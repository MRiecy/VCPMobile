//! Single persistent `rusqlite` write executor for ALL 5 Hub downlink write paths
//! (`bootstrap`, `changes`, `page`, `bulk`, `turn_end`, plus avatar/archive maintenance).
//!
//! Strictly serialized with `sqlx` business + Outbox transactions through
//! `DbState::write_coordinator().acquire_lease(...)` — NEVER touches business+Outbox
//! uplink enqueues, and holds the `WriteLease` in a cancellation-safe durable task
//! until `rusqlite` has finished committing or rolling back.

use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::persistence::db_health;
use crate::vcp_modules::topic_types::TopicKey;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// Online submitted-question in-place promotion payload (`POST /hub/chat/submit` watermark receipt).
#[derive(Debug, Clone)]
pub struct SubmittedQuestionPromotion {
    pub topic: TopicKey,
    pub message_id: String,
    pub hub_epoch: String,
    pub history_reset_seq: i64,
    pub remote_msg_count: i64,
    pub topic_seq: i64,
    pub question_ordinal: i64,
}

/// Outcome of [`HubWriteExecutor::promote_submitted_question`].
#[derive(Debug, Clone, Copy)]
pub struct SubmittedQuestionOutcome {
    pub promoted: bool,
    pub needs_refresh: bool,
}

/// Controls whether [`HubWriteExecutor::execute_tx`] commits or explicitly rolls back
/// (without issuing a wasteful empty commit when a guard short-circuits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxControl<T> {
    Commit(T),
    Rollback(T),
}

type BoxedTxJob = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

