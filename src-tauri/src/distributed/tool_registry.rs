//! Thin Distributed catalog & execution adapter over `PluginHostState`.
//!
//! Keeps `ToolConfigStatus`, `ToolConfigState`, `SessionToolPlan`, and `ToolRegistry`
//! compatible with lifecycle bootstrap/reconciliation while delegating all plugin
//! storage, manifest wire serialization, allowlist persistence, and execution to
//! `crate::vcp_modules::plugin_host::PluginHostState`.

use std::sync::Arc;

use serde_json::value::RawValue;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::vcp_modules::plugin_host::storage::{AllowlistLoadState, AllowlistStatus};
use crate::vcp_modules::plugin_host::types::PluginExecutionContext;
use crate::vcp_modules::plugin_host::PluginHostState;

use super::streaming_scheduler::{StreamingPlan, StreamingPluginSpec};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolConfigStatus {
    pub state: ToolConfigState,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolConfigState {
    Uninitialized,
    Ready,
    RecoveredDisabled,
    PersistenceError,
}

impl From<AllowlistStatus> for ToolConfigStatus {
    fn from(value: AllowlistStatus) -> Self {
        let state = match value.state {
            AllowlistLoadState::Uninitialized => ToolConfigState::Uninitialized,
            AllowlistLoadState::Ready => ToolConfigState::Ready,
            AllowlistLoadState::RecoveredDisabled => ToolConfigState::RecoveredDisabled,
            AllowlistLoadState::PersistenceError => ToolConfigState::PersistenceError,
        };
        Self {
            state,
            message: value.message,
        }
    }
}

pub struct SessionToolPlan {
    pub registration_manifests: Vec<Box<RawValue>>,
    pub streaming: StreamingPlan,
}

pub struct ToolRegistry {
    plugin_host: Arc<PluginHostState>,
}

impl ToolRegistry {
    pub fn new(plugin_host: Arc<PluginHostState>) -> Self {
        Self { plugin_host }
    }

    /// Resolves the active `PluginHostState`: prefers Tauri-managed `PluginHostState`
    /// if registered separately in `lib.rs`, falling back to `self.plugin_host`.
    pub fn resolve_host(&self, app: &AppHandle) -> PluginHostState {
        if let Some(managed) = app.try_state::<PluginHostState>() {
            (*managed).clone()
        } else {
            (*self.plugin_host).clone()
        }
    }

    pub async fn ensure_enabled_config_loaded(&self, app: &AppHandle) -> ToolConfigStatus {
        let host = self.resolve_host(app);
        host.ensure_allowlist_loaded(app).await.into()
    }

    pub async fn persist_and_update_enabled(
        &self,
        app: &AppHandle,
        names: Vec<String>,
    ) -> Result<bool, String> {
        let host = self.resolve_host(app);
        host.update_distributed_enabled_plugins(app, names).await
    }

    pub async fn reset_all_disabled(&self, app: &AppHandle) -> Result<(), String> {
        let host = self.resolve_host(app);
        host.reset_distributed_enabled_plugins(app).await
    }

    pub async fn get_tools_metadata(&self, app: &AppHandle) -> Result<Vec<Value>, String> {
        let host = self.resolve_host(app);
        let summaries = host.list_plugins(app).await?;
        let mut items = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let category = if summary.plugin_type == "static" {
                "streaming"
            } else {
                "oneshot"
            };
            let first_placeholder = summary.placeholders.first().map(|p| p.placeholder.clone());
            let display_name = summary.display_name.clone();

            let mut val = serde_json::to_value(&summary).unwrap_or(Value::Null);
            if let Some(obj) = val.as_object_mut() {
                obj.insert("category".to_string(), json!(category));
                obj.insert("display_name".to_string(), json!(display_name));
                if let Some(ph) = first_placeholder {
                    obj.insert("placeholder".to_string(), json!(ph));
                }
            }
            items.push(val);
        }
        Ok(items)
    }

    pub async fn build_session_plan(&self, app: &AppHandle) -> SessionToolPlan {
        let host = self.resolve_host(app);
        let published = host.build_distributed_registration_snapshot(app).await;

        let mut registration_manifests = Vec::with_capacity(published.len());
        let mut streaming_plugins = Vec::new();

        for (manifest, raw_manifest) in published {
            registration_manifests.push(raw_manifest);
            if manifest.plugin_type == "static" {
                let placeholders: Vec<String> = manifest
                    .capabilities
                    .system_prompt_placeholders
                    .iter()
                    .map(|p| p.placeholder.clone())
                    .collect();
                if !placeholders.is_empty() {
                    streaming_plugins.push(StreamingPluginSpec::from_manifest(
                        manifest.name,
                        placeholders,
                        manifest.communication.poll_interval_secs,
                        host.clone(),
                    ));
                }
            }
        }

        SessionToolPlan {
            registration_manifests,
            streaming: StreamingPlan {
                plugins: streaming_plugins,
            },
        }
    }

    pub async fn execute_with_context(
        &self,
        tool_name: &str,
        args: Value,
        app: &AppHandle,
        context: Option<PluginExecutionContext>,
    ) -> Result<Value, String> {
        let host = self.resolve_host(app);
        host.execute_plugin(app, tool_name, args, context).await
    }

    pub async fn cancel_distributed_request(
        &self,
        app: &AppHandle,
        remote_identity: &str,
        request_id: &str,
    ) {
        let host = self.resolve_host(app);
        host.cancel_distributed_request(app, remote_identity, request_id)
            .await;
    }
}
