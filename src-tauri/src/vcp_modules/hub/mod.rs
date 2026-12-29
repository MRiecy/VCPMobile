//! VChat Private Cloud Hub client subsystem (Step 1 read-only sync, streaming
//! bulk cache, continuous-range paginator, and `/ws-hub` connection FSM).

pub mod apply;
pub mod bulk;
pub mod client;
pub mod manager;
pub mod paginator;
pub mod types;

#[allow(unused_imports)] // Exposed for M1.4 chat_window / chat_navigation / search wiring
pub use manager::{
    hub_cancel_bulk_cache, hub_get_bulk_progress, hub_get_status, hub_start_bulk_cache,
    hub_test_connection, ActiveTopicView, HubConnectionManager,
};
#[allow(unused_imports)] // Exposed for M1.4 chat_window / chat_navigation wiring
pub use paginator::{EnsureOutcome, HubPaginator, WindowEnsureMode};
#[allow(unused_imports)] // Exposed for M1.4 UI / search wiring
pub use types::{
    HubBulkProgress, HubBulkStatus, HubConnectionState, HubConnectionTestResult, HubSearchCursor,
    HubSearchItem, HubSearchRequest, HubSearchResponse, HubStatusSnapshot, LoadedRange,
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
