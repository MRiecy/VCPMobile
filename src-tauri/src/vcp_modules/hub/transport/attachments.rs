//! VChat Hub attachment transfer coordinator & unified 422 self-heal primitive.
//!
//! Improvements over legacy `hub/attachments.rs`:
//! - `lru::LruCache` (2048 entries) replacing abrupt clear-all cache thrashing;
//! - `upload_inflight` keyed by `(hub_epoch, hash, ext)` preventing cross-server/epoch collisions;
//! - Unified one-shot `422 attachment_missing` self-heal helper [`HubAttachmentCoordinator::run_with_heal`]
//!   shared by both online `live` chat submission and `outbox` `turn.append`.

use super::client::{chatcore_extension, sanitize_upload_filename, HubClient, HubClientError};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::events::{
    EVENT_ATTACHMENT_DOWNLOAD_PROGRESS, EVENT_ATTACHMENT_READY, EVENT_ATTACHMENT_UPLOAD_STATUS,
};
use crate::vcp_modules::hub::types::{
    HubAttachmentDownloadProgress, HubAttachmentDownloadResult, HubAttachmentUploadResponse,
    HubAttachmentUploadStatusEvent, HubUploadedAttachmentDto,
};
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::utils::is_valid_cas_hash;
use lru::LruCache;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Runtime};
use tokio::io::AsyncReadExt;
use tokio::sync::{watch, Semaphore};

const DOWNLOAD_PROGRESS_THROTTLE: Duration = Duration::from_millis(120);
const UPLOAD_CONCURRENCY: usize = 2;
const UPLOADED_CACHE_CAPACITY: usize = 2048;

#[derive(Debug, Clone)]
pub enum HubAttachmentUploadError {
    InvalidHash(String),
    CasMissing(String),
    Offline(String),
    Client(HubClientError),
    Internal(String),
}

impl HubAttachmentUploadError {
    pub fn is_permanent_rejection(&self) -> bool {
        match self {
            Self::InvalidHash(_) | Self::CasMissing(_) => true,
            Self::Offline(_) | Self::Internal(_) => false,
            Self::Client(err) => !err.is_retryable() && !err.is_unauthorized(),
        }
    }

    pub fn into_client_error(self) -> HubClientError {
        match self {
            Self::Client(err) => err,
            Self::InvalidHash(msg) | Self::CasMissing(msg) => HubClientError::BadRequest(msg),
            Self::Offline(msg) | Self::Internal(msg) => HubClientError::Transport(msg),
        }
    }
}

impl fmt::Display for HubAttachmentUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHash(msg)
            | Self::CasMissing(msg)
            | Self::Offline(msg)
            | Self::Internal(msg) => write!(f, "{msg}"),
            Self::Client(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for HubAttachmentUploadError {}

/// Optional attachment display metadata hint supplied to [`HubAttachmentCoordinator::run_with_heal`].
#[derive(Debug, Clone, Default)]
pub struct AttachmentHealHint {
    pub name: String,
    pub mime_type: Option<String>,
}

type InflightMap<K, T, E> = Arc<StdMutex<HashMap<K, watch::Receiver<Option<Result<T, E>>>>>>;

struct SingleFlightGuard<K: Eq + Hash, T, E> {
    map: InflightMap<K, T, E>,
    key: Option<K>,
}

impl<K: Eq + Hash, T, E> Drop for SingleFlightGuard<K, T, E> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            if let Ok(mut guard) = self.map.lock() {
                guard.remove(&key);
            }
        }
    }
}

enum SingleFlightSlot<K: Eq + Hash, T, E> {
    Leader(watch::Sender<Option<Result<T, E>>>, SingleFlightGuard<K, T, E>),
    Follower(watch::Receiver<Option<Result<T, E>>>),
}

fn acquire_single_flight<K: Eq + Hash + Clone, T: Clone, E: Clone>(
    map: &InflightMap<K, T, E>,
    key: K,
) -> SingleFlightSlot<K, T, E> {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rx) = guard.get(&key) {
        return SingleFlightSlot::Follower(rx.clone());
    }
    let (tx, rx) = watch::channel(None);
    guard.insert(key.clone(), rx);
    SingleFlightSlot::Leader(
        tx,
        SingleFlightGuard {
            map: map.clone(),
            key: Some(key),
        },
    )
}

