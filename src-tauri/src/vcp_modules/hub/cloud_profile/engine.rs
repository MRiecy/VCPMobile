use super::registry::{BlobPostAction, LocalBlobUpload, PendingBlobDownload, ProfileBlobRef};
use super::sections::default_sections;
use crate::vcp_modules::agent::agent_service::AgentConfigState;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::ports::HubControlPort;
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::types::HubConnectionState;
use crate::vcp_modules::infra::settings_manager::{
    self, ConfigDomain, ConfigSnapshot, HubConfig, SettingsState,
};
use crate::vcp_modules::infra::utils::now_millis;
use crate::vcp_modules::infra::vcp_http_endpoint::{append_url_segments, validate_http_url};
use crate::vcp_modules::plugin_host::PluginHostState;
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Body as ReqwestBody, Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

const KEY_PROFILE_REVISION: &str = "cloud_profile_revision";
const KEY_PROFILE_BOUND: &str = "cloud_profile_bound";
const KEY_PROFILE_DIRTY: &str = "cloud_profile_dirty";
const DEBOUNCE_DELAY: Duration = Duration::from_secs(2);
const LOGIN_BOOTSTRAP_WAIT: Duration = Duration::from_secs(6);
const MAX_BLOB_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;

static PROFILE_HTTP_CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();

