//! Strict FIFO Outbox draining engine with cross-scope causal barriers.
//!
//! Fixes over legacy `hub/outbox.rs`:
//! - **P0-2 strict `MIN(seq)` FIFO**: `claim_next_row` always inspects the true scope
//!   queue head (`MIN(seq)` over `pending`/`inflight`/`retry_wait`); if the head is an
//!   unexpired `retry_wait` row (and `!force_immediate`), returns `None` so the entire
//!   scope waits instead of skipping ahead and triggering spurious continuation forks;
//! - **Zero `LIMIT 16` starvation**: `pick_ready_scopes` computes scope heads via CTE
//!   and enforces owner-before-topic causality directly in SQL;
//! - **`TopicBranch` barrier**: checks `'inflight'` in addition to `'pending'`/`'retry_wait'`
//!   and forces `force_immediate = true` when draining source scope;
//! - **`OwnerDelete` barrier**: waits for any `'inflight'` child topic scopes to finish
//!   and prunes residual pending child rows before issuing `DELETE /hub/owners/...`;
//! - **P1-5 auth & backoff hygiene**: 401/403 pauses retry without `dead_letter` and
//!   triggers `on_auth_rejected`; retry backoff adds ±20% jitter; reconnecting to
//!   `HubOnline` resets `retry_wait.next_retry_at = 0` for immediate flush; `scope_locks`
//!   uses `Weak<Mutex<()>>` to eliminate unbounded memory growth.

use super::ops::fork::commit_continuation_fork_in_tx;
use super::ops::turn_append::promote_turn_append_in_tx;
use super::ops::{
    message as message_ops, owner as owner_ops, topic as topic_ops, turn_append as turn_ops,
    OpExecError, OutboxPayload, OutboxRow, PostSuccessAction,
};
use crate::vcp_modules::chat::chat_focus::DeleteScope;
use crate::vcp_modules::chat::chat_navigation::observe_target_deletion;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::events::{
    HubDirectoryUpdateKind, HubDirectoryUpdatedEvent, HubEvent, HubTopicUpdatedEvent,
};
use crate::vcp_modules::hub::runtime::{HubRuntime, SessionLease};
use crate::vcp_modules::hub::shield::{global_destructive_gen, owner_scope_key, topic_scope_key};
use crate::vcp_modules::hub::types::{
    HubOutboxItemDto, HubOutboxRejectedEvent, HubOutboxStatusDto, HubTurnForkedEvent,
};
use crate::vcp_modules::infra::utils::now_millis;
use crate::vcp_modules::topic_types::{recompute_topic_activity, TopicKey};
use rand::Rng;
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::sync::{Mutex, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

const MAX_CONCURRENT_SCOPES: usize = 3;
const MAX_ONLINE_RETRIES: i32 = 12;
const INITIAL_BACKOFF_MS: i64 = 1_000;
const MAX_BACKOFF_MS: i64 = 60_000;
const SCOPE_LOCK_PRUNE_THRESHOLD: usize = 64;

#[derive(Debug, Clone)]
pub enum OutboxFlushError {
    Cancelled,
    Offline(String),
    Rejected(String),
    Other(String),
}

impl std::fmt::Display for OutboxFlushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "请求已取消"),
            Self::Offline(msg) | Self::Rejected(msg) | Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

enum PostCommitEmit {
    TopicUpdated {
        key: TopicKey,
        written_messages: usize,
        needs_refresh: bool,
        compensation_enqueued: bool,
    },
    TurnForked {
        event: HubTurnForkedEvent,
        source_key: TopicKey,
        source_soft_deleted: bool,
        topic_seq: i64,
    },
}

enum CompleteRowOutcome {
    Committed(Option<PostCommitEmit>),
    GenerationExpired,
}

struct ActiveScopeGuard {
    active_scopes: Arc<StdMutex<HashSet<String>>>,
    scope_key: Option<String>,
}

impl ActiveScopeGuard {
    fn try_register(active_scopes: &Arc<StdMutex<HashSet<String>>>, scope_key: &str) -> Option<Self> {
        let mut guard = active_scopes.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(scope_key.to_string()) {
            Some(Self {
                active_scopes: active_scopes.clone(),
                scope_key: Some(scope_key.to_string()),
            })
        } else {
            None
        }
    }
}

impl Drop for ActiveScopeGuard {
    fn drop(&mut self) {
        if let Some(key) = self.scope_key.take() {
            if let Ok(mut guard) = self.active_scopes.lock() {
                guard.remove(&key);
            }
        }
    }
}

pub struct OutboxEngine {
    notify: Arc<Notify>,
    started: AtomicBool,
    scope_locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    active_scopes: Arc<StdMutex<HashSet<String>>>,
    concurrency: Arc<Semaphore>,
}

