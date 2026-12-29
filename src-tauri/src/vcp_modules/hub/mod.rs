//! VChat Private Cloud Hub client subsystem (Step 1 read-only sync, streaming
//! bulk cache, continuous-range paginator, `/ws-hub` connection FSM,
//! Step 2 post-send attachment upload + on-demand download,
//! Step 3 Unified Outbox + online single-chat + SurfaceSpec, and
//! Step 4 online group-chat / JEV + entities / archive / branch).

pub mod apply;
pub mod attachments;
pub mod bulk;
pub mod client;
pub mod manager;
pub mod outbox;
pub mod paginator;
pub mod stream_bridge;
pub mod surface;
pub mod types;

#[allow(unused_imports)] // Exposed for IPC & chat wiring
pub use manager::{
    hub_cancel_bulk_cache, hub_download_attachment, hub_get_bulk_progress, hub_get_cache_summary,
    hub_get_status, hub_start_bulk_cache, hub_sync_now, hub_test_connection, ActiveTopicView,
    HubConnectionManager,
};
#[allow(unused_imports)] // Exposed for IPC commands.rs
pub use outbox::{
    hub_clear_rejected_outbox, hub_get_outbox_status, hub_retry_rejected_outbox, OutboxEngine,
    OutboxFlushError, OutboxOpType,
};
#[allow(unused_imports)] // Exposed for chat_window / chat_navigation wiring
pub use paginator::{EnsureOutcome, HubPaginator, WindowEnsureMode};
#[allow(unused_imports)] // Exposed for stream_bridge & online chat
pub use stream_bridge::{HubStreamBridge, HubTurnOutcome};
#[allow(unused_imports)] // Exposed for UI / search / attachment / outbox wiring
pub use types::{
    HubAttachmentDownloadProgress, HubAttachmentDownloadResult, HubAttachmentUploadResponse,
    HubAttachmentUploadTarget, HubBulkProgress, HubBulkStatus, HubCacheSummary, HubConnectionState,
    HubConnectionTestResult, HubOutboxItemDto, HubOutboxRejectedEvent, HubOutboxStatusDto,
    HubSearchCursor, HubSearchItem, HubSearchRequest, HubSearchResponse, HubStatusSnapshot,
    HubTurnForkedEvent, LoadedRange,
};

use crate::vcp_modules::infra::settings_manager::HubConfig;
use tauri::{AppHandle, Manager};

pub async fn reconcile_hub_settings(app: &AppHandle, config: HubConfig) {
    if let Some(manager) = app.try_state::<HubConnectionManager>() {
        manager.reconcile_settings(app, config).await;
    }
}

pub async fn start_hub_manager(app: &AppHandle, config: HubConfig) {
    if let Some(manager) = app.try_state::<HubConnectionManager>() {
        manager.start(app.clone(), config).await;
    }
}

pub async fn get_hub_status_snapshot(app: &AppHandle) -> HubStatusSnapshot {
    match app.try_state::<HubConnectionManager>() {
        Some(manager) => manager.snapshot().await,
        None => HubStatusSnapshot::default(),
    }
}
