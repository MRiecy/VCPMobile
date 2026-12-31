//! VChat Hub Connection Manager FSM, `/ws-hub` supervision loop, background
//! avatar fetcher (bounded 5-way concurrency), unified watermark sync scheduler,
//! active-topic priority completion lane, and Tauri IPC commands.

use super::apply::{
    apply_avatar_downloads_batch, apply_bootstrap, apply_changes, read_hub_sync_state,
};
use super::attachments::{HubAttachmentCoordinator, HubAttachmentUploadError};
use super::bulk::run_bulk_cache;
use super::client::{HubAvatarFetch, HubClient, HubClientError};
use super::live_receiver::HubLiveReceiver;
use super::outbox::{has_pending_topic_create_or_branch, OutboxEngine};
use super::paginator::{EnsureOutcome, HubPaginator, WindowEnsureMode};
use super::types::{
    AvatarFetchTarget, HubAttachmentDownloadResult, HubAttachmentUploadResponse, HubBulkProgress,
    HubBulkStatus, HubCacheSummary, HubConnectionState, HubConnectionTestResult, HubSearchRequest,
    HubSearchResponse, HubStatusSnapshot, HubWsFrame,
};
use crate::vcp_modules::chat::chat_focus::DeleteScope;
use crate::vcp_modules::chat::chat_navigation::observe_target_deletion;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::settings_manager::HubConfig;
use crate::vcp_modules::infra::vcp_ws_activity::{
    self, Heartbeat, HeartbeatAction, Retry, SocketEvent,
};
use crate::vcp_modules::topic_types::TopicKey;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{watch, Mutex, Notify, RwLock, Semaphore};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const AVATAR_CONCURRENCY: usize = 5;
const DIRTY_TOPIC_DEBOUNCE: Duration = Duration::from_millis(1500);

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

struct PendingReconcile {
    client: HubClient,
    settings_generation: u64,
    hub_epoch: String,
    latest_seq: i64,
    is_hello: bool,
    query_info_first: bool,
}

struct HubManagerInner {
    app_handle: RwLock<Option<AppHandle>>,
    config_tx: watch::Sender<(u64, HubConfig)>,
    _config_rx: watch::Receiver<(u64, HubConfig)>,
    state_tx: watch::Sender<HubConnectionState>,
    _state_rx: watch::Receiver<HubConnectionState>,
    standalone_mode: AtomicBool,
    auth_blocked: AtomicBool,
    settings_generation: AtomicU64,
    started: AtomicBool,
    status: RwLock<HubStatusSnapshot>,
    active_client: RwLock<Option<HubClient>>,
    reconcile_lock: Mutex<()>,
    pending_reconcile: std::sync::Mutex<Option<PendingReconcile>>,
    reconcile_notify: Arc<Notify>,
    reconcile_worker_started: AtomicBool,
    paginator: Arc<HubPaginator>,
    attachments: Arc<HubAttachmentCoordinator>,
    outbox: Arc<OutboxEngine>,
    live_receiver: Arc<HubLiveReceiver>,
    active_topic: RwLock<Option<ActiveTopicView>>,
    active_sync_task: Mutex<Option<(TopicKey, CancellationToken)>>,
    bulk_progress: Arc<RwLock<HubBulkProgress>>,
    bulk_cancel: Mutex<Option<CancellationToken>>,
    bulk_running: AtomicBool,
    dirty_topics: Mutex<HashSet<TopicKey>>,
    dirty_debounce_cancel: Mutex<Option<CancellationToken>>,
    avatar_inflight: Mutex<HashSet<(String, String)>>,
    avatar_semaphore: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct HubConnectionManager {
    inner: Arc<HubManagerInner>,
}

impl Default for HubConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl HubConnectionManager {
    pub fn new() -> Self {
        let (config_tx, config_rx) = watch::channel((0_u64, HubConfig::default()));
        let (state_tx, state_rx) = watch::channel(HubConnectionState::Disabled);
        Self {
            inner: Arc::new(HubManagerInner {
                app_handle: RwLock::new(None),
                config_tx,
                _config_rx: config_rx,
                state_tx,
                _state_rx: state_rx,
                standalone_mode: AtomicBool::new(false),
                auth_blocked: AtomicBool::new(false),
                settings_generation: AtomicU64::new(0),
                started: AtomicBool::new(false),
                status: RwLock::new(HubStatusSnapshot::default()),
                active_client: RwLock::new(None),
                reconcile_lock: Mutex::new(()),
                pending_reconcile: std::sync::Mutex::new(None),
                reconcile_notify: Arc::new(Notify::new()),
                reconcile_worker_started: AtomicBool::new(false),
                paginator: Arc::new(HubPaginator::new()),
                attachments: Arc::new(HubAttachmentCoordinator::new()),
                outbox: Arc::new(OutboxEngine::new()),
                live_receiver: Arc::new(HubLiveReceiver::new()),
                active_topic: RwLock::new(None),
                active_sync_task: Mutex::new(None),
                bulk_progress: Arc::new(RwLock::new(HubBulkProgress::default())),
                bulk_cancel: Mutex::new(None),
                bulk_running: AtomicBool::new(false),
                dirty_topics: Mutex::new(HashSet::new()),
                dirty_debounce_cancel: Mutex::new(None),
                avatar_inflight: Mutex::new(HashSet::new()),
                avatar_semaphore: Arc::new(Semaphore::new(AVATAR_CONCURRENCY)),
            }),
        }
    }