async fn wait_single_flight<T: Clone, E: Clone>(
    mut rx: watch::Receiver<Option<Result<T, E>>>,
    on_cancelled: impl FnOnce() -> E,
) -> Result<T, E> {
    loop {
        if let Some(result) = rx.borrow().clone() {
            return result;
        }
        if rx.changed().await.is_err() {
            return rx.borrow().clone().unwrap_or_else(|| Err(on_cancelled()));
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UploadKey {
    hub_epoch: String,
    hash: String,
    ext: String,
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
    download_inflight: InflightMap<String, HubAttachmentDownloadResult, String>,
    upload_inflight: InflightMap<UploadKey, HubAttachmentUploadResponse, HubAttachmentUploadError>,
    uploaded_cache: StdMutex<LruCache<UploadKey, CachedUploadReceipt>>,
    upload_semaphore: Arc<Semaphore>,
}

impl Default for HubAttachmentCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl HubAttachmentCoordinator {
    pub fn new() -> Self {
        let cap = NonZeroUsize::new(UPLOADED_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN);
        Self {
            download_inflight: Arc::new(StdMutex::new(HashMap::new())),
            upload_inflight: Arc::new(StdMutex::new(HashMap::new())),
            uploaded_cache: StdMutex::new(LruCache::new(cap)),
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
        let mut cache = self.uploaded_cache.lock().unwrap_or_else(|e| e.into_inner());
        let matching_keys: Vec<UploadKey> = cache
            .iter()
            .filter(|(k, _)| k.hash == normalized)
            .map(|(k, _)| k.clone())
            .collect();
        for key in matching_keys {
            cache.pop(&key);
        }
    }

    fn get_cached_upload(&self, key: &UploadKey) -> Option<CachedUploadReceipt> {
        if key.hub_epoch.is_empty() {
            return None;
        }
        self.uploaded_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    fn mark_cached_uploaded(&self, key: UploadKey, uploaded: &HubAttachmentUploadResponse) {
        if key.hub_epoch.is_empty() {
            return;
        }
        let mut cache = self.uploaded_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.put(
            key,
            CachedUploadReceipt {
                internal_file_name: uploaded.attachment.internal_file_name.clone(),
                mime_type: uploaded.attachment.mime_type.clone(),
                size: uploaded.attachment.size,
                created_at: uploaded.attachment.created_at,
                text_extraction: uploaded.text_extraction.clone(),
            },
        );
    }

    /// Unified one-shot `422 attachment_missing` self-heal primitive shared by
    /// online `chat/submit` (live) and `turns/append` (outbox).
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_heal<R, T, F, Fut>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        client: &HubClient,
        hub_epoch: Option<&str>,
        hints: &HashMap<String, AttachmentHealHint>,
        mut op: F,
    ) -> Result<T, HubClientError>
    where
        R: Runtime,
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, HubClientError>>,
    {
        match op().await {
            Ok(resp) => Ok(resp),
            Err(HubClientError::AttachmentMissing {
                missing_hashes,
                message,
            }) if !missing_hashes.is_empty() => {
                log::info!(
                    "[HubAttachments] 422 attachment_missing ({} hashes), force re-uploading & retrying",
                    missing_hashes.len()
                );
                for raw_hash in &missing_hashes {
                    let hash = raw_hash.trim().to_ascii_lowercase();
                    if !is_valid_cas_hash(&hash) {
                        continue;
                    }
                    self.invalidate_uploaded_hash(&hash);
                    let (name, mime) = match hints.get(&hash) {
                        Some(hint) => (hint.name.clone(), hint.mime_type.clone()),
                        None => {
                            let fallback_mime = sqlx::query_scalar::<_, String>(
                                "SELECT mime_type FROM attachments WHERE hash = ?",
                            )
                            .bind(&hash)
                            .fetch_optional(&db.pool)
                            .await
                            .ok()
                            .flatten();
                            (String::new(), fallback_mime)
                        }
                    };
                    self.upload_cas_attachment(
                        app,
                        db,
                        Some(client.clone()),
                        hub_epoch,
                        &hash,
                        &name,
                        mime.as_deref(),
                        true,
                    )
                    .await
                    .map_err(HubAttachmentUploadError::into_client_error)?;
                }

                op().await.map_err(|err| match err {
                    HubClientError::AttachmentMissing { .. } => HubClientError::AttachmentMissing {
                        missing_hashes,
                        message,
                    },
                    other => other,
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Download a `desktop_only` attachment on demand, verify SHA-256, ingest into Mobile CAS,
    /// bump affected `messages.updated_at` by +1 (preserving warm `render_cache`), and emit events.
    pub async fn download_and_upgrade<R: Runtime>(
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
    pub(crate) async fn download_and_upgrade_with_roots<R: Runtime>(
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

        let (tx, _guard) =
            match acquire_single_flight(&self.download_inflight, normalized_hash.clone()) {
                SingleFlightSlot::Follower(rx) => {
                    return wait_single_flight(rx, || "附件下载已取消".to_string()).await;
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
    async fn download_and_upgrade_inner<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        roots: &file_manager::AttachmentCasRoots,
        client: Option<HubClient>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
    ) -> Result<HubAttachmentDownloadResult, String> {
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
            let _ = app.emit(EVENT_ATTACHMENT_READY, &ready);
            return Ok(ready);
        }

        let client = client.ok_or_else(|| "VChat 中枢当前未在线，无法下载桌面附件".to_string())?;
        let staging_dir = &roots.attachments_dir;
        tokio::fs::create_dir_all(staging_dir)
            .await
            .map_err(|e| format!("无法创建附件下载暂存目录: {e}"))?;
        let temp_path =
            staging_dir.join(format!(".hub-dl-{hash}-{}.tmp", uuid::Uuid::new_v4()));
        let mut temp_guard = TempFileGuard::new(temp_path.clone());

        let _ = app.emit(
            EVENT_ATTACHMENT_DOWNLOAD_PROGRESS,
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
                    EVENT_ATTACHMENT_DOWNLOAD_PROGRESS,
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
            EVENT_ATTACHMENT_DOWNLOAD_PROGRESS,
            HubAttachmentDownloadProgress {
                hash: hash.to_string(),
                phase: "processing".to_string(),
                downloaded_bytes: downloaded.size,
                total_bytes: Some(downloaded.size),
                progress: Some(100),
            },
        );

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
        let _ = tokio::fs::remove_file(&temp_path).await;
        temp_guard.disarm();

        bump_messages_updated_at_for_attachment(db, hash).await?;
        let ready = attachment_data_to_download_result(data);
        let _ = app.emit(EVENT_ATTACHMENT_READY, &ready);
        Ok(ready)
    }

    /// Stream a committed local CAS attachment up to Desktop ChatCore (`POST /hub/attachments`).
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_cas_attachment<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        db: &DbState,
        client: Option<HubClient>,
        hub_epoch: Option<&str>,
        hash: &str,
        original_name: &str,
        mime_hint: Option<&str>,
        force: bool,
    ) -> Result<HubAttachmentUploadResponse, HubAttachmentUploadError> {
        let attachments_dir = file_manager::get_attachments_root_dir(app)
            .map_err(HubAttachmentUploadError::Internal)?;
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
    pub(crate) async fn upload_cas_attachment_at<R: Runtime>(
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
    ) -> Result<HubAttachmentUploadResponse, HubAttachmentUploadError> {
        let normalized_hash = hash.trim().to_ascii_lowercase();
        if !is_valid_cas_hash(&normalized_hash) {
            return Err(HubAttachmentUploadError::InvalidHash(
                "待上传附件缺少有效的 64 位 SHA-256 哈希".to_string(),
            ));
        }

        let cas = file_manager::resolve_attachment_cas_file_at(
            attachments_dir,
            &db.pool,
            &normalized_hash,
        )
        .await
        .map_err(|e| HubAttachmentUploadError::CasMissing(format!("无法解析本地 CAS 附件: {e}")))?;

        let client = client.ok_or_else(|| {
            HubAttachmentUploadError::Offline("VChat 中枢当前未在线，无法上传附件".to_string())
        })?;
        let display_name = if original_name.trim().is_empty() {
            cas.path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&cas.sha256)
                .to_string()
        } else {
            original_name.to_string()
        };

        let base_mime = mime_hint
            .and_then(|raw| file_manager::normalize_attachment_mime(raw).ok())
            .filter(|m| m != "application/octet-stream")
            .unwrap_or_else(|| cas.mime_type.clone());
        let epoch = hub_epoch.unwrap_or_default().trim().to_string();

        // Fast path: check LRU cache before opening file to sniff magic bytes.
        let initial_safe_name =
            sanitize_upload_filename(&display_name, &normalized_hash, &base_mime);
        let initial_ext = chatcore_extension(&initial_safe_name).to_string();
        let initial_key = UploadKey {
            hub_epoch: epoch.clone(),
            hash: normalized_hash.clone(),
            ext: initial_ext.clone(),
        };
        if !force {
            if let Some(cached) = self.get_cached_upload(&initial_key) {
                return Ok(HubAttachmentUploadResponse {
                    ok: true,
                    existing: true,
                    text_extraction: cached.text_extraction,
                    attachment: HubUploadedAttachmentDto {
                        hash: normalized_hash,
                        internal_file_name: cached.internal_file_name,
                        name: initial_safe_name,
                        mime_type: cached.mime_type,
                        size: cached.size,
                        created_at: cached.created_at,
                    },
                });
            }
        }

        let effective_mime = sniff_upload_mime(&cas.path, &base_mime).await;
        let safe_name = sanitize_upload_filename(&display_name, &normalized_hash, &effective_mime);
        let desktop_ext = chatcore_extension(&safe_name).to_string();
        let upload_key = UploadKey {
            hub_epoch: epoch,
            hash: normalized_hash.clone(),
            ext: desktop_ext,
        };

        if !force && upload_key != initial_key {
            if let Some(cached) = self.get_cached_upload(&upload_key) {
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

        // Keyed by `(hub_epoch, hash, ext)` so switching Hub servers never collides inflight uploads!
        let (tx, _guard) = match acquire_single_flight(&self.upload_inflight, upload_key.clone()) {
            SingleFlightSlot::Follower(rx) => {
                return wait_single_flight(rx, || {
                    HubAttachmentUploadError::Offline("附件上传已取消".to_string())
                })
                .await;
            }
            SingleFlightSlot::Leader(tx, guard) => (tx, guard),
        };

        let result = self
            .upload_cas_attachment_inner(app, client, upload_key, &cas, &safe_name, &effective_mime)
            .await;

        let _ = tx.send(Some(result.clone()));
        result
    }

    async fn upload_cas_attachment_inner<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        client: HubClient,
        upload_key: UploadKey,
        cas: &file_manager::AttachmentCasFile,
        display_name: &str,
        effective_mime: &str,
    ) -> Result<HubAttachmentUploadResponse, HubAttachmentUploadError> {
        let _permit = self
            .upload_semaphore
            .acquire()
            .await
            .map_err(|_| HubAttachmentUploadError::Internal("附件上传并发控制已关闭".to_string()))?;
        let _ = app.emit(
            EVENT_ATTACHMENT_UPLOAD_STATUS,
            HubAttachmentUploadStatusEvent {
                hash: cas.sha256.clone(),
                status: "uploading".to_string(),
                existing: None,
                error: None,
            },
        );

        match client
            .upload_attachment(
                &cas.path,
                &cas.sha256,
                display_name,
                effective_mime,
                Some(cas.size_bytes),
            )
            .await
        {
            Ok(uploaded) => {
                self.mark_cached_uploaded(upload_key, &uploaded);
                let _ = app.emit(
                    EVENT_ATTACHMENT_UPLOAD_STATUS,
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
                    EVENT_ATTACHMENT_UPLOAD_STATUS,
                    HubAttachmentUploadStatusEvent {
                        hash: cas.sha256.clone(),
                        status: "error".to_string(),
                        existing: None,
                        error: Some(msg),
                    },
                );
                Err(HubAttachmentUploadError::Client(error))
            }
        }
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
