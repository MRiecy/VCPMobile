//! VChat Hub Step 2 attachment transfer coordinator:
//! - Desktop -> Mobile: on-demand streamed download with SHA-256 verification,
//!   Single-Flight deduplication, and local CAS upgrade (`desktop_only` -> `ready`).
//! - Mobile -> Desktop: post-send streamed upload primitive (never called during
//!   staging to uphold D6 zero-orphan guarantee; consumed directly by Step 3
//!   online `submit` and Unified Outbox).

use super::client::{chatcore_extension, sanitize_upload_filename, HubClient};
use super::types::{
    HubAttachmentDownloadProgress, HubAttachmentDownloadResult, HubAttachmentUploadResponse,
    HubAttachmentUploadStatusEvent, HubAttachmentUploadTarget, HubUploadedAttachmentDto,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::utils::is_valid_cas_hash;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncReadExt;
use tokio::sync::{watch, Semaphore};

const DOWNLOAD_PROGRESS_THROTTLE: Duration = Duration::from_millis(120);
const UPLOAD_CONCURRENCY: usize = 2;
const UPLOADED_CACHE_MAX_ENTRIES: usize = 2048;

type InflightMap<T> = Arc<StdMutex<HashMap<String, watch::Receiver<Option<Result<T, String>>>>>>;

struct SingleFlightGuard<T> {
    map: InflightMap<T>,
    key: String,
}

impl<T> Drop for SingleFlightGuard<T> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.key);
        }
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

enum SingleFlightSlot<T> {
    Leader(watch::Sender<Option<Result<T, String>>>, SingleFlightGuard<T>),
    Follower(watch::Receiver<Option<Result<T, String>>>),
}

fn acquire_single_flight<T: Clone>(map: &InflightMap<T>, key: &str) -> SingleFlightSlot<T> {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rx) = guard.get(key) {
        return SingleFlightSlot::Follower(rx.clone());
    }
    let (tx, rx) = watch::channel(None);
    guard.insert(key.to_string(), rx);
    SingleFlightSlot::Leader(
        tx,
        SingleFlightGuard {
            map: map.clone(),
            key: key.to_string(),
        },
    )
}

async fn wait_single_flight<T: Clone>(
    mut rx: watch::Receiver<Option<Result<T, String>>>,
    cancelled_msg: &str,
) -> Result<T, String> {
    loop {
        if let Some(result) = rx.borrow().clone() {
            return result;
        }
        if rx.changed().await.is_err() {
            return rx
                .borrow()
                .clone()
                .unwrap_or_else(|| Err(cancelled_msg.to_string()));
        }
    }
}

#[derive(Debug, Clone)]
struct CachedUploadReceipt {
    internal_file_name: String,
    mime_type: String,
    size: u64,
    created_at: u64,
    text_extraction: String,
}

pub struct HubAttachmentCoordinator {
    download_inflight: InflightMap<HubAttachmentDownloadResult>,
    upload_inflight: InflightMap<HubAttachmentUploadResponse>,
    uploaded_cache: StdMutex<HashMap<(String, String, String), CachedUploadReceipt>>,
    upload_semaphore: Arc<Semaphore>,
}

impl Default for HubAttachmentCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl HubAttachmentCoordinator {
    pub fn new() -> Self {
        Self {
            download_inflight: Arc::new(StdMutex::new(HashMap::new())),
            upload_inflight: Arc::new(StdMutex::new(HashMap::new())),
            uploaded_cache: StdMutex::new(HashMap::new()),
            upload_semaphore: Arc::new(Semaphore::new(UPLOAD_CONCURRENCY)),
        }
    }

    pub fn clear_uploaded_cache(&self) {
        self.uploaded_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn invalidate_uploaded_hash(&self, hash: &str) {
        let normalized = hash.trim().to_ascii_lowercase();
        self.uploaded_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(_, h, _), _| h != &normalized);
    }

