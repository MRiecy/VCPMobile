//! A single in-memory share inbox backed only by the cross-process `ShareInbox`
//! staging slot (used by the iOS Share Extension and Android handoff). Once a
//! share is bound to a new topic or discarded, its slot is marked consumed and
//! no share draft is persisted in SQLite.
use crate::vcp_modules::{
    chat_manager::Attachment, db_manager::DbState, sync_hash::HashAggregator, topic_types::TopicKey,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
#[cfg(any(target_os = "ios", target_os = "android"))]
use tauri::Manager;
use tauri::{AppHandle, Emitter, State};

const MAX_MANIFEST: u64 = 2 * 1024 * 1024;
const MAX_TEXT: usize = 1024 * 1024;

/// Shared by every WebView document. Holds the short Android intake gate and
/// the in-memory pre-confirmation share state (cleared immediately on bind/discard).
#[derive(Default)]
pub struct ShareInboxState {
    intake: tokio::sync::Mutex<()>,
    cleanup_checked: AtomicBool,
    current: std::sync::Mutex<Option<CurrentShare>>,
}

impl ShareInboxState {
    fn read_current(&self) -> Option<CurrentShare> {
        self.current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn write_current(&self, value: Option<CurrentShare>) {
        *self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }

    fn take_if_matches(&self, generation: u64, delivery_id: &str) -> Option<CurrentShare> {
        let mut guard = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .as_ref()
            .is_some_and(|share| matches(share, generation, delivery_id))
        {
            guard.take()
        } else {
            None
        }
    }

    pub(crate) fn is_hash_active(&self, hash: &str) -> bool {
        let guard = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(share) = guard.as_ref() else {
            return false;
        };
        share_attachment_hashes(share)
            .iter()
            .any(|item| item.eq_ignore_ascii_case(hash))
    }}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Slot {
    generation: u64,
    delivery_id: String,
    state: String,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareItem {
    item_id: String,
    file_name: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    attachment: Option<Attachment>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentShare {
    generation: u64,
    delivery_id: String,
    state: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    items: Vec<ShareItem>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    #[serde(default)]
    manifest_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareHandoff {
    pub generation: u64,
    pub delivery_id: String,
    pub agent_id: String,
    pub topic_id: String,
    pub text: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ShareReadResult {
    Unavailable,
    Available {
        current: Option<Box<CurrentShare>>,
        #[serde(rename = "needsPreparation")]
        needs_preparation: bool,
    },
}

#[derive(Deserialize)]
struct Manifest {
    text: String,
    items: Vec<ShareItem>,
}

fn leaf(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 100
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("分享文件身份无效".into());
    }
    Ok(())
}

async fn available_root(app: &AppHandle) -> Result<Option<PathBuf>, String> {
    #[cfg(target_os = "ios")]
    let path = {
        #[derive(Deserialize)]
        struct Location {
            path: Option<String>,
        }
        let app = app.clone();
        let result: Location = tauri::async_runtime::spawn_blocking(move || {
            app.state::<tauri_plugin_vcp_mobile::VcpMobileState<tauri::Wry>>()
                .mobile_plugin_handle()?
                .run_mobile_plugin("shareInboxLocation", serde_json::json!({}))
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
        result.path.map(PathBuf::from)
    };
    #[cfg(not(target_os = "ios"))]
    let path = Some(super::file_manager::get_support_root_dir(app)?.join("ShareInbox"));
    Ok(path)
}

async fn root(app: &AppHandle) -> Result<PathBuf, String> {
    let path = available_root(app)
        .await?
        .ok_or("当前安装无法从其他 App 接收分享，请在应用内选择文件或粘贴文字")?;
    tokio::fs::create_dir_all(&path)
        .await
        .map_err(|e| e.to_string())?;
    Ok(path)
}

// Rust 1.97's std file locks do not support Android. Use Bionic flock there;
// Apple std locks already use flock, matching the Swift extension. The owning
// File remains the lease: closing it releases the lock on every exit path.
fn lock_file(file: &File) -> std::io::Result<()> {
    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsRawFd;
        loop {
            // SAFETY: file is borrowed throughout the call and owns a valid descriptor.
            // flock only locks that descriptor; it neither closes nor takes ownership of it.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    file.lock()
}

fn try_lock_file(file: &File) -> Result<(), std::fs::TryLockError> {
    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsRawFd;
        loop {
            // SAFETY: file owns the descriptor for the whole borrowed call. flock does
            // not retain or close it; File drop still owns release of the acquired lease.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => return Err(std::fs::TryLockError::WouldBlock),
                _ => return Err(std::fs::TryLockError::Error(error)),
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    file.try_lock()
}

async fn lock(root: &Path) -> Result<File, String> {
    let path = root.join("current.lock");
    tokio::task::spawn_blocking(move || {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| e.to_string())?;
        lock_file(&file).map_err(|e| e.to_string())?;
        Ok(file)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn slot(root: &Path) -> Result<Option<Slot>, String> {
    use std::io::Read;
    let path = root.join("current.json");
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if file.metadata().map_err(|e| e.to_string())?.len() > 8192 {
        return Err("分享槽位损坏".into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let slot: Slot = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    leaf(&slot.delivery_id)?;
    if slot.generation == 0
        || !["receiving", "ready", "failed", "consumed"].contains(&slot.state.as_str())
    {
        return Err("分享槽位状态损坏".into());
    }
    Ok(Some(slot))
}

fn slot_consumed(slot: &Slot) -> bool {
    slot.state == "consumed"
}

fn write_slot(root: &Path, slot: &Slot) -> Result<(), String> {
    use std::io::Write;
    let temporary = root.join("current.tmp");
    let mut file = File::create(&temporary).map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(slot).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(temporary, root.join("current.json")).map_err(|e| e.to_string())
}

fn assert_current(root: &Path, generation: u64, delivery_id: &str) -> Result<Slot, String> {
    slot(root)?
        .filter(|s| s.generation == generation && s.delivery_id == delivery_id)
        .ok_or_else(|| "分享已被新的分享替换".to_string())
}

type AttachmentPathKey = (
    Option<String>,
    u64,
    String,
    String,
    Option<String>,
    Option<String>,
);
type AttachmentPathProjection = (String, String, Option<String>, Option<String>);

async fn refresh_one_attachment_path<R: tauri::Runtime>(
    app: &AppHandle<R>,
    paths: &mut HashMap<AttachmentPathKey, AttachmentPathProjection>,
    attachment: &mut Attachment,
) {
    let key = (
        attachment.hash.clone(),
        attachment.size,
        attachment.internal_path.clone(),
        attachment.src.clone(),
        attachment.thumbnail_path.clone(),
        attachment.status.clone(),
    );
    if let Some((internal_path, src, status, thumbnail)) = paths.get(&key) {
        attachment.internal_path = internal_path.clone();
        attachment.src = src.clone();
        attachment.status = status.clone();
        attachment.thumbnail_path = thumbnail.clone();
    } else {
        super::file_manager::refresh_attachment_paths(app, attachment).await;
        paths.insert(
            key,
            (
                attachment.internal_path.clone(),
                attachment.src.clone(),
                attachment.status.clone(),
                attachment.thumbnail_path.clone(),
            ),
        );
    }
    // The composer consumes import status (`done`); stored messages use
    // the generic local-availability status (`ready`).
    if attachment.status.as_deref() == Some("ready") {
        attachment.status = Some("done".into());
    }
}

async fn refresh_attachment_slice_paths<R: tauri::Runtime>(
    app: &AppHandle<R>,
    attachments: &mut [Attachment],
) {
    let mut paths = HashMap::new();
    for attachment in attachments {
        refresh_one_attachment_path(app, &mut paths, attachment).await;
    }
}

async fn refresh_share_attachment_paths<R: tauri::Runtime>(
    app: &AppHandle<R>,
    share: &mut CurrentShare,
) {
    // One file may occur in both the original items and the prepared attachments.
    // Reuse only its path projection, preserving each copy's other fields.
    let mut paths = HashMap::new();
    for attachment in &mut share.attachments {
        refresh_one_attachment_path(app, &mut paths, attachment).await;
    }
    for item in &mut share.items {
        if let Some(attachment) = item.attachment.as_mut() {
            refresh_one_attachment_path(app, &mut paths, attachment).await;
        }
    }
}

fn needs_preparation(share: &CurrentShare) -> bool {
    share.state == "ready"
}

fn from_slot(slot: &Slot) -> CurrentShare {
    CurrentShare {
        generation: slot.generation,
        delivery_id: slot.delivery_id.clone(),
        state: slot.state.clone(),
        error: slot.error.clone(),
        text: String::new(),
        items: vec![],
        attachments: vec![],
        manifest_hash: String::new(),
    }
}

fn matches(share: &CurrentShare, generation: u64, delivery_id: &str) -> bool {
    share.generation == generation && share.delivery_id == delivery_id
}

fn share_operation_ids(share: &CurrentShare) -> Vec<String> {
    share
        .items
        .iter()
        .map(|item| format!("share_{}_{}", share.delivery_id, item.item_id))
        .collect()
}

fn share_attachment_hashes(share: &CurrentShare) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut hashes = Vec::new();
    for hash in share
        .attachments
        .iter()
        .chain(share.items.iter().filter_map(|i| i.attachment.as_ref()))
        .filter_map(|a| a.hash.as_deref())
        .chain(share.items.iter().map(|item| item.sha256.as_str()))
    {
        if super::utils::is_valid_cas_hash(hash) {
            let normalized = hash.to_ascii_lowercase();
            if seen.insert(normalized.clone()) {
                hashes.push(normalized);
            }
        }
    }
    hashes
}

async fn discard_unreferenced_share_hashes<R: tauri::Runtime>(
    app: &AppHandle<R>,
    db: &DbState,
    state: &ShareInboxState,
    hashes: Vec<String>,
) {
    for hash in hashes {
        if let Err(error) =
            super::file_manager::discard_staged_attachment_for_app(app, db, state, &hash).await
        {
            log::warn!("Cannot reclaim unreferenced share attachment {hash}: {error}");
        }
    }
}

#[derive(Clone)]
struct AndroidOwnerSnapshot {
    observed_slot: Option<Slot>,
    owner_id: Option<String>,
}

fn acquisition_interrupted(
    root: &Path,
    slot: &Slot,
    android_owner: Option<&AndroidOwnerSnapshot>,
) -> bool {
    if slot.state != "receiving" {
        return false;
    }
    if let Some(snapshot) = android_owner {
        // The native query runs without the DB/slot locks. Its answer can only
        // establish liveness for the identity observed before that query.
        if !snapshot.observed_slot.as_ref().is_some_and(|observed| {
            observed.generation == slot.generation && observed.delivery_id == slot.delivery_id
        }) || snapshot.owner_id.as_deref() == Some(slot.delivery_id.as_str())
        {
            return false;
        }
    }
    match File::options()
        .read(true)
        .write(true)
        .open(root.join(&slot.delivery_id).join("lease.lock"))
    {
        Ok(file) => try_lock_file(&file).is_ok(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

async fn cleanup(root: PathBuf, finished_delivery: Option<String>) -> bool {
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&root) else {
            return false;
        };
        let mut pending = false;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if leaf(&name).is_err() {
                continue;
            }
            let path = entry.path();
            if !entry
                .file_type()
                .is_ok_and(|t| t.is_dir() && !t.is_symlink())
            {
                continue;
            }
            let Ok(slot_guard) = File::options()
                .read(true)
                .write(true)
                .open(root.join("current.lock"))
            else {
                continue;
            };
            if lock_file(&slot_guard).is_err() {
                continue;
            }
            let Ok(latest) = slot(&root) else {
                continue;
            };
            if latest
                .as_ref()
                .is_some_and(|s| s.delivery_id == name && !slot_consumed(s))
                && finished_delivery.as_deref() != Some(&name)
            {
                continue;
            }
            let Ok(lease) = File::options()
                .read(true)
                .write(true)
                .open(path.join("lease.lock"))
            else {
                continue;
            };
            match try_lock_file(&lease) {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    pending = true;
                    continue;
                }
                Err(_) => continue,
            }
            // A live provider/import holds this directory lease. No other generation is touched.
            pending |= std::fs::remove_dir_all(path).is_err();
        }
        pending
    })
    .await
    .unwrap_or(true)
}

async fn cleanup_if_needed(root: PathBuf, state: &ShareInboxState) -> Result<(), String> {
    if state.cleanup_checked.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let pending = cleanup(root, None).await;
    if pending {
        state.cleanup_checked.store(false, Ordering::Release);
    }
    Ok(())
}

async fn cleanup_finished(root: PathBuf, delivery_id: String, state: &ShareInboxState) {
    // A stale read may have claimed the startup scan before it saw this terminal
    // state. The operation that finished the delivery always performs its cleanup.
    state.cleanup_checked.store(true, Ordering::Release);
    if cleanup(root, Some(delivery_id)).await {
        state.cleanup_checked.store(false, Ordering::Release);
    }
}

async fn read_slot(root: &Path) -> Result<Option<Slot>, String> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || slot(&root))
        .await
        .map_err(|error| error.to_string())?
}

async fn locked_slot(
    root: &Path,
    android_owner: Option<&AndroidOwnerSnapshot>,
) -> Result<(File, Option<Slot>, bool, bool), String> {
    let guard = lock(root).await?;
    let root = root.to_owned();
    let android_owner = android_owner.cloned();
    tokio::task::spawn_blocking(move || {
        let source = slot(&root)?;
        let interrupted = source
            .as_ref()
            .is_some_and(|source| acquisition_interrupted(&root, source, android_owner.as_ref()));
        let manifest_exists = source.as_ref().is_some_and(|source| {
            source.state == "ready"
                && root
                    .join(&source.delivery_id)
                    .join("manifest.json")
                    .is_file()
        });
        Ok((guard, source, interrupted, manifest_exists))
    })
    .await
    .map_err(|error| error.to_string())?
}

async fn reconcile_share(
    root: &Path,
    state: &ShareInboxState,
    android_owner: Option<&AndroidOwnerSnapshot>,
) -> Result<(Option<CurrentShare>, Vec<String>, bool), String> {
    let (guard, source, interrupted, manifest_exists) = locked_slot(root, android_owner).await?;
    let previous = state.read_current();
    let Some(mut source) = source else {
        state.write_current(None);
        drop(guard);
        let old_operations = previous
            .as_ref()
            .map(share_operation_ids)
            .unwrap_or_default();
        return Ok((None, old_operations, false));
    };
    if slot_consumed(&source) {
        state.write_current(None);
        drop(guard);
        let old_operations = previous
            .as_ref()
            .map(share_operation_ids)
            .unwrap_or_default();
        return Ok((None, old_operations, false));
    }
    let already_prepared = previous.as_ref().is_some_and(|share| {
        matches(share, source.generation, &source.delivery_id) && share.state == "prepared"
    });
    if source.state == "ready" && !already_prepared && !manifest_exists {
        // Legacy versions left `current.json` in `ready` after deleting the
        // delivery folder on bind/discard. Seal orphaned ready slots cleanly.
        source.state = "consumed".into();
        source.error = None;
        let root_owned = root.to_owned();
        let consumed = source.clone();
        let guard = tokio::task::spawn_blocking(move || {
            write_slot(&root_owned, &consumed)?;
            Ok::<_, String>(guard)
        })
        .await
        .map_err(|error| error.to_string())??;
        state.write_current(None);
        drop(guard);
        let old_operations = previous
            .as_ref()
            .map(share_operation_ids)
            .unwrap_or_default();
        return Ok((None, old_operations, false));
    }
    let guard = if interrupted {
        source.state = "failed".into();
        source.error = Some("分享获取已中断，请从来源应用重新分享".into());
        let root_owned = root.to_owned();
        let failed = source.clone();
        tokio::task::spawn_blocking(move || {
            write_slot(&root_owned, &failed)?;
            Ok::<_, String>(guard)
        })
        .await
        .map_err(|error| error.to_string())??
    } else {
        guard
    };
    let replaced = previous
        .as_ref()
        .filter(|share| !matches(share, source.generation, &source.delivery_id));
    let old_operations = replaced.map(share_operation_ids).unwrap_or_default();
    let new_delivery = previous
        .as_ref()
        .is_none_or(|share| !matches(share, source.generation, &source.delivery_id));
    let mut share = previous
        .filter(|share| matches(share, source.generation, &source.delivery_id))
        .unwrap_or_else(|| from_slot(&source));
    if source.state == "failed" || source.state == "receiving" {
        share.state = source.state;
        share.error = source.error;
    } else if share.state == "receiving" && source.state == "ready" {
        share.state = "ready".into();
    }
    state.write_current(Some(share.clone()));
    drop(guard);
    Ok((Some(share), old_operations, new_delivery))
}

#[tauri::command]
pub async fn read_current_share(
    app: AppHandle,
    state: State<'_, ShareInboxState>,
) -> Result<ShareReadResult, String> {
    let Some(root) = available_root(&app).await? else {
        return Ok(ShareReadResult::Unavailable);
    };
    let Some(observed_slot) = read_slot(&root).await? else {
        state.write_current(None);
        return Ok(ShareReadResult::Available {
            current: None,
            needs_preparation: false,
        });
    };
    if slot_consumed(&observed_slot) {
        state.write_current(None);
        cleanup_if_needed(root, &state).await?;
        return Ok(ShareReadResult::Available {
            current: None,
            needs_preparation: false,
        });
    }
    #[cfg(target_os = "android")]
    let android_owner = if observed_slot.state == "receiving" {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Owner {
            delivery_id: Option<String>,
        }
        let app = app.clone();
        let result: Owner = tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_vcp_mobile::VcpMobileState<tauri::Wry>>()
                .mobile_plugin_handle()?
                .run_mobile_plugin("shareInboxOwner", serde_json::json!({}))
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
        Some(AndroidOwnerSnapshot {
            observed_slot: Some(observed_slot),
            owner_id: result.delivery_id,
        })
    } else {
        Some(AndroidOwnerSnapshot {
            observed_slot: Some(observed_slot),
            owner_id: None,
        })
    };
    #[cfg(not(target_os = "android"))]
    let android_owner: Option<AndroidOwnerSnapshot> = {
        let _ = observed_slot;
        None
    };
    let (mut current, old_operations, new_delivery) =
        reconcile_share(&root, &state, android_owner.as_ref()).await?;
    for operation in old_operations {
        super::file_manager::cancel_attachment_operation(&operation).await;
    }
    if let Some(share) = current.as_mut() {
        refresh_share_attachment_paths(&app, share).await;
    }
    if new_delivery {
        state.cleanup_checked.store(false, Ordering::Release);
    }
    cleanup_if_needed(root, &state).await?;
    let needs_preparation = current.as_ref().is_some_and(needs_preparation);
    Ok(ShareReadResult::Available {
        current: current.map(Box::new),
        needs_preparation,
    })
}

#[tauri::command]
pub async fn prepare_current_share(
    app: AppHandle,
    db: State<'_, DbState>,
    state: State<'_, ShareInboxState>,
    generation: u64,
    delivery_id: String,
) -> Result<CurrentShare, String> {
    let root = root(&app).await?;
    {
        let guard = lock(&root).await?;
        let source = assert_current(&root, generation, &delivery_id)?;
        if slot_consumed(&source) {
            return Err("当前分享已结束或被替换".into());
        }
        state
            .read_current()
            .filter(|s| matches(s, generation, &delivery_id))
            .ok_or("分享已被替换")?;
        drop(guard);
    }
    let folder = root.join(&delivery_id);
    leaf(&delivery_id)?;
    let lease_path = folder.join("lease.lock");
    let lease = tokio::task::spawn_blocking(move || {
        let file = File::options()
            .read(true)
            .write(true)
            .open(lease_path)
            .map_err(|e| e.to_string())?;
        lock_file(&file).map_err(|e| e.to_string())?;
        Ok::<_, String>(file)
    })
    .await
    .map_err(|e| e.to_string())??;
    let path = folder.join("manifest.json");
    if tokio::fs::metadata(&path)
        .await
        .map_err(|e| e.to_string())?
        .len()
        > MAX_MANIFEST
    {
        return Err("分享清单超过限制".into());
    }
    let bytes = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
    let manifest_hash = hex::encode(Sha256::digest(&bytes));
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if manifest.text.len() > MAX_TEXT || manifest.items.len() > 16 {
        return Err("分享内容超过限制".into());
    }
    let total_bytes = manifest
        .items
        .iter()
        .try_fold(0_u64, |total, item| total.checked_add(item.size))
        .ok_or("分享大小溢出")?;
    if total_bytes > 512 * 1024 * 1024 {
        return Err("分享总大小超过 512 MiB".into());
    }
    let mut share = {
        let guard = lock(&root).await?;
        let source = assert_current(&root, generation, &delivery_id)?;
        if slot_consumed(&source) {
            return Err("当前分享已结束或被替换".into());
        }
        let mut share = state
            .read_current()
            .filter(|s| matches(s, generation, &delivery_id))
            .ok_or("分享已被替换")?;
        if source.state != "ready" {
            return Err("当前分享尚未准备完成".into());
        }
        if !share.manifest_hash.is_empty() && share.manifest_hash != manifest_hash {
            return Err("同一分享的内容摘要已变化".into());
        }
        if share.manifest_hash.is_empty() {
            share.text = manifest.text;
            share.items = manifest.items;
            share.manifest_hash = manifest_hash;
            state.write_current(Some(share.clone()));
        }
        drop(guard);
        share
    };
    let mut newly_imported_hashes = Vec::new();
    for index in 0..share.items.len() {
        if let Some(hash) = share.items[index]
            .attachment
            .as_ref()
            .and_then(|a| a.hash.as_deref())
        {
            if super::file_manager::resolve_attachment_cas_file(&app, &db.pool, hash)
                .await
                .is_ok()
            {
                continue;
            }
            share.items[index].attachment = None;
        }
        let item = &share.items[index];
        if item.sha256.is_empty() {
            continue;
        }
        let result = async {
            leaf(&item.item_id)?;
            let guard = lock(&root).await?;
            let source = assert_current(&root, generation, &delivery_id)?;
            if slot_consumed(&source) {
                return Err("当前分享已结束或被替换".into());
            }
            drop(guard);
            let source = tokio::fs::canonicalize(folder.join(&item.item_id))
                .await
                .map_err(|e| e.to_string())?;
            let parent = tokio::fs::canonicalize(&folder)
                .await
                .map_err(|e| e.to_string())?;
            if source.parent() != Some(parent.as_path()) {
                return Err("分享文件超出当前目录".into());
            }
            if tokio::fs::metadata(&source)
                .await
                .map_err(|e| e.to_string())?
                .len()
                != item.size
            {
                return Err("分享文件长度不匹配".into());
            }
            let imported = super::file_manager::import_shared_file(
                &app,
                &db.pool,
                &source,
                item.file_name.clone(),
                Some(item.mime_type.clone()),
                format!("share_{}_{}", delivery_id, item.item_id),
                Some(item.sha256.clone()),
            )
            .await?;
            if imported.hash != item.sha256 {
                return Err("分享文件摘要不匹配".into());
            }
            Ok(Attachment {
                r#type: imported.mime_type,
                src: imported.internal_path.clone(),
                internal_path: imported.internal_path,
                name: imported.name,
                size: imported.size,
                hash: Some(imported.hash),
                status: Some("done".into()),
                thumbnail_path: imported.thumbnail_path,
                extracted_text: imported.extracted_text,
                ..Default::default()
            })
        }
        .await;
        match result {
            Ok(attachment) => {
                if let Some(hash) = attachment.hash.clone() {
                    newly_imported_hashes.push(hash);
                }
                share.items[index].attachment = Some(attachment);
                share.items[index].error = None;
            }
            Err(error) => share.items[index].error = Some(error),
        }
    }
    let prepared = {
        let guard = lock(&root).await?;
        let still_active = assert_current(&root, generation, &delivery_id)
            .ok()
            .filter(|source| !slot_consumed(source))
            .is_some();
        let stored = if still_active {
            state
                .read_current()
                .filter(|s| matches(s, generation, &delivery_id))
        } else {
            None
        };
        let result = match stored {
            Some(mut stored) => {
                stored.items = share.items;
                stored.state = "prepared".into();
                stored.attachments = stored
                    .items
                    .iter()
                    .filter_map(|item| item.attachment.clone())
                    .collect();
                state.write_current(Some(stored.clone()));
                Ok(stored)
            }
            None => Err("当前分享已结束或被替换".to_string()),
        };
        drop(guard);
        result
    };
    drop(lease);
    match prepared {
        Ok(mut stored) => {
            refresh_share_attachment_paths(&app, &mut stored).await;
            Ok(stored)
        }
        Err(error) => {
            discard_unreferenced_share_hashes(&app, &db, &state, newly_imported_hashes).await;
            Err(error)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AndroidSharePayload {
    intent_id: String,
    payload_revision: u64,
    state: String,
    text: String,
    error: Option<String>,
    files: Vec<tauri_plugin_vcp_mobile::system::SharedFileItem>,
}

fn notify_share_changed(app: &AppHandle) {
    let _ = app.emit("vcp-share-inbox-changed", ());
}

enum AndroidAcceptResult {
    Accepted(CurrentShare, Vec<String>),
    AlreadyConsumed,
}

/// A document can request a fresh pull, never resubmit a previously read payload.
/// The command itself owns its continuation after the short intake gate is released.
#[tauri::command]
pub async fn receive_android_share(
    app: AppHandle,
    intake_state: State<'_, ShareInboxState>,
) -> Result<(), String> {
    let root = root(&app).await?;
    let Some((payload, outcome)) =
        pull_and_accept_android(&intake_state, &root, || read_android_share(app.clone())).await?
    else {
        return Ok(());
    };
    let (share, old_operations) = match outcome {
        AndroidAcceptResult::Accepted(share, old_operations) => (share, old_operations),
        AndroidAcceptResult::AlreadyConsumed => {
            acknowledge_android_payload(&app, &payload.intent_id, payload.payload_revision, true)
                .await;
            cleanup_if_needed(root, &intake_state).await?;
            return Ok(());
        }
    };
    intake_state.cleanup_checked.store(false, Ordering::Release);
    // Publish acceptance before any potentially slow native ACK or file work.
    // Consumers read the current record; no delayed command returns its old snapshot.
    notify_share_changed(&app);
    for operation in old_operations {
        super::file_manager::cancel_attachment_operation(&operation).await;
    }
    if payload.state != "ready" {
        acknowledge_android_payload(
            &app,
            &payload.intent_id,
            payload.payload_revision,
            payload.state == "failed",
        )
        .await;
        cleanup_if_needed(root, &intake_state).await?;
        return Ok(());
    }
    let result = finish_android_share(
        app.clone(),
        &intake_state,
        share.generation,
        payload.intent_id.clone(),
        payload.text,
        payload.files,
        payload.payload_revision,
    )
    .await;
    if let Err(error) = result {
        // A replacement can invalidate a slow handoff. Its old failure belongs
        // to that delivery, not to the current share or the replacement document.
        let still_current = {
            let _guard = lock(&root).await?;
            slot(&root)?.is_some_and(|current| {
                current.generation == share.generation
                    && current.delivery_id == payload.intent_id
                    && !slot_consumed(&current)
            })
        };
        if !still_current {
            return Ok(());
        }
        notify_share_changed(&app);
        return Err(error);
    }
    cleanup_if_needed(root, &intake_state).await?;
    Ok(())
}

async fn pull_and_accept_android<F, R>(
    state: &ShareInboxState,
    root: &Path,
    read: F,
) -> Result<Option<(AndroidSharePayload, AndroidAcceptResult)>, String>
where
    F: FnOnce() -> R,
    R: std::future::Future<Output = Result<Option<AndroidSharePayload>, String>>,
{
    // Construct the native read only after acquiring the process-wide gate.
    // A second (including replacement-document) request cannot cache an older
    // payload while a first request is still deciding its acceptance.
    let _intake = state.intake.lock().await;
    let Some(payload) = read().await? else {
        return Ok(None);
    };
    let outcome = accept_android_share(root, state, &payload).await?;
    Ok(Some((payload, outcome)))
}

async fn read_android_share(app: AppHandle) -> Result<Option<AndroidSharePayload>, String> {
    #[cfg(target_os = "android")]
    {
        #[derive(Deserialize)]
        struct Pending {
            payload: Option<AndroidSharePayload>,
        }
        let pending: Pending = tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_vcp_mobile::VcpMobileState<tauri::Wry>>()
                .mobile_plugin_handle()?
                .run_mobile_plugin("readShareInboxPayload", serde_json::json!({}))
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
        Ok(pending.payload)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err("Android 分享快照仅在 Android 中可用".into())
    }
}

async fn acknowledge_android_payload(
    app: &AppHandle,
    delivery_id: &str,
    payload_revision: u64,
    settled: bool,
) {
    #[cfg(target_os = "android")]
    {
        let app = app.clone();
        let delivery_id = delivery_id.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_vcp_mobile::VcpMobileState<tauri::Wry>>()
                .mobile_plugin_handle()?
                .run_mobile_plugin::<serde_json::Value>("acknowledgeShareInboxPayload", serde_json::json!({
                    "ownerId": delivery_id, "payloadRevision": payload_revision, "settled": settled,
                }))
                .map_err(|error| error.to_string())
        })
        .await;
        // The durable record already owns the result. Retaining a pending native
        // snapshot on ACK failure is safe: the next pull sees the committed phase.
        if !matches!(result, Ok(Ok(_))) {
            log::warn!("Android share acknowledgement failed: {result:?}");
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = (app, delivery_id, payload_revision, settled);
}

async fn accept_android_share(
    root: &Path,
    state: &ShareInboxState,
    payload: &AndroidSharePayload,
) -> Result<AndroidAcceptResult, String> {
    let delivery_id = payload.intent_id.clone();
    let error = payload.error.clone();
    leaf(&delivery_id)?;
    if payload.payload_revision == 0
        || !["receiving", "ready", "failed"].contains(&payload.state.as_str())
    {
        return Err("分享快照身份或状态无效".into());
    }
    if payload.text.len() > MAX_TEXT {
        return Err("分享文字超过 1 MiB".into());
    }
    let guard = lock(root).await?;
    let old = slot(root)?;
    let old_record = state.read_current();
    if let Some(existing_slot) = old.as_ref().filter(|s| s.delivery_id == delivery_id) {
        if slot_consumed(existing_slot) {
            drop(guard);
            return Ok(AndroidAcceptResult::AlreadyConsumed);
        }
        let mut current = old_record
            .filter(|share| matches(share, existing_slot.generation, &existing_slot.delivery_id))
            .unwrap_or_else(|| from_slot(existing_slot));
        if let Some(error) = error {
            current.state = "failed".into();
            current.error = Some(error);
            let source = Slot {
                generation: current.generation,
                delivery_id: current.delivery_id.clone(),
                state: "failed".into(),
                error: current.error.clone(),
            };
            write_slot(root, &source)?;
        }
        state.write_current(Some(current.clone()));
        drop(guard);
        return Ok(AndroidAcceptResult::Accepted(current, vec![]));
    }
    let slot = Slot {
        generation: old.map_or(1, |s| s.generation + 1),
        delivery_id: delivery_id.clone(),
        state: if error.is_some() {
            "failed"
        } else {
            "receiving"
        }
        .into(),
        error,
    };
    write_slot(root, &slot)?;
    let mut share = from_slot(&slot);
    share.text = payload.text.clone();
    state.write_current(Some(share.clone()));
    drop(guard);
    let old_operations = old_record
        .as_ref()
        .map(share_operation_ids)
        .unwrap_or_default();
    Ok(AndroidAcceptResult::Accepted(share, old_operations))
}

async fn finish_android_share(
    app: AppHandle,
    state: &ShareInboxState,
    generation: u64,
    delivery_id: String,
    text: String,
    files: Vec<tauri_plugin_vcp_mobile::system::SharedFileItem>,
    payload_revision: u64,
) -> Result<CurrentShare, String> {
    let result = finish_android_share_inner(
        app.clone(),
        state,
        generation,
        delivery_id.clone(),
        text,
        files,
    )
    .await;
    if result
        .as_ref()
        .is_ok_and(|share| share.state != "receiving")
    {
        notify_share_changed(&app);
        acknowledge_android_payload(&app, &delivery_id, payload_revision, true).await;
    } else if let Err(error) = &result {
        // Native acquisition may still remember this owner. Persist the actual failed handoff,
        // so a copy/disk error cannot remain a permanently invisible receiving slot.
        if let Ok(root) = root(&app).await {
            if mark_android_share_failed(&root, state, generation, &delivery_id, error).await {
                notify_share_changed(&app);
                acknowledge_android_payload(&app, &delivery_id, payload_revision, true).await;
            }
        }
    }
    result
}

async fn mark_android_share_failed(
    root: &Path,
    state: &ShareInboxState,
    generation: u64,
    delivery_id: &str,
    error: &str,
) -> bool {
    let Ok(_guard) = lock(root).await else {
        return false;
    };
    let Ok(mut current) = assert_current(root, generation, delivery_id) else {
        return false;
    };
    if current.state == "receiving" {
        current.state = "failed".into();
        current.error = Some(error.to_owned());
        if let Err(failure) = write_slot(root, &current) {
            log::warn!("Cannot persist share acquisition failure: {failure}");
            return false;
        }
        if let Some(mut mem) = state
            .read_current()
            .filter(|share| matches(share, generation, delivery_id))
        {
            mem.state = "failed".into();
            mem.error = current.error.clone();
            state.write_current(Some(mem));
        }
    }
    current.state == "failed"
}

async fn finish_android_share_inner(
    app: AppHandle,
    state: &ShareInboxState,
    generation: u64,
    delivery_id: String,
    text: String,
    files: Vec<tauri_plugin_vcp_mobile::system::SharedFileItem>,
) -> Result<CurrentShare, String> {
    if files.len() > 16 || text.len() > MAX_TEXT {
        return Err("分享内容超过限制".into());
    }
    let root = root(&app).await?;
    let folder = root.join(&delivery_id);
    leaf(&delivery_id)?;
    let guard = lock(&root).await?;
    let source = assert_current(&root, generation, &delivery_id)?;
    if slot_consumed(&source) {
        return Err("当前分享已结束或被替换".into());
    }
    let mut existing = state
        .read_current()
        .filter(|share| matches(share, generation, &delivery_id))
        .unwrap_or_else(|| from_slot(&source));
    if source.state != "receiving" && existing.state == "receiving" {
        existing.state = source.state;
        existing.error = source.error;
        state.write_current(Some(existing.clone()));
        return Ok(existing);
    }
    if existing.state != "receiving" {
        return Ok(existing);
    }
    tokio::fs::create_dir_all(&folder)
        .await
        .map_err(|e| e.to_string())?;
    let lease = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("lease.lock"))
        .map_err(|e| e.to_string())?;
    match try_lock_file(&lease) {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            // A reloaded WebView may request the same snapshot while its old
            // command still owns the copy. Wait without holding the slot lock.
            drop(guard);
            let _lease = tokio::task::spawn_blocking(move || {
                lock_file(&lease).map_err(|error| error.to_string())?;
                Ok::<_, String>(lease)
            })
            .await
            .map_err(|error| error.to_string())??;
            let _guard = lock(&root).await?;
            let source = assert_current(&root, generation, &delivery_id)?;
            if slot_consumed(&source) {
                return Err("当前分享已结束或被替换".into());
            }
            let mut share = state
                .read_current()
                .filter(|share| matches(share, generation, &delivery_id))
                .unwrap_or_else(|| from_slot(&source));
            if share.state == "receiving" {
                share.state = source.state;
                share.error = source.error;
                state.write_current(Some(share.clone()));
            }
            return Ok(share);
        }
        Err(error) => return Err(error.to_string()),
    }
    drop(guard);
    let mut created = Vec::<PathBuf>::new();
    let mut published = false;
    let result = async {
        let mut items = vec![];
        let mut total_bytes = 0_u64;
        for file in files {
            let name = file.file_name.clone();
            let id = uuid::Uuid::new_v4().to_string();
            let app = app.clone();
            let owner = delivery_id.clone();
            let registered = tokio::task::spawn_blocking(move || {
                tauri_plugin_vcp_mobile::system::register_shared_files(app, owner, vec![file])
            })
            .await
            .map_err(|e| e.to_string())?;
            match registered {
                Ok(mut result) if !result.is_empty() => {
                    let file = result.remove(0);
                    let target = folder.join(&id);
                    created.push(target.clone());
                    copy_android_share_file(
                        Path::new(&file.path),
                        &target,
                        &mut total_bytes,
                        file.size,
                    )
                    .await?;
                    items.push(ShareItem {
                        item_id: id,
                        file_name: file.name,
                        mime_type: file.mime,
                        size: file.size,
                        sha256: file.hash,
                        error: None,
                        attachment: None,
                    });
                }
                result => items.push(ShareItem {
                    item_id: id,
                    file_name: name,
                    mime_type: String::new(),
                    size: 0,
                    sha256: String::new(),
                    error: Some(result.err().unwrap_or_else(|| "提供方未返回文件".into())),
                    attachment: None,
                }),
            }
        }
        let manifest = serde_json::json!({"text": text, "items": items});
        created.push(folder.join("manifest.json"));
        tokio::fs::write(
            folder.join("manifest.json"),
            serde_json::to_vec(&manifest).map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
        let guard = lock(&root).await?;
        let mut source = assert_current(&root, generation, &delivery_id)?;
        if slot_consumed(&source) {
            return Err("当前分享已结束或被替换".into());
        }
        let mut share = state
            .read_current()
            .filter(|share| matches(share, generation, &delivery_id))
            .ok_or("当前分享已结束或被替换")?;
        source.state = "ready".into();
        write_slot(&root, &source)?;
        published = true;
        share.state = "ready".into();
        state.write_current(Some(share.clone()));
        drop(guard);
        Ok::<_, String>(share)
    }
    .await;
    if !published {
        for path in created {
            remove_handoff_file(&path).await;
        }
    }
    if let Err(error) = &result {
        mark_android_share_failed(&root, state, generation, &delivery_id, error).await;
    }
    drop(lease);
    result
}

async fn copy_android_share_file(
    source: &Path,
    target: &Path,
    total_bytes: &mut u64,
    size: u64,
) -> Result<(), String> {
    // Once native registration returns, Rust owns this upload on every exit,
    // including a size rejection before the destination is opened.
    let result = async {
        *total_bytes = total_bytes.checked_add(size).ok_or("分享文件大小溢出")?;
        if *total_bytes > 512 * 1024 * 1024 {
            return Err("分享超过 512 MiB".into());
        }
        tokio::fs::copy(source, target)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    .await;
    remove_handoff_file(source).await;
    if result.is_err() {
        remove_handoff_file(target).await;
    }
    result
}

async fn remove_handoff_file(path: &Path) {
    if let Err(error) = tokio::fs::remove_file(path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            log::warn!(
                "Cannot remove share handoff file {}: {error}",
                path.display()
            );
        }
    }
}

async fn allocate_agent_topic_id(
    tx: &mut sqlx::SqliteConnection,
    agent_id: &str,
    mut now: i64,
) -> Result<(String, i64), String> {
    loop {
        let candidate = format!("topic_{now}");
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM topics WHERE owner_type = 'agent' AND owner_id = ? AND topic_id = ?)",
        )
        .bind(agent_id)
        .bind(&candidate)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if !taken {
            return Ok((candidate, now));
        }
        now = now.checked_add(1).ok_or_else(|| "时间戳溢出".to_string())?;
    }
}

#[tauri::command]
pub async fn bind_current_share(
    app: AppHandle,
    db: State<'_, DbState>,
    state: State<'_, ShareInboxState>,
    generation: u64,
    delivery_id: String,
    agent_id: String,
    allow_partial: bool,
) -> Result<ShareHandoff, String> {
    let root = root(&app).await?;
    let mut tx = db.write_transaction("share.bind").await?;
    let guard = lock(&root).await?;
    let mut source = assert_current(&root, generation, &delivery_id)?;
    if slot_consumed(&source) {
        return Err("当前分享已结束或被替换".into());
    }
    let share = state
        .read_current()
        .filter(|s| matches(s, generation, &delivery_id))
        .ok_or("当前分享已结束或被替换")?;
    if share.state != "prepared" {
        return Err("分享内容尚未完成导入".into());
    }
    if !allow_partial && share.items.iter().any(|i| i.error.is_some()) {
        return Err("部分附件失败，请明确选择重试或仅继续成功内容".into());
    }
    if share.text.trim().is_empty() && share.attachments.is_empty() {
        return Err("本次分享没有可继续的文字或附件，请从来源应用重新分享".into());
    }
    let exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE agent_id=? AND deleted_at IS NULL")
            .bind(&agent_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    if exists == 0 {
        return Err("所选助手已不可用，请重新选择".into());
    }
    let (topic, now) =
        allocate_agent_topic_id(&mut tx, &agent_id, super::utils::now_millis()).await?;
    sqlx::query("INSERT INTO topics(topic_id, owner_id, owner_type, title, created_at, updated_at, msg_count, locked, unread, unread_count) VALUES(?,?,'agent',?,?,?,0,1,0,0)")
        .bind(&topic).bind(&agent_id).bind(format!("分享 {}", chrono::Local::now().format("%H:%M:%S"))).bind(now).bind(now)
        .execute(&mut *tx).await.map_err(|e| e.to_string())?;
    HashAggregator::bubble_from_topic(&mut tx, &TopicKey::new("agent", &agent_id, &topic)).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    // Consume the share immediately once the topic is committed; no draft is persisted.
    source.state = "consumed".into();
    source.error = None;
    if let Err(error) = write_slot(&root, &source) {
        log::warn!("Cannot mark share slot consumed after binding topic {topic}: {error}");
    }
    state.write_current(None);
    drop(guard);
    cleanup_finished(root, delivery_id.clone(), &state).await;
    let mut attachments = share.attachments;
    refresh_attachment_slice_paths(&app, &mut attachments).await;
    Ok(ShareHandoff {
        generation,
        delivery_id,
        agent_id,
        topic_id: topic,
        text: share.text,
        attachments,
    })
}

#[tauri::command]
pub async fn discard_current_share(
    app: AppHandle,
    db: State<'_, DbState>,
    state: State<'_, ShareInboxState>,
    generation: u64,
    delivery_id: String,
) -> Result<(), String> {
    let root = root(&app).await?;
    let guard = lock(&root).await?;
    let mut source = assert_current(&root, generation, &delivery_id)?;
    let previous = state.take_if_matches(generation, &delivery_id);
    if !slot_consumed(&source) {
        source.state = "consumed".into();
        source.error = None;
        write_slot(&root, &source)?;
    }
    drop(guard);
    if let Some(share) = previous {
        for operation in share_operation_ids(&share) {
            super::file_manager::cancel_attachment_operation(&operation).await;
        }
        discard_unreferenced_share_hashes(&app, &db, &state, share_attachment_hashes(&share)).await;
    }
    cleanup_finished(root, delivery_id, &state).await;
    Ok(())
}
