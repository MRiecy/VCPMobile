// distributed/mod.rs
// Distributed WebSocket transport and thin IPC entry points delegating plugin
// catalog, allowlist, and execution to `vcp_modules::plugin_host::PluginHostState`.

pub mod client;
mod streaming_scheduler;
pub mod tool_registry;
pub mod types;

use std::sync::Arc;

use client::DistributedClient;
use tauri::State;
use tokio::sync::RwLock;

use crate::vcp_modules::plugin_host::PluginHostState;

/// Managed state for the distributed node. Registered via `app.manage()` in `lib.rs`.
pub struct DistributedState {
    /// Serializes settings reconciliation with lifecycle suspension.
    /// Lock order: Settings runtime reconciliation -> this lock -> client lifecycle.
    pub reconciliation: tokio::sync::Mutex<()>,
    pub client: RwLock<DistributedClient>,
    pub registry: Arc<tool_registry::ToolRegistry>,
}

impl Default for DistributedState {
    fn default() -> Self {
        Self::new()
    }
}

impl DistributedState {
    pub fn with_plugin_host(plugin_host: Arc<PluginHostState>) -> Self {
        let registry = Arc::new(tool_registry::ToolRegistry::new(plugin_host));
        Self {
            reconciliation: tokio::sync::Mutex::new(()),
            client: RwLock::new(DistributedClient::new()),
            registry,
        }
    }

    pub fn new() -> Self {
        Self::with_plugin_host(Arc::new(PluginHostState::new()))
    }
}

// ============================================================
// Tauri commands — entry points registered in commands.rs
// ============================================================

/// Get current distributed node status.
#[tauri::command]
pub async fn get_distributed_status(
    state: State<'_, DistributedState>,
) -> Result<types::DistributedStatus, String> {
    let client = state.client.read().await;
    Ok(client.get_status().await)
}

/// Get the complete installed plugin catalog for Distributed display.
#[tauri::command]
pub async fn get_registered_tools_metadata(
    app: tauri::AppHandle,
    state: State<'_, DistributedState>,
) -> Result<Vec<crate::vcp_modules::plugin_host::InstalledPluginSummary>, String> {
    state.registry.get_tools_metadata(&app).await
}

/// Expose Distributed plugin allowlist load and persistence status.
#[tauri::command]
pub async fn get_distributed_tool_config_status(
    app: tauri::AppHandle,
    state: State<'_, DistributedState>,
) -> Result<tool_registry::ToolConfigStatus, String> {
    Ok(state.registry.ensure_enabled_config_loaded(&app).await)
}

/// Persist the explicit enabled-plugin allowlist and re-register if connected.
#[tauri::command]
pub async fn update_enabled_tools(
    app: tauri::AppHandle,
    state: State<'_, DistributedState>,
    enabled_names: Vec<String>,
) -> Result<(), String> {
    let changed = state
        .registry
        .persist_and_update_enabled(&app, enabled_names)
        .await?;

    if changed {
        let client = state.client.read().await;
        if client.is_running().await {
            client.reconfigure_tools().await;
        }
    }
    Ok(())
}

/// Explicit recovery entry: atomically persist and apply an empty allowlist.
#[tauri::command]
pub async fn reset_distributed_tools_disabled(
    app: tauri::AppHandle,
    state: State<'_, DistributedState>,
) -> Result<(), String> {
    state.registry.reset_all_disabled(&app).await?;
    let client = state.client.read().await;
    if client.is_running().await {
        client.reconfigure_tools().await;
    }
    Ok(())
}

/// Execute an installed plugin locally by name with optional JSON arguments (UI debug test).
#[tauri::command]
pub async fn execute_distributed_tool(
    app: tauri::AppHandle,
    state: State<'_, DistributedState>,
    name: String,
    args: Option<serde_json::Value>,
) -> Result<String, String> {
    let effective_args = args.unwrap_or(serde_json::Value::Null);
    let res = state
        .registry
        .execute_with_context(&name, effective_args, &app, None)
        .await?;
    match res {
        serde_json::Value::String(s) => Ok(s),
        other => serde_json::to_string_pretty(&other).or_else(|_| Ok(other.to_string())),
    }
}

/// Trigger immediate reconnect of the distributed client.
#[tauri::command]
pub async fn reconnect_distributed_client(
    state: State<'_, DistributedState>,
) -> Result<(), String> {
    let client = state.client.read().await;
    client.trigger_reconnect().await;
    Ok(())
}