fn http_client() -> Result<Client, String> {
    PROFILE_HTTP_CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(45))
                .tcp_keepalive(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("初始化云配置 HTTP 客户端失败: {e}"))
        })
        .clone()
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoginConflictPolicy {
    UseCloud,
    OverwriteCloud,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum HubAccountLoginOutcome {
    #[serde(rename_all = "camelCase")]
    Applied {
        snapshot: Box<ConfigSnapshot>,
        restored_from_cloud: bool,
        seeded_from_desktop: bool,
        pending_blob_downloads: usize,
    },
    #[serde(rename_all = "camelCase")]
    Conflict { cloud_updated_at: i64 },
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct DesktopSeedDto {
    user_name: String,
    admin_username: String,
    server_url: String,
    api_key: String,
    human_tool_url: String,
    human_tool_token: String,
    file_key: String,
    log_url: String,
    log_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloudProfileEnvelopeDto {
    revision: u64,
    updated_at: i64,
    #[serde(default)]
    sections: BTreeMap<String, Value>,
    #[serde(default)]
    blobs: Vec<ProfileBlobRef>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthLoginResponseDto {
    session_token: String,
    #[serde(default)]
    desktop_seed: DesktopSeedDto,
    profile: Option<CloudProfileEnvelopeDto>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PutSnapshotResponseDto {
    revision: u64,
    #[serde(default)]
    missing_blob_hashes: Vec<String>,
}

#[derive(Clone)]
pub struct CloudProfileEngine {
    inner: Arc<CloudProfileInner>,
}

struct CloudProfileInner {
    app: OnceLock<AppHandle>,
    generation: AtomicU64,
    debounce_seq: AtomicU64,
    push_in_flight: AtomicBool,
    sync_lock: Mutex<()>,
    active_cancel: std::sync::Mutex<CancellationToken>,
}

impl Default for CloudProfileEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudProfileEngine {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CloudProfileInner {
                app: OnceLock::new(),
                generation: AtomicU64::new(1),
                debounce_seq: AtomicU64::new(0),
                push_in_flight: AtomicBool::new(false),
                sync_lock: Mutex::new(()),
                active_cancel: std::sync::Mutex::new(CancellationToken::new()),
            }),
        }
    }

    pub fn bind_app(&self, app: AppHandle) {
        let _ = self.inner.app.set(app);
    }

    pub fn notify_changed_bound(&self) {
        if let Some(app) = self.inner.app.get() {
            self.notify_changed(app);
        }
    }

    fn reset_generation(&self) -> (u64, CancellationToken) {
        let gen = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let next = CancellationToken::new();
        if let Ok(mut guard) = self.inner.active_cancel.lock() {
            guard.cancel();
            *guard = next.clone();
        }
        (gen, next)
    }

    fn current_generation_and_token(&self) -> (u64, CancellationToken) {
        let gen = self.inner.generation.load(Ordering::SeqCst);
        let token = self
            .inner
            .active_cancel
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| CancellationToken::new());
        (gen, token)
    }

    pub fn notify_changed(&self, app: &AppHandle) {
        let seq = self.inner.debounce_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (gen, cancel) = self.current_generation_and_token();
        let engine = self.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = mark_profile_dirty(&app, true).await;
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(DEBOUNCE_DELAY) => {}
            }
            if engine.inner.debounce_seq.load(Ordering::SeqCst) != seq {
                return;
            }
            if engine.inner.generation.load(Ordering::SeqCst) != gen {
                return;
            }
            if let Err(err) = engine
                .push_snapshot_if_bound(&app, false, gen, cancel)
                .await
            {
                log::debug!("[CloudProfile] Debounced push deferred: {err}");
            }
        });
    }

    pub fn notify_hub_online(&self, app: &AppHandle) {
        let (gen, cancel) = self.current_generation_and_token();
        let engine = self.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if !is_profile_dirty(&app).await {
                return;
            }
            if let Err(err) = engine
                .push_snapshot_if_bound(&app, false, gen, cancel)
                .await
            {
                log::debug!("[CloudProfile] Online dirty flush deferred: {err}");
            }
        });
    }

    pub(crate) fn schedule_immediate_push(&self, app: &AppHandle, force_overwrite: bool) {
        let (gen, cancel) = self.current_generation_and_token();
        let engine = self.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(err) = engine
                .push_snapshot_if_bound(&app, force_overwrite, gen, cancel)
                .await
            {
                log::warn!("[CloudProfile] Immediate push failed (will retry online): {err}");
            }
        });
    }

    async fn push_snapshot_if_bound(
        &self,
        app: &AppHandle,
        force_overwrite: bool,
        expected_gen: u64,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let settings =
            settings_manager::read_config(app.clone(), app.state::<SettingsState>()).await?;
        if settings.hub.standalone_mode
            || settings.hub.url.trim().is_empty()
            || settings.hub.token.trim().is_empty()
        {
            return Ok(());
        }
        if self.inner.generation.load(Ordering::SeqCst) != expected_gen || cancel.is_cancelled() {
            return Ok(());
        }
        let _lock = self.inner.sync_lock.lock().await;
        if self.inner.generation.load(Ordering::SeqCst) != expected_gen || cancel.is_cancelled() {
            return Ok(());
        }
        self.inner.push_in_flight.store(true, Ordering::SeqCst);
        let result = self
            .push_snapshot_locked(app, &settings.hub, force_overwrite, expected_gen, cancel)
            .await;
        self.inner.push_in_flight.store(false, Ordering::SeqCst);
        result
    }

    async fn push_snapshot_locked(
        &self,
        app: &AppHandle,
        hub: &HubConfig,
        force_overwrite: bool,
        expected_gen: u64,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let db = app.state::<DbState>();
        let db_path = db.path.clone();
        let app_clone = app.clone();

        let (sections_map, blob_refs, blob_uploads, last_rev) =
            tokio::task::spawn_blocking(move || -> Result<_, String> {
                let conn = open_rusqlite_readonly_or_rw(&db_path)?;
                let last_rev = read_kv_u64(&conn, KEY_PROFILE_REVISION).unwrap_or(0);
                let mut sections_map = BTreeMap::new();
                let mut blob_refs = Vec::new();
                let mut blob_uploads = HashMap::<String, LocalBlobUpload>::new();

                for section in default_sections() {
                    let captured = section.capture(&conn, Some(&app_clone))?;
                    sections_map.insert(section.key().to_string(), captured.payload);
                    for upload in captured.blobs {
                        let hash = upload.blob.sha256.clone();
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            blob_uploads.entry(hash)
                        {
                            blob_refs.push(upload.blob.clone());
                            entry.insert(upload);
                        }
                    }
                }
                Ok((sections_map, blob_refs, blob_uploads, last_rev))
            })
            .await
            .map_err(|e| format!("采集云配置快照任务失败: {e}"))??;

        if self.inner.generation.load(Ordering::SeqCst) != expected_gen || cancel.is_cancelled() {
            return Ok(());
        }

        let next_rev = last_rev.saturating_add(1).max(1);
        let endpoint = build_endpoint_url(&hub.url, &["hub", "profile", "snapshot"])?;
        let client = http_client()?;
        let body = json!({
            "revision": next_rev,
            "forceOverwrite": force_overwrite,
            "updatedAt": now_millis(),
            "sections": sections_map,
            "blobs": blob_refs,
        });

        let resp = client
            .put(endpoint)
            .header(AUTHORIZATION, format!("Bearer {}", hub.token.trim()))
            .header(CONTENT_TYPE, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("上传云配置快照失败: {e}"))?;

        let status = resp.status();
        if status == StatusCode::CONFLICT && !force_overwrite {
            // Re-sync local revision from server metadata? Keep dirty so explicit reconciliation can handle it.
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("云配置版本冲突 (409): {text}"));
        }
        if !status.is_success() {
            let msg = parse_hub_error_message(resp).await;
            return Err(format!("上传云配置快照失败 ({}): {msg}", status.as_u16()));
        }

        let parsed: PutSnapshotResponseDto = resp
            .json()
            .await
            .map_err(|e| format!("解析云配置上传回执失败: {e}"))?;

        persist_profile_kv(
            app,
            &[
                (KEY_PROFILE_REVISION, parsed.revision.to_string()),
                (KEY_PROFILE_DIRTY, "0".to_string()),
            ],
        )
        .await?;

        // Non-blocking attachment-grade background upload for missing blobs only.
        if !parsed.missing_blob_hashes.is_empty() {
            let missing_uploads: Vec<LocalBlobUpload> = parsed
                .missing_blob_hashes
                .into_iter()
                .filter_map(|h| blob_uploads.get(&h).cloned())
                .collect();
            if !missing_uploads.is_empty() {
                spawn_blob_upload_worker(
                    hub.url.clone(),
                    hub.token.clone(),
                    missing_uploads,
                    cancel,
                );
            }
        }

        Ok(())
    }
}