struct PersistentWorker {
    tx: std::sync::mpsc::SyncSender<BoxedTxJob>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl PersistentWorker {
    fn spawn(db_path: PathBuf) -> Result<Self, String> {
        if db_path.as_os_str().is_empty() {
            return Err("HubWriteExecutor 需要物理文件路径的 SQLite 数据库".to_string());
        }
        db_health::ensure_writable()?;
        let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<BoxedTxJob>(4);
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let join = std::thread::Builder::new()
            .name("vcp-hub-writer".to_string())
            .spawn(move || {
                let mut conn = match open_hub_rusqlite_connection(&db_path) {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                while let Ok(job) = job_rx.recv() {
                    job(&mut conn);
                }
            })
            .map_err(|e| format!("启动 Hub rusqlite 写线程失败: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| "初始化 Hub rusqlite 写线程失败".to_string())??;

        Ok(Self {
            tx: job_tx,
            join: Some(join),
        })
    }
}

fn open_hub_rusqlite_connection(db_path: &Path) -> Result<Connection, String> {
    let _scope = db_health::MainRusqliteScope::enter();
    db_health::ensure_writable()?;
    let conn = Connection::open(db_path).map_err(|e| format!("打开 Hub rusqlite 连接失败: {e}"))?;
    db_health::protect_rusqlite(&conn)
        .map_err(|e| format!("配置 Hub rusqlite 健康保护失败: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("设置 Hub rusqlite busy_timeout 失败: {e}"))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = 1;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16384;",
    )
    .map_err(|e| format!("配置 Hub rusqlite PRAGMA 失败: {e}"))?;
    Ok(conn)
}

struct HubWriteExecutorInner {
    db: DbState,
    runtime: Handle,
    worker: StdMutex<Option<PersistentWorker>>,
}

/// Process-wide (per `DbState`) persistent `rusqlite` executor shared across all
/// Hub downlink write paths. Cheaply `Clone`-able.
#[derive(Clone)]
pub struct HubWriteExecutor {
    inner: Arc<HubWriteExecutorInner>,
}

impl HubWriteExecutor {
    pub fn new(db: DbState) -> Self {
        Self {
            inner: Arc::new(HubWriteExecutorInner {
                db,
                runtime: Handle::current(),
                worker: StdMutex::new(None),
            }),
        }
    }

    fn sender(&self) -> Result<std::sync::mpsc::SyncSender<BoxedTxJob>, String> {
        let mut guard = self.inner.worker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref worker) = *guard {
            return Ok(worker.tx.clone());
        }
        let spawned = PersistentWorker::spawn(self.inner.db.path.clone())?;
        let tx = spawned.tx.clone();
        *guard = Some(spawned);
        Ok(tx)
    }

    fn reset_worker(&self) {
        let stale = {
            let mut guard = self.inner.worker.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut worker) = stale {
            drop(worker.tx);
            if let Some(join) = worker.join.take() {
                let _ = join.join();
            }
        }
    }

    /// Execute one `BEGIN IMMEDIATE` transaction on the persistent `rusqlite` thread,
    /// serialized with all `sqlx` transactions via `DbState::write_coordinator()`.
    ///
    /// Cancellation-safe: once the write lease is acquired and the job is dispatched,
    /// a durable runtime task keeps holding the `WriteLease` until SQLite finishes
    /// committing or rolling back, even if the caller's future is dropped.
    pub async fn execute_tx<T, F>(&self, operation: &'static str, work: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<TxControl<T>, String> + Send + 'static,
    {
        db_health::ensure_writable()?;
        let mut lease = self
            .inner
            .db
            .write_coordinator()
            .acquire_lease(operation)
            .await;
        db_health::ensure_writable()?;

        let started = Instant::now();
        let (reply_tx, reply_rx) = oneshot::channel::<Result<(T, &'static str), String>>();
        let job: BoxedTxJob = Box::new(move |conn: &mut Connection| {
            let res = run_immediate_tx(conn, work);
            let _ = reply_tx.send(res);
        });

        let send_res = match self.sender() {
            Ok(tx) => tx.send(job),
            Err(err) => {
                lease.finish("worker_init_failed", started.elapsed());
                return Err(err);
            }
        };

        if let Err(std::sync::mpsc::SendError(unsent_job)) = send_res {
            // Worker thread died unexpectedly; recreate once and retry dispatch while holding lease.
            self.reset_worker();
            let tx = match self.sender() {
                Ok(tx) => tx,
                Err(err) => {
                    lease.finish("worker_restart_failed", started.elapsed());
                    return Err(err);
                }
            };
            if tx.send(unsent_job).is_err() {
                lease.finish("channel_closed", started.elapsed());
                return Err(format!("Hub rusqlite 写线程已退出 ({operation})"));
            }
        }

        // Hold `lease` in a durable runtime task so caller cancellation NEVER releases
        // the process-local write mutex while rusqlite is mid-transaction.
        let durable = self.inner.runtime.spawn(async move {
            let outcome = reply_rx.await;
            let elapsed = started.elapsed();
            match outcome {
                Ok(Ok((val, tag))) => {
                    lease.finish(tag, elapsed);
                    Ok(val)
                }
                Ok(Err(err)) => {
                    lease.finish("failed", elapsed);
                    Err(err)
                }
                Err(_) => {
                    lease.finish("worker_dropped_failed", elapsed);
                    Err(format!("Hub rusqlite 写事务未返回结果 ({operation})"))
                }
            }
        });

        durable
            .await
            .map_err(|e| format!("Hub rusqlite 持久化写任务异常 ({operation}): {e}"))?
    }

    /// Atomically promote a locally appended online user question to `sync_origin = 'hub'`
    /// with its assigned `question_ordinal`, evicting any colliding stale `'hub'` occupant
    /// and advancing `TopicCacheState` only when tail continuity holds.
    pub async fn promote_submitted_question(
        &self,
        req: SubmittedQuestionPromotion,
    ) -> Result<SubmittedQuestionOutcome, String> {
        self.execute_tx("hub.promote_question", move |tx| {
            super::message_repo::promote_submitted_question_in_tx(tx, &req)
        })
        .await
    }
}

fn run_immediate_tx<T, F>(conn: &mut Connection, work: F) -> Result<(T, &'static str), String>
where
    F: FnOnce(&Transaction<'_>) -> Result<TxControl<T>, String>,
{
    let _scope = db_health::MainRusqliteScope::enter();
    db_health::ensure_writable()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("启动 Hub rusqlite 事务失败: {e}"))?;

    match work(&tx)? {
        TxControl::Commit(val) => {
            db_health::ensure_writable()?;
            tx.commit()
                .map_err(|e| format!("提交 Hub rusqlite 事务失败: {e}"))?;
            Ok((val, "committed"))
        }
        TxControl::Rollback(val) => {
            // Explicit drop triggers SQLite ROLLBACK cleanly with zero empty commit.
            drop(tx);
            Ok((val, "rolled_back"))
        }
    }
}
