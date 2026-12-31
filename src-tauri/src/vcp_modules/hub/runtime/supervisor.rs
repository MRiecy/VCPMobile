//! Unified [`HubRuntime`] supervisor replacing legacy `HubConnectionManager`'s
//! 18+ scattered locks/atomics with ONE immutable `watch::Sender<Arc<HubRuntimeState>>`.
//!
//! Architecture highlights:
//! - Single atomic [`HubRuntimeState`] snapshot (`generation`, `config`, `connection_state`,
//!   `auth_blocked`, `online_session: Option<OnlineSession>`) published alongside a derived
//!   `watch::Sender<Option<OnlineSession>>` consumed directly by `hub::live::sse_client`;
//! - Synchronous [`HubRuntime::seed_initial_config`] called in `lifecycle_manager::bootstrap`
//!   BEFORE `CoreStatus::Ready` (eliminates cold-start standalone Outbox leakage);
//! - Unified [`HubRuntime::apply_config`] serialized with [`HubReconciler`] via `gen_cancel`
//!   + `reconcile_lock` (prevents old-server dirty writes on server/standalone switch);
//! - Unified [`HubRuntime::on_auth_rejected`] stops WS/SSE/Outbox/Reconciler retry loops
//!   cleanly on 401/403 until configuration changes;
//! - Delegates all background history sync to [`TopicSyncScheduler`] and all `vcp-hub-*`
//!   events + foreground replay snapshots to [`HubEventEmitter`].