fn build_endpoint_url(base_url: &str, segments: &[&str]) -> Result<url::Url, String> {
    let mut parsed = validate_http_url(base_url.trim()).map_err(|e| e.to_string())?;
    if parsed.query().is_some() {
        return Err("VChat 地址不能包含查询参数".to_string());
    }
    append_url_segments(&mut parsed, segments).map_err(|e| e.to_string())?;
    Ok(parsed)
}

async fn parse_hub_error_message(resp: reqwest::Response) -> String {
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap_or_default();
    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            if !msg.trim().is_empty() {
                return msg.to_string();
            }
        }
    }
    format!("HTTP {}", status.as_u16())
}

fn open_rusqlite_readonly_or_rw(path: &std::path::Path) -> Result<rusqlite::Connection, String> {
    let conn = rusqlite::Connection::open(path).map_err(|e| format!("打开数据库失败: {e}"))?;
    let _ = conn.busy_timeout(Duration::from_secs(30));
    let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");
    Ok(conn)
}

fn read_kv_string(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .ok()
}

fn read_kv_u64(conn: &rusqlite::Connection, key: &str) -> Option<u64> {
    read_kv_string(conn, key).and_then(|s| s.parse::<u64>().ok())
}

fn write_kv_in_tx(tx: &rusqlite::Transaction<'_>, key: &str, value: &str) -> Result<(), String> {
    tx.execute(
        "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        rusqlite::params![key, value, now_millis()],
    )
    .map_err(|e| format!("写入状态键 {key} 失败: {e}"))?;
    Ok(())
}

async fn persist_profile_kv(app: &AppHandle, pairs: &[(&str, String)]) -> Result<(), String> {
    let db = app.state::<DbState>();
    let mut tx = db.write_transaction("cloud_profile.kv").await?;
    let now = now_millis();
    for (key, value) in pairs {
        sqlx::query(
            "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(*key)
        .bind(value)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

async fn mark_profile_dirty(app: &AppHandle, dirty: bool) -> Result<(), String> {
    persist_profile_kv(
        app,
        &[(KEY_PROFILE_DIRTY, if dirty { "1" } else { "0" }.into())],
    )
    .await
}

async fn is_profile_dirty(app: &AppHandle) -> bool {
    let db = app.state::<DbState>();
    sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?")
        .bind(KEY_PROFILE_DIRTY)
        .fetch_optional(&db.pool)
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v == "1")
}

fn detect_local_customizations_sync(
    conn: &rusqlite::Connection,
    app: &AppHandle,
) -> Result<bool, String> {
    // Already previously bound to VChat -> treat as known session, not fresh standalone edits.
    if read_kv_string(conn, KEY_PROFILE_BOUND).as_deref() == Some("1") {
        return Ok(false);
    }

    // Any non-Hub config domain saved beyond initial default revision (> 1).
    let customized_domains: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM config_domains WHERE domain != 'hub' AND revision > 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if customized_domains > 0 {
        return Ok(true);
    }

    for table in [
        "agent_local_preferences",
        "tarven_rules",
        "tarven_official_overrides",
        "tarven_owner_rule_states",
        "model_favorites",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or(0);
        if count > 0 {
            return Ok(true);
        }
    }

    // Check voice clone library samples.
    if let Ok(data_dir) = app.path().app_data_dir() {
        let reg_path = data_dir.join("voice_library").join("registry.json");
        if let Ok(bytes) = std::fs::read(reg_path) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if val
                    .get("samples")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty())
                {
                    return Ok(true);
                }
            }
        }
    }

    Ok(false)
}