    fn get_cached_upload(
        &self,
        epoch: &str,
        hash: &str,
        ext: &str,
    ) -> Option<CachedUploadReceipt> {
        if epoch.is_empty() {
            return None;
        }
        self.uploaded_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(epoch.to_string(), hash.to_string(), ext.to_string()))
            .cloned()
    }

    fn mark_cached_uploaded(
        &self,
        epoch: &str,
        hash: &str,
        ext: &str,
        uploaded: &HubAttachmentUploadResponse,
    ) {
        if epoch.is_empty() {
            return;
        }
        let mut cache = self.uploaded_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= UPLOADED_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(
            (epoch.to_string(), hash.to_string(), ext.to_string()),
            CachedUploadReceipt {
                internal_file_name: uploaded.attachment.internal_file_name.clone(),
                mime_type: uploaded.attachment.mime_type.clone(),
                size: uploaded.attachment.size,
                created_at: uploaded.attachment.created_at,
                text_extraction: uploaded.text_extraction.clone(),
            },
        );
    }

    /// Download a `desktop_only` attachment on demand from VChat Hub, verify SHA-256,
    /// atomically ingest into Mobile CAS, promote all live `desktop_only` message
    /// relations to `ready`, bump affected `messages.updated_at` by +1 (preserving warm
    /// `render_cache`), and emit progress/ready events.
    pub async fn download_and_upgrade<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        client: Option<HubClient>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
    ) -> Result<HubAttachmentDownloadResult, String> {
        let roots = file_manager::AttachmentCasRoots::from_app(app)?;
        self.download_and_upgrade_with_roots(
            app,
            db,
            &roots,
            client,
            hash,
            original_name,
            mime_hint,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_and_upgrade_with_roots<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        roots: &file_manager::AttachmentCasRoots,
        client: Option<HubClient>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
    ) -> Result<HubAttachmentDownloadResult, String> {
        let normalized_hash = hash.trim().to_ascii_lowercase();
        if !is_valid_cas_hash(&normalized_hash) {
            return Err("附件缺少有效的 64 位 SHA-256 哈希，无法下载".to_string());
        }

        let (tx, _guard) = match acquire_single_flight(&self.download_inflight, &normalized_hash) {
            SingleFlightSlot::Follower(rx) => {
                return wait_single_flight(rx, "附件下载已取消").await;
            }
            SingleFlightSlot::Leader(tx, guard) => (tx, guard),
        };

        let result = self
            .download_and_upgrade_inner(
                app,
                db,
                roots,
                client,
                &normalized_hash,
                original_name,
                mime_hint,
            )
            .await;

        let _ = tx.send(Some(result.clone()));
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_and_upgrade_inner<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        roots: &file_manager::AttachmentCasRoots,
        client: Option<HubClient>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
    ) -> Result<HubAttachmentDownloadResult, String> {
        // 1. Local CAS fast-path: zero network round-trip if bytes already exist locally.
        if let Some(existing) = file_manager::try_promote_existing_cas_attachment_at(
            app,
            db,
            roots,
            hash,
            original_name,
        )
        .await?
        {
            bump_messages_updated_at_for_attachment(db, hash).await?;
            let ready = attachment_data_to_download_result(existing);
            let _ = app.emit("vcp-hub-attachment-ready", &ready);
            return Ok(ready);
        }

        // 2. Network path requires an online Hub client.
        let client = client.ok_or_else(|| "VChat 中枢当前未在线，无法下载桌面附件".to_string())?;

        let uploads_dir = &roots.uploads_dir;
        tokio::fs::create_dir_all(uploads_dir)
            .await
            .map_err(|e| format!("无法创建下载暂存目录: {e}"))?;
        let temp_path =
            uploads_dir.join(format!("hub-dl-{hash}-{}.tmp", uuid::Uuid::new_v4()));
        let mut temp_guard = TempFileGuard::new(temp_path.clone());

        let _ = app.emit(
            "vcp-hub-attachment-download-progress",
            HubAttachmentDownloadProgress {
                hash: hash.to_string(),
                phase: "downloading".to_string(),
                downloaded_bytes: 0,
                total_bytes: None,
                progress: Some(0),
            },
        );

        let mut last_emit = Instant::now()
            .checked_sub(DOWNLOAD_PROGRESS_THROTTLE)
            .unwrap_or_else(Instant::now);
        let downloaded = client
            .download_attachment_to_path(hash, &temp_path, |seen, total| {
                let now = Instant::now();
                let is_complete = total.is_some_and(|t| t > 0 && seen >= t);
                if !is_complete && now.duration_since(last_emit) < DOWNLOAD_PROGRESS_THROTTLE {
                    return;
                }
                last_emit = now;
                let progress = total
                    .and_then(|t| seen.saturating_mul(100).checked_div(t))
                    .map(|pct| pct.min(99) as u8);
                let _ = app.emit(
                    "vcp-hub-attachment-download-progress",
                    HubAttachmentDownloadProgress {
                        hash: hash.to_string(),
                        phase: "downloading".to_string(),
                        downloaded_bytes: seen,
                        total_bytes: total,
                        progress,
                    },
                );
            })
            .await
            .map_err(|e| e.to_string())?;

        let _ = app.emit(
            "vcp-hub-attachment-download-progress",
            HubAttachmentDownloadProgress {
                hash: hash.to_string(),
                phase: "processing".to_string(),
                downloaded_bytes: downloaded.size,
                total_bytes: Some(downloaded.size),
                progress: Some(100),
            },
        );

        // Validate MIME hint strictly before preferring it over ChatCore's Content-Type;
        // invalid non-MIME hints (e.g. legacy "image"/"document") fall back cleanly, and
        // ingest_verified_attachment_file_at further enforces physical magic for raster images/PDF.
        let normalized_hint = mime_hint
            .and_then(|raw| file_manager::normalize_attachment_mime(raw).ok())
            .filter(|m| m != "application/octet-stream");
        let normalized_server = downloaded
            .content_type
            .as_deref()
            .and_then(|raw| file_manager::normalize_attachment_mime(raw).ok())
            .filter(|m| m != "application/octet-stream");
        let effective_mime = normalized_hint.or(normalized_server);

        let data = file_manager::ingest_verified_attachment_file_at(
            app,
            db,
            roots,
            &temp_path,
            &downloaded.sha256,
            original_name,
            effective_mime.as_deref(),
            downloaded.size,
        )
        .await?;
        // File was either moved to CAS or removed by ingest; disarm guard after checking cleanup.
        let _ = tokio::fs::remove_file(&temp_path).await;
        temp_guard.disarm();

        // Bump `messages.updated_at` by +1 ms for affected live messages so `chat_window::changed_rows`
        // detects the `desktop_only -> ready` transition without invalidating warm `render_cache`
        // or perturbing topic ordering.
        bump_messages_updated_at_for_attachment(db, hash).await?;

        let ready = attachment_data_to_download_result(data);
        let _ = app.emit("vcp-hub-attachment-ready", &ready);
        Ok(ready)
    }

    /// Stream a committed local CAS attachment up to Desktop ChatCore via `POST /hub/attachments`.
    /// Must ONLY be called after a message is genuinely sent (never during staging).
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_cas_attachment<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        client: Option<HubClient>,
        hub_epoch: Option<&str>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
        force: bool,
    ) -> Result<HubAttachmentUploadResponse, String> {
        let attachments_dir = file_manager::get_attachments_root_dir(app)?;
        self.upload_cas_attachment_at(
            app,
            db,
            attachments_dir,
            client,
            hub_epoch,
            hash,
            original_name,
            mime_hint,
            force,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn upload_cas_attachment_at<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        attachments_dir: PathBuf,
        client: Option<HubClient>,
        hub_epoch: Option<&str>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
        force: bool,
    ) -> Result<HubAttachmentUploadResponse, String> {
        let normalized_hash = hash.trim().to_ascii_lowercase();
        if !is_valid_cas_hash(&normalized_hash) {
            return Err("待上传附件缺少有效的 64 位 SHA-256 哈希".to_string());
        }

        let cas =
            file_manager::resolve_attachment_cas_file_at(attachments_dir, &db.pool, &normalized_hash)
                .await
                .map_err(|e| format!("无法解析本地 CAS 附件: {e}"))?;

        let client = client.ok_or_else(|| "VChat 中枢当前未在线，无法上传附件".to_string())?;
        let display_name = if original_name.trim().is_empty() {
            cas.path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&cas.sha256)
                .to_string()
        } else {
            original_name.to_string()
        };

        // Sniff actual magic bytes so extension-renamed gallery images/PDFs never fail
        // ChatCore's `415 TYPE_MISMATCH` check.
        let base_mime = mime_hint
            .and_then(|raw| file_manager::normalize_attachment_mime(raw).ok())
            .filter(|m| m != "application/octet-stream")
            .unwrap_or_else(|| cas.mime_type.clone());
        let effective_mime = sniff_upload_mime(&cas.path, &base_mime).await;
        let safe_name = sanitize_upload_filename(&display_name, &normalized_hash, &effective_mime);
        let desktop_ext = chatcore_extension(&safe_name).to_string();

        let epoch = hub_epoch.unwrap_or_default();
        if !force {
            if let Some(cached) = self.get_cached_upload(epoch, &normalized_hash, &desktop_ext) {
                return Ok(HubAttachmentUploadResponse {
                    ok: true,
                    existing: true,
                    text_extraction: cached.text_extraction,
                    attachment: HubUploadedAttachmentDto {
                        hash: normalized_hash,
                        internal_file_name: cached.internal_file_name,
                        name: safe_name,
                        mime_type: cached.mime_type,
                        size: cached.size,
                        created_at: cached.created_at,
                    },
                });
            }
        }

        let inflight_key = format!("{normalized_hash}{desktop_ext}");
        let (tx, _guard) = match acquire_single_flight(&self.upload_inflight, &inflight_key) {
            SingleFlightSlot::Follower(rx) => {
                return wait_single_flight(rx, "附件上传已取消").await;
            }
            SingleFlightSlot::Leader(tx, guard) => (tx, guard),
        };

        let result = self
            .upload_cas_attachment_inner(
                app,
                client,
                epoch,
                &cas,
                &safe_name,
                &desktop_ext,
                &effective_mime,
            )
            .await;

        let _ = tx.send(Some(result.clone()));
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_cas_attachment_inner<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        client: HubClient,
        hub_epoch: &str,
        cas: &file_manager::AttachmentCasFile,
        display_name: &str,
        desktop_ext: &str,
        effective_mime: &str,
    ) -> Result<HubAttachmentUploadResponse, String> {
        let _ = app.emit(
            "vcp-hub-attachment-upload-status",
            HubAttachmentUploadStatusEvent {
                hash: cas.sha256.clone(),
                status: "uploading".to_string(),
                existing: None,
                error: None,
            },
        );

        match client
            .upload_attachment(&cas.path, &cas.sha256, display_name, effective_mime)
            .await
        {
            Ok(uploaded) => {
                self.mark_cached_uploaded(hub_epoch, &cas.sha256, desktop_ext, &uploaded);
                let _ = app.emit(
                    "vcp-hub-attachment-upload-status",
                    HubAttachmentUploadStatusEvent {
                        hash: cas.sha256.clone(),
                        status: "uploaded".to_string(),
                        existing: Some(uploaded.existing),
                        error: None,
                    },
                );
                Ok(uploaded)
            }
            Err(error) => {
                let msg = error.to_string();
                let _ = app.emit(
                    "vcp-hub-attachment-upload-status",
                    HubAttachmentUploadStatusEvent {
                        hash: cas.sha256.clone(),
                        status: "error".to_string(),
                        existing: None,
                        error: Some(msg.clone()),
                    },
                );
                Err(msg)
            }
        }
    }

    /// Upload all unique local CAS attachments of a committed message with bounded concurrency.
    pub async fn upload_message_attachments<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        client: Option<HubClient>,
        hub_epoch: Option<String>,
        targets: Vec<HubAttachmentUploadTarget>,
        force: bool,
    ) -> Vec<(String, Result<HubAttachmentUploadResponse, String>)> {
        let attachments_dir = match file_manager::get_attachments_root_dir(app) {
            Ok(dir) => dir,
            Err(err) => {
                return targets
                    .into_iter()
                    .map(|t| (t.hash, Err(err.clone())))
                    .collect();
            }
        };
        self.upload_message_attachments_at(
            app,
            db,
            attachments_dir,
            client,
            hub_epoch,
            targets,
            force,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn upload_message_attachments_at<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        attachments_dir: PathBuf,
        client: Option<HubClient>,
        hub_epoch: Option<String>,
        targets: Vec<HubAttachmentUploadTarget>,
        force: bool,
    ) -> Vec<(String, Result<HubAttachmentUploadResponse, String>)> {
        let mut seen = HashSet::new();
        let unique: Vec<HubAttachmentUploadTarget> = targets
            .into_iter()
            .filter_map(|mut t| {
                t.hash = t.hash.trim().to_ascii_lowercase();
                if !is_valid_cas_hash(&t.hash) {
                    return None;
                }
                let ext = chatcore_extension(&sanitize_upload_filename(
                    &t.name,
                    &t.hash,
                    t.mime_type.as_deref().unwrap_or("application/octet-stream"),
                ))
                .to_string();
                if seen.insert((t.hash.clone(), ext)) {
                    Some(t)
                } else {
                    None
                }
            })
            .collect();

        let mut results = Vec::with_capacity(unique.len());
        let mut futures = futures_util::stream::FuturesUnordered::new();

        for target in unique {
            let sem = self.upload_semaphore.clone();
            let client_c = client.clone();
            let epoch_c = hub_epoch.clone();
            let dir_c = attachments_dir.clone();
            futures.push(async move {
                let _permit = match sem.acquire_owned().await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return (
                            target.hash,
                            Err("附件上传并发控制已关闭".to_string()),
                        );
                    }
                };
                let res = self
                    .upload_cas_attachment_at(
                        app,
                        db,
                        dir_c,
                        client_c,
                        epoch_c.as_deref(),
                        &target.hash,
                        &target.name,
                        target.mime_type.as_deref(),
                        force,
                    )
                    .await;
                (target.hash, res)
            });
        }

        use futures_util::StreamExt;
        while let Some(item) = futures.next().await {
            results.push(item);
        }
        results
    }
}

