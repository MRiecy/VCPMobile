//! Unified [`TopicSyncScheduler`] replacing dual bulk lanes (`active_sync_task`
//! + `spawn_bulk_cache`) and `dirty_topics` / `dirty_debounce_cancel`.
//!
//! Architecture:
//! - Single long-lived background worker woken by `Arc<Notify>` (zero polling);
//! - Strict 3-tier priority queue: `ActiveTopic > DirtySet > FullCatchup`;
//! - Per-`TopicKey` mutual exclusion (only one bulk stream runs at a time, preempted
//!   cleanly when a higher-priority active topic arrives);
//! - Uncommitted dirty topics are preserved back into `DirtySet` on preemption/cancel,
//!   completely eliminating lost dirty batches and cancel races (P1-4).

use super::bulk_stream::{find_pending_bulk_topics, run_bulk_stream, BulkRunOutcome};
use crate::vcp_modules::hub::events::{HubEvent, HubEventEmitter, HubTopicUpdatedEvent};
use crate::vcp_modules::hub::storage::HubWriteExecutor;
use crate::vcp_modules::hub::transport::HubClient;
use crate::vcp_modules::hub::types::{HubBulkProgress, HubBulkStatus};
use crate::vcp_modules::topic_types::TopicKey;
use sqlx::SqlitePool;
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tauri::AppHandle;
use tokio::sync::{Notify, RwLock};
use tokio_util::sync::CancellationToken;