fn spawn_blob_upload_worker(
    base_url: String,
    token: String,
    uploads: Vec<LocalBlobUpload>,
    cancel: CancellationToken,
) {
    tauri::async_runtime::spawn(async move {
        let Ok(client) = http_client() else {
            return;
        };
        for item in uploads {
            if cancel.is_cancelled() {
                return;
            }
            let Ok(url) =
                build_endpoint_url(&base_url, &["hub", "profile", "blobs", &item.blob.sha256])
            else {
                continue;
            };
            let Ok(file) = tokio::fs::File::open(&item.path).await else {
                continue;
            };
            let stream = ReaderStream::new(file);
            let res = tokio::select! {
                _ = cancel.cancelled() => return,
                r = client
                    .put(url)
                    .header(AUTHORIZATION, format!("Bearer {}", token.trim()))
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .body(ReqwestBody::wrap_stream(stream))
                    .send() => r,
            };
            match res {
                Ok(resp) if resp.status().is_success() => {
                    log::debug!("[CloudProfileBlob] Uploaded {}", item.blob.sha256);
                }
                Ok(resp) => {
                    log::warn!(
                        "[CloudProfileBlob] Upload {} returned HTTP {}",
                        item.blob.sha256,
                        resp.status().as_u16()
                    );
                }
                Err(err) => {
                    log::warn!(
                        "[CloudProfileBlob] Upload {} failed: {err}",
                        item.blob.sha256
                    );
                }
            }
        }
    });
}