    /// Start supervision loop once during `lifecycle_manager::bootstrap`.
    pub async fn start(&self, app: AppHandle, initial_config: HubConfig) {
        *self.inner.app_handle.write().await = Some(app.clone());
        self.reconcile_settings(&app, initial_config).await;
        self.inner.outbox.ensure_started(app.clone(), self.clone());
        self.inner
            .live_receiver
            .ensure_started(app.clone(), self.clone());
        if !self.inner.started.swap(true, Ordering::SeqCst) {
            let manager = self.clone();
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                manager.run_supervisor(app_clone).await;
            });
        }
    }

    /// Reconcile runtime Hub configuration after `settings_manager` commits changes.
    pub async fn reconcile_settings(&self, app: &AppHandle, config: HubConfig) {
        *self.inner.app_handle.write().await = Some(app.clone());
        let prev_cfg = self.inner.config_tx.borrow().1.clone();
        let connection_changed = prev_cfg.standalone_mode != config.standalone_mode
            || prev_cfg.url.trim() != config.url.trim()
            || prev_cfg.token.trim() != config.token.trim();
        let configured = !config.standalone_mode
            && !config.url.trim().is_empty()
            && !config.token.trim().is_empty();

        self.inner
            .standalone_mode
            .store(config.standalone_mode, Ordering::Release);
        if connection_changed {
            // MOB-G5: bump settings generation BEFORE updating client/state so any in-flight
            // bootstrap/changes HTTP request from the previous server/mode cannot write SQLite
            // or transition back to HubOnline after `await`.
            self.inner.auth_blocked.store(false, Ordering::Release);
            self.inner
                .settings_generation
                .fetch_add(1, Ordering::AcqRel);
            *self
                .inner
                .pending_reconcile
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }

        let client_opt = if configured {
            HubClient::new(&config.url, &config.token).ok()
        } else {
            None
        };
        *self.inner.active_client.write().await = client_opt;

        {
            let mut st = self.inner.status.write().await;
            st.standalone_mode = config.standalone_mode;
            st.configured = configured;
            if config.standalone_mode {
                st.state = HubConnectionState::Disabled;
                st.cds_ready = false;
                st.last_error = None;
                let _ = self.inner.state_tx.send(HubConnectionState::Disabled);
            } else if !configured || connection_changed {
                // MOB-G5: immediately exit HubOnline whenever URL/token/standalone changes so
                // callers never treat an unverified new server as HubOnline.
                st.state = HubConnectionState::ToolBoxFallback;
                st.cds_ready = false;
                st.last_error = None;
                let _ = self
                    .inner
                    .state_tx
                    .send(HubConnectionState::ToolBoxFallback);
            }
        }

        if config.standalone_mode || !configured || connection_changed {
            self.cancel_bulk_internal().await;
            self.cancel_active_topic_sync().await;
            self.cancel_dirty_debounce().await;
            self.inner.live_receiver.clear_all_live_state(app, true).await;
        }
        if connection_changed {
            self.inner.attachments.clear_uploaded_cache();
        }

        self.inner.config_tx.send_if_modified(|current| {
            if current.1 == config {
                return false;
            }
            current.0 = current.0.wrapping_add(1);
            current.1 = config.clone();
            true
        });

        self.emit_status(app).await;
        self.inner.outbox.ensure_started(app.clone(), self.clone());
        self.inner
            .live_receiver
            .ensure_started(app.clone(), self.clone());

        if !self.inner.started.swap(true, Ordering::SeqCst) {
            let manager = self.clone();
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                manager.run_supervisor(app_clone).await;
            });
        }
    }

    /// D18: Hub tracking (`offline_outbox` recording) is ALWAYS active unless the user
    /// explicitly enables `standaloneMode = true`.
    pub fn is_tracking_enabled(&self) -> bool {
        !self.inner.standalone_mode.load(Ordering::Acquire)
    }

    pub fn is_auth_blocked(&self) -> bool {
        self.inner.auth_blocked.load(Ordering::Acquire)
    }

    pub fn current_settings_generation(&self) -> u64 {
        self.inner.settings_generation.load(Ordering::Acquire)
    }

    pub fn subscribe_state(&self) -> watch::Receiver<HubConnectionState> {
        self.inner.state_tx.subscribe()
    }

    pub fn subscribe_config(&self) -> watch::Receiver<(u64, HubConfig)> {
        self.inner.config_tx.subscribe()
    }

    pub async fn configured_client(&self) -> Option<HubClient> {
        if !self.is_tracking_enabled() {
            return None;
        }
        self.inner.active_client.read().await.clone()
    }

    fn is_generation_current(&self, expected_generation: u64) -> bool {
        self.is_tracking_enabled() && self.current_settings_generation() == expected_generation
    }

    pub fn outbox(&self) -> Arc<OutboxEngine> {
        self.inner.outbox.clone()
    }

    pub fn live_receiver(&self) -> Arc<HubLiveReceiver> {
        self.inner.live_receiver.clone()
    }

    pub fn notify_outbox(&self) {
        self.inner.outbox.notify();
    }

    pub async fn snapshot(&self) -> HubStatusSnapshot {
        let mut st = self.inner.status.read().await.clone();
        st.bulk = self.inner.bulk_progress.read().await.clone();
        st
    }

    pub async fn is_online(&self) -> bool {
        let st = self.inner.status.read().await;
        !st.standalone_mode
            && st.configured
            && st.state == HubConnectionState::HubOnline
            && st.cds_ready
    }

    pub async fn online_client(&self) -> Option<HubClient> {
        if !self.is_online().await {
            return None;
        }
        self.inner.active_client.read().await.clone()
    }

    /// Turn-level freeze helper: if Hub is currently in `HubReconciling`, wait up to
    /// `1.5s` (cancellable) for it to reach `HubOnline`, then return an online client
    /// ONLY if the topic is Hub-backed (`remote_msg_count IS NOT NULL`) or has a pending
    /// `topic.create` / `topic.branch` in `offline_outbox`.
    pub async fn resolve_online_chat_client(
        &self,
        db: &DbState,
        key: &TopicKey,
        cancel: &CancellationToken,
    ) -> Option<HubClient> {
        if !self.is_tracking_enabled() {
            return None;
        }
        if *self.inner.state_tx.borrow() == HubConnectionState::HubReconciling {
            let mut rx = self.inner.state_tx.subscribe();
            let _ = tokio::time::timeout(Duration::from_millis(1500), async {
                loop {
                    if *rx.borrow_and_update() != HubConnectionState::HubReconciling {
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
        let client = self.online_client().await?;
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
        topic_is_hub.then_some(client)
    }

    /// Refresh a specific topic on demand (e.g. after `#588` orphan reconciliation or `409` bounce).
    pub fn refresh_topic_on_demand(&self, app: AppHandle, key: TopicKey) {
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let Some(client) = manager.online_client().await else {
                return;
            };
            let view = ActiveTopicView {
                key,
                pinned: false,
                anchor_id: None,
            };
            manager.refresh_active_topic(&app, &client, view, false).await;
        });
    }

    /// Trigger directory + topic reconcile when Desktop rejects an Outbox op with `409`/`404`.
    pub fn trigger_reconcile_after_rejection(&self, app: AppHandle, topic: Option<TopicKey>) {
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let gen = manager.current_settings_generation();
            let Some(client) = manager.online_client().await else {
                return;
            };
            if let Ok(info) = client.info().await {
                if info.cds_ready && manager.is_generation_current(gen) {
                    manager
                        .reconcile_from_signal(
                            &app,
                            &client,
                            gen,
                            &info.hub_epoch,
                            info.latest_seq,
                            false,
                        )
                        .await;
                }
            }
            if let Some(key) = topic {
                if !manager.is_generation_current(gen) {
                    return;
                }
                let view = ActiveTopicView {
                    key,
                    pinned: false,
                    anchor_id: None,
                };
                manager
                    .refresh_active_topic(&app, &client, view, false)
                    .await;
            }
        });
    }

    pub fn paginator(&self) -> Arc<HubPaginator> {
        self.inner.paginator.clone()
    }

    pub async fn set_active_topic_view(&self, view: Option<ActiveTopicView>) {
        let next_key = view.as_ref().map(|v| v.key.clone());
        *self.inner.active_topic.write().await = view;
        match next_key {
            Some(key) => {
                if let Some(app) = self.inner.app_handle.read().await.clone() {
                    self.ensure_active_topic_hydrated(&app, key, false).await;
                }
            }
            None => {
                self.cancel_active_topic_sync().await;
            }
        }
    }

    pub async fn active_topic_view(&self) -> Option<ActiveTopicView> {
        self.inner.active_topic.read().await.clone()
    }

    /// Q6 zero-switch global search: returns `Ok(None)` when Hub is not online so
    /// caller runs pure local FTS5 with zero network wait.
    pub async fn search_messages_remote(
        &self,
        request: &HubSearchRequest,
        timeout: Duration,
    ) -> Result<Option<HubSearchResponse>, HubClientError> {
        let Some(client) = self.online_client().await else {
            return Ok(None);
        };
        client.search_messages(request, timeout).await.map(Some)
    }

    /// Step 2 entrypoint: download a `desktop_only` attachment on demand and upgrade
    /// local CAS & live `message_attachments` relations to `ready`.
    pub async fn download_attachment<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
    ) -> Result<HubAttachmentDownloadResult, String> {
        let db = app
            .try_state::<DbState>()
            .ok_or_else(|| "数据库尚未初始化".to_string())?;
        let client = self.online_client().await;
        self.inner
            .attachments
            .download_and_upgrade(app, db.inner(), client, hash, original_name, mime_hint)
            .await
    }

    /// Step 2/3 primitive: stream a committed local CAS attachment to Desktop ChatCore
    /// (`POST /hub/attachments`). Never called during staging.
    pub async fn upload_cas_attachment<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
        force: bool,
    ) -> Result<HubAttachmentUploadResponse, HubAttachmentUploadError> {
        let db = app
            .try_state::<DbState>()
            .ok_or_else(|| HubAttachmentUploadError::Internal("数据库尚未初始化".to_string()))?;
        let client = self.online_client().await;
        let hub_epoch = self.inner.status.read().await.hub_epoch.clone();
        self.inner
            .attachments
            .upload_cas_attachment(
                app,
                db.inner(),
                client,
                hub_epoch.as_deref(),
                hash,
                original_name,
                mime_hint,
                force,
            )
            .await
    }

    pub fn invalidate_uploaded_attachment_hash(&self, hash: &str) {
        self.inner.attachments.invalidate_uploaded_hash(hash);
    }

    async fn emit_status(&self, app: &AppHandle) {
        if !crate::vcp_modules::infra::lifecycle_manager::is_app_in_foreground(app) {
            return;
        }
        let snap = self.snapshot().await;
        let _ = app.emit("vcp-hub-status-changed", &snap);
    }

    async fn set_state(
        &self,
        app: &AppHandle,
        state: HubConnectionState,
        cds_ready: Option<bool>,
        last_error: Option<Option<String>>,
    ) {
        {
            let mut st = self.inner.status.write().await;
            st.state = state;
            if let Some(ready) = cds_ready {
                st.cds_ready = ready;
            }
            if let Some(err) = last_error {
                st.last_error = err;
            }
        }
        let _ = self.inner.state_tx.send(state);
        if state == HubConnectionState::HubOnline {
            self.inner.outbox.notify();
        }
        self.emit_status(app).await;
    }

    async fn run_supervisor(&self, app: AppHandle) {
        let mut config_rx = self.inner.config_tx.subscribe();
        let mut activity_rx = vcp_ws_activity::subscribe(&app);
        let mut retry = Retry::default();

        // Seed initial persisted watermark into status snapshot if DB is ready.
        if let Some(db) = app.try_state::<DbState>() {
            if let Ok(persisted) = read_hub_sync_state(&db.pool).await {
                let mut st = self.inner.status.write().await;
                st.hub_epoch = persisted.hub_epoch;
                st.last_applied_seq = persisted.last_applied_seq;
            }
        }

        'outer: loop {
            let activity = *activity_rx.borrow_and_update();
            let (_rev, cfg) = config_rx.borrow_and_update().clone();

            if cfg.standalone_mode {
                self.set_state(&app, HubConnectionState::Disabled, Some(false), Some(None))
                    .await;
                retry = Retry::default();
                let wake = tokio::select! {
                    r = config_rx.changed() => r,
                    r = activity_rx.changed() => r,
                };
                if wake.is_err() {
                    break 'outer;
                }
                continue 'outer;
            }

            if cfg.url.trim().is_empty() || cfg.token.trim().is_empty() {
                self.set_state(
                    &app,
                    HubConnectionState::ToolBoxFallback,
                    Some(false),
                    Some(None),
                )
                .await;
                retry = Retry::default();
                let wake = tokio::select! {
                    r = config_rx.changed() => r,
                    r = activity_rx.changed() => r,
                };
                if wake.is_err() {
                    break 'outer;
                }
                continue 'outer;
            }

            if !activity.maintain() {
                self.set_state(
                    &app,
                    HubConnectionState::ToolBoxFallback,
                    Some(false),
                    Some(None),
                )
                .await;
                retry = Retry::default();
                let wake = tokio::select! {
                    r = config_rx.changed() => r,
                    r = activity_rx.changed() => r,
                };
                if wake.is_err() {
                    break 'outer;
                }
                continue 'outer;
            }

            let client = match HubClient::new(&cfg.url, &cfg.token) {
                Ok(c) => {
                    *self.inner.active_client.write().await = Some(c.clone());
                    c
                }
                Err(error) => {
                    self.set_state(
                        &app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(error.to_string())),
                    )
                    .await;
                    let wake = tokio::select! {
                        r = config_rx.changed() => r,
                        r = activity_rx.changed() => r,
                    };
                    if wake.is_err() {
                        break 'outer;
                    }
                    continue 'outer;
                }
            };

            let ws_url = match client.derive_ws_url() {
                Ok(u) => u,
                Err(error) => {
                    self.set_state(
                        &app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(error.to_string())),
                    )
                    .await;
                    retry.wait(&mut config_rx, &mut activity_rx).await;
                    continue 'outer;
                }
            };

            let mut request = match ws_url.as_str().into_client_request() {
                Ok(req) => req,
                Err(error) => {
                    self.set_state(
                        &app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(format!("构建 WebSocket 请求失败: {error}"))),
                    )
                    .await;
                    retry.wait(&mut config_rx, &mut activity_rx).await;
                    continue 'outer;
                }
            };

            if let Ok(auth_val) = HeaderValue::from_str(&format!("Bearer {}", client.token())) {
                request.headers_mut().insert("Authorization", auth_val);
            } else {
                self.set_state(
                    &app,
                    HubConnectionState::ToolBoxFallback,
                    Some(false),
                    Some(Some("中枢访问令牌包含非法字符".to_string())),
                )
                .await;
                let _ = config_rx.changed().await;
                continue 'outer;
            }

            self.set_state(&app, HubConnectionState::HubReconciling, None, None)
                .await;

            let connect_res = tokio::select! {
                biased;
                _ = config_rx.changed() => {
                    let latest = config_rx.borrow().1.clone();
                    if Self::connection_params_changed(&cfg, &latest) {
                        retry = Retry::default();
                        continue 'outer;
                    }
                    continue 'outer;
                }
                _ = vcp_ws_activity::until_idle(&mut activity_rx) => continue 'outer,
                res = tokio::time::timeout(
                    WS_CONNECT_TIMEOUT,
                    connect_async_with_config(request, None, true),
                ) => res,
            };

            let ws_stream = match connect_res {
                Ok(Ok((stream, _))) => {
                    self.inner.auth_blocked.store(false, Ordering::Release);
                    stream
                }
                Ok(Err(error)) => {
                    let is_auth_rejected = matches!(
                        &error,
                        tokio_tungstenite::tungstenite::Error::Http(resp)
                            if matches!(resp.status().as_u16(), 401 | 403)
                    );
                    if is_auth_rejected {
                        log::warn!("[Hub] /ws-hub rejected authentication: {error}");
                        self.inner.auth_blocked.store(true, Ordering::Release);
                        self.inner.live_receiver.clear_all_live_state(&app, true).await;
                        self.set_state(
                            &app,
                            HubConnectionState::ToolBoxFallback,
                            Some(false),
                            Some(Some("中枢鉴权失败，请检查访问令牌".to_string())),
                        )
                        .await;
                        retry = Retry::default();
                        if config_rx.changed().await.is_err() {
                            break 'outer;
                        }
                        continue 'outer;
                    }
                    log::warn!("[Hub] /ws-hub connect failed: {error}");
                    self.set_state(
                        &app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some(format!("中枢连接失败: {error}"))),
                    )
                    .await;
                    if !retry.disconnected(false) {
                        retry.wait(&mut config_rx, &mut activity_rx).await;
                    }
                    continue 'outer;
                }
                Err(_) => {
                    log::warn!("[Hub] /ws-hub connect timed out");
                    self.set_state(
                        &app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some("中枢连接超时".to_string())),
                    )
                    .await;
                    if !retry.disconnected(false) {
                        retry.wait(&mut config_rx, &mut activity_rx).await;
                    }
                    continue 'outer;
                }
            };

            let (mut ws_writer, mut ws_reader) = ws_stream.split();
            let mut heartbeat = Heartbeat::new(*activity_rx.borrow_and_update());
            let mut socket_healthy = false;
            let mut active_cfg = cfg;

            'connected: loop {
                tokio::select! {
                    biased;
                    changed = config_rx.changed() => {
                        if changed.is_err() {
                            break 'outer;
                        }
                        let latest = config_rx.borrow_and_update().1.clone();
                        if Self::connection_params_changed(&active_cfg, &latest) {
                            let _ = ws_writer.close().await;
                            retry = Retry::default();
                            continue 'outer;
                        }
                        active_cfg = latest;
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
                                        self.handle_ws_frame(&app, &client, frame).await;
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
            if self.is_tracking_enabled() {
                let err_msg = if activity_rx.borrow().maintain() {
                    Some("中枢连接已断开，等待重连".to_string())
                } else {
                    None
                };
                self.set_state(
                    &app,
                    HubConnectionState::ToolBoxFallback,
                    Some(false),
                    Some(err_msg),
                )
                .await;
            }

            if !retry.disconnected(healthy) {
                retry.wait(&mut config_rx, &mut activity_rx).await;
            }
        }
    }

    fn connection_params_changed(old: &HubConfig, new: &HubConfig) -> bool {
        old.standalone_mode != new.standalone_mode
            || old.url.trim() != new.url.trim()
            || old.token.trim() != new.token.trim()
    }

    fn schedule_reconcile(&self, app: &AppHandle, req: PendingReconcile) {
        {
            let mut slot = self
                .inner
                .pending_reconcile
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match slot.as_mut() {
                Some(prev) if prev.settings_generation == req.settings_generation => {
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

        if !self
            .inner
            .reconcile_worker_started
            .swap(true, Ordering::SeqCst)
        {
            let manager = self.clone();
            let app_c = app.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let notified = manager.inner.reconcile_notify.notified();
                    let next = {
                        manager
                            .inner
                            .pending_reconcile
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                    };
                    let Some(req) = next else {
                        notified.await;
                        continue;
                    };

                    if !manager.is_generation_current(req.settings_generation) {
                        continue;
                    }

                    if req.query_info_first {
                        match req.client.info().await {
                            Ok(info) if info.cds_ready => {
                                if !manager.is_generation_current(req.settings_generation) {
                                    continue;
                                }
                                manager
                                    .reconcile_from_signal(
                                        &app_c,
                                        &req.client,
                                        req.settings_generation,
                                        &info.hub_epoch,
                                        info.latest_seq,
                                        req.is_hello,
                                    )
                                    .await;
                            }
                            Ok(_) => {
                                if manager.is_generation_current(req.settings_generation) {
                                    manager
                                        .set_state(
                                            &app_c,
                                            HubConnectionState::ToolBoxFallback,
                                            Some(false),
                                            None,
                                        )
                                        .await;
                                }
                            }
                            Err(err) => {
                                if manager.is_generation_current(req.settings_generation) {
                                    manager
                                        .set_state(
                                            &app_c,
                                            HubConnectionState::ToolBoxFallback,
                                            Some(false),
                                            Some(Some(err.to_string())),
                                        )
                                        .await;
                                }
                            }
                        }
                    } else {
                        manager
                            .reconcile_from_signal(
                                &app_c,
                                &req.client,
                                req.settings_generation,
                                &req.hub_epoch,
                                req.latest_seq,
                                req.is_hello,
                            )
                            .await;
                    }
                }
            });
        }
        self.inner.reconcile_notify.notify_one();
    }

    async fn handle_ws_frame(&self, app: &AppHandle, client: &HubClient, frame: HubWsFrame) {
        match frame {
            HubWsFrame::Hello {
                hub_epoch,
                latest_seq,
                cds_ready,
            } => {
                if !cds_ready {
                    // Keep WS open while CDS is unavailable; switch status to fallback.
                    self.set_state(
                        app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some("桌面数据服务尚未就绪".to_string())),
                    )
                    .await;
                    return;
                }
                let settings_generation = self.current_settings_generation();
                self.schedule_reconcile(
                    app,
                    PendingReconcile {
                        client: client.clone(),
                        settings_generation,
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
                let settings_generation = self.current_settings_generation();
                self.schedule_reconcile(
                    app,
                    PendingReconcile {
                        client: client.clone(),
                        settings_generation,
                        hub_epoch,
                        latest_seq,
                        is_hello: false,
                        query_info_first: false,
                    },
                );
            }
            HubWsFrame::CdsState { cds_ready } => {
                if !cds_ready {
                    self.set_state(
                        app,
                        HubConnectionState::ToolBoxFallback,
                        Some(false),
                        Some(Some("桌面数据服务暂不可用".to_string())),
                    )
                    .await;
                } else {
                    let settings_generation = self.current_settings_generation();
                    self.schedule_reconcile(
                        app,
                        PendingReconcile {
                            client: client.clone(),
                            settings_generation,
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

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_from_signal(
        &self,
        app: &AppHandle,
        client: &HubClient,
        expected_generation: u64,
        remote_epoch: &str,
        remote_seq: i64,
        is_hello: bool,
    ) {
        let _guard = self.inner.reconcile_lock.lock().await;
        if !self.is_generation_current(expected_generation) {
            return;
        }
        let Some(db_state) = app.try_state::<DbState>() else {
            return;
        };
        let db = db_state.inner();
        let local = match read_hub_sync_state(&db.pool).await {
            Ok(state) => state,
            Err(err) => {
                log::error!("[Hub] Failed to read hub_sync_state: {err}");
                return;
            }
        };

        let url_fp = client.url_fingerprint();
        let needs_bootstrap = local.hub_epoch.as_deref() != Some(remote_epoch)
            || local.url_fingerprint.as_deref() != Some(url_fp.as_str())
            || local.last_bootstrap_at == 0
            || remote_seq < local.last_applied_seq;

        if !needs_bootstrap && remote_seq <= local.last_applied_seq {
            if is_hello {
                if !self.is_generation_current(expected_generation) {
                    return;
                }
                {
                    let mut st = self.inner.status.write().await;
                    st.hub_epoch = Some(remote_epoch.to_string());
                    st.last_applied_seq = local.last_applied_seq;
                    st.cds_ready = true;
                    st.state = HubConnectionState::HubOnline;
                    st.last_error = None;
                }
                let _ = self.inner.state_tx.send(HubConnectionState::HubOnline);
                self.inner.outbox.notify();
                self.emit_status(app).await;
                if let Some(view) = self.active_topic_view().await {
                    self.ensure_active_topic_hydrated(app, view.key, false).await;
                }
                let _ = self.spawn_bulk_cache(app.clone(), None).await;
            }
            return;
        }

        if is_hello || needs_bootstrap {
            if !self.is_generation_current(expected_generation) {
                return;
            }
            self.set_state(app, HubConnectionState::HubReconciling, Some(true), None)
                .await;
        }

        if needs_bootstrap {
            if let Err(err) = self
                .run_bootstrap(app, db, client, expected_generation, &url_fp)
                .await
            {
                log::warn!("[Hub] Bootstrap failed: {err}");
                if self.is_generation_current(expected_generation) {
                    self.set_state(
                        app,
                        HubConnectionState::ToolBoxFallback,
                        Some(!err.contains("503")),
                        Some(Some(err)),
                    )
                    .await;
                }
            }
            return;
        }

        // Incremental `/hub/changes`
        match client.changes(local.last_applied_seq).await {
            Ok(changes) => {
                // MOB-G5: verify settings/standaloneMode did not change while HTTP awaited.
                if !self.is_generation_current(expected_generation) {
                    return;
                }
                if changes.truncated || changes.hub_epoch != remote_epoch {
                    if let Err(err) = self
                        .run_bootstrap(app, db, client, expected_generation, &url_fp)
                        .await
                    {
                        log::warn!("[Hub] Truncated changes -> bootstrap failed: {err}");
                        if self.is_generation_current(expected_generation) {
                            self.set_state(
                                app,
                                HubConnectionState::ToolBoxFallback,
                                Some(!err.contains("503")),
                                Some(Some(err)),
                            )
                            .await;
                        }
                    }
                    return;
                }

                match apply_changes(db, &changes).await {
                    Ok(outcome) => {
                        if outcome.owners_changed {
                            invalidate_entity_caches(app);
                        }
                        // Notify chat_focus about every soft-deleted topic/owner so open deleted views transition cleanly.
                        for key in &outcome.soft_deleted_topics {
                            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
                        }
                        for owner in &outcome.soft_deleted_owners {
                            observe_target_deletion(app, &DeleteScope::Owner(owner.clone())).await;
                        }

                        if !self.is_generation_current(expected_generation) {
                            return;
                        }

                        {
                            let mut st = self.inner.status.write().await;
                            st.hub_epoch = Some(changes.hub_epoch.clone());
                            st.last_applied_seq = outcome.last_applied_seq;
                            st.cds_ready = true;
                            st.state = HubConnectionState::HubOnline;
                            st.last_error = None;
                        }
                        let _ = self.inner.state_tx.send(HubConnectionState::HubOnline);
                        self.inner.outbox.notify();
                        self.emit_status(app).await;

                        let _ = app.emit(
                            "vcp-hub-directory-updated",
                            serde_json::json!({
                                "kind": "changes",
                                "latestSeq": outcome.last_applied_seq,
                                "ownersChanged": outcome.owners_changed,
                                "dirtyTopics": outcome.dirty_topics,
                                "historyResetTopics": outcome.history_reset_topics,
                                "recoveredTopics": outcome.recovered_topics,
                                "archivedTopics": outcome.archived_topics,
                                "unboundTopics": outcome.unbound_topics,
                                "softDeletedTopics": outcome.soft_deleted_topics,
                            }),
                        );

                        if outcome.avatars_restored {
                            let _ = app.emit("vcp-hub-avatars-updated", serde_json::json!({}));
                        }
                        if !outcome.avatars_to_fetch.is_empty() {
                            self.spawn_avatar_fetcher(
                                app.clone(),
                                client.clone(),
                                expected_generation,
                                outcome.avatars_to_fetch,
                            );
                        }

                        // Refresh active topic on-demand if affected; queue closed dirty topics for autoCacheHistory.
                        let active = self.active_topic_view().await;
                        let active_key = active.as_ref().map(|v| v.key.clone());

                        if let Some(view) = active {
                            let was_soft_deleted = outcome.soft_deleted_topics.contains(&view.key)
                                || outcome.soft_deleted_owners.iter().any(|o| {
                                    o.owner_type == view.key.owner_type
                                        && o.owner_id == view.key.owner_id
                                });
                            if was_soft_deleted {
                                self.set_active_topic_view(None).await;
                            } else if outcome.unbound_topics.contains(&view.key) {
                                // Active topic unbound (local unsynced messages kept): clear stale remote HTML cache & reconcile.
                                let _ = app.emit(
                                    "vcp-hub-topic-updated",
                                    serde_json::json!({
                                        "ownerType": view.key.owner_type,
                                        "ownerId": view.key.owner_id,
                                        "topicId": view.key.topic_id,
                                        "historyReset": true,
                                        "writtenMessages": 0,
                                    }),
                                );
                            } else {
                                let was_history_reset =
                                    outcome.history_reset_topics.contains(&view.key)
                                        || outcome.recovered_topics.contains(&view.key);
                                let is_affected = was_history_reset
                                    || outcome.dirty_topics.contains(&view.key);
                                if is_affected {
                                    let manager = self.clone();
                                    let app_c = app.clone();
                                    let client_c = client.clone();
                                    tauri::async_runtime::spawn(async move {
                                        manager
                                            .refresh_active_topic(
                                                &app_c,
                                                &client_c,
                                                view,
                                                was_history_reset,
                                            )
                                            .await;
                                    });
                                }
                            }
                        }

                        let closed_dirty: Vec<TopicKey> = outcome
                            .dirty_topics
                            .into_iter()
                            .filter(|k| active_key.as_ref() != Some(k))
                            .collect();
                        if !closed_dirty.is_empty() {
                            self.schedule_debounced_dirty_catchup(app.clone(), closed_dirty)
                                .await;
                        }
                    }
                    Err(err) => {
                        log::error!("[Hub] Failed to apply /hub/changes: {err}");
                        if self.is_generation_current(expected_generation) {
                            self.set_state(
                                app,
                                HubConnectionState::ToolBoxFallback,
                                None,
                                Some(Some(err)),
                            )
                            .await;
                        }
                    }
                }
            }
            Err(err) => {
                log::warn!("[Hub] /hub/changes failed: {err}");
                if self.is_generation_current(expected_generation) {
                    let cds_ready = !err.is_cds_unavailable();
                    self.set_state(
                        app,
                        HubConnectionState::ToolBoxFallback,
                        Some(cds_ready),
                        Some(Some(err.to_string())),
                    )
                    .await;
                }
            }
        }
    }

    async fn run_bootstrap(
        &self,
        app: &AppHandle,
        db: &DbState,
        client: &HubClient,
        expected_generation: u64,
        url_fp: &str,
    ) -> Result<(), String> {
        if !self.is_generation_current(expected_generation) {
            return Ok(());
        }
        let resp = client.bootstrap().await.map_err(|e| e.to_string())?;
        // MOB-G5: re-verify generation & standaloneMode BEFORE writing SQLite.
        if !self.is_generation_current(expected_generation) {
            return Ok(());
        }
        let outcome = apply_bootstrap(db, url_fp, &resp).await?;
        invalidate_entity_caches(app);

        for key in &outcome.soft_deleted_topics {
            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
        }
        for owner in &outcome.soft_deleted_owners {
            observe_target_deletion(app, &DeleteScope::Owner(owner.clone())).await;
        }

        // MOB-G5: re-verify generation & standaloneMode BEFORE setting HubOnline.
        if !self.is_generation_current(expected_generation) {
            return Ok(());
        }

        {
            let mut st = self.inner.status.write().await;
            let epoch_changed = st.hub_epoch.as_deref() != Some(outcome.hub_epoch.as_str());
            st.hub_epoch = Some(outcome.hub_epoch.clone());
            st.last_applied_seq = outcome.last_applied_seq;
            st.cds_ready = true;
            st.state = HubConnectionState::HubOnline;
            st.last_error = None;
            if epoch_changed {
                self.inner.attachments.clear_uploaded_cache();
            }
        }
        let _ = self.inner.state_tx.send(HubConnectionState::HubOnline);
        self.inner.outbox.notify();
        self.emit_status(app).await;

        let _ = app.emit(
            "vcp-hub-directory-updated",
            serde_json::json!({
                "kind": "bootstrap",
                "hubEpoch": outcome.hub_epoch,
                "latestSeq": outcome.last_applied_seq,
                "unboundTopics": outcome.unbound_topics,
                "softDeletedTopics": outcome.soft_deleted_topics,
            }),
        );

        if !outcome.avatars_to_fetch.is_empty() {
            self.spawn_avatar_fetcher(
                app.clone(),
                client.clone(),
                expected_generation,
                outcome.avatars_to_fetch,
            );
        }

        if let Some(view) = self.active_topic_view().await {
            let was_soft_deleted = outcome.soft_deleted_topics.contains(&view.key)
                || outcome.soft_deleted_owners.iter().any(|o| {
                    o.owner_type == view.key.owner_type && o.owner_id == view.key.owner_id
                });
            if was_soft_deleted {
                self.set_active_topic_view(None).await;
            } else if outcome.unbound_topics.contains(&view.key) {
                let _ = app.emit(
                    "vcp-hub-topic-updated",
                    serde_json::json!({
                        "ownerType": view.key.owner_type,
                        "ownerId": view.key.owner_id,
                        "topicId": view.key.topic_id,
                        "historyReset": true,
                        "writtenMessages": 0,
                    }),
                );
            } else {
                let manager = self.clone();
                let app_c = app.clone();
                let client_c = client.clone();
                tauri::async_runtime::spawn(async move {
                    // Bootstrap purged remote rows and reset ranges; force re-hydrate + historyReset clear.
                    manager
                        .refresh_active_topic(&app_c, &client_c, view, true)
                        .await;
                });
            }
        }

        let _ = self.spawn_bulk_cache(app.clone(), None).await;

        Ok(())
    }

    async fn refresh_active_topic(
        &self,
        app: &AppHandle,
        client: &HubClient,
        view: ActiveTopicView,
        was_history_reset: bool,
    ) {
        let Some(db_state) = app.try_state::<DbState>() else {
            return;
        };
        let attachments_root = file_manager::get_attachments_root_dir(app).ok();

        if was_history_reset {
            // apply_changes / apply_bootstrap already purged remote rows & reset ranges/seq.
            // Re-hydrate anchor via Around (404 -> Latest) or Latest directly, and ALWAYS emit
            // historyReset: true so chatWindow clears cached HTML and reconciles cleanly.
            let mut written_messages = 0usize;
            let mut hydrated = false;
            if let Some(anchor_id) = view.anchor_id.clone() {
                match self
                    .inner
                    .paginator
                    .ensure_window_ready(
                        db_state.inner(),
                        client,
                        attachments_root.as_deref(),
                        &view.key,
                        WindowEnsureMode::Around {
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
                    Ok(EnsureOutcome::AnchorNotFound) => {
                        // Anchor deleted on desktop -> fall through to Latest below.
                    }
                    Ok(_) => {
                        hydrated = true;
                    }
                    Err(err) => {
                        log::warn!(
                            "[Hub] Active topic post-reset Around hydration failed for {}: {err}",
                            view.key.topic_id
                        );
                    }
                }
            }

            if !hydrated {
                match self
                    .inner
                    .paginator
                    .ensure_window_ready(
                        db_state.inner(),
                        client,
                        attachments_root.as_deref(),
                        &view.key,
                        WindowEnsureMode::Latest {
                            limit: super::paginator::DEFAULT_PAGE_LIMIT,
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
                            "[Hub] Active topic post-reset Latest hydration failed for {}: {err}",
                            view.key.topic_id
                        );
                    }
                }
            }

            let _ = app.emit(
                "vcp-hub-topic-updated",
                serde_json::json!({
                    "ownerType": view.key.owner_type,
                    "ownerId": view.key.owner_id,
                    "topicId": view.key.topic_id,
                    "historyReset": true,
                    "writtenMessages": written_messages,
                }),
            );
            self.ensure_active_topic_hydrated(app, view.key, true).await;
            return;
        }

        let mode = WindowEnsureMode::Reconcile {
            follow_latest: !view.pinned && view.anchor_id.is_none(),
            pinned: view.pinned,
            anchor_id: view.anchor_id.clone(),
            limit: super::paginator::DEFAULT_PAGE_LIMIT,
        };
        match self
            .inner
            .paginator
            .ensure_window_ready(
                db_state.inner(),
                client,
                attachments_root.as_deref(),
                &view.key,
                mode,
            )
            .await
        {
            Ok(EnsureOutcome::Fetched {
                history_reset,
                written_messages,
                ..
            }) => {
                let _ = app.emit(
                    "vcp-hub-topic-updated",
                    serde_json::json!({
                        "ownerType": view.key.owner_type,
                        "ownerId": view.key.owner_id,
                        "topicId": view.key.topic_id,
                        "historyReset": history_reset,
                        "writtenMessages": written_messages,
                    }),
                );
            }
            Ok(_) => {}
            Err(err) => {
                log::warn!(
                    "[Hub] Active topic refresh failed for {}: {err}",
                    view.key.topic_id
                );
            }
        }
        self.ensure_active_topic_hydrated(app, view.key, true).await;
    }

    fn spawn_avatar_fetcher(
        &self,
        app: AppHandle,
        client: HubClient,
        expected_generation: u64,
        targets: Vec<AvatarFetchTarget>,
    ) {
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let Some(db_state) = app.try_state::<DbState>() else {
                return;
            };
            let db = db_state.inner().clone();
            let mut handles = Vec::with_capacity(targets.len());

            for target in targets {
                let dedup_key = (target.owner_type.clone(), target.owner_id.clone());
                {
                    let mut inflight = manager.inner.avatar_inflight.lock().await;
                    if !inflight.insert(dedup_key.clone()) {
                        continue;
                    }
                }
                let sem = manager.inner.avatar_semaphore.clone();
                let client_c = client.clone();
                let manager_c = manager.clone();

                let handle = tokio::spawn(async move {
                    let _permit = match sem.acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => {
                            manager_c.inner.avatar_inflight.lock().await.remove(&dedup_key);
                            return None;
                        }
                    };
                    if !manager_c.is_generation_current(expected_generation) {
                        manager_c.inner.avatar_inflight.lock().await.remove(&dedup_key);
                        return None;
                    }
                    let fetched = match client_c
                        .avatar(
                            &target.owner_type,
                            &target.owner_id,
                            target.existing_etag.as_deref(),
                        )
                        .await
                    {
                        Ok(HubAvatarFetch::Fetched { bytes, mime_type }) => {
                            Some((target.owner_type, target.owner_id, mime_type, bytes))
                        }
                        Ok(HubAvatarFetch::NotModified | HubAvatarFetch::NotFound) => None,
                        Err(err) => {
                            log::debug!(
                                "[Hub] Avatar fetch skipped for {}/{}: {err}",
                                target.owner_type,
                                target.owner_id
                            );
                            None
                        }
                    };
                    manager_c.inner.avatar_inflight.lock().await.remove(&dedup_key);
                    fetched
                });
                handles.push(handle);
            }

            let mut downloaded: Vec<(String, String, String, Vec<u8>)> = Vec::new();
            for h in handles {
                if let Ok(Some(item)) = h.await {
                    downloaded.push(item);
                }
            }

            if !manager.is_generation_current(expected_generation) {
                return;
            }

            let mut wrote_any = false;
            for chunk in downloaded.chunks(20) {
                if !manager.is_generation_current(expected_generation) {
                    return;
                }
                match apply_avatar_downloads_batch(&db, chunk).await {
                    Ok(written) if written > 0 => {
                        wrote_any = true;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        log::warn!("[Hub] Failed to store avatar batch ({} items): {err}", chunk.len());
                    }
                }
            }
            if wrote_any {
                let _ = app.emit("vcp-hub-avatars-updated", serde_json::json!({}));
            }
        });
    }

    async fn schedule_debounced_dirty_catchup(&self, app: AppHandle, topics: Vec<TopicKey>) {
        {
            let mut q = self.inner.dirty_topics.lock().await;
            for key in topics {
                q.insert(key);
            }
        }
        let token = CancellationToken::new();
        {
            let mut guard = self.inner.dirty_debounce_cancel.lock().await;
            if let Some(prev) = guard.replace(token.clone()) {
                prev.cancel();
            }
        }
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(DIRTY_TOPIC_DEBOUNCE) => {}
            }
            if !manager.is_online().await {
                return;
            }
            let batch: Vec<TopicKey> = {
                let mut q = manager.inner.dirty_topics.lock().await;
                q.drain().collect()
            };
            if batch.is_empty() {
                return;
            }
            let _ = manager.spawn_bulk_cache(app, Some(batch)).await;
        });
    }

    async fn cancel_dirty_debounce(&self) {
        if let Some(prev) = self.inner.dirty_debounce_cancel.lock().await.take() {
            prev.cancel();
        }
        self.inner.dirty_topics.lock().await.clear();
    }

    async fn cancel_active_topic_sync(&self) {
        if let Some((_, prev)) = self.inner.active_sync_task.lock().await.take() {
            prev.cancel();
        }
    }

    /// High-priority silent completion lane for the currently opened topic.
    /// Runs independently of the background bulk queue so an opened topic is never stuck
    /// waiting behind older historical topics, using pure watermark delta (`sinceSeq = last_synced_seq`).
    /// When `force_restart` is true (e.g. after a new `SeqAdvance` or `history_reset`), cancels any
    /// older in-flight task for the same topic so stale pre-delete frames cannot race ahead.
    pub async fn ensure_active_topic_hydrated(
        &self,
        app: &AppHandle,
        key: TopicKey,
        force_restart: bool,
    ) {
        let Some(client) = self.online_client().await else {
            return;
        };
        let Some(db_state) = app.try_state::<DbState>() else {
            return;
        };

        let needs_sync: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM topics
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
                   AND deleted_at IS NULL
                   AND is_archived = 0
                   AND remote_msg_count IS NOT NULL
                   AND (
                     last_synced_seq < remote_change_seq
                     OR (remote_msg_count > 0 AND last_synced_seq = 0)
                   )
             )",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_one(&db_state.pool)
        .await
        .unwrap_or(false);

        if !needs_sync {
            return;
        }

        let cancel = {
            let mut slot = self.inner.active_sync_task.lock().await;
            if let Some((ref cur_key, ref cur_cancel)) = *slot {
                if !force_restart && cur_key == &key && !cur_cancel.is_cancelled() {
                    return;
                }
                cur_cancel.cancel();
            }
            let next_cancel = CancellationToken::new();
            *slot = Some((key.clone(), next_cancel.clone()));
            next_cancel
        };

        let db = db_state.inner().clone();
        let attachments_root: Option<PathBuf> = file_manager::get_attachments_root_dir(app).ok();
        let manager = self.clone();
        let app_for_emit = app.clone();
        let target_key = key.clone();
        let local_progress = Arc::new(RwLock::new(HubBulkProgress::default()));

        tauri::async_runtime::spawn(async move {
            let emit_app = app_for_emit.clone();
            let res = run_bulk_cache(
                db,
                client,
                attachments_root,
                Some(vec![target_key.clone()]),
                cancel.clone(),
                local_progress,
                |_| {},
                move |committed_key, history_reset| {
                    let _ = emit_app.emit(
                        "vcp-hub-topic-updated",
                        serde_json::json!({
                            "ownerType": committed_key.owner_type,
                            "ownerId": committed_key.owner_id,
                            "topicId": committed_key.topic_id,
                            "historyReset": history_reset,
                            "writtenMessages": 0,
                        }),
                    );
                },
            )
            .await;
            if let Err(err) = res {
                log::debug!(
                    "[Hub] Active-topic silent completion ended for {}: {err}",
                    target_key.topic_id
                );
            }
            let mut slot = manager.inner.active_sync_task.lock().await;
            if slot
                .as_ref()
                .is_some_and(|(cur_key, cur_cancel)| cur_key == &target_key && cur_cancel.is_cancelled() == cancel.is_cancelled())
            {
                *slot = None;
            }
        });
    }

    pub async fn spawn_bulk_cache(
        &self,
        app: AppHandle,
        filter_keys: Option<Vec<TopicKey>>,
    ) -> Result<HubBulkProgress, String> {
        let Some(client) = self.online_client().await else {
            return Err("VChat 中枢当前未在线，无法执行全量历史缓存".to_string());
        };
        let Some(db_state) = app.try_state::<DbState>() else {
            return Err("数据库尚未初始化".to_string());
        };
        if self.inner.bulk_running.swap(true, Ordering::SeqCst) {
            return Ok(self.inner.bulk_progress.read().await.clone());
        }

        let cancel = CancellationToken::new();
        *self.inner.bulk_cancel.lock().await = Some(cancel.clone());
        let progress_arc = self.inner.bulk_progress.clone();
        {
            let mut p = progress_arc.write().await;
            *p = HubBulkProgress {
                status: HubBulkStatus::Running,
                ..Default::default()
            };
        }
        let initial_snap = progress_arc.read().await.clone();

        let db = db_state.inner().clone();
        let attachments_root: Option<PathBuf> = file_manager::get_attachments_root_dir(&app).ok();
        let manager = self.clone();
        let app_for_emit = app.clone();

        tauri::async_runtime::spawn(async move {
            let emit_app = app_for_emit.clone();
            let commit_app = app_for_emit.clone();
            let commit_manager = manager.clone();
            let res = run_bulk_cache(
                db,
                client,
                attachments_root,
                filter_keys,
                cancel,
                progress_arc,
                move |prog| {
                    if crate::vcp_modules::infra::lifecycle_manager::is_app_in_foreground(&emit_app) {
                        let _ = emit_app.emit("vcp-hub-bulk-progress", prog);
                    }
                },
                move |committed_key, history_reset| {
                    let is_active = commit_manager
                        .inner
                        .active_topic
                        .try_read()
                        .ok()
                        .and_then(|guard| guard.as_ref().map(|v| v.key == *committed_key))
                        .unwrap_or(false);
                    if is_active {
                        let _ = commit_app.emit(
                            "vcp-hub-topic-updated",
                            serde_json::json!({
                                "ownerType": committed_key.owner_type,
                                "ownerId": committed_key.owner_id,
                                "topicId": committed_key.topic_id,
                                "historyReset": history_reset,
                                "writtenMessages": 0,
                            }),
                        );
                    }
                },
            )
            .await;
            if let Err(err) = res {
                log::warn!("[Hub] Bulk cache finished with error: {err}");
            }
            manager.inner.bulk_running.store(false, Ordering::SeqCst);
            *manager.inner.bulk_cancel.lock().await = None;
            manager.emit_status(&app_for_emit).await;
        });

        Ok(initial_snap)
    }

    async fn cancel_bulk_internal(&self) -> HubBulkProgress {
        if let Some(token) = self.inner.bulk_cancel.lock().await.as_ref() {
            token.cancel();
        }
        let mut p = self.inner.bulk_progress.write().await;
        if p.status == HubBulkStatus::Running {
            p.status = HubBulkStatus::Cancelled;
            p.current_topic_id = None;
        }
        p.clone()
    }
}

