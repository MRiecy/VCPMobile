//! Single-consumer Hub directory & active-topic reconciler.
//!
//! Key fixes:
//! - **P0-3**: HTTP `/hub/info` / `/bootstrap` / `/changes` failure no longer freezes the
//!   client in `ToolBoxFallback` while `/ws-hub` stays open: retries with jittered
//!   exponential backoff and triggers WS reconnect after consecutive failures to close the loop;
//! - **P0-5**: Reconnect `Hello` taking the `/hub/changes` branch checks the active topic's
//!   `TopicCacheState::needs_full_catchup` even when it is NOT in `dirty_topics`, and schedules
//!   `TopicSyncScheduler` hydration so offline hit-top topics always recover;
//! - Serializes against `HubRuntime::apply_config` via `reconcile_lock` + `gen_cancel`
//!   so switching server/standalone aborts in-flight HTTP immediately and prevents old-server writes.

use super::supervisor::{invalidate_entity_caches, ActiveTopicView, HubRuntime};
use crate::vcp_modules::chat::chat_focus::DeleteScope;
use crate::vcp_modules::chat::chat_navigation::observe_target_deletion;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::events::{
    HubAvatarsUpdatedEvent, HubDirectoryUpdateKind, HubDirectoryUpdatedEvent, HubEvent,
    HubTopicUpdatedEvent,
};
use crate::vcp_modules::hub::state::TopicCacheState;
use crate::vcp_modules::hub::storage::{
    apply_bootstrap, apply_changes, read_hub_sync_state, read_hub_topic_cache_record,
};
use crate::vcp_modules::hub::sync::{EnsureOutcome, WindowReadIntent, DEFAULT_PAGE_LIMIT};
use crate::vcp_modules::hub::transport::HubClient;
use crate::vcp_modules::hub::types::HubConnectionState;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::topic_types::TopicKey;
use rand::Rng;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const MAX_HTTP_FAILURES_BEFORE_WS_RECONNECT: u32 = 3;
const INITIAL_RETRY_MS: u64 = 1_000;
const MAX_RETRY_MS: u64 = 30_000;

#[derive(Clone)]
pub(crate) struct PendingReconcile {
    pub client: HubClient,
    pub generation: u64,
    pub hub_epoch: String,
    pub latest_seq: i64,
    pub is_hello: bool,
    pub query_info_first: bool,
}

pub(crate) enum ReconcileStepOutcome {
    Success,
    CdsNotReady,
    CancelledOrStale,
    Unauthorized(String),
    RetryableError(String),
}

pub(crate) struct HubReconciler {
    pending: StdMutex<Option<PendingReconcile>>,
    notify: Arc<Notify>,
    started: AtomicBool,
}

impl Default for HubReconciler {
    fn default() -> Self {
        Self::new()
    }
}

impl HubReconciler {
    pub(crate) fn new() -> Self {
        Self {
            pending: StdMutex::new(None),
            notify: Arc::new(Notify::new()),
            started: AtomicBool::new(false),
        }
    }