use super::avatar_fetcher::AvatarFetcher;
use super::reconciler::{refresh_active_topic, HubReconciler, PendingReconcile};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::events::HubEventEmitter;
use crate::vcp_modules::hub::live::HubLiveRuntime;
use crate::vcp_modules::hub::outbox::{has_pending_topic_create_or_branch, OutboxEngine};
use crate::vcp_modules::hub::storage::{read_hub_sync_state, HubWriteExecutor};
use crate::vcp_modules::hub::sync::{HubPaginator, TopicSyncScheduler};
use crate::vcp_modules::hub::transport::{HubAttachmentCoordinator, HubClient};
use crate::vcp_modules::hub::types::{
    AvatarFetchTarget, HubBulkProgress, HubConnectionState, HubStatusSnapshot, HubWsFrame,
    SessionLease,
};
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::settings_manager::HubConfig;
use crate::vcp_modules::infra::vcp_ws_activity::{
    self, Heartbeat, HeartbeatAction, Retry, SocketEvent,
};
use crate::vcp_modules::topic_types::TopicKey;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::sync::{watch, Mutex, MutexGuard, Notify, RwLock};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Invalidate in-memory agent/group configuration caches after Hub directory sync
/// bypasses service facades.
pub(crate) fn invalidate_entity_caches(app_handle: &AppHandle) {
    if let Some(state) =
        app_handle.try_state::<crate::vcp_modules::agent_service::AgentConfigState>()
    {
        state.invalidate_cache();
    }
    if let Some(state) =
        app_handle.try_state::<crate::vcp_modules::group_service::GroupManagerState>()
    {
        state.invalidate_cache();
    }
    if let Some(turns) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
    {
        turns.notify_all_groups_changed();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTopicView {
    pub key: TopicKey,
    pub pinned: bool,
    pub anchor_id: Option<String>,
}

#[inline]
fn same_lease_lineage(a: &SessionLease, b: &SessionLease) -> bool {
    a.generation == b.generation
        && a.hub_epoch == b.hub_epoch
        && !a.cancel.is_cancelled()
        && !b.cancel.is_cancelled()
}

/// Single immutable runtime state snapshot replacing scattered locks/atomics.
#[derive(Clone)]
pub struct HubRuntimeState {
    pub generation: u64,
    pub gen_cancel: CancellationToken,
    pub config: HubConfig,
    pub configured: bool,
    pub connection_state: HubConnectionState,
    pub cds_ready: bool,
    pub auth_blocked: bool,
    pub hub_epoch: Option<String>,
    pub last_applied_seq: i64,
    pub last_error: Option<String>,
    pub session_lease: Option<SessionLease>,
}

impl Default for HubRuntimeState {
    fn default() -> Self {
        Self {
            generation: 0,
            gen_cancel: CancellationToken::new(),
            config: HubConfig::default(),
            configured: false,
            connection_state: HubConnectionState::Disabled,
            cds_ready: false,
            auth_blocked: false,
            hub_epoch: None,
            last_applied_seq: 0,
            last_error: None,
            session_lease: None,
        }
    }
}

impl HubRuntimeState {
    fn to_status_snapshot(&self, bulk: HubBulkProgress) -> HubStatusSnapshot {
        HubStatusSnapshot {
            status_revision: 0, // Stamped monotonically by `HubEventEmitter::publish_status`.
            standalone_mode: self.config.standalone_mode,
            configured: self.configured,
            state: self.connection_state,
            cds_ready: self.cds_ready,
            hub_epoch: self.hub_epoch.clone(),
            last_applied_seq: self.last_applied_seq,
            last_error: self.last_error.clone(),
            bulk,
        }
    }
}

struct HubRuntimeInner {
    state_write_lock: StdMutex<()>,
    state_tx: watch::Sender<Arc<HubRuntimeState>>,
    _state_rx: watch::Receiver<Arc<HubRuntimeState>>,
    session_lease_tx: watch::Sender<Option<SessionLease>>,
    _session_lease_rx: watch::Receiver<Option<SessionLease>>,
    reconcile_lock: Mutex<()>,
    ws_reconnect_notify: Arc<Notify>,
    reconciler: Arc<HubReconciler>,
    avatar_fetcher: Arc<AvatarFetcher>,
    emitter: Arc<HubEventEmitter>,
    paginator: Arc<HubPaginator>,
    attachments: Arc<HubAttachmentCoordinator>,
    outbox: Arc<OutboxEngine>,
    live: Arc<HubLiveRuntime>,
    executor: StdMutex<Option<HubWriteExecutor>>,
    scheduler: StdMutex<Option<TopicSyncScheduler>>,
    active_topic: RwLock<Option<ActiveTopicView>>,
    started: AtomicBool,
}

#[derive(Clone)]
pub struct HubRuntime {
    inner: Arc<HubRuntimeInner>,
}

impl Default for HubRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl HubRuntime {
    pub fn new() -> Self {
        let (state_tx, state_rx) = watch::channel(Arc::new(HubRuntimeState::default()));
        let (session_lease_tx, session_lease_rx) = watch::channel(None);
        Self {
            inner: Arc::new(HubRuntimeInner {
                state_write_lock: StdMutex::new(()),
                state_tx,
                _state_rx: state_rx,
                session_lease_tx,
                _session_lease_rx: session_lease_rx,
                reconcile_lock: Mutex::new(()),
                ws_reconnect_notify: Arc::new(Notify::new()),
                reconciler: Arc::new(HubReconciler::new()),
                avatar_fetcher: Arc::new(AvatarFetcher::new()),
                emitter: Arc::new(HubEventEmitter::new()),
                paginator: Arc::new(HubPaginator::new()),
                attachments: Arc::new(HubAttachmentCoordinator::new()),
                outbox: Arc::new(OutboxEngine::new()),
                live: Arc::new(HubLiveRuntime::new()),
                executor: StdMutex::new(None),
                scheduler: StdMutex::new(None),
                active_topic: RwLock::new(None),
                started: AtomicBool::new(false),
            }),
        }
    }

    // ========================================================================
    // State Accessors & Atomic State Transition Kernel
    // ========================================================================

    #[inline]
    pub fn state_snapshot(&self) -> Arc<HubRuntimeState> {
        self.inner.state_tx.borrow().clone()
    }

    #[inline]
    pub fn subscribe_state(&self) -> watch::Receiver<Arc<HubRuntimeState>> {
        self.inner.state_tx.subscribe()
    }

    #[inline]
    pub fn subscribe_session_lease(&self) -> watch::Receiver<Option<SessionLease>> {
        self.inner.session_lease_tx.subscribe()
    }

    #[inline]
    pub fn is_tracking_enabled(&self) -> bool {
        !self.inner.state_tx.borrow().config.standalone_mode
    }

    #[inline]
    pub fn is_online(&self) -> bool {
        self.inner
            .state_tx
            .borrow()
            .session_lease
            .as_ref()
            .is_some_and(|l| !l.cancel.is_cancelled())
    }

    #[inline]
    pub fn session_lease(&self) -> Option<SessionLease> {
        self.inner
            .state_tx
            .borrow()
            .session_lease
            .clone()
            .filter(|l| !l.cancel.is_cancelled())
    }

    #[inline]
    pub fn last_applied_seq(&self) -> i64 {
        self.inner.state_tx.borrow().last_applied_seq
    }

    #[inline]
    pub fn is_generation_current(&self, expected_generation: u64) -> bool {
        let st = self.inner.state_tx.borrow();
        !st.config.standalone_mode && !st.auth_blocked && st.generation == expected_generation
    }

    pub(crate) fn generation_cancel_token(&self) -> CancellationToken {
        self.inner.state_tx.borrow().gen_cancel.clone()
    }

    pub(crate) async fn lock_reconcile(&self) -> MutexGuard<'_, ()> {
        self.inner.reconcile_lock.lock().await
    }

    pub(crate) fn request_ws_reconnect(&self) {
        self.inner.ws_reconnect_notify.notify_one();
    }

    pub fn emitter(&self) -> &Arc<HubEventEmitter> {
        &self.inner.emitter
    }

    pub fn paginator(&self) -> &Arc<HubPaginator> {
        &self.inner.paginator
    }

    pub fn attachments(&self) -> &Arc<HubAttachmentCoordinator> {
        &self.inner.attachments
    }

    pub fn outbox(&self) -> &Arc<OutboxEngine> {
        &self.inner.outbox
    }

    pub fn live(&self) -> &Arc<HubLiveRuntime> {
        &self.inner.live
    }

    pub fn notify_outbox(&self) {
        self.inner.outbox.notify();
    }

    pub fn status_snapshot(&self) -> HubStatusSnapshot {
        self.inner.emitter.latest_status()
    }

    pub fn writer(&self) -> Option<HubWriteExecutor> {
        self.inner
            .executor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Lazily construct the single persistent `rusqlite` [`HubWriteExecutor`] once `DbState` exists.
    pub fn ensure_executor<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
    ) -> Result<HubWriteExecutor, String> {
        let mut slot = self
            .inner
            .executor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref existing) = *slot {
            return Ok(existing.clone());
        }
        let db = app
            .try_state::<DbState>()
            .ok_or_else(|| "数据库尚未初始化".to_string())?;
        let executor = HubWriteExecutor::new(db.inner().clone());
        *slot = Some(executor.clone());
        Ok(executor)
    }

    /// Lazily construct and start the single [`TopicSyncScheduler`] once `DbState` exists.
    pub fn ensure_scheduler(&self, app: &AppHandle) -> Result<TopicSyncScheduler, String> {
        let mut slot = self
            .inner
            .scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref existing) = *slot {
            existing.start(app.clone());
            return Ok(existing.clone());
        }
        let executor = self.ensure_executor(app)?;
        let db = app
            .try_state::<DbState>()
            .ok_or_else(|| "数据库尚未初始化".to_string())?;
        let attachments_root = file_manager::get_attachments_root_dir(app).ok();
        let scheduler = TopicSyncScheduler::new(
            executor,
            db.pool.clone(),
            attachments_root,
            self.inner.emitter.clone(),
        );
        scheduler.apply_session_lease(self.session_lease());
        scheduler.start(app.clone());
        *slot = Some(scheduler.clone());
        Ok(scheduler)
    }

    fn current_scheduler(&self) -> Option<TopicSyncScheduler> {
        self.inner
            .scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn mutate_state(
        &self,
        f: impl FnOnce(&mut HubRuntimeState),
    ) -> (Arc<HubRuntimeState>, Arc<HubRuntimeState>) {
        let mut lease_changed = false;
        let next_lease_for_scheduler: Option<SessionLease>;
        let (prev, next_arc) = {
            let _lock = self
                .inner
                .state_write_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = self.inner.state_tx.borrow().clone();
            let mut next = (*prev).clone();
            f(&mut next);

            // Generation switch, auth block, standalone mode, or unconfigured state
            // automatically cancels the previous generation token and any active lease.
            let gen_bumped = next.generation != prev.generation;
            let gen_disabled = next.config.standalone_mode || next.auth_blocked || !next.configured;
            if gen_bumped {
                prev.gen_cancel.cancel();
                next.gen_cancel = CancellationToken::new();
                if gen_disabled {
                    next.gen_cancel.cancel();
                }
            } else if gen_disabled {
                prev.gen_cancel.cancel();
                next.gen_cancel.cancel();
            }
            if gen_disabled {
                next.session_lease = None;
            }

            if let Some(ref old_lease) = prev.session_lease {
                let keep_same = next
                    .session_lease
                    .as_ref()
                    .is_some_and(|cur| same_lease_lineage(old_lease, cur));
                if !keep_same {
                    old_lease.cancel.cancel();
                }
            }

            let next_arc = Arc::new(next);
            let next_lease = next_arc.session_lease.clone();
            next_lease_for_scheduler = next_lease.clone();
            let _ = self.inner.state_tx.send(next_arc.clone());
            self.inner.session_lease_tx.send_if_modified(|cur| {
                let same = match (cur.as_ref(), next_lease.as_ref()) {
                    (None, None) => true,
                    (Some(a), Some(b)) => same_lease_lineage(a, b),
                    _ => false,
                };
                if same {
                    false
                } else {
                    *cur = next_lease;
                    lease_changed = true;
                    true
                }
            });
            (prev, next_arc)
        };
        if lease_changed {
            if let Some(scheduler) = self.current_scheduler() {
                scheduler.apply_session_lease(next_lease_for_scheduler);
            }
        }
        (prev, next_arc)
    }

    fn publish_state_snapshot(&self, app: &AppHandle, state: &HubRuntimeState) {
        let current_bulk = self.inner.emitter.latest_status().bulk;
        let snap = state.to_status_snapshot(current_bulk);
        let _ = self.inner.emitter.publish_status(app, snap);
    }

    // ========================================================================
    // Lifecycle: Synchronous Cold-Start Seed + Unified `apply_config`
    // ========================================================================

    /// Called synchronously in `lifecycle_manager::bootstrap` right after `read_config`
    /// and BEFORE `CoreStatus::Ready`, eliminating cold-start standalone Outbox leakage.
    pub fn seed_initial_config(&self, app: &AppHandle, config: HubConfig) {
        let _ = self.ensure_executor(app);
        let configured = !config.standalone_mode
            && !config.url.trim().is_empty()
            && !config.token.trim().is_empty();
        let (_, next) = self.mutate_state(|st| {
            st.config = config.clone();
            st.configured = configured;
            st.session_lease = None;
            st.cds_ready = false;
            st.auth_blocked = false;
            st.last_error = None;
            st.connection_state = if config.standalone_mode {
                HubConnectionState::Disabled
            } else {
                HubConnectionState::ToolBoxFallback
            };
        });
        self.publish_state_snapshot(app, &next);
    }

    /// Unified configuration entry point (replaces separate `start` + `reconcile_settings`).
    ///
    /// Serializes server/standalone transitions with [`HubReconciler`] by cancelling the
    /// active lease & generation token and acquiring `reconcile_lock` before clearing caches.
    pub async fn apply_config(&self, app: &AppHandle, config: HubConfig) {
        let _ = self.ensure_executor(app);
        let prev_cfg = self.state_snapshot().config.clone();
        let connection_changed = Self::connection_params_changed(&prev_cfg, &config);
        let configured = !config.standalone_mode
            && !config.url.trim().is_empty()
            && !config.token.trim().is_empty();

        if connection_changed {
            // 1. Bump generation (auto-cancelling in-flight gen_cancel + session_lease + scheduler)
            //    BEFORE acquiring reconcile_lock so switches never stall on old-server HTTP timeouts.
            self.inner.reconciler.clear_pending();

            let (_, next) = self.mutate_state(|st| {
                st.generation = st.generation.wrapping_add(1);
                st.config = config.clone();
                st.configured = configured;
                st.auth_blocked = false;
                st.session_lease = None;
                st.cds_ready = false;
                st.last_error = None;
                st.connection_state = if config.standalone_mode {
                    HubConnectionState::Disabled
                } else {
                    HubConnectionState::ToolBoxFallback
                };
            });

            // 2. Serialize against any finishing reconciler DB commit.
            let _reconcile_guard = self.inner.reconcile_lock.lock().await;
            self.inner
                .live
                .clear_all_detached(app, &self.inner.emitter, true)
                .await;
            self.inner.attachments.clear_uploaded_cache();
            self.publish_state_snapshot(app, &next);
        } else {
            let (_, next) = self.mutate_state(|st| {
                st.config = config.clone();
                st.configured = configured;
                if config.standalone_mode {
                    st.connection_state = HubConnectionState::Disabled;
                    st.cds_ready = false;
                    st.session_lease = None;
                    st.last_error = None;
                } else if !configured {
                    st.connection_state = HubConnectionState::ToolBoxFallback;
                    st.cds_ready = false;
                    st.session_lease = None;
                    st.last_error = None;
                }
            });
            if config.standalone_mode || !configured {
                self.inner
                    .live
                    .clear_all_detached(app, &self.inner.emitter, true)
                    .await;
            }
            self.publish_state_snapshot(app, &next);
        }

        // Ensure background workers are started (all idempotent).
        let _ = self.ensure_scheduler(app);
        self.inner.outbox.ensure_started(app.clone(), self.clone());
        self.inner.live.ensure_started(app.clone(), self.clone());

        if !self.inner.started.swap(true, Ordering::SeqCst) {
            let runtime = self.clone();
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                runtime.run_ws_supervisor(app_clone).await;
            });
        }
    }

    /// Unified 401/403 authentication failure handler called from WS, Reconciler, SSE, and Outbox.
    /// Sets `auth_blocked = true`, cancels the active [`SessionLease`], and parks all connection loops.
    pub async fn on_auth_rejected(&self, app: &AppHandle, generation: u64, reason: String) {
        let mut applied_next = None;
        let (_, next) = self.mutate_state(|st| {
            if st.generation != generation || st.config.standalone_mode {
                return;
            }
            st.auth_blocked = true;
            st.session_lease = None;
            st.cds_ready = false;
            st.connection_state = HubConnectionState::ToolBoxFallback;
            st.last_error = Some(if reason.trim().is_empty() {
                "中枢鉴权失败，请检查访问令牌".to_string()
            } else {
                reason.clone()
            });
            applied_next = Some(st.clone());
        });
        if applied_next.is_none() {
            return;
        }
        self.inner.reconciler.clear_pending();
        self.inner
            .live
            .clear_all_detached(app, &self.inner.emitter, true)
            .await;
        self.publish_state_snapshot(app, &next);
    }

    pub(crate) async fn set_non_online_state(
        &self,
        app: &AppHandle,
        expected_generation: u64,
        state: HubConnectionState,
        cds_ready: Option<bool>,
        last_error: Option<Option<String>>,
    ) {
        let mut changed = false;
        let (_, next) = self.mutate_state(|st| {
            if st.generation != expected_generation {
                return;
            }
            st.connection_state = state;
            st.session_lease = None;
            if let Some(ready) = cds_ready {
                st.cds_ready = ready;
            }
            if let Some(err) = last_error {
                st.last_error = err;
            }
            changed = true;
        });
        if !changed {
            return;
        }
        self.publish_state_snapshot(app, &next);
    }

    pub(crate) async fn enter_hub_online(
        &self,
        app: &AppHandle,
        expected_generation: u64,
        client: HubClient,
        hub_epoch: String,
        last_applied_seq: i64,
    ) {
        let _ = self.ensure_scheduler(app);
        let mut epoch_changed = false;
        let mut entered = false;
        let (_, next) = self.mutate_state(|st| {
            if st.generation != expected_generation
                || st.config.standalone_mode
                || st.auth_blocked
                || !st.configured
            {
                return;
            }
            epoch_changed = st
                .hub_epoch
                .as_deref()
                .is_some_and(|prev| !prev.is_empty() && prev != hub_epoch.as_str());
            st.hub_epoch = Some(hub_epoch.clone());
            st.last_applied_seq = last_applied_seq;
            st.cds_ready = true;
            st.connection_state = HubConnectionState::HubOnline;
            st.last_error = None;
            let reuse_existing = st.session_lease.as_ref().is_some_and(|prev| {
                prev.generation == expected_generation
                    && prev.hub_epoch == hub_epoch
                    && !prev.cancel.is_cancelled()
            });
            if !reuse_existing {
                st.session_lease = Some(SessionLease {
                    client: client.clone(),
                    hub_epoch: hub_epoch.clone(),
                    generation: expected_generation,
                    cancel: st.gen_cancel.child_token(),
                });
            }
            entered = true;
        });
        if !entered {
            return;
        }
        crate::vcp_modules::hub::cloud_profile::notify_hub_online(app);
        if epoch_changed {
            self.inner.attachments.clear_uploaded_cache();
        }
        self.publish_state_snapshot(app, &next);

        // P1-5: Immediately flush transient `retry_wait` outbox rows on transition to HubOnline.
        if let Some(db) = app.try_state::<DbState>() {
            self.inner.outbox.on_hub_online(db.inner()).await;
        } else {
            self.inner.outbox.notify();
        }
    }

    // ========================================================================
    // Active Topic View, On-Demand Refresh & Online Chat Client Resolution
    // ========================================================================

    pub async fn set_active_topic_view(&self, view: Option<ActiveTopicView>) {
        let next_key = view.as_ref().map(|v| v.key.clone());
        *self.inner.active_topic.write().await = view;
        if let Some(scheduler) = self.current_scheduler() {
            scheduler.set_observed_active_topic(next_key.clone());
            if let Some(key) = next_key {
                scheduler.request_active_topic(key, false);
            }
        }
    }

    pub async fn active_topic_view(&self) -> Option<ActiveTopicView> {
        self.inner.active_topic.read().await.clone()
    }

    /// Turn-level freeze helper: if Hub is currently in `HubReconciling`, wait up to
    /// `1.5s` (cancellable) for it to reach `HubOnline`, then return `Some(SessionLease)`
    /// ONLY if the topic is Hub-backed (`remote_msg_count IS NOT NULL`) or has a pending
    /// `topic.create` / `topic.branch` in `offline_outbox`.
    pub async fn resolve_online_chat_session(
        &self,
        db: &DbState,
        key: &TopicKey,
        cancel: &CancellationToken,
    ) -> Option<SessionLease> {
        if !self.is_tracking_enabled() {
            return None;
        }
        if self.state_snapshot().connection_state == HubConnectionState::HubReconciling {
            let mut rx = self.subscribe_state();
            let _ = tokio::time::timeout(Duration::from_millis(1500), async {
                loop {
                    if rx.borrow_and_update().connection_state
                        != HubConnectionState::HubReconciling
                    {
                        break;
                    }
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        res = rx.changed() => {
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .await;
        }
        let lease = self.session_lease()?;
        let remote_count: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT remote_msg_count FROM topics
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND deleted_at IS NULL AND is_archived = 0",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_optional(&db.pool)
        .await
        .ok();
        let topic_is_hub = matches!(remote_count, Some(Some(_)))
            || has_pending_topic_create_or_branch(&db.pool, key)
                .await
                .unwrap_or(false);
        topic_is_hub.then_some(lease)
    }

    async fn refresh_or_enqueue_topic(&self, app: &AppHandle, lease: &SessionLease, key: TopicKey) {
        if let Some(active_view) = self.active_topic_view().await.filter(|v| v.key == key) {
            refresh_active_topic(
                app,
                self,
                &lease.client,
                &lease.hub_epoch,
                active_view,
                false,
            )
            .await;
        } else if let Ok(scheduler) = self.ensure_scheduler(app) {
            scheduler.enqueue_dirty_topics(vec![key]);
        }
    }

    pub fn refresh_topic_on_demand(&self, app: AppHandle, key: TopicKey) {
        let runtime = self.clone();
        tauri::async_runtime::spawn(async move {
            let Some(lease) = runtime.session_lease() else {
                return;
            };
            runtime.refresh_or_enqueue_topic(&app, &lease, key).await;
        });
    }

    pub fn trigger_reconcile_after_rejection(&self, app: AppHandle, topic: Option<TopicKey>) {
        let runtime = self.clone();
        tauri::async_runtime::spawn(async move {
            let Some(lease) = runtime.session_lease() else {
                return;
            };
            if let Ok(info) = lease.client.info().await {
                if info.cds_ready && runtime.is_generation_current(lease.generation) {
                    let _ = runtime
                        .inner
                        .reconciler
                        .reconcile_from_signal(
                            &app,
                            &runtime,
                            &lease.client,
                            lease.generation,
                            &info.hub_epoch,
                            info.latest_seq,
                            false,
                            &lease.cancel,
                        )
                        .await;
                }
            }
            if let Some(key) = topic {
                if !runtime.is_generation_current(lease.generation) || lease.cancel.is_cancelled() {
                    return;
                }
                runtime.refresh_or_enqueue_topic(&app, &lease, key).await;
            }
        });
    }

    pub async fn sync_now(&self, app: AppHandle) -> Result<HubBulkProgress, String> {
        let Some(lease) = self.session_lease() else {
            return Err("VChat 中枢当前未在线，无法立即同步".to_string());
        };
        if let Ok(info) = lease.client.info().await {
            if info.cds_ready && self.is_generation_current(lease.generation) {
                let _ = self
                    .inner
                    .reconciler
                    .reconcile_from_signal(
                        &app,
                        self,
                        &lease.client,
                        lease.generation,
                        &info.hub_epoch,
                        info.latest_seq,
                        false,
                        &lease.cancel,
                    )
                    .await;
            }
        }
        self.notify_outbox();
        if let Some(view) = self.active_topic_view().await {
            if let Ok(scheduler) = self.ensure_scheduler(&app) {
                scheduler.request_active_topic(view.key, false);
            }
        }
        Ok(self.inner.emitter.latest_status().bulk)
    }

    pub async fn start_bulk_cache(&self, app: AppHandle) -> Result<HubBulkProgress, String> {
        let scheduler = self.ensure_scheduler(&app)?;
        scheduler.request_full_catchup().await
    }

    pub async fn cancel_bulk_cache(&self, app: &AppHandle) -> HubBulkProgress {
        if let Some(scheduler) = self.current_scheduler() {
            scheduler.cancel_full_catchup(app).await
        } else {
            HubBulkProgress::default()
        }
    }

    pub(crate) fn spawn_avatar_fetcher(
        &self,
        app: AppHandle,
        client: HubClient,
        expected_generation: u64,
        targets: Vec<AvatarFetchTarget>,
    ) {
        self.inner
            .avatar_fetcher
            .spawn(app, self.clone(), client, expected_generation, targets);
    }

    pub(crate) async fn reconciler_worker_loop(&self, app: AppHandle) {
        self.inner
            .reconciler
            .run_worker_loop(app, self.clone())
            .await;
    }

    // ========================================================================
    // `/ws-hub` Supervision Loop
    // ========================================================================

    async fn run_ws_supervisor(&self, app: AppHandle) {
        let mut state_rx = self.subscribe_state();
        let mut activity_rx = vcp_ws_activity::subscribe(&app);
        let mut retry = Retry::default();

        // Seed initial persisted watermark into runtime state if DB is ready.
        if let Some(db) = app.try_state::<DbState>() {
            if let Ok(persisted) = read_hub_sync_state(&db.pool).await {
                let (_, next) = self.mutate_state(|st| {
                    if st.hub_epoch.is_none() {
                        st.hub_epoch = persisted.hub_epoch;
                    }
                    if st.last_applied_seq == 0 {
                        st.last_applied_seq = persisted.last_applied_seq;
                    }
                });
                self.publish_state_snapshot(&app, &next);
            }
        }

        'outer: loop {
            let activity = *activity_rx.borrow_and_update();
            let snap = state_rx.borrow_and_update().clone();
            let generation = snap.generation;

            if snap.config.standalone_mode {
                self.set_non_online_state(
                    &app,
                    generation,
                    HubConnectionState::Disabled,
                    Some(false),
                    Some(None),
                )
                .await;
                retry = Retry::default();
                if wait_for_config_or_activity(&mut state_rx, generation, &mut activity_rx)
                    .await
                    .is_err()
                {
                    break 'outer;
                }
                continue 'outer;
            }

            if !snap.configured || snap.auth_blocked || !activity.maintain() {
                if !snap.auth_blocked {
                    self.set_non_online_state(
                        &app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(None),
                    )
                    .await;
                }
                retry = Retry::default();
                if wait_for_config_or_activity(&mut state_rx, generation, &mut activity_rx)
                    .await
                    .is_err()
                {
                    break 'outer;
                }
                continue 'outer;
            }

            let client = match HubClient::new(&snap.config.url, &snap.config.token) {
                Ok(c) => c,
                Err(error) => {
                    self.set_non_online_state(
                        &app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(error.to_string())),
                    )
                    .await;
                    if wait_for_config_or_activity(&mut state_rx, generation, &mut activity_rx)
                        .await
                        .is_err()
                    {
                        break 'outer;
                    }
                    continue 'outer;
                }
            };

            let ws_url = match client.derive_ws_url() {
                Ok(u) => u,
                Err(error) => {
                    self.set_non_online_state(
                        &app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(error.to_string())),
                    )
                    .await;
                    wait_retry(&mut retry, &mut state_rx, generation, &mut activity_rx).await;
                    continue 'outer;
                }
            };

            let mut request = match ws_url.as_str().into_client_request() {
                Ok(req) => req,
                Err(error) => {
                    self.set_non_online_state(
                        &app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(format!("构建 WebSocket 请求失败: {error}"))),
                    )
                    .await;
                    wait_retry(&mut retry, &mut state_rx, generation, &mut activity_rx).await;
                    continue 'outer;
                }
            };

            if let Ok(auth_val) = HeaderValue::from_str(&format!("Bearer {}", client.token())) {
                request.headers_mut().insert("Authorization", auth_val);
            } else {
                self.on_auth_rejected(
                    &app,
                    generation,
                    "中枢访问令牌包含非法字符".to_string(),
                )
                .await;
                continue 'outer;
            }

            self.set_non_online_state(&app, generation, HubConnectionState::HubReconciling, None, None)
                .await;

            let connect_res = tokio::select! {
                biased;
                _ = wait_for_generation_or_auth_change(&mut state_rx, generation) => {
                    retry = Retry::default();
                    continue 'outer;
                }
                _ = vcp_ws_activity::until_idle(&mut activity_rx) => continue 'outer,
                res = tokio::time::timeout(
                    WS_CONNECT_TIMEOUT,
                    connect_async_with_config(request, None, true),
                ) => res,
            };

            let ws_stream = match connect_res {
                Ok(Ok((stream, _))) => stream,
                Ok(Err(error)) => {
                    let is_auth_rejected = matches!(
                        &error,
                        tokio_tungstenite::tungstenite::Error::Http(resp)
                            if matches!(resp.status().as_u16(), 401 | 403)
                    );
                    if is_auth_rejected {
                        log::warn!("[Hub] /ws-hub rejected authentication: {error}");
                        self.on_auth_rejected(
                            &app,
                            generation,
                            "中枢鉴权失败，请检查访问令牌".to_string(),
                        )
                        .await;
                        retry = Retry::default();
                        continue 'outer;
                    }
                    log::warn!("[Hub] /ws-hub connect failed: {error}");
                    self.set_non_online_state(
                        &app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(format!("中枢连接失败: {error}"))),
                    )
                    .await;
                    if !retry.disconnected(false) {
                        wait_retry(&mut retry, &mut state_rx, generation, &mut activity_rx).await;
                    }
                    continue 'outer;
                }
                Err(_) => {
                    log::warn!("[Hub] /ws-hub connect timed out");
                    self.set_non_online_state(
                        &app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some("中枢连接超时".to_string())),
                    )
                    .await;
                    if !retry.disconnected(false) {
                        wait_retry(&mut retry, &mut state_rx, generation, &mut activity_rx).await;
                    }
                    continue 'outer;
                }
            };

            let (mut ws_writer, mut ws_reader) = ws_stream.split();
            let mut heartbeat = Heartbeat::new(*activity_rx.borrow_and_update());
            let mut socket_healthy = false;

            'connected: loop {
                tokio::select! {
                    biased;
                    _ = wait_for_generation_or_auth_change(&mut state_rx, generation) => {
                        let _ = ws_writer.close().await;
                        retry = Retry::default();
                        continue 'outer;
                    }
                    _ = self.inner.ws_reconnect_notify.notified() => {
                        log::info!("[Hub] Reconciler requested /ws-hub reconnect");
                        let _ = ws_writer.close().await;
                        break 'connected;
                    }
                    changed = activity_rx.changed() => {
                        if changed.is_err() {
                            break 'outer;
                        }
                        let next_activity = *activity_rx.borrow_and_update();
                        if !next_activity.maintain() {
                            let _ = ws_writer.close().await;
                            continue 'outer;
                        }
                        heartbeat.update(next_activity);
                    }
                    event = heartbeat.next(&mut ws_reader) => {
                        match event {
                            SocketEvent::Timer(HeartbeatAction::Ping(payload)) => {
                                if let Err(err) = heartbeat.send_ping(&mut ws_writer, payload).await {
                                    log::warn!("[Hub] WS ping failed: {err}");
                                    break 'connected;
                                }
                            }
                            SocketEvent::Timer(HeartbeatAction::ProbeExpired) => {
                                log::warn!("[Hub] WS heartbeat probe expired; reconnecting");
                                break 'connected;
                            }
                            SocketEvent::Message(Some(Ok(Message::Ping(payload)))) => {
                                let _ = tokio::time::timeout(
                                    WS_WRITE_TIMEOUT,
                                    ws_writer.send(Message::Pong(payload)),
                                ).await;
                            }
                            SocketEvent::Message(Some(Ok(Message::Pong(payload)))) => {
                                heartbeat.pong(&payload);
                                if heartbeat.confirmed() {
                                    socket_healthy = true;
                                }
                            }
                            SocketEvent::Message(Some(Ok(Message::Text(text)))) => {
                                socket_healthy = true;
                                match serde_json::from_str::<HubWsFrame>(text.as_str()) {
                                    Ok(frame) => {
                                        self.handle_ws_frame(&app, &client, generation, frame).await;
                                    }
                                    Err(err) => {
                                        log::debug!("[Hub] Ignored unknown /ws-hub frame: {err}");
                                    }
                                }
                            }
                            SocketEvent::Message(Some(Ok(Message::Close(_))))
                            | SocketEvent::Message(None) => {
                                log::info!("[Hub] /ws-hub closed by remote");
                                break 'connected;
                            }
                            SocketEvent::Message(Some(Err(err))) => {
                                log::warn!("[Hub] /ws-hub read error: {err}");
                                break 'connected;
                            }
                            SocketEvent::Message(Some(Ok(_))) => {}
                        }
                    }
                }
            }

            let healthy = socket_healthy || heartbeat.confirmed();
            if self.is_generation_current(generation) {
                let err_msg = if activity_rx.borrow().maintain() {
                    Some("中枢连接已断开，等待重连".to_string())
                } else {
                    None
                };
                self.set_non_online_state(
                    &app,
                    generation,
                    HubConnectionState::ToolBoxFallback,
                    Some(false),
                    Some(err_msg),
                )
                .await;
            }

            if !retry.disconnected(healthy) {
                wait_retry(&mut retry, &mut state_rx, generation, &mut activity_rx).await;
            }
        }
    }

    async fn handle_ws_frame(
        &self,
        app: &AppHandle,
        client: &HubClient,
        generation: u64,
        frame: HubWsFrame,
    ) {
        match frame {
            HubWsFrame::Hello {
                hub_epoch,
                latest_seq,
                cds_ready,
            } => {
                if !cds_ready {
                    self.set_non_online_state(
                        app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some("桌面数据服务尚未就绪".to_string())),
                    )
                    .await;
                    return;
                }
                self.inner.reconciler.schedule(
                    app,
                    self,
                    PendingReconcile {
                        client: client.clone(),
                        generation,
                        hub_epoch,
                        latest_seq,
                        is_hello: true,
                        query_info_first: false,
                    },
                );
            }
            HubWsFrame::SeqAdvance {
                hub_epoch,
                latest_seq,
            } => {
                self.inner.reconciler.schedule(
                    app,
                    self,
                    PendingReconcile {
                        client: client.clone(),
                        generation,
                        hub_epoch,
                        latest_seq,
                        is_hello: false,
                        query_info_first: false,
                    },
                );
            }
            HubWsFrame::CdsState { cds_ready } => {
                if !cds_ready {
                    self.set_non_online_state(
                        app,
                        generation,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some("桌面数据服务暂不可用".to_string())),
                    )
                    .await;
                } else {
                    self.inner.reconciler.schedule(
                        app,
                        self,
                        PendingReconcile {
                            client: client.clone(),
                            generation,
                            hub_epoch: String::new(),
                            latest_seq: 0,
                            is_hello: true,
                            query_info_first: true,
                        },
                    );
                }
            }
        }
    }

    fn connection_params_changed(old: &HubConfig, new: &HubConfig) -> bool {
        old.standalone_mode != new.standalone_mode
            || old.url.trim() != new.url.trim()
            || old.token.trim() != new.token.trim()
    }
}