fn attachment_data_to_download_result(
    data: file_manager::AttachmentData,
) -> HubAttachmentDownloadResult {
    let src = format!("file://{}", data.internal_path);
    HubAttachmentDownloadResult {
        hash: data.hash,
        internal_path: data.internal_path,
        src,
        mime_type: data.mime_type,
        size: data.size,
        thumbnail_path: data.thumbnail_path,
        status: "ready".to_string(),
    }
}

async fn bump_messages_updated_at_for_attachment(db: &DbState, hash: &str) -> Result<(), String> {
    let mut tx = db.write_transaction("hub.attachment.bump_msg").await?;
    sqlx::query(
        "UPDATE messages
         SET updated_at = updated_at + 1
         WHERE deleted_at IS NULL
           AND EXISTS (
             SELECT 1 FROM message_attachments ma
             WHERE ma.owner_type = messages.owner_type
               AND ma.owner_id = messages.owner_id
               AND ma.topic_id = messages.topic_id
               AND ma.msg_id = messages.msg_id
               AND ma.hash = ?
           )",
    )
    .bind(hash)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("更新附件关联消息时间戳失败: {e}"))?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn sniff_upload_mime(path: &Path, fallback: &str) -> String {
    let mut head = [0_u8; 32];
    if let Ok(mut file) = tokio::fs::File::open(path).await {
        let mut filled = 0;
        while filled < head.len() {
            match file.read(&mut head[filled..]).await {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => {
                    filled = 0;
                    break;
                }
            }
        }
        if filled > 0 {
            if let Some(kind) = infer::get(&head[..filled]) {
                let detected = kind.mime_type();
                if matches!(
                    detected,
                    "image/png"
                        | "image/jpeg"
                        | "image/gif"
                        | "image/webp"
                        | "image/bmp"
                        | "image/tiff"
                        | "application/pdf"
                ) {
                    return detected.to_string();
                }
            }
        }
    }
    fallback.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::infra::utils::calculate_sha256;
    use axum::{
        body::Body as AxumBody,
        extract::{Path as AxumPath, Query as AxumQuery},
        http::{HeaderMap as AxumHeaders, StatusCode as AxumStatus},
        routing::{get, post},
        Json, Router,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tauri::Manager;

    async fn setup_test_db() -> (DbState, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE agents (owner_type TEXT, agent_id TEXT PRIMARY KEY, deleted_at INTEGER);
             CREATE TABLE groups (owner_type TEXT, group_id TEXT PRIMARY KEY, deleted_at INTEGER);
             CREATE TABLE topics (
                owner_type TEXT, owner_id TEXT, topic_id TEXT, deleted_at INTEGER,
                PRIMARY KEY(owner_type, owner_id, topic_id)
             );
             CREATE TABLE messages (
                owner_type TEXT, owner_id TEXT, topic_id TEXT, msg_id TEXT,
                updated_at INTEGER NOT NULL DEFAULT 1000, deleted_at INTEGER,
                PRIMARY KEY(owner_type, owner_id, topic_id, msg_id)
             );
             CREATE TABLE render_cache (
                owner_type TEXT, owner_id TEXT, topic_id TEXT, msg_id TEXT,
                render_content BLOB,
                PRIMARY KEY(owner_type, owner_id, topic_id, msg_id)
             );
             CREATE TABLE attachments (
                hash TEXT PRIMARY KEY, mime_type TEXT, size INTEGER, internal_path TEXT,
                extracted_text TEXT, thumbnail_path TEXT, extraction_version INTEGER DEFAULT 0,
                created_at INTEGER, updated_at INTEGER
             );
             CREATE TABLE message_attachments (
                owner_type TEXT, owner_id TEXT, topic_id TEXT, msg_id TEXT,
                hash TEXT, attachment_order INTEGER, display_name TEXT,
                src TEXT, status TEXT, created_at INTEGER, hidden_in_context INTEGER DEFAULT 0
             );
             INSERT INTO agents VALUES ('agent', 'a1', NULL);
             INSERT INTO topics VALUES ('agent', 'a1', 't1', NULL);
             INSERT INTO messages VALUES ('agent', 'a1', 't1', 'm1', 1000, NULL);
             INSERT INTO render_cache VALUES ('agent', 'a1', 't1', 'm1', X'DEADBEEF');",
        )
        .execute(&pool)
        .await
        .unwrap();
        let db = DbState::new(pool, temp.path().join("test.db"));
        (db, temp)
    }

    #[tokio::test]
    async fn download_upgrades_desktop_only_preserves_render_cache_and_single_flights() {
        let app = tauri::test::mock_app();
        let (db, temp) = setup_test_db().await;
        app.manage(db.clone());
        let handle = app.handle().clone();
        let roots = file_manager::AttachmentCasRoots {
            attachments_dir: temp.path().join("attachments"),
            thumbnails_dir: Some(temp.path().join("thumbnails")),
            uploads_dir: temp.path().join("uploads"),
        };

        let payload = b"hello from desktop attachment body".to_vec();
        let hash = calculate_sha256(&payload);

        sqlx::query(
            "INSERT INTO attachments (hash, mime_type, size, internal_path, created_at, updated_at)
             VALUES (?, 'text/plain', ?, '', 1000, 1000)",
        )
        .bind(&hash)
        .bind(payload.len() as i64)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO message_attachments VALUES ('agent', 'a1', 't1', 'm1', ?, 0, 'notes.txt', '', 'desktop_only', 1000, 0)",
        )
        .bind(&hash)
        .execute(&db.pool)
        .await
        .unwrap();

        let hit_count = Arc::new(AtomicUsize::new(0));
        let hit_route = hit_count.clone();
        let payload_route = payload.clone();
        let router = Router::new().route(
            "/hub/attachments/{id}",
            get(move |AxumPath(_id): AxumPath<String>| {
                let hit_route = hit_route.clone();
                let payload_route = payload_route.clone();
                async move {
                    hit_route.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    axum::response::Response::builder()
                        .status(AxumStatus::OK)
                        .header("content-type", "text/plain")
                        .header("content-length", payload_route.len().to_string())
                        .body(AxumBody::from(payload_route))
                        .unwrap()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = HubClient::new(&format!("http://{addr}"), "tok").unwrap();
        let coord = Arc::new(HubAttachmentCoordinator::new());

        // Two concurrent callers share a single HTTP download (Single-Flight).
        let (r1, r2) = tokio::join!(
            coord.download_and_upgrade_with_roots(
                &handle,
                &db,
                &roots,
                Some(client.clone()),
                &hash,
                "notes.txt",
                Some("text/plain"),
            ),
            coord.download_and_upgrade_with_roots(
                &handle,
                &db,
                &roots,
                Some(client.clone()),
                &hash,
                "notes.txt",
                Some("text/plain"),
            ),
        );
        let r1 = r1.expect("first download succeeds");
        let r2 = r2.expect("second waiter succeeds");
        assert_eq!(r1.status, "ready");
        assert_eq!(r1.hash, hash);
        assert_eq!(r1.internal_path, r2.internal_path);
        assert_eq!(hit_count.load(Ordering::SeqCst), 1);

        // Verify DB promotion + updated_at +1 + warm render_cache preserved.
        let (ma_status, ma_src): (String, String) = sqlx::query_as(
            "SELECT status, src FROM message_attachments WHERE msg_id = 'm1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(ma_status, "ready");
        assert!(ma_src.starts_with("file://"));

        let updated_at: i64 =
            sqlx::query_scalar("SELECT updated_at FROM messages WHERE msg_id = 'm1'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(updated_at, 1001);

        let cache_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM render_cache WHERE msg_id = 'm1'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(cache_count, 1, "render_cache must remain warm");

        // Subsequent call hits local CAS fast-path with ZERO network (even when client=None).
        let cached = coord
            .download_and_upgrade_with_roots(
                &handle,
                &db,
                &roots,
                None,
                &hash,
                "notes.txt",
                Some("text/plain"),
            )
            .await
            .expect("local CAS fast-path succeeds offline");
        assert_eq!(cached.status, "ready");
        assert_eq!(hit_count.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn upload_sniffs_image_magic_caches_by_epoch_and_respects_invalidation() {
        let app = tauri::test::mock_app();
        let (db, temp) = setup_test_db().await;
        app.manage(db.clone());
        let handle = app.handle().clone();

        // Write a real PNG header to local CAS, deliberately mislabeled as image/jpeg in DB.
        let png_bytes = b"\x89PNG\r\n\x1a\nFAKE_PNG_BODY_BYTES".to_vec();
        let hash = calculate_sha256(&png_bytes);
        let att_dir = temp.path().join("attachments");
        tokio::fs::create_dir_all(&att_dir).await.unwrap();
        let cas_path = att_dir.join(format!("{hash}.jpg"));
        tokio::fs::write(&cas_path, &png_bytes).await.unwrap();

        sqlx::query(
            "INSERT INTO attachments (hash, mime_type, size, internal_path, created_at, updated_at)
             VALUES (?, 'image/jpeg', ?, ?, 1000, 1000)",
        )
        .bind(&hash)
        .bind(png_bytes.len() as i64)
        .bind(cas_path.to_string_lossy().into_owned())
        .execute(&db.pool)
        .await
        .unwrap();

        let upload_hits = Arc::new(AtomicUsize::new(0));
        let hits_route = upload_hits.clone();
        let expected_hash = hash.clone();
        let router = Router::new().route(
            "/hub/attachments",
            post(move |AxumQuery(q): AxumQuery<HashMap<String, String>>, headers: AxumHeaders, body: AxumBody| {
                let hits_route = hits_route.clone();
                let expected_hash = expected_hash.clone();
                async move {
                    hits_route.fetch_add(1, Ordering::SeqCst);
                    let ct = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(ct, "image/png", "magic sniffing must override mismatched extension MIME");
                    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    assert_eq!(calculate_sha256(&bytes), expected_hash);
                    let name = q.get("name").cloned().unwrap_or_default();
                    (
                        AxumStatus::OK,
                        Json(serde_json::json!({
                            "ok": true,
                            "existing": false,
                            "textExtraction": "notApplicable",
                            "attachment": {
                                "hash": expected_hash,
                                "internalFileName": format!("{expected_hash}.jpg"),
                                "name": name,
                                "type": ct,
                                "size": bytes.len(),
                                "createdAt": 1700000000000_u64
                            }
                        })),
                    )
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = HubClient::new(&format!("http://{addr}"), "tok").unwrap();
        let coord = HubAttachmentCoordinator::new();

        // First upload hits server with sniffed image/png.
        let r1 = coord
            .upload_cas_attachment_at(
                &handle,
                &db,
                att_dir.clone(),
                Some(client.clone()),
                Some("epoch-1"),
                &hash,
                "renamed.jpg",
                Some("image/jpeg"),
                false,
            )
            .await
            .expect("upload succeeds");
        assert!(!r1.existing);
        assert_eq!(upload_hits.load(Ordering::SeqCst), 1);

        // Same epoch & same extension short-circuits via cache and preserves real Desktop receipt.
        let r2 = coord
            .upload_cas_attachment_at(
                &handle,
                &db,
                att_dir.clone(),
                Some(client.clone()),
                Some("epoch-1"),
                &hash,
                "renamed.jpg",
                Some("image/jpeg"),
                false,
            )
            .await
            .expect("cached upload succeeds");
        assert!(r2.existing);
        assert_eq!(r2.attachment.mime_type, "image/png");
        assert_eq!(r2.attachment.internal_file_name, format!("{hash}.jpg"));
        assert_eq!(upload_hits.load(Ordering::SeqCst), 1);

        // Offline upload (client=None) MUST fail even when cached for the same epoch!
        let offline_err = coord
            .upload_cas_attachment_at(
                &handle,
                &db,
                att_dir.clone(),
                None,
                Some("epoch-1"),
                &hash,
                "renamed.jpg",
                Some("image/jpeg"),
                false,
            )
            .await
            .expect_err("offline upload must never return false Ok from cache");
        assert!(offline_err.contains("未在线"));
        assert_eq!(upload_hits.load(Ordering::SeqCst), 1);

        // Different extension with same content uploads so Desktop creates `<hash>.png`.
        let _ = coord
            .upload_cas_attachment_at(
                &handle,
                &db,
                att_dir.clone(),
                Some(client.clone()),
                Some("epoch-1"),
                &hash,
                "renamed.png",
                Some("image/png"),
                false,
            )
            .await
            .expect("different extension upload succeeds");
        assert_eq!(upload_hits.load(Ordering::SeqCst), 2);

        // Invalidating hash clears all extension entries and re-uploads cleanly.
        coord.invalidate_uploaded_hash(&hash);
        let _ = coord
            .upload_cas_attachment_at(
                &handle,
                &db,
                att_dir,
                Some(client),
                Some("epoch-1"),
                &hash,
                "renamed.jpg",
                Some("image/jpeg"),
                false,
            )
            .await
            .expect("re-upload succeeds");
        assert_eq!(upload_hits.load(Ordering::SeqCst), 3);

        server.abort();
    }

    #[tokio::test]
    async fn download_normalizes_malformed_or_mismatched_mime_self_heals_corrupt_cas_and_survives_zero_size_resync()
    {
        let app = tauri::test::mock_app();
        let (db, temp) = setup_test_db().await;
        app.manage(db.clone());
        let handle = app.handle().clone();
        let roots = file_manager::AttachmentCasRoots {
            attachments_dir: temp.path().join("attachments"),
            thumbnails_dir: Some(temp.path().join("thumbnails")),
            uploads_dir: temp.path().join("uploads"),
        };

        let png_bytes = b"\x89PNG\r\n\x1a\nREAL_PNG_BYTES_FOR_SELF_HEAL_TEST".to_vec();
        let hash = calculate_sha256(&png_bytes);

        // Plant a corrupt/truncated leftover CAS file at the exact destination path.
        tokio::fs::create_dir_all(&roots.attachments_dir)
            .await
            .unwrap();
        let corrupt_dest = roots.attachments_dir.join(format!("{hash}.png"));
        tokio::fs::write(&corrupt_dest, b"short").await.unwrap();

        sqlx::query(
            "INSERT INTO attachments (hash, mime_type, size, internal_path, created_at, updated_at)
             VALUES (?, 'image', 0, '', 1000, 1000)",
        )
        .bind(&hash)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO message_attachments VALUES ('agent', 'a1', 't1', 'm1', ?, 0, 'photo.png', '', 'desktop_only', 1000, 0)",
        )
        .bind(&hash)
        .execute(&db.pool)
        .await
        .unwrap();

        let payload_route = png_bytes.clone();
        let router = Router::new().route(
            "/hub/attachments/{id}",
            get(move |AxumPath(_id): AxumPath<String>| {
                let payload_route = payload_route.clone();
                async move {
                    axum::response::Response::builder()
                        .status(AxumStatus::OK)
                        .header("content-type", "image/png")
                        .header("content-length", payload_route.len().to_string())
                        .body(AxumBody::from(payload_route))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = HubClient::new(&format!("http://{addr}"), "tok").unwrap();
        let coord = HubAttachmentCoordinator::new();

        // Pass malformed non-MIME hint "image" (or mismatched "image/jpeg"): must normalize to "image/png"
        // and replace the truncated leftover file at `corrupt_dest`.
        let res = coord
            .download_and_upgrade_with_roots(
                &handle,
                &db,
                &roots,
                Some(client),
                &hash,
                "photo.png",
                Some("image"),
            )
            .await
            .expect("self-healing download must succeed even with malformed mime hint and corrupt leftover");
        assert_eq!(res.status, "ready");
        assert_eq!(res.mime_type, "image/png");
        assert_eq!(res.size, png_bytes.len() as u64);

        // Downstream CAS resolver (used by get_attachment_image / read_attachment_text_preview)
        // must succeed with the normalized MIME and intact file bytes.
        let cas = file_manager::resolve_attachment_cas_file_at(
            roots.attachments_dir.clone(),
            &db.pool,
            &hash,
        )
        .await
        .expect("CAS resolution must succeed after download");
        assert_eq!(cas.mime_type, "image/png");
        assert_eq!(cas.size_bytes, png_bytes.len() as u64);
        assert_eq!(tokio::fs::read(&cas.path).await.unwrap(), png_bytes);

        // Verify resolve_cas_attachments_for_batch keeps status='ready' even if a subsequent
        // Hub message DTO carries size=0 and malformed type="image".
        let batch_msg = crate::vcp_modules::hub::types::HubMessageDto {
            id: "m1".to_string(),
            role: "user".to_string(),
            name: None,
            speaker_agent_id: None,
            is_group_message: false,
            group_id: None,
            content: "hi".to_string(),
            timestamp: 1000,
            updated_at: 1000,
            finish_reason: None,
            remote_ordinal: 0,
            content_hash: String::new(),
            attachments: vec![crate::vcp_modules::hub::types::HubAttachmentDto {
                hash: hash.clone(),
                name: "photo.png".to_string(),
                mime_type: "image".to_string(),
                size: 0,
                created_at: Some(1000),
                hidden_in_context: false,
            }],
            live_references: Vec::new(),
        };
        let resolved = crate::vcp_modules::hub::apply::resolve_cas_attachments_for_batch(
            &db.pool,
            Some(&roots.attachments_dir),
            &[batch_msg],
        )
        .await
        .unwrap();
        assert_eq!(
            resolved.get(&hash).map(|r| r.status),
            Some("ready"),
            "subsequent Hub batch with size=0 must NOT demote a downloaded local attachment"
        );

        server.abort();
    }
}
