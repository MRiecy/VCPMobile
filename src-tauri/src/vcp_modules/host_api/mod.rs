//! Unified Semantic Host API module for VCPMobile.
//!
//! Exposes a single structured capability surface across In-App domains (`app.*`),
//! cross-platform L0 device telemetry (`device.*`), and Android L1/L2 system takeover
//! (`android.*`), shared by JS plugins, Tauri IPC, and `VCPMobileCLI`.

use std::sync::Arc;

use serde_json::Value;
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

pub mod catalog;
pub mod cli_bridge;
pub mod domain_android;
pub mod domain_app;
pub mod domain_device;
pub mod router;
pub mod types;

pub use cli_bridge::HostApiCliBridge;
pub use types::*;

/// Process-wide Host API state holding the lazily-started CLI loopback HTTP bridge.
pub struct HostApiState {
    cli_bridge: Mutex<Option<Arc<HostApiCliBridge>>>,
}

impl HostApiState {
    pub fn new() -> Self {
        Self {
            cli_bridge: Mutex::new(None),
        }
    }
}

impl Default for HostApiState {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the complete catalog of all Unified Semantic Host APIs.
pub fn get_catalog() -> Vec<HostApiCatalogEntry> {
    catalog::build_catalog()
}

/// Dispatches a Unified Semantic Host API call and returns a structured response envelope.
pub async fn dispatch(app: &AppHandle, request: HostApiCallRequest) -> HostApiCallResponse {
    router::dispatch_request(app, request).await
}

/// Ensures the localhost loopback HTTP bridge is running and registered into `MobileCliRuntimeState`.
pub async fn ensure_cli_bridge_installed(app: &AppHandle) -> Result<(), String> {
    if app.try_state::<HostApiState>().is_none() {
        app.manage(HostApiState::new());
    }
    let host_state = app.state::<HostApiState>();
    let mut guard = host_state.cli_bridge.lock().await;
    let bridge = match guard.as_ref() {
        Some(existing) => Arc::clone(existing),
        None => {
            let started = HostApiCliBridge::start(app.clone()).await?;
            log::info!(
                "[HostApi] CLI loopback bridge listening on {}",
                started.endpoint_url()
            );
            *guard = Some(Arc::clone(&started));
            started
        }
    };
    drop(guard);

    if let Some(cli_state) = app.try_state::<crate::vcp_modules::cli::MobileCliRuntimeState>() {
        let trait_obj: Arc<dyn crate::vcp_modules::cli::native_bridge::CliNativeBridge> = bridge;
        cli_state.set_native_bridge(trait_obj).await;
    }
    Ok(())
}

#[tauri::command]
pub async fn get_host_api_catalog() -> Result<Vec<HostApiCatalogEntry>, String> {
    Ok(get_catalog())
}

#[tauri::command]
pub async fn call_host_api(
    app: AppHandle,
    request: HostApiCallRequest,
) -> Result<HostApiCallResponse, String> {
    Ok(dispatch(&app, request).await)
}

#[tauri::command]
pub async fn get_android_takeover_status(app: AppHandle) -> Result<Value, String> {
    Ok(domain_android::get_consolidated_takeover_status(&app).await)
}

#[tauri::command]
pub async fn open_android_takeover_settings(app: AppHandle, target: String) -> Result<(), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("target 不能为空".to_string());
    }
    tauri_plugin_vcp_mobile::takeover::open_takeover_settings(&app, trimmed).await
}