const DIRTY_TOPIC_DEBOUNCE: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub struct SchedulerSession {
    pub client: HubClient,
    pub hub_epoch: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JobPriority {
    FullCatchup = 1,
    DirtySet = 2,
    ActiveTopic = 3,
}

struct RunningJob {
    priority: JobPriority,
    active_key: Option<TopicKey>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct SchedulerQueue {
    session: Option<SchedulerSession>,
    observed_active_topic: Option<TopicKey>,
    pending_active: Option<TopicKey>,
    dirty_queue: VecDeque<TopicKey>,
    dirty_set: HashSet<TopicKey>,
    dirty_ready_at: Option<Instant>,
    full_catchup_requested: bool,
    running: Option<RunningJob>,
}

enum NextWork {
    ActiveTopic {
        session: SchedulerSession,
        key: TopicKey,
        cancel: CancellationToken,
    },
    DirtySet {
        session: SchedulerSession,
        keys: Vec<TopicKey>,
        cancel: CancellationToken,
    },
    FullCatchup {
        session: SchedulerSession,
        cancel: CancellationToken,
    },
    WaitUntil(Instant),
    Park,
}

struct SchedulerInner {
    executor: HubWriteExecutor,
    pool: SqlitePool,
    attachments_root: Option<PathBuf>,
    emitter: Arc<HubEventEmitter>,
    progress: Arc<RwLock<HubBulkProgress>>,
    queue: StdMutex<SchedulerQueue>,
    notify: Arc<Notify>,
    started: AtomicBool,
}

#[derive(Clone)]
pub struct TopicSyncScheduler {
    inner: Arc<SchedulerInner>,
}

impl TopicSyncScheduler {
    pub fn new(
        executor: HubWriteExecutor,
        pool: SqlitePool,
        attachments_root: Option<PathBuf>,
        emitter: Arc<HubEventEmitter>,
    ) -> Self {
        Self {
            inner: Arc::new(SchedulerInner {
                executor,
                pool,
                attachments_root,
                emitter,
                progress: Arc::new(RwLock::new(HubBulkProgress::default())),
                queue: StdMutex::new(SchedulerQueue::default()),
                notify: Arc::new(Notify::new()),
                started: AtomicBool::new(false),
            }),
        }
    }

    /// Start the single scheduler worker loop (idempotent).
    pub fn start(&self, app: AppHandle) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let scheduler = self.clone();
        tauri::async_runtime::spawn(async move {
            scheduler.worker_loop(app).await;
        });
    }

    /// Attach a verified online session (wakes worker immediately if work is pending).
    pub fn attach_session(&self, session: SchedulerSession) {
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            let changed = q
                .session
                .as_ref()
                .is_none_or(|s| s.generation != session.generation || s.hub_epoch != session.hub_epoch);
            if changed {
                if let Some(running) = q.running.as_ref() {
                    running.cancel.cancel();
                }
            }
            q.session = Some(session);
        }
        self.inner.notify.notify_one();
    }

    /// Detach session on disconnect, settings change, or standalone mode.
    pub async fn detach_session(&self, app: &AppHandle) {
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.session = None;
            q.pending_active = None;
            q.dirty_queue.clear();
            q.dirty_set.clear();
            q.dirty_ready_at = None;
            q.full_catchup_requested = false;
            if let Some(running) = q.running.as_ref() {
                running.cancel.cancel();
            }
        }
        let mut p = self.inner.progress.write().await;
        if p.status == HubBulkStatus::Running {
            p.status = HubBulkStatus::Cancelled;
            p.current_topic_id = None;
            self.inner.emitter.publish_bulk_progress(app, p.clone());
        }
        self.inner.notify.notify_one();
    }

    /// Update the currently viewed topic (used to emit `vcp-hub-topic-updated` when
    /// background sync finishes committing the active topic).
    pub fn set_observed_active_topic(&self, key: Option<TopicKey>) {
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.observed_active_topic = key;
    }

    /// Schedule highest-priority hydration for the currently opened topic.
    /// Preempts lower-priority background bulk cleanly without losing dirty topics.
    pub fn request_active_topic(&self, key: TopicKey, force_restart: bool) {
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.observed_active_topic = Some(key.clone());
            // Remove from dirty queue to avoid duplicate scheduling once active completes.
            if q.dirty_set.remove(&key) {
                q.dirty_queue.retain(|k| k != &key);
            }
            if let Some(ref running) = q.running {
                let same_active =
                    running.priority == JobPriority::ActiveTopic && running.active_key.as_ref() == Some(&key);
                if same_active && !force_restart && !running.cancel.is_cancelled() {
                    return;
                }
                if running.priority < JobPriority::ActiveTopic || force_restart || !same_active {
                    running.cancel.cancel();
                }
            }
            q.pending_active = Some(key);
        }
        self.inner.notify.notify_one();
    }

    /// Enqueue closed dirty topics from `/hub/changes` with debounced coalescing.
    pub fn enqueue_dirty_topics(&self, keys: impl IntoIterator<Item = TopicKey>) {
        let mut added = false;
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            for key in keys {
                if q.observed_active_topic.as_ref() == Some(&key) {
                    continue;
                }
                if q.dirty_set.insert(key.clone()) {
                    q.dirty_queue.push_back(key);
                    added = true;
                }
            }
            if added {
                q.dirty_ready_at = Some(Instant::now() + DIRTY_TOPIC_DEBOUNCE);
            }
        }
        if added {
            self.inner.notify.notify_one();
        }
    }

    /// Request a full background cache pass across all pending Hub topics.
    pub async fn request_full_catchup(&self) -> Result<HubBulkProgress, String> {
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.session.is_none() {
                return Err("VChat 中枢当前未在线，无法执行全量历史缓存".to_string());
            }
            q.full_catchup_requested = true;
        }
        let snap = {
            let mut p = self.inner.progress.write().await;
            if p.status != HubBulkStatus::Running {
                *p = HubBulkProgress {
                    status: HubBulkStatus::Running,
                    ..Default::default()
                };
            }
            p.clone()
        };
        self.inner.notify.notify_one();
        Ok(snap)
    }

    /// Cancel an active full catchup job.
    pub async fn cancel_full_catchup(&self, app: &AppHandle) -> HubBulkProgress {
        {
            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.full_catchup_requested = false;
            if let Some(ref running) = q.running {
                if running.priority == JobPriority::FullCatchup {
                    running.cancel.cancel();
                }
            }
        }
        let mut p = self.inner.progress.write().await;
        if p.status == HubBulkStatus::Running {
            p.status = HubBulkStatus::Cancelled;
            p.current_topic_id = None;
            self.inner.emitter.publish_bulk_progress(app, p.clone());
        }
        p.clone()
    }

    pub async fn progress_snapshot(&self) -> HubBulkProgress {
        self.inner.progress.read().await.clone()
    }

    fn take_next_work(&self) -> NextWork {
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = q.session.clone() else {
            return NextWork::Park;
        };

        // Tier 1: ActiveTopic (highest priority, immediate)
        if let Some(key) = q.pending_active.take() {
            let cancel = CancellationToken::new();
            q.running = Some(RunningJob {
                priority: JobPriority::ActiveTopic,
                active_key: Some(key.clone()),
                cancel: cancel.clone(),
            });
            return NextWork::ActiveTopic {
                session,
                key,
                cancel,
            };
        }

        // Tier 2: DirtySet (coalesced after debounce)
        if !q.dirty_queue.is_empty() {
            let now = Instant::now();
            if let Some(ready_at) = q.dirty_ready_at {
                if now < ready_at {
                    return NextWork::WaitUntil(ready_at);
                }
            }
            let keys: Vec<TopicKey> = q.dirty_queue.drain(..).collect();
            q.dirty_set.clear();
            q.dirty_ready_at = None;
            let cancel = CancellationToken::new();
            q.running = Some(RunningJob {
                priority: JobPriority::DirtySet,
                active_key: None,
                cancel: cancel.clone(),
            });
            return NextWork::DirtySet {
                session,
                keys,
                cancel,
            };
        }

        // Tier 3: FullCatchup
        if q.full_catchup_requested {
            q.full_catchup_requested = false;
            let cancel = CancellationToken::new();
            q.running = Some(RunningJob {
                priority: JobPriority::FullCatchup,
                active_key: None,
                cancel: cancel.clone(),
            });
            return NextWork::FullCatchup { session, cancel };
        }

        NextWork::Park
    }

    fn clear_running(&self) {
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.running = None;
    }

    fn requeue_uncommitted_dirty(&self, requested: Vec<TopicKey>, committed: &[TopicKey]) {
        let done: HashSet<&TopicKey> = committed.iter().collect();
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.session.is_none() {
            return;
        }
        let mut any = false;
        for key in requested {
            if !done.contains(&key) && q.dirty_set.insert(key.clone()) {
                q.dirty_queue.push_back(key);
                any = true;
            }
        }
        if any && q.dirty_ready_at.is_none() {
            q.dirty_ready_at = Some(Instant::now());
        }
    }

    async fn worker_loop(&self, app: AppHandle) {
        loop {
            let work = self.take_next_work();
            match work {
                NextWork::Park => {
                    self.inner.notify.notified().await;
                }
                NextWork::WaitUntil(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    tokio::select! {
                        biased;
                        _ = self.inner.notify.notified() => {}
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                NextWork::ActiveTopic {
                    session,
                    key,
                    cancel,
                } => {
                    let needs = find_pending_bulk_topics(&self.inner.pool, Some(std::slice::from_ref(&key)))
                        .await
                        .map(|v| !v.is_empty())
                        .unwrap_or(false);
                    if needs && !cancel.is_cancelled() {
                        let local_progress = Arc::new(RwLock::new(HubBulkProgress::default()));
                        let emit_app = app.clone();
                        let emitter = self.inner.emitter.clone();
                        let res = run_bulk_stream(
                            self.inner.executor.clone(),
                            self.inner.pool.clone(),
                            session.client,
                            session.hub_epoch,
                            self.inner.attachments_root.clone(),
                            Some(vec![key.clone()]),
                            cancel,
                            local_progress,
                            |_| {},
                            move |committed_key, written, history_reset| {
                                emitter.emit(
                                    &emit_app,
                                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                                        committed_key,
                                        written,
                                        history_reset,
                                    )),
                                );
                            },
                        )
                        .await;
                        if let Err(err) = res {
                            log::debug!(
                                "[HubScheduler] Active-topic sync ended for {}: {err}",
                                key.topic_id
                            );
                        }
                    }
                    self.clear_running();
                }
                NextWork::DirtySet {
                    session,
                    keys,
                    cancel,
                } => {
                    let local_progress = Arc::new(RwLock::new(HubBulkProgress::default()));
                    let emit_app = app.clone();
                    let emitter = self.inner.emitter.clone();
                    let sched_ref = self.clone();
                    let res = run_bulk_stream(
                        self.inner.executor.clone(),
                        self.inner.pool.clone(),
                        session.client,
                        session.hub_epoch,
                        self.inner.attachments_root.clone(),
                        Some(keys.clone()),
                        cancel.clone(),
                        local_progress,
                        |_| {},
                        move |committed_key, written, history_reset| {
                            let is_observed = sched_ref
                                .inner
                                .queue
                                .lock()
                                .ok()
                                .and_then(|g| g.observed_active_topic.as_ref().map(|k| k == committed_key))
                                .unwrap_or(false);
                            if is_observed {
                                emitter.emit(
                                    &emit_app,
                                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                                        committed_key,
                                        written,
                                        history_reset,
                                    )),
                                );
                            }
                        },
                    )
                    .await;
                    self.clear_running();
                    match res {
                        Ok(BulkRunOutcome::Cancelled { committed_topics }) => {
                            // Preempted by ActiveTopic: preserve uncommitted dirty topics!
                            self.requeue_uncommitted_dirty(keys, &committed_topics);
                        }
                        Ok(BulkRunOutcome::Completed | BulkRunOutcome::StaleRetriesExhausted) => {}
                        Err(err) => {
                            log::warn!("[HubScheduler] DirtySet sync failed: {err}");
                        }
                    }
                }
                NextWork::FullCatchup { session, cancel } => {
                    let prog_app = app.clone();
                    let prog_emitter = self.inner.emitter.clone();
                    let commit_app = app.clone();
                    let commit_emitter = self.inner.emitter.clone();
                    let sched_ref = self.clone();
                    let res = run_bulk_stream(
                        self.inner.executor.clone(),
                        self.inner.pool.clone(),
                        session.client,
                        session.hub_epoch,
                        self.inner.attachments_root.clone(),
                        None,
                        cancel.clone(),
                        self.inner.progress.clone(),
                        move |prog| {
                            prog_emitter.publish_bulk_progress(&prog_app, prog.clone());
                        },
                        move |committed_key, written, history_reset| {
                            let is_observed = sched_ref
                                .inner
                                .queue
                                .lock()
                                .ok()
                                .and_then(|g| g.observed_active_topic.as_ref().map(|k| k == committed_key))
                                .unwrap_or(false);
                            if is_observed {
                                commit_emitter.emit(
                                    &commit_app,
                                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                                        committed_key,
                                        written,
                                        history_reset,
                                    )),
                                );
                            }
                        },
                    )
                    .await;

                    let was_preempted_by_active = {
                        let q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.session.is_some() && q.pending_active.is_some()
                    };
                    self.clear_running();

                    match res {
                        Ok(BulkRunOutcome::Cancelled { .. }) if was_preempted_by_active => {
                            // ActiveTopic preempted FullCatchup: resume FullCatchup right after ActiveTopic finishes!
                            let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
                            q.full_catchup_requested = true;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            log::warn!("[HubScheduler] FullCatchup failed: {err}");
                        }
                    }
                }
            }
        }
    }
}