// ============================================================================
// Tauri IPC Commands (zero unwrap()/expect(), registered in commands.rs)
// ============================================================================

#[tauri::command]
pub async fn hub_test_connection(
    url: String,
    token: String,
) -> Result<HubConnectionTestResult, String> {
    let started = Instant::now();
    let client = match HubClient::new(&url, &token) {
        Ok(c) => c,
        Err(error) => {
            return Ok(HubConnectionTestResult {
                ok: false,
                health_ok: false,
                info_ok: false,
                protocol_version: None,
                cds_ready: None,
                hub_epoch: None,
                latest_seq: None,
                capabilities: Vec::new(),
                latency_ms: started.elapsed().as_millis() as u64,
                message: error.to_string(),
            });
        }
    };

    let health = match client.health().await {
        Ok(h) if h.ok => h,
        Ok(_) => {
            return Ok(HubConnectionTestResult {
                ok: false,
                health_ok: false,
                info_ok: false,
                protocol_version: None,
                cds_ready: None,
                hub_epoch: None,
                latest_seq: None,
                capabilities: Vec::new(),
                latency_ms: started.elapsed().as_millis() as u64,
                message: "中枢探活返回非就绪状态".to_string(),
            });
        }
        Err(error) => {
            return Ok(HubConnectionTestResult {
                ok: false,
                health_ok: false,
                info_ok: false,
                protocol_version: None,
                cds_ready: None,
                hub_epoch: None,
                latest_seq: None,
                capabilities: Vec::new(),
                latency_ms: started.elapsed().as_millis() as u64,
                message: error.to_string(),
            });
        }
    };

    match client.info().await {
        Ok(info) => {
            let msg = if info.cds_ready {
                format!(
                    "连接成功（协议 v{}，水位 seq={}）",
                    info.protocol_version, info.latest_seq
                )
            } else {
                "中枢网关可达且鉴权通过，但桌面数据服务 (CDS) 暂未就绪".to_string()
            };
            Ok(HubConnectionTestResult {
                ok: info.cds_ready,
                health_ok: true,
                info_ok: true,
                protocol_version: Some(info.protocol_version),
                cds_ready: Some(info.cds_ready),
                hub_epoch: Some(info.hub_epoch),
                latest_seq: Some(info.latest_seq),
                capabilities: info.capabilities,
                latency_ms: started.elapsed().as_millis() as u64,
                message: msg,
            })
        }
        Err(error) => Ok(HubConnectionTestResult {
            ok: false,
            health_ok: true,
            info_ok: false,
            protocol_version: Some(health.protocol_version),
            cds_ready: None,
            hub_epoch: None,
            latest_seq: None,
            capabilities: Vec::new(),
            latency_ms: started.elapsed().as_millis() as u64,
            message: error.to_string(),
        }),
    }
}

