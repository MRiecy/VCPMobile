//! VChat Hub Connection Manager FSM, `/ws-hub` supervision loop, background
//! avatar fetcher (bounded 5-way concurrency), `autoCacheHistory` scheduler,
//! and Tauri IPC commands.

use super::apply::{
    apply_avatar_download, apply_bootstrap, apply_changes, read_hub_sync_state,
};
use super::attachments::HubAttachmentCoordinator;
use super::bulk::run_bulk_cache;
use super::client::{HubAvatarFetch, HubClient, HubClientError};
use super::paginator::{EnsureOutcome, HubPaginator, WindowEnsureMode};
use super::types::{
    AvatarFetchTarget, HubAttachmentDownloadResult, HubAttachmentUploadResponse,
    HubAttachmentUploadTarget, HubBulkProgress, HubBulkStatus, HubConnectionState,
    HubConnectionTestResult, HubSearchRequest, HubSearchResponse, HubStatusSnapshot, HubWsFrame,
};
use crate::vcp_modules::chat::chat_focus::DeleteScope;
use crate::vcp_modules::chat::chat_navigation::observe_target_deletion;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::settings_manager::HubConfig;
use crate::vcp_modules::infra::vcp_ws_activity::{
    self, Heartbeat, HeartbeatAction, Retry, SocketEvent,
};
use crate::vcp_modules::sync::sync_finalize::invalidate_sync_entity_caches;
use crate::vcp_modules::topic_types::TopicKey;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{watch, Mutex, RwLock, Semaphore};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const AVATAR_CONCURRENCY: usize = 5;
const DIRTY_TOPIC_DEBOUNCE: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTopicView {
    pub key: TopicKey,
    pub pinned: bool,
    pub anchor_id: Option<String>,
}