    pub(crate) fn clear_pending(&self) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.notify.notify_one();
    }

    pub(crate) fn schedule(&self, app: &AppHandle, runtime: &HubRuntime, req: PendingReconcile) {
        {
            let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_mut() {
                Some(prev) if prev.generation == req.generation => {
                    prev.client = req.client;
                    if req.query_info_first {
                        prev.query_info_first = true;
                    } else if prev.hub_epoch == req.hub_epoch && !req.hub_epoch.is_empty() {
                        prev.latest_seq = prev.latest_seq.max(req.latest_seq);
                    } else if !req.hub_epoch.is_empty() {
                        prev.hub_epoch = req.hub_epoch;
                        prev.latest_seq = req.latest_seq;
                    }
                    prev.is_hello |= req.is_hello;
                }
                _ => {
                    *slot = Some(req);
                }
            }
        }

        if !self.started.swap(true, Ordering::SeqCst) {
            let runtime_c = runtime.clone();
            let app_c = app.clone();
            tauri::async_runtime::spawn(async move {
                runtime_c.reconciler_worker_loop(app_c).await;
            });
        }
        self.notify.notify_one();
    }

    pub(crate) async fn run_worker_loop(&self, app: AppHandle, runtime: HubRuntime) {
        let mut consecutive_failures: u32 = 0;

        loop {
            let notified = self.notify.notified();
            let next = {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
            };
            let Some(req) = next else {
                notified.await;
                continue;
            };

            if !runtime.is_generation_current(req.generation) {
                consecutive_failures = 0;
                continue;
            }

            let gen_cancel = runtime.generation_cancel_token();
            let outcome = self
                .execute_request(&app, &runtime, &req, &gen_cancel)
                .await;

            match outcome {
                ReconcileStepOutcome::Success
                | ReconcileStepOutcome::CdsNotReady
                | ReconcileStepOutcome::CancelledOrStale => {
                    consecutive_failures = 0;
                }
                ReconcileStepOutcome::Unauthorized(msg) => {
                    consecutive_failures = 0;
                    runtime.on_auth_rejected(&app, req.generation, msg).await;
                }
                ReconcileStepOutcome::RetryableError(err_msg) => {
                    if !runtime.is_generation_current(req.generation) {
                        consecutive_failures = 0;
                        continue;
                    }
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures >= MAX_HTTP_FAILURES_BEFORE_WS_RECONNECT {
                        log::warn!(
                            "[HubReconciler] {consecutive_failures} consecutive HTTP failures ({err_msg}); triggering WS reconnect"
                        );
                        consecutive_failures = 0;
                        runtime.request_ws_reconnect();
                        continue;
                    }

                    let delay = jittered_retry_delay(consecutive_failures);
                    log::info!(
                        "[HubReconciler] Scheduling reconcile retry #{consecutive_failures} in {}ms: {err_msg}",
                        delay.as_millis()
                    );
                    let wake_early = tokio::select! {
                        biased;
                        _ = gen_cancel.cancelled() => true,
                        _ = self.notify.notified() => true,
                        _ = tokio::time::sleep(delay) => false,
                    };

                    if !wake_early && runtime.is_generation_current(req.generation) {
                        let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_none() {
                            *slot = Some(PendingReconcile {
                                client: req.client,
                                generation: req.generation,
                                hub_epoch: String::new(),
                                latest_seq: 0,
                                is_hello: true,
                                query_info_first: true,
                            });
                        }
                    }
                }
            }
        }
    }

    async fn execute_request(
        &self,
        app: &AppHandle,
        runtime: &HubRuntime,
        req: &PendingReconcile,
        gen_cancel: &CancellationToken,
    ) -> ReconcileStepOutcome {
        if req.query_info_first {
            let info_res = tokio::select! {
                biased;
                _ = gen_cancel.cancelled() => return ReconcileStepOutcome::CancelledOrStale,
                res = req.client.info() => res,
            };
            match info_res {
                Ok(info) if info.cds_ready => {
                    if !runtime.is_generation_current(req.generation) {
                        return ReconcileStepOutcome::CancelledOrStale;
                    }
                    self.reconcile_from_signal(
                        app,
                        runtime,
                        &req.client,
                        req.generation,
                        &info.hub_epoch,
                        info.latest_seq,
                        req.is_hello,
                        gen_cancel,
                    )
                    .await
                }
                Ok(_) => {
                    if runtime.is_generation_current(req.generation) {
                        runtime
                            .set_non_online_state(
                                app,
                                req.generation,
                                HubConnectionState::ToolBoxFallback,
                                Some(false),
                                Some(Some("桌面数据服务尚未就绪".to_string())),
                            )
                            .await;
                    }
                    ReconcileStepOutcome::CdsNotReady
                }
                Err(err) => {
                    if !runtime.is_generation_current(req.generation) {
                        return ReconcileStepOutcome::CancelledOrStale;
                    }
                    if err.is_unauthorized() {
                        return ReconcileStepOutcome::Unauthorized(err.to_string());
                    }
                    let msg = err.to_string();
                    runtime
                        .set_non_online_state(
                            app,
                            req.generation,
                            HubConnectionState::ToolBoxFallback,
                            Some(!err.is_cds_unavailable()),
                            Some(Some(msg.clone())),
                        )
                        .await;
                    ReconcileStepOutcome::RetryableError(msg)
                }
            }
        } else {
            self.reconcile_from_signal(
                app,
                runtime,
                &req.client,
                req.generation,
                &req.hub_epoch,
                req.latest_seq,
                req.is_hello,
                gen_cancel,
            )
            .await
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn reconcile_from_signal(
        &self,
        app: &AppHandle,
        runtime: &HubRuntime,
        client: &HubClient,
        expected_generation: u64,
        remote_epoch: &str,
        remote_seq: i64,
        is_hello: bool,
        gen_cancel: &CancellationToken,
    ) -> ReconcileStepOutcome {
        let _guard = runtime.lock_reconcile().await;
        if !runtime.is_generation_current(expected_generation) {
            return ReconcileStepOutcome::CancelledOrStale;
        }
        let Some(db_state) = app.try_state::<DbState>() else {
            return ReconcileStepOutcome::CancelledOrStale;
        };
        let db = db_state.inner();
        let local = match read_hub_sync_state(&db.pool).await {
            Ok(state) => state,
            Err(err) => {
                log::error!("[HubReconciler] Failed to read hub_sync_state: {err}");
                return ReconcileStepOutcome::RetryableError(err);
            }
        };

        let url_fp = client.url_fingerprint();
        let needs_bootstrap = local.hub_epoch.as_deref() != Some(remote_epoch)
            || local.url_fingerprint.as_deref() != Some(url_fp.as_str())
            || local.last_bootstrap_at == 0
            || remote_seq < local.last_applied_seq;

        if !needs_bootstrap && remote_seq <= local.last_applied_seq {
            if is_hello {
                if !runtime.is_generation_current(expected_generation) {
                    return ReconcileStepOutcome::CancelledOrStale;
                }
                runtime
                    .enter_hub_online(
                        app,
                        expected_generation,
                        client.clone(),
                        remote_epoch.to_string(),
                        local.last_applied_seq,
                    )
                    .await;
                self.reconcile_post_hello_catchup(app, runtime, db, client, remote_epoch)
                    .await;
            }
            return ReconcileStepOutcome::Success;
        }

        if is_hello || needs_bootstrap {
            if !runtime.is_generation_current(expected_generation) {
                return ReconcileStepOutcome::CancelledOrStale;
            }
            runtime
                .set_non_online_state(
                    app,
                    expected_generation,
                    HubConnectionState::HubReconciling,
                    Some(true),
                    None,
                )
                .await;
        }

        if needs_bootstrap {
            return self
                .run_bootstrap(
                    app,
                    runtime,
                    db,
                    client,
                    expected_generation,
                    &url_fp,
                    gen_cancel,
                )
                .await;
        }

        // Incremental `/hub/changes`
        let changes_res = tokio::select! {
            biased;
            _ = gen_cancel.cancelled() => return ReconcileStepOutcome::CancelledOrStale,
            res = client.changes(local.last_applied_seq, local.hub_epoch.as_deref()) => res,
        };
        let changes = match changes_res {
            Ok(c) => c,
            Err(err) => {
                if !runtime.is_generation_current(expected_generation) {
                    return ReconcileStepOutcome::CancelledOrStale;
                }
                if err.is_unauthorized() {
                    return ReconcileStepOutcome::Unauthorized(err.to_string());
                }
                let msg = err.to_string();
                log::warn!("[HubReconciler] /hub/changes failed: {msg}");
                runtime
                    .set_non_online_state(
                        app,
                        expected_generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(!err.is_cds_unavailable()),
                        Some(Some(msg.clone())),
                    )
                    .await;
                return ReconcileStepOutcome::RetryableError(msg);
            }
        };

        if !runtime.is_generation_current(expected_generation) {
            return ReconcileStepOutcome::CancelledOrStale;
        }
        if changes.truncated || changes.hub_epoch != remote_epoch {
            return self
                .run_bootstrap(
                    app,
                    runtime,
                    db,
                    client,
                    expected_generation,
                    &url_fp,
                    gen_cancel,
                )
                .await;
        }

        let executor = match runtime.ensure_executor(app) {
            Ok(ex) => ex,
            Err(err) => return ReconcileStepOutcome::RetryableError(err),
        };
        let outcome = match apply_changes(&executor, &changes).await {
            Ok(o) => o,
            Err(err) => {
                log::error!("[HubReconciler] Failed to apply /hub/changes: {err}");
                if runtime.is_generation_current(expected_generation) {
                    runtime
                        .set_non_online_state(
                            app,
                            expected_generation,
                            HubConnectionState::ToolBoxFallback,
                            None,
                            Some(Some(err.clone())),
                        )
                        .await;
                }
                return ReconcileStepOutcome::RetryableError(err);
            }
        };

        if outcome.owners_changed {
            invalidate_entity_caches(app);
        }
        for key in &outcome.soft_deleted_topics {
            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
        }
        for key in &outcome.archived_topics {
            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
        }
        for owner in &outcome.soft_deleted_owners {
            observe_target_deletion(app, &DeleteScope::Owner(owner.clone())).await;
        }

        if !runtime.is_generation_current(expected_generation) {
            return ReconcileStepOutcome::CancelledOrStale;
        }

        runtime
            .enter_hub_online(
                app,
                expected_generation,
                client.clone(),
                changes.hub_epoch.clone(),
                outcome.last_applied_seq,
            )
            .await;

        runtime.emitter().emit(
            app,
            &HubEvent::DirectoryUpdated(HubDirectoryUpdatedEvent {
                kind: HubDirectoryUpdateKind::Changes,
                latest_seq: outcome.last_applied_seq,
                owners_changed: outcome.owners_changed,
                dirty_topics: outcome.dirty_topics.clone(),
                archived_topics: outcome.archived_topics.clone(),
                history_reset_topics: outcome.history_reset_topics.clone(),
                recovered_topics: outcome.recovered_topics.clone(),
                unbound_topics: outcome.unbound_topics.clone(),
                soft_deleted_topics: outcome.soft_deleted_topics.clone(),
            }),
        );

        if !outcome.avatars_restored_owners.is_empty() {
            runtime.emitter().emit(
                app,
                &HubEvent::AvatarsUpdated(HubAvatarsUpdatedEvent::for_owners(
                    outcome.avatars_restored_owners,
                )),
            );
        }
        if !outcome.avatars_to_fetch.is_empty() {
            runtime.spawn_avatar_fetcher(
                app.clone(),
                client.clone(),
                expected_generation,
                outcome.avatars_to_fetch,
            );
        }

        let active = runtime.active_topic_view().await;
        let active_key = active.as_ref().map(|v| v.key.clone());
        let mut active_handled = false;

        if let Some(view) = active {
            let was_soft_deleted = outcome.soft_deleted_topics.contains(&view.key)
                || outcome.archived_topics.contains(&view.key)
                || outcome.soft_deleted_owners.iter().any(|o| {
                    o.owner_type == view.key.owner_type && o.owner_id == view.key.owner_id
                });
            if was_soft_deleted {
                runtime.set_active_topic_view(None).await;
                active_handled = true;
            } else if outcome.unbound_topics.contains(&view.key) {
                runtime.emitter().emit(
                    app,
                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(&view.key, 0, true)),
                );
                active_handled = true;
            } else {
                let was_history_reset = outcome.history_reset_topics.contains(&view.key)
                    || outcome.recovered_topics.contains(&view.key);
                let is_affected = was_history_reset || outcome.dirty_topics.contains(&view.key);
                if is_affected {
                    active_handled = true;
                    let runtime_c = runtime.clone();
                    let app_c = app.clone();
                    let client_c = client.clone();
                    let epoch_c = changes.hub_epoch.clone();
                    tauri::async_runtime::spawn(async move {
                        refresh_active_topic(
                            &app_c,
                            &runtime_c,
                            &client_c,
                            &epoch_c,
                            view,
                            was_history_reset,
                        )
                        .await;
                    });
                }
            }
        }

        let closed_dirty_candidates: Vec<TopicKey> = outcome
            .dirty_topics
            .into_iter()
            .filter(|k| active_key.as_ref() != Some(k))
            .collect();
        if !closed_dirty_candidates.is_empty() {
            // Only incrementally follow up topics already cached on device (Partial/Full);
            // cold Empty topics that were never opened on mobile stay metadata-only until opened.
            let mut cached_dirty = Vec::with_capacity(closed_dirty_candidates.len());
            for key in closed_dirty_candidates {
                if let Ok(Some(record)) = read_hub_topic_cache_record(&db.pool, &key).await {
                    if !record.is_archived && !matches!(record.state, TopicCacheState::Empty { .. })
                    {
                        cached_dirty.push(key);
                    }
                }
            }
            if !cached_dirty.is_empty() {
                if let Ok(scheduler) = runtime.ensure_scheduler(app) {
                    scheduler.enqueue_dirty_topics(cached_dirty);
                }
            }
        }

        // On reconnect `Hello` taking the `/hub/changes` branch, hydrate only the
        // currently viewed topic if it still needs full catchup (never trigger global all-topics bulk).
        if is_hello && !active_handled {
            self.reconcile_post_hello_catchup(app, runtime, db, client, &changes.hub_epoch)
                .await;
        }

        ReconcileStepOutcome::Success
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_bootstrap(
        &self,
        app: &AppHandle,
        runtime: &HubRuntime,
        db: &DbState,
        client: &HubClient,
        expected_generation: u64,
        url_fp: &str,
        gen_cancel: &CancellationToken,
    ) -> ReconcileStepOutcome {
        if !runtime.is_generation_current(expected_generation) {
            return ReconcileStepOutcome::CancelledOrStale;
        }
        let resp = tokio::select! {
            biased;
            _ = gen_cancel.cancelled() => return ReconcileStepOutcome::CancelledOrStale,
            res = client.bootstrap() => match res {
                Ok(r) => r,
                Err(err) => {
                    if !runtime.is_generation_current(expected_generation) {
                        return ReconcileStepOutcome::CancelledOrStale;
                    }
                    if err.is_unauthorized() {
                        return ReconcileStepOutcome::Unauthorized(err.to_string());
                    }
                    let msg = err.to_string();
                    log::warn!("[HubReconciler] /hub/bootstrap failed: {msg}");
                    runtime
                        .set_non_online_state(
                            app,
                            expected_generation,
                            HubConnectionState::ToolBoxFallback,
                            Some(!err.is_cds_unavailable()),
                            Some(Some(msg.clone())),
                        )
                        .await;
                    return ReconcileStepOutcome::RetryableError(msg);
                }
            }
        };

        if !runtime.is_generation_current(expected_generation) {
            return ReconcileStepOutcome::CancelledOrStale;
        }

        let executor = match runtime.ensure_executor(app) {
            Ok(ex) => ex,
            Err(err) => return ReconcileStepOutcome::RetryableError(err),
        };
        let bootstrap_res = apply_bootstrap(&executor, &db.pool, url_fp, &resp).await;
        // Always invalidate entity caches even if a mid-stream bootstrap chunk returned Err.
        invalidate_entity_caches(app);
        let outcome = match bootstrap_res {
            Ok(o) => o,
            Err(err) => {
                log::warn!("[HubReconciler] apply_bootstrap failed: {err}");
                if runtime.is_generation_current(expected_generation) {
                    runtime
                        .set_non_online_state(
                            app,
                            expected_generation,
                            HubConnectionState::ToolBoxFallback,
                            Some(true),
                            Some(Some(err.clone())),
                        )
                        .await;
                }
                return ReconcileStepOutcome::RetryableError(err);
            }
        };
        for key in &outcome.soft_deleted_topics {
            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
        }
        for owner in &outcome.soft_deleted_owners {
            observe_target_deletion(app, &DeleteScope::Owner(owner.clone())).await;
        }

        if !runtime.is_generation_current(expected_generation) {
            return ReconcileStepOutcome::CancelledOrStale;
        }

        runtime
            .enter_hub_online(
                app,
                expected_generation,
                client.clone(),
                outcome.hub_epoch.clone(),
                outcome.last_applied_seq,
            )
            .await;

        runtime.emitter().emit(
            app,
            &HubEvent::DirectoryUpdated(HubDirectoryUpdatedEvent {
                kind: HubDirectoryUpdateKind::Bootstrap,
                latest_seq: outcome.last_applied_seq,
                owners_changed: true,
                dirty_topics: Vec::new(),
                archived_topics: Vec::new(),
                history_reset_topics: Vec::new(),
                recovered_topics: Vec::new(),
                unbound_topics: outcome.unbound_topics.clone(),
                soft_deleted_topics: outcome.soft_deleted_topics.clone(),
            }),
        );

        if !outcome.avatars_restored_owners.is_empty() {
            runtime.emitter().emit(
                app,
                &HubEvent::AvatarsUpdated(HubAvatarsUpdatedEvent::for_owners(
                    outcome.avatars_restored_owners,
                )),
            );
        }
        if !outcome.avatars_to_fetch.is_empty() {
            runtime.spawn_avatar_fetcher(
                app.clone(),
                client.clone(),
                expected_generation,
                outcome.avatars_to_fetch,
            );
        }

        if let Some(view) = runtime.active_topic_view().await {
            let was_soft_deleted = outcome.soft_deleted_topics.contains(&view.key)
                || outcome.soft_deleted_owners.iter().any(|o| {
                    o.owner_type == view.key.owner_type && o.owner_id == view.key.owner_id
                });
            if was_soft_deleted {
                runtime.set_active_topic_view(None).await;
            } else if outcome.unbound_topics.contains(&view.key) {
                runtime.emitter().emit(
                    app,
                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(&view.key, 0, true)),
                );
            } else {
                let runtime_c = runtime.clone();
                let app_c = app.clone();
                let client_c = client.clone();
                let epoch_c = outcome.hub_epoch.clone();
                tauri::async_runtime::spawn(async move {
                    refresh_active_topic(&app_c, &runtime_c, &client_c, &epoch_c, view, true).await;
                });
            }
        }

        ReconcileStepOutcome::Success
    }

    /// After any reconnect `Hello` reaches `HubOnline`, check only the currently
    /// viewed topic's `needs_full_catchup` even when it wasn't listed in `dirty_topics`,
    /// and hydrate it with highest priority via `TopicSyncScheduler`. Global all-topics
    /// bulk catchup is strictly manual via HubSyncCenterView (`hub_start_bulk_cache`).
    async fn reconcile_post_hello_catchup(
        &self,
        app: &AppHandle,
        runtime: &HubRuntime,
        db: &DbState,
        client: &HubClient,
        hub_epoch: &str,
    ) {
        if let Some(view) = runtime.active_topic_view().await {
            if let Ok(Some(record)) = read_hub_topic_cache_record(&db.pool, &view.key).await {
                if !record.is_archived && record.state.needs_full_catchup(record.remote_change_seq)
                {
                    if !record.state.is_tail_up_to_date(record.remote_change_seq) {
                        let runtime_c = runtime.clone();
                        let app_c = app.clone();
                        let client_c = client.clone();
                        let epoch_c = hub_epoch.to_string();
                        let view_c = view.clone();
                        tauri::async_runtime::spawn(async move {
                            refresh_active_topic(
                                &app_c, &runtime_c, &client_c, &epoch_c, view_c, false,
                            )
                            .await;
                        });
                    }
                    if let Ok(scheduler) = runtime.ensure_scheduler(app) {
                        scheduler.request_active_topic(view.key, false);
                    }
                }
            }
        }
    }
}