#[tauri::command]
pub async fn hub_get_status(
    hub: State<'_, HubConnectionManager>,
) -> Result<HubStatusSnapshot, String> {
    Ok(hub.snapshot().await)
}

#[tauri::command]
pub async fn hub_start_bulk_cache(
    app: AppHandle,
    hub: State<'_, HubConnectionManager>,
) -> Result<HubBulkProgress, String> {
    hub.spawn_bulk_cache(app, None).await
}

#[tauri::command]
pub async fn hub_cancel_bulk_cache(
    hub: State<'_, HubConnectionManager>,
) -> Result<HubBulkProgress, String> {
    Ok(hub.cancel_bulk_internal().await)
}

#[tauri::command]
pub async fn hub_get_bulk_progress(
    hub: State<'_, HubConnectionManager>,
) -> Result<HubBulkProgress, String> {
    Ok(hub.inner.bulk_progress.read().await.clone())
}

#[tauri::command]
pub async fn hub_get_cache_summary(
    db_state: State<'_, DbState>,
) -> Result<HubCacheSummary, String> {
    let topic_rows: Vec<(Option<i64>, i64, i64)> = sqlx::query_as(
        "SELECT remote_msg_count, remote_change_seq, last_synced_seq
         FROM topics
         WHERE deleted_at IS NULL AND is_archived = 0",
    )
    .fetch_all(&db_state.pool)
    .await
    .map_err(|e| e.to_string())?;

    let total_active_topics = topic_rows.len();
    let mut fully_cached_topics = 0usize;
    let mut pending_topics = 0usize;
    for (remote_msg_count, remote_change_seq, last_synced_seq) in topic_rows {
        match remote_msg_count {
            None | Some(0) => fully_cached_topics += 1,
            Some(_) => {
                if last_synced_seq > 0 && last_synced_seq >= remote_change_seq {
                    fully_cached_topics += 1;
                } else {
                    pending_topics += 1;
                }
            }
        }
    }

    let cached_messages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE deleted_at IS NULL",
    )
    .fetch_one(&db_state.pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(HubCacheSummary {
        total_active_topics,
        fully_cached_topics,
        pending_topics,
        cached_messages,
    })
}