fn spawn_blob_download_worker(
    app: AppHandle,
    base_url: String,
    token: String,
    downloads: Vec<PendingBlobDownload>,
    cancel: CancellationToken,
) {
    tauri::async_runtime::spawn(async move {
        let Ok(client) = http_client() else {
            return;
        };
        let mut need_plugin_reload = false;
        for item in downloads {
            if cancel.is_cancelled() {
                return;
            }
            let Ok(url) = build_endpoint_url(&base_url, &["hub", "profile", "blobs", &item.sha256])
            else {
                continue;
            };
            let resp = tokio::select! {
                _ = cancel.cancelled() => return,
                r = client
                    .get(url)
                    .header(AUTHORIZATION, format!("Bearer {}", token.trim()))
                    .send() => match r {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            log::warn!(
                                "[CloudProfileBlob] Download {} HTTP {}",
                                item.sha256,
                                r.status().as_u16()
                            );
                            continue;
                        }
                        Err(e) => {
                            log::warn!("[CloudProfileBlob] Download {} failed: {e}", item.sha256);
                            continue;
                        }
                    }
            };

            if let Some(parent) = item.target_path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            let tmp_path = item
                .target_path
                .with_extension(format!("vcpdl-{}.tmp", now_millis()));
            let Ok(mut file) = tokio::fs::File::create(&tmp_path).await else {
                continue;
            };

            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut stream = resp.bytes_stream();
            let mut failed = false;
            while let Some(chunk_res) = stream.next().await {
                if cancel.is_cancelled() {
                    failed = true;
                    break;
                }
                match chunk_res {
                    Ok(chunk) => {
                        total = total.saturating_add(chunk.len() as u64);
                        if total > MAX_BLOB_DOWNLOAD_BYTES {
                            failed = true;
                            break;
                        }
                        hasher.update(&chunk);
                        if file.write_all(&chunk).await.is_err() {
                            failed = true;
                            break;
                        }
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if !failed && file.sync_all().await.is_err() {
                failed = true;
            }
            drop(file);

            let actual = hex::encode(hasher.finalize());
            if failed || actual != item.sha256 {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                log::warn!(
                    "[CloudProfileBlob] Verification failed for {} (actual={actual})",
                    item.sha256
                );
                continue;
            }
            if tokio::fs::rename(&tmp_path, &item.target_path)
                .await
                .is_err()
            {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                continue;
            }
            if item.post_action == BlobPostAction::ReloadPlugins {
                need_plugin_reload = true;
            }
        }

        if need_plugin_reload && !cancel.is_cancelled() {
            if let Some(plugin_host) = app.try_state::<PluginHostState>() {
                let _ = plugin_host.reload_from_disk(&app).await;
            }
        }
    });
}

async fn wait_for_initial_hub_online(app: &AppHandle, max_wait: Duration) {
    let deadline = tokio::time::Instant::now() + max_wait;
    while tokio::time::Instant::now() < deadline {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return;
        };
        let snap = runtime.status_snapshot();
        if snap.state == HubConnectionState::HubOnline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

#[tauri::command]
pub async fn hub_account_login(
    app: AppHandle,
    url: String,
    username: String,
    password: String,
    conflict_policy: Option<LoginConflictPolicy>,
) -> Result<HubAccountLoginOutcome, String> {
    let trimmed_url = url.trim().trim_end_matches('/').to_string();
    let trimmed_user = username.trim().to_string();
    if trimmed_url.is_empty() {
        return Err("请填写 VChat 地址".to_string());
    }
    if trimmed_user.is_empty() || password.is_empty() {
        return Err("请填写管理员账号和密码".to_string());
    }

    let login_endpoint = build_endpoint_url(&trimmed_url, &["hub", "auth", "login"])?;
    let client = http_client()?;
    let resp = client
        .post(login_endpoint)
        .header(CONTENT_TYPE, "application/json")
        .json(&json!({
            "username": trimmed_user,
            "password": password,
        }))
        .send()
        .await
        .map_err(|e| format!("无法连接到 VChat 中枢：{e}"))?;

    if !resp.status().is_success() {
        let msg = parse_hub_error_message(resp).await;
        return Err(msg);
    }

    let auth: AuthLoginResponseDto = resp
        .json()
        .await
        .map_err(|e| format!("解析 VChat 登录响应失败：{e}"))?;

    if auth.session_token.trim().is_empty() {
        return Err("VChat 未返回有效的会话令牌".to_string());
    }

    let db = app.state::<DbState>();
    let db_path = db.path.clone();
    let app_check = app.clone();
    let has_local_custom = tokio::task::spawn_blocking(move || {
        let conn = open_rusqlite_readonly_or_rw(&db_path)?;
        detect_local_customizations_sync(&conn, &app_check)
    })
    .await
    .map_err(|e| format!("检查本机配置状态失败：{e}"))??;

    // Standalone device with local edits logging into an existing cloud profile:
    // prompt user once to pick UseCloud vs OverwriteCloud before mutating anything.
    if let Some(ref cloud) = auth.profile {
        if conflict_policy.is_none() && has_local_custom {
            return Ok(HubAccountLoginOutcome::Conflict {
                cloud_updated_at: cloud.updated_at,
            });
        }
    }

    let engine = app.state::<CloudProfileEngine>();
    let (_gen, cancel) = engine.reset_generation();

    let use_cloud = auth.profile.is_some()
        && !matches!(conflict_policy, Some(LoginConflictPolicy::OverwriteCloud));

    if use_cloud {
        let cloud = auth
            .profile
            .as_ref()
            .ok_or_else(|| "云端配置快照缺失".to_string())?;
        let sections_data = cloud.sections.clone();
        let cloud_rev = cloud.revision;
        let lease = db
            .write_coordinator()
            .acquire_lease("cloud_profile.restore")
            .await;
        let db_path = db.path.clone();
        let app_restore = app.clone();

        let (pending_downloads, need_plugin_reload, invalidate_agents) =
            tokio::task::spawn_blocking(move || -> Result<_, String> {
                let mut conn = open_rusqlite_readonly_or_rw(&db_path)?;
                let tx = conn
                    .transaction()
                    .map_err(|e| format!("开启云主档恢复事务失败: {e}"))?;
                let mut all_downloads = Vec::new();
                let mut reload_plugins = false;
                let mut invalidate_agents = false;

                for section in default_sections() {
                    if let Some(payload) = sections_data.get(section.key()) {
                        let res = section.restore(&tx, Some(&app_restore), payload)?;
                        all_downloads.extend(res.pending_downloads);
                        reload_plugins |= res.reload_plugins;
                        invalidate_agents |= res.invalidate_agents_cache;
                    }
                }

                write_kv_in_tx(&tx, KEY_PROFILE_REVISION, &cloud_rev.to_string())?;
                write_kv_in_tx(&tx, KEY_PROFILE_BOUND, "1")?;
                write_kv_in_tx(&tx, KEY_PROFILE_DIRTY, "0")?;
                tx.commit()
                    .map_err(|e| format!("提交云主档恢复事务失败: {e}"))?;
                Ok((all_downloads, reload_plugins, invalidate_agents))
            })
            .await
            .map_err(|e| format!("执行云主档恢复任务失败: {e}"))??;
        drop(lease);

        let restored_from_cloud = true;
        let seeded_from_desktop = false;

        // Refresh SettingsState from DB first so restored domains load cleanly, then enforce active Hub & credentials.
        let reloaded = settings_manager::reload_config_from_db(&app, false).await?;
        let mut overrides = BTreeMap::new();
        let mut server = reloaded.data.server.clone();
        server.admin_username = trimmed_user.clone();
        server.admin_password = password.clone();
        overrides.insert(
            ConfigDomain::Server,
            serde_json::to_value(server).map_err(|e| e.to_string())?,
        );
        if !auth.desktop_seed.user_name.trim().is_empty()
            && reloaded.data.identity.user_name.trim() == "用户"
        {
            let mut ident = reloaded.data.identity.clone();
            ident.user_name = auth.desktop_seed.user_name.trim().to_string();
            overrides.insert(
                ConfigDomain::Identity,
                serde_json::to_value(ident).map_err(|e| e.to_string())?,
            );
        }
        overrides.insert(
            ConfigDomain::Hub,
            json!({
                "standaloneMode": false,
                "onboardingSettled": true,
                "url": trimmed_url,
                "token": auth.session_token,
            }),
        );
        let snapshot = settings_manager::replace_config_domains(&app, overrides, false).await?;

        if invalidate_agents {
            if let Some(agents) = app.try_state::<AgentConfigState>() {
                agents.invalidate_cache();
            }
        }
        if need_plugin_reload {
            if let Some(plugins) = app.try_state::<PluginHostState>() {
                let _ = plugins.reload_from_disk(&app).await;
            }
        }

        let pending_count = pending_downloads.len();
        if !pending_downloads.is_empty() {
            spawn_blob_download_worker(
                app.clone(),
                trimmed_url.clone(),
                auth.session_token.clone(),
                pending_downloads,
                cancel,
            );
        }

        // Apply Hub runtime config immediately and await initial directory bootstrap (bounded).
        HubControlPort::apply_config(&app, snapshot.data.hub.clone()).await;
        wait_for_initial_hub_online(&app, LOGIN_BOOTSTRAP_WAIT).await;

        return Ok(HubAccountLoginOutcome::Applied {
            snapshot: Box::new(snapshot),
            restored_from_cloud,
            seeded_from_desktop,
            pending_blob_downloads: pending_count,
        });
    }

    // Branch B: Desktop has no saved mobile profile yet (first bind) OR user chose OverwriteCloud.
    let mut seeded_from_desktop = false;
    let current = settings_manager::read_config(app.clone(), app.state::<SettingsState>()).await?;
    let mut overrides = BTreeMap::new();
    let mut server = current.server.clone();
    let mut log_cfg = current.log.clone();
    let mut ident = current.identity.clone();

    if auth.profile.is_none() && !has_local_custom {
        seeded_from_desktop = true;
        if !auth.desktop_seed.server_url.trim().is_empty() {
            server.url = auth.desktop_seed.server_url.trim().to_string();
        }
        if !auth.desktop_seed.api_key.trim().is_empty() {
            server.api_key = auth.desktop_seed.api_key.trim().to_string();
        }
        if !auth.desktop_seed.human_tool_url.trim().is_empty() {
            server.human_tool_url = auth.desktop_seed.human_tool_url.trim().to_string();
        }
        if !auth.desktop_seed.human_tool_token.trim().is_empty() {
            server.human_tool_token = auth.desktop_seed.human_tool_token.trim().to_string();
        }
        if !auth.desktop_seed.file_key.trim().is_empty() {
            server.file_key = auth.desktop_seed.file_key.trim().to_string();
        }
        if !auth.desktop_seed.log_url.trim().is_empty() {
            log_cfg.url = auth.desktop_seed.log_url.trim().to_string();
        }
        if !auth.desktop_seed.log_key.trim().is_empty() {
            log_cfg.key = auth.desktop_seed.log_key.trim().to_string();
        }
        if !auth.desktop_seed.user_name.trim().is_empty() {
            ident.user_name = auth.desktop_seed.user_name.trim().to_string();
        }
    } else if (ident.user_name.trim().is_empty() || ident.user_name.trim() == "用户")
        && !auth.desktop_seed.user_name.trim().is_empty()
    {
        ident.user_name = auth.desktop_seed.user_name.trim().to_string();
    }

    server.admin_username = trimmed_user.clone();
    server.admin_password = password.clone();

    overrides.insert(
        ConfigDomain::Identity,
        serde_json::to_value(ident).map_err(|e| e.to_string())?,
    );
    overrides.insert(
        ConfigDomain::Server,
        serde_json::to_value(server).map_err(|e| e.to_string())?,
    );
    overrides.insert(
        ConfigDomain::Log,
        serde_json::to_value(log_cfg).map_err(|e| e.to_string())?,
    );
    overrides.insert(
        ConfigDomain::Hub,
        json!({
            "standaloneMode": false,
            "onboardingSettled": true,
            "url": trimmed_url,
            "token": auth.session_token,
        }),
    );

    let snapshot = settings_manager::replace_config_domains(&app, overrides, false).await?;
    let cloud_rev = auth.profile.as_ref().map(|p| p.revision).unwrap_or(0);
    persist_profile_kv(
        &app,
        &[
            (KEY_PROFILE_REVISION, cloud_rev.to_string()),
            (KEY_PROFILE_BOUND, "1".to_string()),
            (KEY_PROFILE_DIRTY, "1".to_string()),
        ],
    )
    .await?;

    let force_overwrite = matches!(conflict_policy, Some(LoginConflictPolicy::OverwriteCloud));
    engine.schedule_immediate_push(&app, force_overwrite);

    HubControlPort::apply_config(&app, snapshot.data.hub.clone()).await;
    wait_for_initial_hub_online(&app, LOGIN_BOOTSTRAP_WAIT).await;

    Ok(HubAccountLoginOutcome::Applied {
        snapshot: Box::new(snapshot),
        restored_from_cloud: false,
        seeded_from_desktop,
        pending_blob_downloads: 0,
    })
}

#[tauri::command]
pub async fn hub_switch_to_standalone(app: AppHandle) -> Result<ConfigSnapshot, String> {
    let engine = app.state::<CloudProfileEngine>();
    engine.reset_generation();

    let current = settings_manager::read_config(app.clone(), app.state::<SettingsState>()).await?;
    let mut overrides = BTreeMap::new();
    overrides.insert(
        ConfigDomain::Hub,
        json!({
            "standaloneMode": true,
            "onboardingSettled": true,
            "url": current.hub.url,
            "token": "",
        }),
    );

    let snapshot = settings_manager::replace_config_domains(&app, overrides, false).await?;
    let _ = persist_profile_kv(
        &app,
        &[
            (KEY_PROFILE_BOUND, "0".to_string()),
            (KEY_PROFILE_DIRTY, "0".to_string()),
        ],
    )
    .await;

    HubControlPort::apply_config(&app, snapshot.data.hub.clone()).await;
    Ok(snapshot)
}

#[tauri::command]
pub async fn hub_skip_login_onboarding(app: AppHandle) -> Result<ConfigSnapshot, String> {
    let current = settings_manager::read_config(app.clone(), app.state::<SettingsState>()).await?;
    let mut overrides = BTreeMap::new();
    overrides.insert(
        ConfigDomain::Hub,
        json!({
            "standaloneMode": true,
            "onboardingSettled": true,
            "url": current.hub.url,
            "token": "",
        }),
    );
    let snapshot = settings_manager::replace_config_domains(&app, overrides, false).await?;
    Ok(snapshot)
}