struct HubManagerInner {
    config_tx: watch::Sender<(u64, HubConfig)>,
    _config_rx: watch::Receiver<(u64, HubConfig)>,
    started: AtomicBool,
    status: RwLock<HubStatusSnapshot>,
    active_client: RwLock<Option<HubClient>>,
    reconcile_lock: Mutex<()>,
    paginator: Arc<HubPaginator>,
    attachments: Arc<HubAttachmentCoordinator>,
    active_topic: RwLock<Option<ActiveTopicView>>,
    bulk_progress: Arc<RwLock<HubBulkProgress>>,
    bulk_cancel: Mutex<Option<CancellationToken>>,
    bulk_running: AtomicBool,
    dirty_topics: Mutex<HashSet<TopicKey>>,
    dirty_debounce_cancel: Mutex<Option<CancellationToken>>,
    avatar_inflight: Mutex<HashSet<(String, String)>>,
    avatar_semaphore: Arc<Semaphore>,
    #[cfg(test)]
    test_attachments_dir: RwLock<Option<PathBuf>>,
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
        Self {
            inner: Arc::new(HubManagerInner {
                config_tx,
                _config_rx: config_rx,
                started: AtomicBool::new(false),
                status: RwLock::new(HubStatusSnapshot::default()),
                active_client: RwLock::new(None),
                reconcile_lock: Mutex::new(()),
                paginator: Arc::new(HubPaginator::new()),
                attachments: Arc::new(HubAttachmentCoordinator::new()),
                active_topic: RwLock::new(None),
                bulk_progress: Arc::new(RwLock::new(HubBulkProgress::default())),
                bulk_cancel: Mutex::new(None),
                bulk_running: AtomicBool::new(false),
                dirty_topics: Mutex::new(HashSet::new()),
                dirty_debounce_cancel: Mutex::new(None),
                avatar_inflight: Mutex::new(HashSet::new()),
                avatar_semaphore: Arc::new(Semaphore::new(AVATAR_CONCURRENCY)),
                #[cfg(test)]
                test_attachments_dir: RwLock::new(None),
            }),
        }
    }

    /// Start supervision loop once during `lifecycle_manager::bootstrap`.
    pub async fn start(&self, app: AppHandle, initial_config: HubConfig) {
        self.reconcile_settings(&app, initial_config).await;
        if !self.inner.started.swap(true, Ordering::SeqCst) {
            let manager = self.clone();
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                manager.run_supervisor(app_clone).await;
            });
        }
    }

    /// Reconcile runtime Hub configuration after `settings_manager` commits changes.
    /// Changing only `auto_cache_history` keeps the WebSocket connected.
    pub async fn reconcile_settings(&self, app: &AppHandle, config: HubConfig) {
        let prev_cfg = self.inner.config_tx.borrow().1.clone();
        let connection_changed = prev_cfg.enabled != config.enabled
            || prev_cfg.url.trim() != config.url.trim()
            || prev_cfg.token.trim() != config.token.trim();
        let auto_cache_enabled_now = !prev_cfg.auto_cache_history && config.auto_cache_history;

        let client_opt = if config.enabled {
            HubClient::new(&config.url, &config.token).ok()
        } else {
            None
        };
        *self.inner.active_client.write().await = client_opt;

        {
            let mut st = self.inner.status.write().await;
            st.enabled = config.enabled;
            st.url_configured = !config.url.trim().is_empty() && !config.token.trim().is_empty();
            st.auto_cache_history = config.auto_cache_history;
            if !config.enabled {
                st.state = HubConnectionState::Disabled;
                st.cds_ready = false;
                st.last_error = None;
            } else if connection_changed && st.state == HubConnectionState::Disabled {
                st.state = HubConnectionState::ToolBoxFallback;
            }
        }

        if !config.enabled {
            self.cancel_bulk_internal().await;
            self.cancel_dirty_debounce().await;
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

        if !self.inner.started.swap(true, Ordering::SeqCst) {
            let manager = self.clone();
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                manager.run_supervisor(app_clone).await;
            });
        } else if auto_cache_enabled_now && !connection_changed && self.is_online().await {
            let _ = self.spawn_bulk_cache(app.clone(), None).await;
        }
    }

    pub async fn snapshot(&self) -> HubStatusSnapshot {
        let mut st = self.inner.status.read().await.clone();
        st.bulk = self.inner.bulk_progress.read().await.clone();
        st
    }

    pub async fn is_online(&self) -> bool {
        let st = self.inner.status.read().await;
        st.enabled && st.state == HubConnectionState::HubOnline && st.cds_ready
    }

    pub async fn online_client(&self) -> Option<HubClient> {
        if !self.is_online().await {
            return None;
        }
        self.inner.active_client.read().await.clone()
    }

    #[allow(dead_code)] // Wired in M1.4 chat_window / chat_navigation
    pub fn paginator(&self) -> Arc<HubPaginator> {
        self.inner.paginator.clone()
    }

    #[allow(dead_code)] // Wired in M1.4 chat_window / chat_navigation
    pub async fn set_active_topic_view(&self, view: Option<ActiveTopicView>) {
        *self.inner.active_topic.write().await = view;
    }

    pub async fn active_topic_view(&self) -> Option<ActiveTopicView> {
        self.inner.active_topic.read().await.clone()
    }

    /// M1.4 entrypoint for `chat_window.rs::window_projection`: returns immediately
    /// with `LocalOnly` when Hub is offline/disabled (zero network stall).
    #[allow(dead_code)] // Wired in M1.4 chat_window.rs
    pub async fn ensure_window_ready(
        &self,
        app: &AppHandle,
        key: &TopicKey,
        mode: WindowEnsureMode,
    ) -> Result<EnsureOutcome, String> {
        let Some(client) = self.online_client().await else {
            return Ok(EnsureOutcome::LocalOnly);
        };
        let Some(db) = app.try_state::<DbState>() else {
            return Ok(EnsureOutcome::LocalOnly);
        };
        let attachments_root = file_manager::get_attachments_root_dir(app).ok();
        self.inner
            .paginator
            .ensure_window_ready(
                db.inner(),
                &client,
                attachments_root.as_deref(),
                key,
                mode,
            )
            .await
    }

    /// M1.4 entrypoint for `chat_navigation.rs::resolve_target`: hydrates a remote
    /// anchor message via `around_msg_id` when Hub is online and message is missing locally.
    #[allow(dead_code)] // Wired in M1.4 chat_navigation.rs
    pub async fn ensure_anchor_hydrated(
        &self,
        app: &AppHandle,
        key: &TopicKey,
        anchor_msg_id: &str,
    ) -> Result<bool, String> {
        let Some(client) = self.online_client().await else {
            return Ok(false);
        };
        let Some(db) = app.try_state::<DbState>() else {
            return Ok(false);
        };
        let attachments_root = file_manager::get_attachments_root_dir(app).ok();
        self.inner
            .paginator
            .ensure_anchor_hydrated(
                db.inner(),
                &client,
                attachments_root.as_deref(),
                key,
                anchor_msg_id,
            )
            .await
    }

    /// M1.4 entrypoint for Q6 zero-switch global search: returns `Ok(None)` when
    /// Hub is not online so caller runs pure local FTS5 with zero network wait.
    #[allow(dead_code)] // Wired in M1.4 db_manager.rs search_messages_fts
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
    #[allow(dead_code)] // Consumed directly by Step 3 online submit & Unified Outbox
    pub async fn upload_cas_attachment<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
        force: bool,
    ) -> Result<HubAttachmentUploadResponse, String> {
        let db = app
            .try_state::<DbState>()
            .ok_or_else(|| "数据库尚未初始化".to_string())?;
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

    /// Step 2/3 primitive: upload all unique ready local CAS attachments of a sent message.
    pub async fn upload_message_attachments<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        targets: Vec<HubAttachmentUploadTarget>,
        force: bool,
    ) -> Result<Vec<(String, Result<HubAttachmentUploadResponse, String>)>, String> {
        let db = app
            .try_state::<DbState>()
            .ok_or_else(|| "数据库尚未初始化".to_string())?;
        let client = self.online_client().await;
        let hub_epoch = self.inner.status.read().await.hub_epoch.clone();
        #[cfg(test)]
        if let Some(dir) = self.inner.test_attachments_dir.read().await.clone() {
            return Ok(self
                .inner
                .attachments
                .upload_message_attachments_at(app, db.inner(), dir, client, hub_epoch, targets, force)
                .await);
        }
        Ok(self
            .inner
            .attachments
            .upload_message_attachments(app, db.inner(), client, hub_epoch, targets, force)
            .await)
    }

    #[cfg(test)]
    pub(crate) async fn configure_test_online(
        &self,
        client: HubClient,
        hub_epoch: &str,
        attachments_dir: PathBuf,
    ) {
        *self.inner.active_client.write().await = Some(client);
        *self.inner.test_attachments_dir.write().await = Some(attachments_dir);
        let mut st = self.inner.status.write().await;
        st.enabled = true;
        st.state = HubConnectionState::HubOnline;
        st.cds_ready = true;
        st.hub_epoch = Some(hub_epoch.to_string());
    }

    /// Step 2 best-effort post-send hook: only invoked AFTER a user message with ready
    /// local CAS attachments has committed to SQLite. No-ops cleanly when Hub is offline
    /// (durable offline-retry upload queuing arrives in Step 3's Unified Outbox).
    pub fn spawn_post_send_upload<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        targets: Vec<HubAttachmentUploadTarget>,
    ) {
        if targets.is_empty() {
            return;
        }
        let manager = self.clone();
        let app_handle = app.clone();
        tauri::async_runtime::spawn(async move {
            if !manager.is_online().await {
                return;
            }
            match manager
                .upload_message_attachments(&app_handle, targets, false)
                .await
            {
                Ok(outcomes) => {
                    for (hash, outcome) in outcomes {
                        if let Err(err) = outcome {
                            log::warn!(
                                "[Hub] Post-send attachment upload failed for {hash}: {err}"
                            );
                        }
                    }
                }
                Err(err) => {
                    log::warn!("[Hub] Post-send attachment upload skipped: {err}");
                }
            }
        });
    }

    #[allow(dead_code)] // Consumed by Step 3 retry-on-missing-attachment path
    pub fn invalidate_uploaded_attachment_hash(&self, hash: &str) {
        self.inner.attachments.invalidate_uploaded_hash(hash);
    }

    async fn emit_status(&self, app: &AppHandle) {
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

            if !cfg.enabled {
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

            if !activity.maintain() {
                self.set_state(&app, HubConnectionState::ToolBoxFallback, Some(false), None)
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
                res = tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(request)) => res,
            };

            let ws_stream = match connect_res {
                Ok(Ok((stream, _))) => stream,
                Ok(Err(error)) => {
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
            self.set_state(
                &app,
                HubConnectionState::ToolBoxFallback,
                Some(false),
                Some(Some("中枢连接已断开，等待重连".to_string())),
            )
            .await;

            if !retry.disconnected(healthy) {
                retry.wait(&mut config_rx, &mut activity_rx).await;
            }
        }
    }

    fn connection_params_changed(old: &HubConfig, new: &HubConfig) -> bool {
        old.enabled != new.enabled
            || old.url.trim() != new.url.trim()
            || old.token.trim() != new.token.trim()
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
                self.reconcile_from_signal(app, client, &hub_epoch, latest_seq, true)
                    .await;
            }
            HubWsFrame::SeqAdvance {
                hub_epoch,
                latest_seq,
            } => {
                self.reconcile_from_signal(app, client, &hub_epoch, latest_seq, false)
                    .await;
            }
            HubWsFrame::Activity { items } => {
                let _ = app.emit("vcp-hub-activity", &items);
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
                    match client.info().await {
                        Ok(info) if info.cds_ready => {
                            self.reconcile_from_signal(
                                app,
                                client,
                                &info.hub_epoch,
                                info.latest_seq,
                                true,
                            )
                            .await;
                        }
                        Ok(_) => {
                            self.set_state(
                                app,
                                HubConnectionState::ToolBoxFallback,
                                Some(false),
                                None,
                            )
                            .await;
                        }
                        Err(err) => {
                            self.set_state(
                                app,
                                HubConnectionState::ToolBoxFallback,
                                Some(false),
                                Some(Some(err.to_string())),
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    async fn reconcile_from_signal(
        &self,
        app: &AppHandle,
        client: &HubClient,
        remote_epoch: &str,
        remote_seq: i64,
        is_hello: bool,
    ) {
        let _guard = self.inner.reconcile_lock.lock().await;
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
                {
                    let mut st = self.inner.status.write().await;
                    st.hub_epoch = Some(remote_epoch.to_string());
                    st.last_applied_seq = local.last_applied_seq;
                    st.cds_ready = true;
                    st.state = HubConnectionState::HubOnline;
                    st.last_error = None;
                }
                self.emit_status(app).await;
                if self.inner.config_tx.borrow().1.auto_cache_history {
                    let _ = self.spawn_bulk_cache(app.clone(), None).await;
                }
            }
            return;
        }

        if is_hello || needs_bootstrap {
            self.set_state(app, HubConnectionState::HubReconciling, Some(true), None)
                .await;
        }

        if needs_bootstrap {
            if let Err(err) = self.run_bootstrap(app, db, client, &url_fp).await {
                log::warn!("[Hub] Bootstrap failed: {err}");
                self.set_state(
                    app,
                    HubConnectionState::ToolBoxFallback,
                    Some(!err.contains("503")),
                    Some(Some(err)),
                )
                .await;
            }
            return;
        }

        // Incremental `/hub/changes`
        match client.changes(local.last_applied_seq).await {
            Ok(changes) => {
                if changes.truncated || changes.hub_epoch != remote_epoch {
                    if let Err(err) = self.run_bootstrap(app, db, client, &url_fp).await {
                        log::warn!("[Hub] Truncated changes -> bootstrap failed: {err}");
                        self.set_state(
                            app,
                            HubConnectionState::ToolBoxFallback,
                            Some(!err.contains("503")),
                            Some(Some(err)),
                        )
                        .await;
                    }
                    return;
                }

                match apply_changes(db, &changes).await {
                    Ok(outcome) => {
                        if outcome.owners_changed {
                            invalidate_sync_entity_caches(app);
                        }
                        // Notify chat_focus about every soft-deleted topic/owner so open deleted views transition cleanly.
                        for key in &outcome.soft_deleted_topics {
                            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
                        }
                        for owner in &outcome.soft_deleted_owners {
                            observe_target_deletion(app, &DeleteScope::Owner(owner.clone())).await;
                        }

                        {
                            let mut st = self.inner.status.write().await;
                            st.hub_epoch = Some(changes.hub_epoch.clone());
                            st.last_applied_seq = outcome.last_applied_seq;
                            st.cds_ready = true;
                            st.state = HubConnectionState::HubOnline;
                            st.last_error = None;
                        }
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

                        if self.inner.config_tx.borrow().1.auto_cache_history {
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
                    }
                    Err(err) => {
                        log::error!("[Hub] Failed to apply /hub/changes: {err}");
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
            Err(err) => {
                log::warn!("[Hub] /hub/changes failed: {err}");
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

    async fn run_bootstrap(
        &self,
        app: &AppHandle,
        db: &DbState,
        client: &HubClient,
        url_fp: &str,
    ) -> Result<(), String> {
        let resp = client.bootstrap().await.map_err(|e| e.to_string())?;
        let outcome = apply_bootstrap(db, url_fp, &resp).await?;
        invalidate_sync_entity_caches(app);

        for key in &outcome.soft_deleted_topics {
            observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;
        }
        for owner in &outcome.soft_deleted_owners {
            observe_target_deletion(app, &DeleteScope::Owner(owner.clone())).await;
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
            self.spawn_avatar_fetcher(app.clone(), client.clone(), outcome.avatars_to_fetch);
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

        if self.inner.config_tx.borrow().1.auto_cache_history {
            let _ = self.spawn_bulk_cache(app.clone(), None).await;
        }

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
    }

    fn spawn_avatar_fetcher(
        &self,
        app: AppHandle,
        client: HubClient,
        targets: Vec<AvatarFetchTarget>,
    ) {
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            let Some(db_state) = app.try_state::<DbState>() else {
                return;
            };
            let db = db_state.inner().clone();
            let updated_any = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::new();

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
                let db_c = db.clone();
                let manager_c = manager.clone();
                let updated_c = updated_any.clone();

                let handle = tokio::spawn(async move {
                    let _permit = match sem.acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => {
                            manager_c.inner.avatar_inflight.lock().await.remove(&dedup_key);
                            return;
                        }
                    };
                    let existing_etag: Option<String> = sqlx::query_scalar(
                        "SELECT avatar_hash FROM avatars
                         WHERE owner_type = ? AND owner_id = ? AND deleted_at IS NULL",
                    )
                    .bind(&target.owner_type)
                    .bind(&target.owner_id)
                    .fetch_optional(&db_c.pool)
                    .await
                    .ok()
                    .flatten();

                    match client_c
                        .avatar(
                            &target.owner_type,
                            &target.owner_id,
                            existing_etag.as_deref(),
                        )
                        .await
                    {
                        Ok(HubAvatarFetch::Fetched {
                            bytes, mime_type, ..
                        }) => {
                            if let Err(err) = apply_avatar_download(
                                &db_c,
                                &target.owner_type,
                                &target.owner_id,
                                &mime_type,
                                &bytes,
                            )
                            .await
                            {
                                log::warn!(
                                    "[Hub] Failed to store avatar {}/{}: {err}",
                                    target.owner_type,
                                    target.owner_id
                                );
                            } else {
                                updated_c.store(true, Ordering::Release);
                            }
                        }
                        Ok(HubAvatarFetch::NotModified | HubAvatarFetch::NotFound) => {}
                        Err(err) => {
                            log::debug!(
                                "[Hub] Avatar fetch skipped for {}/{}: {err}",
                                target.owner_type,
                                target.owner_id
                            );
                        }
                    }
                    manager_c.inner.avatar_inflight.lock().await.remove(&dedup_key);
                });
                handles.push(handle);
            }

            for h in handles {
                let _ = h.await;
            }
            if updated_any.load(Ordering::Acquire) {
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
            if !manager.inner.config_tx.borrow().1.auto_cache_history || !manager.is_online().await {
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
            let res = run_bulk_cache(
                db,
                client,
                attachments_root,
                filter_keys,
                cancel,
                progress_arc,
                move |prog| {
                    let _ = emit_app.emit("vcp-hub-bulk-progress", prog);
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
                            retention_floor_seq: 0,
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
