use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use tauri::AppHandle;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileBlobRef {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct LocalBlobUpload {
    pub blob: ProfileBlobRef,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobPostAction {
    None,
    ReloadPlugins,
}

#[derive(Debug, Clone)]
pub struct PendingBlobDownload {
    pub sha256: String,
    pub target_path: PathBuf,
    pub post_action: BlobPostAction,
}

#[derive(Debug, Clone)]
pub struct CapturedSection {
    pub payload: Value,
    pub blobs: Vec<LocalBlobUpload>,
}

#[derive(Debug, Default)]
pub struct RestoredSection {
    pub pending_downloads: Vec<PendingBlobDownload>,
    pub reload_plugins: bool,
    pub invalidate_agents_cache: bool,
}

/// Modular contract implemented by every `MobileCloud` data owner.
/// Desktop `vcp_mobile_hub` stores section payloads opaquely (`BTreeMap<String, Value>`),
/// so adding fields or registering new sections requires zero desktop changes.
pub trait ProfileSection: Send + Sync {
    fn key(&self) -> &'static str;

    fn capture(
        &self,
        conn: &rusqlite::Connection,
        app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String>;

    fn restore(
        &self,
        tx: &rusqlite::Transaction<'_>,
        app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String>;
}