async fn wait_for_generation_or_auth_change(
    state_rx: &mut watch::Receiver<Arc<HubRuntimeState>>,
    generation: u64,
) {
    loop {
        {
            let st = state_rx.borrow();
            if st.generation != generation
                || st.auth_blocked
                || st.config.standalone_mode
                || !st.configured
            {
                return;
            }
        }
        if state_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_retry(
    retry: &mut Retry,
    state_rx: &mut watch::Receiver<Arc<HubRuntimeState>>,
    generation: u64,
    activity_rx: &mut watch::Receiver<vcp_ws_activity::WsActivity>,
) {
    // Consume our own `set_non_online_state` update so `Retry::wait` doesn't wake immediately
    // on the same generation and spin without backoff.
    let _ = state_rx.borrow_and_update();
    if state_rx.borrow().generation != generation {
        *retry = Retry::default();
        return;
    }
    retry.wait(state_rx, activity_rx).await;
}

async fn wait_for_config_or_activity(
    state_rx: &mut watch::Receiver<Arc<HubRuntimeState>>,
    current_generation: u64,
    activity_rx: &mut watch::Receiver<vcp_ws_activity::WsActivity>,
) -> Result<(), ()> {
    loop {
        tokio::select! {
            res = state_rx.changed() => {
                if res.is_err() {
                    return Err(());
                }
                let st = state_rx.borrow_and_update();
                if st.generation != current_generation || (!st.config.standalone_mode && st.configured && !st.auth_blocked) {
                    return Ok(());
                }
            }
            res = activity_rx.changed() => {
                if res.is_err() {
                    return Err(());
                }
                return Ok(());
            }
        }
    }
}