pub(crate) async fn refresh_active_topic(
    app: &AppHandle,
    runtime: &HubRuntime,
    client: &HubClient,
    hub_epoch: &str,
    view: ActiveTopicView,
    was_history_reset: bool,
) {
    let Some(db_state) = app.try_state::<DbState>() else {
        return;
    };
    let Ok(executor) = runtime.ensure_executor(app) else {
        return;
    };
    let attachments_root = file_manager::get_attachments_root_dir(app).ok();

    if was_history_reset {
        let mut written_messages = 0usize;
        let mut hydrated = false;
        if let Some(anchor_id) = view.anchor_id.clone() {
            match runtime
                .paginator()
                .ensure_window_ready(
                    &executor,
                    &db_state.pool,
                    client,
                    hub_epoch,
                    attachments_root.as_deref(),
                    &view.key,
                    WindowReadIntent::Around {
                        anchor_id,
                        before: 12,
                        after: 8,
                    },
                )
                .await
            {
                Ok(EnsureOutcome::Fetched {
                    written_messages: w,
                    ..
                }) => {
                    written_messages = w;
                    hydrated = true;
                }
                Ok(EnsureOutcome::AnchorNotFound) => {}
                Ok(_) => {
                    hydrated = true;
                }
                Err(err) => {
                    log::warn!(
                        "[HubReconciler] Post-reset Around hydration failed for {}: {err}",
                        view.key.topic_id
                    );
                }
            }
        }

        if !hydrated {
            match runtime
                .paginator()
                .ensure_window_ready(
                    &executor,
                    &db_state.pool,
                    client,
                    hub_epoch,
                    attachments_root.as_deref(),
                    &view.key,
                    WindowReadIntent::Latest {
                        limit: DEFAULT_PAGE_LIMIT,
                    },
                )
                .await
            {
                Ok(EnsureOutcome::Fetched {
                    written_messages: w,
                    ..
                }) => {
                    written_messages = w;
                }
                Ok(_) => {}
                Err(err) => {
                    log::warn!(
                        "[HubReconciler] Post-reset Latest hydration failed for {}: {err}",
                        view.key.topic_id
                    );
                }
            }
        }

        runtime.emitter().emit(
            app,
            &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                &view.key,
                written_messages,
                true,
            )),
        );
        if let Ok(scheduler) = runtime.ensure_scheduler(app) {
            scheduler.request_active_topic(view.key, true);
        }
        return;
    }

    let intent = WindowReadIntent::Reconcile {
        follow_latest: !view.pinned && view.anchor_id.is_none(),
        pinned: view.pinned,
        anchor_id: view.anchor_id.clone(),
        limit: DEFAULT_PAGE_LIMIT,
    };
    let mut effective_history_reset = false;
    match runtime
        .paginator()
        .ensure_window_ready(
            &executor,
            &db_state.pool,
            client,
            hub_epoch,
            attachments_root.as_deref(),
            &view.key,
            intent,
        )
        .await
    {
        Ok(EnsureOutcome::Fetched {
            history_reset,
            written_messages,
            ..
        }) => {
            effective_history_reset = history_reset;
            runtime.emitter().emit(
                app,
                &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                    &view.key,
                    written_messages,
                    history_reset,
                )),
            );
        }
        Ok(_) => {}
        Err(err) => {
            log::warn!(
                "[HubReconciler] Active topic refresh failed for {}: {err}",
                view.key.topic_id
            );
        }
    }

    if let Ok(scheduler) = runtime.ensure_scheduler(app) {
        scheduler.request_active_topic(view.key, effective_history_reset);
    }
}

fn jittered_retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(5);
    let base_ms = INITIAL_RETRY_MS
        .saturating_mul(1_u64 << shift)
        .min(MAX_RETRY_MS);
    let factor: f64 = rand::thread_rng().gen_range(0.8..=1.2);
    Duration::from_millis(((base_ms as f64) * factor).round().max(200.0) as u64)
}