#[tauri::command]
pub async fn hub_sync_now(
    app: AppHandle,
    hub: State<'_, HubConnectionManager>,
) -> Result<HubBulkProgress, String> {
    let gen = hub.current_settings_generation();
    let Some(client) = hub.online_client().await else {
        return Err("VChat 中枢当前未在线，无法立即同步".to_string());
    };
    if let Ok(info) = client.info().await {
        if info.cds_ready && hub.is_generation_current(gen) {
            hub.reconcile_from_signal(
                &app,
                &client,
                gen,
                &info.hub_epoch,
                info.latest_seq,
                false,
            )
            .await;
        }
    }
    hub.notify_outbox();
    hub.spawn_bulk_cache(app, None).await
}

#[tauri::command]
pub async fn hub_download_attachment(
    app: AppHandle,
    hub: State<'_, HubConnectionManager>,
    hash: String,
    original_name: String,
    mime_type: Option<String>,
) -> Result<HubAttachmentDownloadResult, String> {
    hub.download_attachment(&app, &hash, &original_name, mime_type.as_deref())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::hub::types::{HubHealthResponse, HubInfoResponse};
    use axum::http::{HeaderMap, StatusCode};
    use axum::{routing::get, Json, Router};

    #[tokio::test]
    async fn hub_test_connection_probes_health_then_bearer_info_with_subpath() {
        let app = Router::new()
            .route(
                "/sub/hub/health",
                get(|| async {
                    Json(HubHealthResponse {
                        ok: true,
                        protocol_version: 1,
                    })
                }),
            )
            .route(
                "/sub/hub/info",
                get(|headers: HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "Bearer secret-tok" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(serde_json::json!({
                                "error": {
                                    "code": "unauthorized",
                                    "message": "bad token",
                                    "retryable": false
                                }
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::to_value(HubInfoResponse {
                            hub_epoch: "ep-test".into(),
                            protocol_version: 1,
                            latest_seq: 42,
                            cds_ready: true,
                            capabilities: vec!["hub.readonly.v1".into()],
                        })
                        .unwrap()),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}/sub");
        let bad = hub_test_connection(base.clone(), "wrong-tok".into())
            .await
            .unwrap();
        assert!(!bad.ok);
        assert!(bad.health_ok);
        assert!(!bad.info_ok);
        assert!(bad.message.contains("401"));

        let good = hub_test_connection(base, "secret-tok".into())
            .await
            .unwrap();
        assert!(good.ok);
        assert!(good.health_ok);
        assert!(good.info_ok);
        assert_eq!(good.hub_epoch.as_deref(), Some("ep-test"));
        assert_eq!(good.latest_seq, Some(42));
        assert_eq!(good.cds_ready, Some(true));

        server.abort();
    }
}
