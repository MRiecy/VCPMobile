//! Unified Hub Control Port for `lifecycle_manager`, `lifecycle_controller`,
//! `lifecycle_reconciler`, and `settings_manager`.

use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::types::{HubActivityItem, HubStatusSnapshot};
use crate::vcp_modules::infra::settings_manager::HubConfig;
use tauri::{AppHandle, Manager};

pub struct HubControlPort;

impl HubControlPort {
    /// Synchronous cold-start config seed called in `lifecycle_manager::bootstrap`
    /// BEFORE `CoreStatus::Ready` so `standaloneMode` is authoritative before any UI write.
    pub fn seed_initial_config(app: &AppHandle, config: HubConfig) {
        if let Some(runtime) = app.try_state::<HubRuntime>() {
            runtime.seed_initial_config(app, config);
        }
    }

    /// Reconcile Hub runtime configuration (used by both startup reconciler and settings updates).
    pub async fn apply_config(app: &AppHandle, config: HubConfig) {
        if let Some(runtime) = app.try_state::<HubRuntime>() {
            runtime.apply_config(app, config).await;
        }
    }

    /// Latest status snapshot (carrying monotonic `statusRevision` and live `bulk` progress).
    pub fn status_snapshot(app: &AppHandle) -> HubStatusSnapshot {
        match app.try_state::<HubRuntime>() {
            Some(runtime) => runtime.status_snapshot(),
            None => HubStatusSnapshot::default(),
        }
    }

    /// Latest active remote generation list for `SystemSnapshot.hubActivities`.
    pub fn activities_snapshot(app: &AppHandle) -> Vec<HubActivityItem> {
        match app.try_state::<HubRuntime>() {
            Some(runtime) => runtime.emitter().latest_activities(),
            None => Vec::new(),
        }
    }

    /// Replay cached status snapshot & active remote generations upon returning to foreground.
    pub fn replay_on_foreground(app: &AppHandle) {
        if let Some(runtime) = app.try_state::<HubRuntime>() {
            runtime.emitter().replay_on_foreground(app);
        }
    }
}