impl Default for OutboxEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboxEngine {
    pub fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            started: AtomicBool::new(false),
            scope_locks: StdMutex::new(HashMap::new()),
            active_scopes: Arc::new(StdMutex::new(HashSet::new())),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_SCOPES)),
        }
    }

    pub fn notify(&self) {
        self.notify.notify_one();
    }

    /// Leak-free per-scope mutex lookup backed by `Weak<Mutex<()>>`.
    fn scope_lock(&self, scope_key: &str) -> Arc<Mutex<()>> {
        let mut map = self
            .scope_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(scope_key).and_then(Weak::upgrade) {
            return existing;
        }
        if map.len() >= SCOPE_LOCK_PRUNE_THRESHOLD {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock = Arc::new(Mutex::new(()));
        map.insert(scope_key.to_string(), Arc::downgrade(&lock));
        lock
    }

    /// Reset any stale `inflight` rows left behind by a previous process crash.
    pub async fn reset_stale_inflight(db: &DbState) -> Result<u64, String> {
        let mut tx = db.write_transaction("hub.outbox.reset_inflight").await?;
        let res = sqlx::query(
            "UPDATE offline_outbox SET status = 'pending', updated_at = ? WHERE status = 'inflight'",
        )
        .bind(now_millis())
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(res.rows_affected())
    }

    /// P1-5: When Hub transitions back into `HubOnline`, immediately zero `next_retry_at`
    /// on transient `retry_wait` rows and wake the drainer without waiting out stale backoff.
    pub async fn on_hub_online(&self, db: &DbState) {
        let res: Result<(), String> = async {
            let mut tx = db.write_transaction("hub.outbox.online_reset").await?;
            sqlx::query(
                "UPDATE offline_outbox
                 SET next_retry_at = 0, updated_at = ?
                 WHERE status = 'retry_wait' AND next_retry_at > 0",
            )
            .bind(now_millis())
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            Ok(())
        }
        .await;
        if let Err(err) = res {
            log::warn!("[HubOutbox] Failed to reset retry_wait timers on HubOnline: {err}");
        }
        self.notify();
    }

    /// Spawn the background `Notify`-driven drainer loop once.
    pub fn ensure_started(self: &Arc<Self>, app: AppHandle, runtime: HubRuntime) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let engine = self.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(db) = app.try_state::<DbState>() {
                if let Err(err) = Self::reset_stale_inflight(db.inner()).await {
                    log::warn!("[HubOutbox] Failed to reset stale inflight rows: {err}");
                }
            }
            engine.drainer_loop(app, runtime).await;
        });
    }

    async fn drainer_loop(self: Arc<Self>, app: AppHandle, runtime: HubRuntime) {
        loop {
            let notified = self.notify.notified();
            if !runtime.is_online() {
                notified.await;
                continue;
            }
            let Some(db_state) = app.try_state::<DbState>() else {
                notified.await;
                continue;
            };
            let db = db_state.inner();
            let now = now_millis();

            let ready_scopes = match self.pick_ready_scopes(&db.pool, now).await {
                Ok(scopes) => scopes,
                Err(err) => {
                    log::warn!("[HubOutbox] Failed to scan ready scopes: {err}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };

            let mut spawned_any = false;
            for scope_key in ready_scopes {
                let Ok(permit) = self.concurrency.clone().try_acquire_owned() else {
                    break;
                };
                let Some(active_guard) =
                    ActiveScopeGuard::try_register(&self.active_scopes, &scope_key)
                else {
                    drop(permit);
                    continue;
                };
                spawned_any = true;
                let engine = self.clone();
                let app_c = app.clone();
                let runtime_c = runtime.clone();
                tauri::async_runtime::spawn(async move {
                    let _permit = permit;
                    let _active_guard = active_guard;
                    let _ = engine
                        .drain_single_scope(&app_c, &runtime_c, &scope_key, false, None)
                        .await;
                    drop(_active_guard);
                    engine.notify.notify_one();
                });
            }

            if spawned_any {
                continue;
            }

            // Sleep until notified OR until the earliest retry_wait scope head becomes due.
            let next_retry: Option<i64> = sqlx::query_scalar(
                "SELECT MIN(o.next_retry_at)
                 FROM (
                     SELECT scope_key, MIN(seq) AS head_seq
                     FROM offline_outbox
                     WHERE status IN ('pending', 'inflight', 'retry_wait')
                     GROUP BY scope_key
                 ) h
                 JOIN offline_outbox o ON o.seq = h.head_seq
                 WHERE o.status = 'retry_wait'",
            )
            .fetch_optional(&db.pool)
            .await
            .ok()
            .flatten();

            match next_retry {
                Some(ts) if ts > 0 => {
                    let wait_ms = (ts - now_millis()).clamp(50, MAX_BACKOFF_MS) as u64;
                    tokio::select! {
                        _ = notified => {}
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                    }
                }
                _ => {
                    notified.await;
                }
            }
        }
    }

    /// Select ready scopes using true `MIN(seq)` scope heads and SQL owner-before-topic
    /// enforcement with zero `LIMIT 16` starvation.
    async fn pick_ready_scopes(
        &self,
        pool: &SqlitePool,
        now: i64,
    ) -> Result<Vec<String>, String> {
        let candidate_scopes: Vec<String> = sqlx::query_scalar(
            "WITH scope_heads AS (
                 SELECT scope_key, MIN(seq) AS head_seq
                 FROM offline_outbox
                 WHERE status IN ('pending', 'inflight', 'retry_wait')
                 GROUP BY scope_key
             )
             SELECT o.scope_key
             FROM scope_heads h
             JOIN offline_outbox o ON o.seq = h.head_seq
             WHERE (o.status = 'pending' OR (o.status = 'retry_wait' AND o.next_retry_at <= ?))
               AND (
                   o.scope_key NOT LIKE 'topic:%'
                   OR NOT EXISTS (
                       SELECT 1 FROM offline_outbox ow
                       WHERE ow.scope_key = 'owner:' || o.owner_type || ':' || o.owner_id
                         AND ow.status IN ('pending', 'inflight', 'retry_wait')
                   )
               )
             ORDER BY o.seq ASC",
        )
        .bind(now)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;

        let active = self
            .active_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut selected = Vec::with_capacity(MAX_CONCURRENT_SCOPES);
        for scope_key in candidate_scopes {
            if active.contains(&scope_key) {
                continue;
            }
            selected.push(scope_key);
            if selected.len() >= MAX_CONCURRENT_SCOPES {
                break;
            }
        }
        Ok(selected)
    }

    /// Pre-submit barrier: drain `owner:<type>:<id>` first, then `topic:<type>:<id>:<tid>`
    /// (forcing immediate claim so interactive sends flush without waiting on retry backoff).
    pub async fn flush_scope(
        self: &Arc<Self>,
        app: &AppHandle,
        runtime: &HubRuntime,
        key: &TopicKey,
        cancel: &CancellationToken,
    ) -> Result<(), OutboxFlushError> {
        if cancel.is_cancelled() {
            return Err(OutboxFlushError::Cancelled);
        }
        let o_scope = owner_scope_key(&key.owner_type, &key.owner_id);
        self.drain_single_scope(app, runtime, &o_scope, true, Some(cancel))
            .await?;
        if cancel.is_cancelled() {
            return Err(OutboxFlushError::Cancelled);
        }
        let t_scope = topic_scope_key(key);
        self.drain_single_scope(app, runtime, &t_scope, true, Some(cancel))
            .await?;
        Ok(())
    }

    async fn drain_single_scope(
        self: &Arc<Self>,
        app: &AppHandle,
        runtime: &HubRuntime,
        scope_key: &str,
        force_immediate: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), OutboxFlushError> {
        let Some(db_state) = app.try_state::<DbState>() else {
            return Err(OutboxFlushError::Other("数据库尚未初始化".to_string()));
        };
        let db = db_state.inner();

        // Zero-lock fast path: check read-only existence before acquiring scope lock or BEGIN IMMEDIATE.
        let has_work: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM offline_outbox
                 WHERE scope_key = ? AND status IN ('pending', 'inflight', 'retry_wait')
             )",
        )
        .bind(scope_key)
        .fetch_one(&db.pool)
        .await
        .unwrap_or(true);
        if !has_work {
            return Ok(());
        }

        let lock = self.scope_lock(scope_key);
        let _guard = match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(OutboxFlushError::Cancelled),
                g = lock.lock() => g,
            },
            None => lock.lock().await,
        };

        let mut completed_any = false;
        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                if completed_any {
                    self.emit_status_changed(app, db, runtime).await;
                }
                return Err(OutboxFlushError::Cancelled);
            }

            let Some(lease) = runtime.session_lease() else {
                if completed_any {
                    self.emit_status_changed(app, db, runtime).await;
                }
                return Err(OutboxFlushError::Offline(
                    "VChat 中枢当前未在线".to_string(),
                ));
            };

            let row = self
                .claim_next_row(db, scope_key, force_immediate)
                .await
                .map_err(OutboxFlushError::Other)?;
            let Some(row) = row else {
                if completed_any {
                    self.emit_status_changed(app, db, runtime).await;
                }
                return Ok(());
            };

            if lease.cancel.is_cancelled() || !runtime.is_generation_current(lease.generation) {
                let _ = self.requeue_or_collapse_row(db, &row).await;
                if completed_any {
                    self.emit_status_changed(app, db, runtime).await;
                }
                return Err(OutboxFlushError::Offline(
                    "VChat 中枢当前未在线".to_string(),
                ));
            }

            let parsed_payload = match serde_json::from_str::<OutboxPayload>(&row.payload_json) {
                Ok(p) => p,
                Err(err) => {
                    let msg = format!("Outbox 载荷解析失败: {err}");
                    self.reject_row(app, db, runtime, &row, &msg)
                        .await
                        .map_err(OutboxFlushError::Other)?;
                    completed_any = false;
                    if force_immediate {
                        return Err(OutboxFlushError::Rejected(msg));
                    }
                    continue;
                }
            };

            // If `topic.create` was reset from stale `inflight` after the user already deleted
            // the local uncreated topic, collapse `topic.create` + trailing `topic.delete` directly.
            if matches!(parsed_payload, OutboxPayload::TopicCreate { .. })
                && self
                    .collapse_deleted_uncreated_topic_scope(db, &row)
                    .await
                    .unwrap_or(false)
            {
                completed_any = true;
                continue;
            }

            // Cross-scope causal barrier 1: `topic.branch` registers `src_scope` in `active_scopes`
            // during nested flush, and pauses in `retry_wait` with an explicit reason if the source
            // topic has a blocking `rejected` / `dead_letter` `turn.append` (or create/branch).
            if let OutboxPayload::TopicBranch {
                ref source_topic_id,
                ..
            } = parsed_payload
            {
                if !source_topic_id.is_empty() && source_topic_id != &row.topic_id {
                    let src_scope = topic_scope_key(&TopicKey::new(
                        &row.owner_type,
                        &row.owner_id,
                        source_topic_id,
                    ));
                    let src_busy: bool = sqlx::query_scalar(
                        "SELECT EXISTS(
                             SELECT 1 FROM offline_outbox
                             WHERE scope_key = ?
                               AND status IN ('pending', 'inflight', 'retry_wait')
                         )",
                    )
                    .bind(&src_scope)
                    .fetch_one(&db.pool)
                    .await
                    .unwrap_or(false);
                    if src_busy {
                        let _nested_active =
                            ActiveScopeGuard::try_register(&self.active_scopes, &src_scope);
                        let res = Box::pin(self.drain_single_scope(
                            app,
                            runtime,
                            &src_scope,
                            true, // Always force_immediate across topic.branch barrier
                            cancel,
                        ))
                        .await;
                        drop(_nested_active);
                        if let Err(err) = res {
                            // Fall through to inspect whether `src_scope` now has a blocking
                            // `rejected`/`dead_letter` prerequisite; otherwise requeue & return.
                            if let Some((blk_op, blk_status)) = self
                                .find_blocking_source_op(&db.pool, &src_scope, row.seq)
                                .await
                            {
                                let reason = format!(
                                    "等待源话题 ({source_topic_id}) 前置未决操作 ({blk_op}: {blk_status}) 处理后再同步分支"
                                );
                                let _ = self
                                    .schedule_retry(
                                        db,
                                        row.seq,
                                        row.retry_count,
                                        now_millis().saturating_add(MAX_BACKOFF_MS),
                                        &reason,
                                    )
                                    .await;
                                self.emit_status_changed(app, db, runtime).await;
                                return Err(OutboxFlushError::Other(reason));
                            }
                            let _ = self.requeue_or_collapse_row(db, &row).await;
                            if completed_any {
                                self.emit_status_changed(app, db, runtime).await;
                            }
                            return Err(err);
                        }
                    }

                    if let Some((blk_op, blk_status)) = self
                        .find_blocking_source_op(&db.pool, &src_scope, row.seq)
                        .await
                    {
                        let reason = format!(
                            "等待源话题 ({source_topic_id}) 前置未决操作 ({blk_op}: {blk_status}) 处理后再同步分支"
                        );
                        self.schedule_retry(
                            db,
                            row.seq,
                            row.retry_count,
                            now_millis().saturating_add(MAX_BACKOFF_MS),
                            &reason,
                        )
                        .await
                        .map_err(OutboxFlushError::Other)?;
                        self.emit_status_changed(app, db, runtime).await;
                        return Err(OutboxFlushError::Other(reason));
                    }
                }
            }

            // Cross-scope causal barrier 2: `owner.delete` blocks until all currently
            // `inflight` child topic scopes complete so in-flight topic HTTP writes cannot
            // race with or resurrect after `DELETE /hub/owners/...`.
            if parsed_payload.op_type().spec().waits_for_inflight_child_topics {
                if let Err(err) = self
                    .wait_inflight_child_topics(
                        db,
                        &row.owner_type,
                        &row.owner_id,
                        &lease.cancel,
                        cancel,
                    )
                    .await
                {
                    let _ = self.requeue_or_collapse_row(db, &row).await;
                    if completed_any {
                        self.emit_status_changed(app, db, runtime).await;
                    }
                    return Err(err);
                }
            }

            let exec_fut = self.execute_op(app, db, runtime, &lease, &row, &parsed_payload);
            let outcome = match cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => {
                        let _ = self.requeue_or_collapse_row(db, &row).await;
                        if completed_any {
                            self.emit_status_changed(app, db, runtime).await;
                        }
                        return Err(OutboxFlushError::Cancelled);
                    }
                    _ = lease.cancel.cancelled() => {
                        let _ = self.requeue_or_collapse_row(db, &row).await;
                        if completed_any {
                            self.emit_status_changed(app, db, runtime).await;
                        }
                        return Err(OutboxFlushError::Offline(
                            "VChat 中枢会话已断开或切换".to_string(),
                        ));
                    }
                    res = exec_fut => res,
                },
                None => tokio::select! {
                    biased;
                    _ = lease.cancel.cancelled() => {
                        let _ = self.requeue_or_collapse_row(db, &row).await;
                        if completed_any {
                            self.emit_status_changed(app, db, runtime).await;
                        }
                        return Err(OutboxFlushError::Offline(
                            "VChat 中枢会话已断开或切换".to_string(),
                        ));
                    }
                    res = exec_fut => res,
                },
            };

            match outcome {
                Ok(post_action) => {
                    match self
                        .complete_row(db, runtime, lease.generation, &row, post_action)
                        .await
                    {
                        Ok(CompleteRowOutcome::Committed(post_emit)) => {
                            if let Some(emit) = post_emit {
                                self.emit_post_commit_events(app, runtime, emit).await;
                            }
                            completed_any = true;
                        }
                        Ok(CompleteRowOutcome::GenerationExpired) => {
                            if completed_any {
                                self.emit_status_changed(app, db, runtime).await;
                            }
                            return Err(OutboxFlushError::Offline(
                                "VChat 中枢会话代际已变更".to_string(),
                            ));
                        }
                        Err(err) => {
                            // Never leave a zombie `'inflight'` row locking the scope forever!
                            log::error!(
                                "[HubOutbox] complete_row failed for {} (seq={}): {err}",
                                row.op_type,
                                row.seq
                            );
                            if runtime.is_online()
                                && !lease.cancel.is_cancelled()
                                && runtime.is_generation_current(lease.generation)
                            {
                                let next_retry = row.retry_count.saturating_add(1);
                                let backoff = jittered_backoff_ms(next_retry);
                                if self
                                    .schedule_retry(
                                        db,
                                        row.seq,
                                        next_retry,
                                        now_millis().saturating_add(backoff),
                                        &format!("本地落盘提交失败: {err}"),
                                    )
                                    .await
                                    .is_err()
                                {
                                    let _ = self.requeue_pending(db, row.seq).await;
                                }
                            } else {
                                let _ = self.requeue_pending(db, row.seq).await;
                            }
                            self.emit_status_changed(app, db, runtime).await;
                            return Err(OutboxFlushError::Other(err));
                        }
                    }
                }
                Err(OpExecError::Reject(message)) => {
                    self.reject_row(app, db, runtime, &row, &message)
                        .await
                        .map_err(OutboxFlushError::Other)?;
                    completed_any = false;
                    if force_immediate {
                        return Err(OutboxFlushError::Rejected(message));
                    }
                }
                Err(OpExecError::Unauthorized(message)) => {
                    // P1-5: NEVER move auth failure to `dead_letter`; requeue to `pending`
                    // without incrementing `retry_count` and trigger `on_auth_rejected`.
                    let _ = self.requeue_or_collapse_row(db, &row).await;
                    runtime
                        .on_auth_rejected(app, lease.generation, message.clone())
                        .await;
                    if completed_any {
                        self.emit_status_changed(app, db, runtime).await;
                    }
                    return Err(OutboxFlushError::Offline(message));
                }
                Err(OpExecError::Retryable(message)) => {
                    if self
                        .collapse_deleted_uncreated_topic_scope(db, &row)
                        .await
                        .unwrap_or(false)
                    {
                        self.emit_status_changed(app, db, runtime).await;
                        continue;
                    }
                    if !runtime.is_online()
                        || lease.cancel.is_cancelled()
                        || !runtime.is_generation_current(lease.generation)
                    {
                        let _ = self.requeue_pending(db, row.seq).await;
                        if completed_any {
                            self.emit_status_changed(app, db, runtime).await;
                        }
                        return Err(OutboxFlushError::Offline(message));
                    }
                    let next_retry = row.retry_count.saturating_add(1);
                    if next_retry >= MAX_ONLINE_RETRIES {
                        self.mark_dead_letter(app, db, runtime, &row, &message)
                            .await
                            .map_err(OutboxFlushError::Other)?;
                    } else {
                        let backoff = jittered_backoff_ms(next_retry);
                        self.schedule_retry(
                            db,
                            row.seq,
                            next_retry,
                            now_millis().saturating_add(backoff),
                            &message,
                        )
                        .await
                        .map_err(OutboxFlushError::Other)?;
                        self.emit_status_changed(app, db, runtime).await;
                    }
                    return Err(OutboxFlushError::Offline(message));
                }
            }
        }
    }

    async fn find_blocking_source_op(
        &self,
        pool: &SqlitePool,
        src_scope: &str,
        before_seq: i64,
    ) -> Option<(String, String)> {
        sqlx::query_as::<_, (String, String)>(
            "SELECT op_type, status
             FROM offline_outbox
             WHERE scope_key = ?
               AND seq < ?
               AND op_type IN ('turn.append', 'topic.create', 'topic.branch')
               AND status IN ('rejected', 'dead_letter')
             ORDER BY seq ASC
             LIMIT 1",
        )
        .bind(src_scope)
        .bind(before_seq)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    }

    /// When a `topic.create` op has not yet been created on remote (`topics.remote_msg_count IS NULL`)
    /// and the user deleted the topic locally while `topic.create` was `'inflight'`
    /// (`topics.deleted_at IS NOT NULL`), atomically eliminate `topic.create` and any subsequent
    /// ops in this topic scope (including trailing `topic.delete`).
    async fn collapse_deleted_uncreated_topic_scope(
        &self,
        db: &DbState,
        row: &OutboxRow,
    ) -> Result<bool, String> {
        if row.op_type != "topic.create" || row.topic_id.is_empty() {
            return Ok(false);
        }
        let mut tx = db
            .write_transaction("hub.outbox.collapse_deleted_topic_create")
            .await?;
        let state: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT deleted_at, remote_msg_count
             FROM topics
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(&row.owner_type)
        .bind(&row.owner_id)
        .bind(&row.topic_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let should_collapse = matches!(state, Some((Some(_), None)));
        if !should_collapse {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(false);
        }

        sqlx::query("DELETE FROM offline_outbox WHERE scope_key = ?")
            .bind(&row.scope_key)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        global_destructive_gen().bump_for_op(
            "topic.delete",
            &row.owner_type,
            &row.owner_id,
            &row.topic_id,
        );
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(true)
    }

    async fn requeue_or_collapse_row(&self, db: &DbState, row: &OutboxRow) -> Result<(), String> {
        if self.collapse_deleted_uncreated_topic_scope(db, row).await? {
            return Ok(());
        }
        self.requeue_pending(db, row.seq).await
    }

    async fn wait_inflight_child_topics(
        &self,
        db: &DbState,
        owner_type: &str,
        owner_id: &str,
        lease_cancel: &CancellationToken,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), OutboxFlushError> {
        let inflight_child_scopes: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT scope_key FROM offline_outbox
             WHERE owner_type = ? AND owner_id = ?
               AND scope_key LIKE 'topic:%'
               AND status = 'inflight'",
        )
        .bind(owner_type)
        .bind(owner_id)
        .fetch_all(&db.pool)
        .await
        .map_err(|e| OutboxFlushError::Other(e.to_string()))?;

        for child_scope in inflight_child_scopes {
            let child_lock = self.scope_lock(&child_scope);
            let _child_guard = match cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(OutboxFlushError::Cancelled),
                    _ = lease_cancel.cancelled() => {
                        return Err(OutboxFlushError::Offline(
                            "VChat 中枢会话已断开或切换".to_string(),
                        ));
                    }
                    g = child_lock.lock() => g,
                },
                None => tokio::select! {
                    biased;
                    _ = lease_cancel.cancelled() => {
                        return Err(OutboxFlushError::Offline(
                            "VChat 中枢会话已断开或切换".to_string(),
                        ));
                    }
                    g = child_lock.lock() => g,
                },
            };
            // Drop guard once the inflight child scope finishes.
        }

        // Clean up any child rows that were requeued back to pending/retry_wait after abort/error.
        let mut tx = db
            .write_transaction("hub.outbox.owner_delete_cleanup_children")
            .await
            .map_err(OutboxFlushError::Other)?;
        sqlx::query(
            "DELETE FROM offline_outbox
             WHERE owner_type = ? AND owner_id = ?
               AND scope_key LIKE 'topic:%'
               AND status IN ('pending', 'retry_wait')",
        )
        .bind(owner_type)
        .bind(owner_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| OutboxFlushError::Other(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| OutboxFlushError::Other(e.to_string()))?;
        Ok(())
    }

    /// P0-2 strict FIFO claim: ALWAYS inspects the scope's true `MIN(seq)` queue head!
    /// If the head is `inflight` OR an unexpired `retry_wait` (when `!force_immediate`),
    /// returns `Ok(None)` so the entire scope waits in strict FIFO order.
    async fn claim_next_row(
        &self,
        db: &DbState,
        scope_key: &str,
        force_immediate: bool,
    ) -> Result<Option<OutboxRow>, String> {
        let mut tx = db.write_transaction("hub.outbox.claim").await?;
        let now = now_millis();

        let head = sqlx::query(
            "SELECT seq, op_id, scope_key, op_type, owner_type, owner_id, topic_id,
                    target_id, payload_json, status, retry_count, next_retry_at, created_at
             FROM offline_outbox
             WHERE scope_key = ? AND status IN ('pending', 'inflight', 'retry_wait')
             ORDER BY seq ASC
             LIMIT 1",
        )
        .bind(scope_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let Some(row) = head else {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        };

        let status: String = row.try_get("status").map_err(|e| e.to_string())?;
        let next_retry_at: i64 = row.try_get("next_retry_at").map_err(|e| e.to_string())?;

        if status == "inflight" {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        }
        if !force_immediate && status == "retry_wait" && next_retry_at > now {
            // Strict FIFO: NEVER skip past an unexpired retry_wait head!
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        }

        let claimed = OutboxRow {
            seq: row.try_get("seq").map_err(|e| e.to_string())?,
            op_id: row.try_get("op_id").map_err(|e| e.to_string())?,
            scope_key: row.try_get("scope_key").map_err(|e| e.to_string())?,
            op_type: row.try_get("op_type").map_err(|e| e.to_string())?,
            owner_type: row.try_get("owner_type").map_err(|e| e.to_string())?,
            owner_id: row.try_get("owner_id").map_err(|e| e.to_string())?,
            topic_id: row.try_get("topic_id").map_err(|e| e.to_string())?,
            target_id: row.try_get("target_id").map_err(|e| e.to_string())?,
            payload_json: row.try_get("payload_json").map_err(|e| e.to_string())?,
            retry_count: row.try_get("retry_count").map_err(|e| e.to_string())?,
            created_at: row.try_get("created_at").map_err(|e| e.to_string())?,
        };

        sqlx::query("UPDATE offline_outbox SET status = 'inflight', updated_at = ? WHERE seq = ?")
            .bind(now)
            .bind(claimed.seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Some(claimed))
    }

    async fn requeue_pending(&self, db: &DbState, seq: i64) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.requeue").await?;
        sqlx::query(
            "UPDATE offline_outbox SET status = 'pending', updated_at = ?
             WHERE seq = ? AND status = 'inflight'",
        )
        .bind(now_millis())
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn schedule_retry(
        &self,
        db: &DbState,
        seq: i64,
        retry_count: i32,
        next_retry_at: i64,
        error: &str,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.retry").await?;
        sqlx::query(
            "UPDATE offline_outbox
             SET status = 'retry_wait', retry_count = ?, next_retry_at = ?,
                 last_error = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(retry_count)
        .bind(next_retry_at)
        .bind(error)
        .bind(now_millis())
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn complete_row(
        &self,
        db: &DbState,
        runtime: &HubRuntime,
        expected_generation: u64,
        row: &OutboxRow,
        post: PostSuccessAction,
    ) -> Result<CompleteRowOutcome, String> {
        let mut tx = db.write_transaction("hub.outbox.complete").await?;
        if !runtime.is_generation_current(expected_generation) {
            sqlx::query(
                "UPDATE offline_outbox SET status = 'pending', updated_at = ?
                 WHERE seq = ? AND status = 'inflight'",
            )
            .bind(now_millis())
            .bind(row.seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(CompleteRowOutcome::GenerationExpired);
        }

        sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
            .bind(row.seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;

        let emit = match post {
            PostSuccessAction::None => None,
            PostSuccessAction::MarkTopicRemoteCreated(key) => {
                sqlx::query(
                    "UPDATE topics
                     SET remote_msg_count = COALESCE(remote_msg_count, 0)
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                None
            }
            PostSuccessAction::MarkTopicBranched { key, msg_count } => {
                // Collect message IDs belonging to any follow-up offline `turn.append` ops
                // recorded AFTER `topic.branch` so only pre-cloned branch prefix rows are removed.
                let pending_turn_payloads: Vec<String> = sqlx::query_scalar(
                    "SELECT payload_json FROM offline_outbox
                     WHERE scope_key = ? AND op_type = 'turn.append'
                       AND status IN ('pending', 'inflight', 'retry_wait')",
                )
                .bind(&row.scope_key)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                let mut protected_turn_ids = HashSet::new();
                for raw in pending_turn_payloads {
                    if let Ok(OutboxPayload::TurnAppend { msg_ids, .. }) =
                        serde_json::from_str::<OutboxPayload>(&raw)
                    {
                        for id in msg_ids {
                            protected_turn_ids.insert(id);
                        }
                    }
                }

                let local_prefix_candidates: Vec<String> = sqlx::query_scalar(
                    "SELECT msg_id FROM messages
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
                       AND sync_origin = 'local'
                       AND remote_ordinal IS NULL
                       AND created_at <= ?
                       AND NOT EXISTS (
                           SELECT 1 FROM active_generations ag
                           WHERE ag.owner_type = messages.owner_type
                             AND ag.owner_id = messages.owner_id
                             AND ag.topic_id = messages.topic_id
                             AND ag.msg_id = messages.msg_id
                       )",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .bind(row.created_at)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;

                let purge_ids: Vec<String> = local_prefix_candidates
                    .into_iter()
                    .filter(|id| !protected_turn_ids.contains(id))
                    .collect();
                if !purge_ids.is_empty() {
                    let ids_json = serde_json::to_string(&purge_ids).map_err(|e| e.to_string())?;
                    sqlx::query(
                        "DELETE FROM messages
                         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
                           AND sync_origin = 'local'
                           AND remote_ordinal IS NULL
                           AND msg_id IN (SELECT value FROM json_each(?))",
                    )
                    .bind(&key.owner_type)
                    .bind(&key.owner_id)
                    .bind(&key.topic_id)
                    .bind(ids_json)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
                }

                sqlx::query(
                    "UPDATE topics
                     SET remote_msg_count = ?,
                         remote_epoch = '',
                         remote_reset_seq = 0,
                         last_synced_seq = 0,
                         tail_lo = NULL,
                         tail_seq = 0,
                         around_lo = NULL,
                         around_hi = NULL
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                )
                .bind(msg_count.max(0))
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;

                recompute_topic_activity(&mut tx, &key).await?;
                Some(PostCommitEmit::TopicUpdated {
                    key,
                    written_messages: 0,
                    needs_refresh: true,
                    compensation_enqueued: false,
                })
            }
            PostSuccessAction::MarkTopicArchived { key, archived_at } => {
                sqlx::query(
                    "UPDATE topics
                     SET is_archived = 1, archived_at = COALESCE(?, archived_at, ?)
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
                )
                .bind((archived_at > 0).then_some(archived_at))
                .bind(now_millis())
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                None
            }
            PostSuccessAction::PromoteTurnAppend {
                key,
                resp,
                sent_snapshots,
            } => {
                let outcome =
                    promote_turn_append_in_tx(&mut tx, &key, &resp, &sent_snapshots).await?;
                Some(PostCommitEmit::TopicUpdated {
                    key,
                    written_messages: outcome.promoted,
                    needs_refresh: outcome.needs_refresh,
                    compensation_enqueued: outcome.compensation_enqueued,
                })
            }
            PostSuccessAction::CommitContinuationFork {
                source_key,
                fork_key,
                fork_title,
                reason,
                migrated_msg_ids,
                resp,
                sent_snapshots,
            } => {
                let topic_seq = resp.topic_seq.max(0);
                let (migrated_count, source_soft_deleted) = commit_continuation_fork_in_tx(
                    &mut tx,
                    &source_key,
                    &fork_key,
                    &fork_title,
                    &reason,
                    &migrated_msg_ids,
                    &resp,
                    &sent_snapshots,
                )
                .await?;
                Some(PostCommitEmit::TurnForked {
                    event: HubTurnForkedEvent {
                        owner_type: fork_key.owner_type,
                        owner_id: fork_key.owner_id,
                        source_topic_id: source_key.topic_id.clone(),
                        new_topic_id: fork_key.topic_id,
                        title: fork_title,
                        migrated_count,
                        reason,
                    },
                    source_key,
                    source_soft_deleted,
                    topic_seq,
                })
            }
        };

        if !runtime.is_generation_current(expected_generation) {
            drop(tx);
            let _ = self.requeue_pending(db, row.seq).await;
            return Ok(CompleteRowOutcome::GenerationExpired);
        }

        tx.commit().await.map_err(|e| e.to_string())?;
        global_destructive_gen().bump_for_op(
            &row.op_type,
            &row.owner_type,
            &row.owner_id,
            &row.topic_id,
        );
        Ok(CompleteRowOutcome::Committed(emit))
    }

    async fn emit_post_commit_events(
        &self,
        app: &AppHandle,
        runtime: &HubRuntime,
        emit: PostCommitEmit,
    ) {
        let emitter = runtime.emitter();
        match emit {
            PostCommitEmit::TopicUpdated {
                key,
                written_messages,
                needs_refresh,
                compensation_enqueued,
            } => {
                emitter.emit(
                    app,
                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                        &key,
                        written_messages,
                        false,
                    )),
                );
                if needs_refresh {
                    runtime.refresh_topic_on_demand(app.clone(), key);
                }
                if compensation_enqueued {
                    self.notify();
                }
            }
            PostCommitEmit::TurnForked {
                event,
                source_key,
                source_soft_deleted,
                topic_seq,
            } => {
                if source_soft_deleted {
                    observe_target_deletion(app, &DeleteScope::Topic(source_key.clone())).await;
                }
                let archived_topics = if event.reason == "topic_archived" {
                    vec![source_key.clone()]
                } else {
                    Vec::new()
                };
                let soft_deleted_topics = if source_soft_deleted {
                    vec![source_key.clone()]
                } else {
                    Vec::new()
                };
                let latest_seq = runtime.last_applied_seq().max(topic_seq);
                emitter.emit(
                    app,
                    &HubEvent::DirectoryUpdated(HubDirectoryUpdatedEvent {
                        kind: HubDirectoryUpdateKind::Changes,
                        latest_seq,
                        owners_changed: false,
                        dirty_topics: Vec::new(),
                        archived_topics,
                        history_reset_topics: Vec::new(),
                        recovered_topics: Vec::new(),
                        unbound_topics: Vec::new(),
                        soft_deleted_topics,
                    }),
                );
                emitter.emit(
                    app,
                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent {
                        owner_type: event.owner_type.clone(),
                        owner_id: event.owner_id.clone(),
                        topic_id: event.source_topic_id.clone(),
                        written_messages: 0,
                        history_reset: true,
                    }),
                );
                emitter.emit(app, &HubEvent::TurnForked(event));
                self.notify();
            }
        }
    }

    async fn reject_row(
        &self,
        app: &AppHandle,
        db: &DbState,
        runtime: &HubRuntime,
        row: &OutboxRow,
        message: &str,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.reject").await?;
        sqlx::query(
            "UPDATE offline_outbox
             SET status = 'rejected', last_error = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(message)
        .bind(now_millis())
        .bind(row.seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;

        runtime.emitter().emit(
            app,
            &HubEvent::OutboxRejected(HubOutboxRejectedEvent {
                op_id: row.op_id.clone(),
                op_type: row.op_type.clone(),
                scope_key: row.scope_key.clone(),
                owner_type: row.owner_type.clone(),
                owner_id: row.owner_id.clone(),
                topic_id: row.topic_id.clone(),
                target_id: row.target_id.clone(),
                message: message.to_string(),
            }),
        );
        self.emit_status_changed(app, db, runtime).await;

        let key = (!row.topic_id.is_empty())
            .then(|| TopicKey::new(&row.owner_type, &row.owner_id, &row.topic_id));
        runtime.trigger_reconcile_after_rejection(app.clone(), key);
        Ok(())
    }

    async fn mark_dead_letter(
        &self,
        app: &AppHandle,
        db: &DbState,
        runtime: &HubRuntime,
        row: &OutboxRow,
        message: &str,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.dead_letter").await?;
        sqlx::query(
            "UPDATE offline_outbox
             SET status = 'dead_letter', retry_count = ?, last_error = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(MAX_ONLINE_RETRIES)
        .bind(message)
        .bind(now_millis())
        .bind(row.seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        self.emit_status_changed(app, db, runtime).await;
        Ok(())
    }

    async fn execute_op(
        &self,
        app: &AppHandle,
        db: &DbState,
        runtime: &HubRuntime,
        session: &SessionLease,
        row: &OutboxRow,
        payload: &OutboxPayload,
    ) -> Result<PostSuccessAction, OpExecError> {
        let key = TopicKey::new(&row.owner_type, &row.owner_id, &row.topic_id);
        let client = &session.client;

        match payload {
            OutboxPayload::AttachmentUpload {
                hash,
                name,
                mime_type,
            } => {
                message_ops::execute_attachment_upload(
                    app,
                    db,
                    runtime.attachments(),
                    client,
                    &session.hub_epoch,
                    hash,
                    name,
                    mime_type.as_deref(),
                )
                .await
            }
            OutboxPayload::MessagePatch {
                msg_id,
                content,
                updated_at,
            } => {
                message_ops::execute_message_patch(client, row, &key, msg_id, content, *updated_at)
                    .await
            }
            OutboxPayload::MessageDelete { msg_ids } => {
                message_ops::execute_message_delete(client, row, &key, msg_ids).await
            }
            OutboxPayload::MessagesTruncateAfter { anchor_msg_id } => {
                message_ops::execute_truncate_after(client, row, &key, anchor_msg_id).await
            }
            OutboxPayload::AttachmentSetHidden {
                msg_id,
                hash,
                attachment_order,
                hidden,
            } => {
                message_ops::execute_attachment_set_hidden(
                    client,
                    row,
                    &key,
                    msg_id,
                    hash,
                    *attachment_order,
                    *hidden,
                )
                .await
            }
            OutboxPayload::AttachmentDelete {
                msg_id,
                hash,
                attachment_order,
            } => {
                message_ops::execute_attachment_delete(
                    client,
                    row,
                    &key,
                    msg_id,
                    hash,
                    *attachment_order,
                )
                .await
            }
            OutboxPayload::OwnerCreate {
                owner_id,
                name,
                config,
            } => owner_ops::execute_owner_create(client, row, owner_id, name, config).await,
            OutboxPayload::OwnerPatch { patch } => {
                owner_ops::execute_owner_patch(client, row, patch).await
            }
            OutboxPayload::OwnerDelete { .. } => owner_ops::execute_owner_delete(client, row).await,
            OutboxPayload::AvatarUpload { .. } => {
                owner_ops::execute_avatar_upload(db, client, row).await
            }
            OutboxPayload::TopicCreate { topic_id, title } => {
                topic_ops::execute_topic_create(client, row, topic_id, title).await
            }
            OutboxPayload::TopicPatch { patch } => {
                topic_ops::execute_topic_patch(client, row, &key, patch).await
            }
            OutboxPayload::TopicDelete { .. } => {
                topic_ops::execute_topic_delete(client, row, &key).await
            }
            OutboxPayload::TopicBranch {
                source_topic_id,
                up_to_msg_id,
                new_topic_id,
                title,
            } => {
                topic_ops::execute_topic_branch(
                    client,
                    row,
                    source_topic_id,
                    up_to_msg_id,
                    new_topic_id,
                    title,
                )
                .await
            }
            OutboxPayload::TopicArchive { .. } => {
                topic_ops::execute_topic_archive(client, row, &key).await
            }
            OutboxPayload::TopicUnarchive { .. } => {
                topic_ops::execute_topic_unarchive(client, row, &key).await
            }
            OutboxPayload::TurnAppend {
                msg_ids,
                base_msg_id,
            } => {
                turn_ops::execute_turn_append(
                    app,
                    db,
                    runtime.attachments(),
                    client,
                    &session.hub_epoch,
                    row,
                    &key,
                    msg_ids,
                    base_msg_id.clone(),
                )
                .await
            }
        }
    }

    pub async fn get_status(pool: &SqlitePool) -> Result<HubOutboxStatusDto, String> {
        let count_rows =
            sqlx::query("SELECT status, COUNT(*) AS cnt FROM offline_outbox GROUP BY status")
                .fetch_all(pool)
                .await
                .map_err(|e| e.to_string())?;
        let mut dto = HubOutboxStatusDto::default();
        for row in count_rows {
            let status: String = row.try_get("status").map_err(|e| e.to_string())?;
            let cnt = usize::try_from(row.try_get::<i64, _>("cnt").unwrap_or(0)).unwrap_or(0);
            match status.as_str() {
                "pending" => dto.pending_count = cnt,
                "inflight" => dto.inflight_count = cnt,
                "retry_wait" => dto.retry_wait_count = cnt,
                "rejected" => dto.rejected_count = cnt,
                "dead_letter" => dto.dead_letter_count = cnt,
                _ => {}
            }
        }
        if dto.rejected_count > 0 || dto.dead_letter_count > 0 {
            let items = sqlx::query(
                "SELECT op_id, scope_key, op_type, owner_type, owner_id, topic_id, target_id,
                        status, retry_count, last_error, created_at, updated_at
                 FROM offline_outbox
                 WHERE status IN ('rejected', 'dead_letter')
                 ORDER BY updated_at DESC, seq DESC
                 LIMIT 50",
            )
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
            for row in items {
                dto.rejected_items.push(HubOutboxItemDto {
                    op_id: row.try_get("op_id").map_err(|e| e.to_string())?,
                    scope_key: row.try_get("scope_key").map_err(|e| e.to_string())?,
                    op_type: row.try_get("op_type").map_err(|e| e.to_string())?,
                    owner_type: row.try_get("owner_type").map_err(|e| e.to_string())?,
                    owner_id: row.try_get("owner_id").map_err(|e| e.to_string())?,
                    topic_id: row.try_get("topic_id").map_err(|e| e.to_string())?,
                    target_id: row.try_get("target_id").map_err(|e| e.to_string())?,
                    status: row.try_get("status").map_err(|e| e.to_string())?,
                    retry_count: row.try_get("retry_count").map_err(|e| e.to_string())?,
                    last_error: row.try_get("last_error").map_err(|e| e.to_string())?,
                    created_at: row.try_get("created_at").map_err(|e| e.to_string())?,
                    updated_at: row.try_get("updated_at").map_err(|e| e.to_string())?,
                });
            }
        }
        Ok(dto)
    }

    pub async fn emit_status_changed(&self, app: &AppHandle, db: &DbState, runtime: &HubRuntime) {
        if let Ok(status) = Self::get_status(&db.pool).await {
            runtime
                .emitter()
                .emit(app, &HubEvent::OutboxChanged(status));
        }
    }

    pub async fn clear_rejected(
        &self,
        app: &AppHandle,
        db: &DbState,
        runtime: &HubRuntime,
        op_id: Option<&str>,
    ) -> Result<HubOutboxStatusDto, String> {
        let mut tx = db.write_transaction("hub.outbox.clear_rejected").await?;
        match op_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                sqlx::query(
                    "DELETE FROM offline_outbox
                     WHERE op_id = ? AND status IN ('rejected', 'dead_letter')",
                )
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            None => {
                sqlx::query(
                    "DELETE FROM offline_outbox WHERE status IN ('rejected', 'dead_letter')",
                )
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        let status = Self::get_status(&db.pool).await?;
        runtime
            .emitter()
            .emit(app, &HubEvent::OutboxChanged(status.clone()));
        Ok(status)
    }

    pub async fn retry_rejected(
        &self,
        app: &AppHandle,
        db: &DbState,
        runtime: &HubRuntime,
        op_id: Option<&str>,
    ) -> Result<HubOutboxStatusDto, String> {
        let mut tx = db.write_transaction("hub.outbox.retry_rejected").await?;
        let now = now_millis();
        match op_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                sqlx::query(
                    "UPDATE offline_outbox
                     SET status = 'pending', retry_count = 0, next_retry_at = 0,
                         last_error = NULL, updated_at = ?
                     WHERE op_id = ? AND status IN ('rejected', 'dead_letter')",
                )
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            None => {
                sqlx::query(
                    "UPDATE offline_outbox
                     SET status = 'pending', retry_count = 0, next_retry_at = 0,
                         last_error = NULL, updated_at = ?
                     WHERE status IN ('rejected', 'dead_letter')",
                )
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        let status = Self::get_status(&db.pool).await?;
        runtime
            .emitter()
            .emit(app, &HubEvent::OutboxChanged(status.clone()));
        self.notify();
        Ok(status)
    }
}

fn jittered_backoff_ms(retry_count: i32) -> i64 {
    let base = (INITIAL_BACKOFF_MS.saturating_mul(1_i64 << retry_count.min(10))).min(MAX_BACKOFF_MS);
    let factor: f64 = rand::thread_rng().gen_range(0.8..=1.2);
    ((base as f64) * factor).round().max(100.0) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::db_manager::run_migrations;
    use crate::vcp_modules::hub::outbox::coalesce::{
        enqueue_topic_archive_in_tx, enqueue_topic_create_in_tx, enqueue_topic_patch_in_tx,
        enqueue_turn_append_in_tx,
    };
    use crate::vcp_modules::hub::types::{HubAssignedOrdinalDto, HubTurnAppendResponse};
    use serde_json::{json, Map};
    use std::path::PathBuf;

    async fn create_test_db() -> DbState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open memory db");
        run_migrations(&pool).await.expect("migrations");
        DbState::new(pool, PathBuf::new())
    }

    #[tokio::test]
    async fn strict_fifo_blocks_tail_when_head_is_unexpired_retry_wait() {
        let db = create_test_db().await;
        let engine = OutboxEngine::new();
        let key = TopicKey::new("agent", "a1", "t1");
        let scope = topic_scope_key(&key);

        let mut tx = db.write_transaction("test.fifo").await.unwrap();
        enqueue_topic_create_in_tx(&mut tx, &key, "Draft")
            .await
            .unwrap();
        enqueue_turn_append_in_tx(&mut tx, &key, &["u1".into()], None)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // Put head (`topic.create`) into future retry_wait while `turn.append` stays pending.
        let head = engine
            .claim_next_row(&db, &scope, false)
            .await
            .unwrap()
            .expect("first claim gets topic.create");
        assert_eq!(head.op_type, "topic.create");
        engine
            .schedule_retry(&db, head.seq, 1, now_millis() + 60_000, "network")
            .await
            .unwrap();

        // Non-forced claim MUST return None (never skip past head to `turn.append`!).
        assert!(engine
            .claim_next_row(&db, &scope, false)
            .await
            .unwrap()
            .is_none());

        // Forced barrier claim claims head (`topic.create`), still preserving FIFO.
        let forced = engine
            .claim_next_row(&db, &scope, true)
            .await
            .unwrap()
            .expect("forced claim gets head");
        assert_eq!(forced.op_type, "topic.create");
    }

    #[tokio::test]
    async fn patch_coalescing_preserves_order_and_resets_retry_state() {
        let db = create_test_db().await;
        let key = TopicKey::new("agent", "a1", "t2");
        let scope = topic_scope_key(&key);

        let mut tx = db.write_transaction("test.patch1").await.unwrap();
        let mut p1 = Map::new();
        p1.insert("title".into(), json!("T1"));
        enqueue_topic_patch_in_tx(&mut tx, &key, p1).await.unwrap();
        tx.commit().await.unwrap();

        // Mark patch1 as retry_wait with high retry_count.
        sqlx::query("UPDATE offline_outbox SET status = 'retry_wait', retry_count = 9, next_retry_at = 9999999999999")
            .execute(&db.pool)
            .await
            .unwrap();

        // Second consecutive patch coalesces via DELETE + INSERT -> pending & retry_count = 0.
        let mut tx = db.write_transaction("test.patch2").await.unwrap();
        let mut p2 = Map::new();
        p2.insert("unread".into(), json!(false));
        enqueue_topic_patch_in_tx(&mut tx, &key, p2).await.unwrap();
        tx.commit().await.unwrap();

        let (status, retry_count, raw): (String, i32, String) = sqlx::query_as(
            "SELECT status, retry_count, payload_json FROM offline_outbox WHERE scope_key = ?",
        )
        .bind(&scope)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(retry_count, 0);
        let parsed: OutboxPayload = serde_json::from_str(&raw).unwrap();
        match parsed {
            OutboxPayload::TopicPatch { patch } => {
                assert_eq!(patch.get("title"), Some(&json!("T1")));
                assert_eq!(patch.get("unread"), Some(&json!(false)));
            }
            other => panic!("expected TopicPatch, got {other:?}"),
        }

        // Interleaved archive + patch MUST NOT reorder patch before archive.
        let mut tx = db.write_transaction("test.interleave").await.unwrap();
        enqueue_topic_archive_in_tx(&mut tx, &key).await.unwrap();
        let mut p3 = Map::new();
        p3.insert("title".into(), json!("T2"));
        enqueue_topic_patch_in_tx(&mut tx, &key, p3).await.unwrap();
        tx.commit().await.unwrap();

        let ops: Vec<String> = sqlx::query_scalar(
            "SELECT op_type FROM offline_outbox WHERE scope_key = ? ORDER BY seq ASC",
        )
        .bind(&scope)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(ops, vec!["topic.patch", "topic.archive", "topic.patch"]);
    }

    #[tokio::test]
    async fn promote_turn_append_skips_soft_deleted_rows_and_preserves_watermark() {
        let db = create_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'a1', 'Bot', 'gpt', 100)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO topics (
                 owner_type, owner_id, topic_id, title, created_at, updated_at,
                 remote_msg_count, remote_epoch, remote_reset_seq, remote_change_seq, last_synced_seq, tail_lo, tail_seq
             ) VALUES ('agent', 'a1', 't1', '原话题', 100, 100, 2, 'ep1', 0, 10, 10, 0, 10)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, deleted_at, sync_origin, remote_ordinal)
             VALUES
               ('agent', 'a1', 't1', 'u1', 'user', 'keep', 200, 200, 200, NULL, 'local', NULL),
               ('agent', 'a1', 't1', 'a1', 'assistant', 'deleted_mid_flight', 201, 201, 201, 999, 'local', NULL)",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let mut snapshots = HashMap::new();
        snapshots.insert("u1".to_string(), 200);
        snapshots.insert("a1".to_string(), 201);

        let mut tx = db.write_transaction("test.promote").await.unwrap();
        let outcome = promote_turn_append_in_tx(
            &mut tx,
            &key,
            &HubTurnAppendResponse {
                ok: true,
                mutated: true,
                replayed: false,
                revision: String::new(),
                hub_epoch: "ep1".into(),
                history_reset_seq: 0,
                remote_msg_count: 4,
                topic_seq: 12,
                assigned_ordinals: vec![
                    HubAssignedOrdinalDto {
                        msg_id: "u1".into(),
                        ordinal: 2,
                    },
                    HubAssignedOrdinalDto {
                        msg_id: "a1".into(),
                        ordinal: 3,
                    },
                ],
            },
            &snapshots,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(outcome.promoted, 1, "soft-deleted row a1 must NOT be promoted");
        assert!(
            outcome.compensation_enqueued,
            "mid-flight soft-deleted row a1 must record compensating message.delete"
        );
        let compensating_op: String = sqlx::query_scalar(
            "SELECT op_type FROM offline_outbox WHERE topic_id = 't1' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(compensating_op, "message.delete");
        let (a1_origin, a1_ord): (String, Option<i64>) = sqlx::query_as(
            "SELECT sync_origin, remote_ordinal FROM messages WHERE msg_id = 'a1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(a1_origin, "local");
        assert_eq!(a1_ord, None);

        let (remote_cnt, synced_seq, tail_lo): (Option<i64>, i64, Option<i64>) = sqlx::query_as(
            "SELECT remote_msg_count, last_synced_seq, tail_lo FROM topics WHERE topic_id = 't1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(remote_cnt, Some(4));
        assert_eq!(synced_seq, 12);
        assert_eq!(tail_lo, Some(0));
    }
}
