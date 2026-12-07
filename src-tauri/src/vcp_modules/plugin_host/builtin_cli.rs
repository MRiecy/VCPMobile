//! Built-in `VCPMobileCLI` adapter for `PluginHostState`.
//!
//! Per architecture mandate, `VCPMobileCLI` is the ONLY built-in plugin.
//! All protocol validation, job ledger idempotency, and PRoot container lifecycle
//! remain owned by `crate::vcp_modules::cli`.

use std::collections::BTreeMap;

use serde_json::value::RawValue;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use crate::vcp_modules::cli::manifest::{
    serialize_vcp_mobile_cli_manifest, vcp_mobile_cli_manifest, VCP_MOBILE_CLI_TOOL_NAME,
};
use crate::vcp_modules::cli::protocol::{
    validate_distributed_vcp_cli_args, validate_structured_vcp_cli_action, VcpCliAction,
    VcpCliProtocolError,
};
use crate::vcp_modules::cli::result::project_vcp_plugin_outcome;
use crate::vcp_modules::cli::runtime::{ExecuteVcpMobileCliRequest, MobileCliRuntimeState};

use super::manifest::render_vcp_tool_prompt;
use super::types::{
    InstalledPluginSummary, PluginCapabilities, PluginCommunication, PluginEntryPoint,
    PluginExecutionContext, PluginInvocationCommand, PluginManifest, PluginSourceKind,
};

const MAX_REQUEST_ID_BYTES: usize = 128;
const MAX_REMOTE_IDENTITY_BYTES: usize = 256;

pub fn is_builtin_cli_name(name: &str) -> bool {
    name == VCP_MOBILE_CLI_TOOL_NAME
}

/// Converts the canonical `VcpMobileCliManifest` into `PluginManifest`.
pub fn builtin_cli_plugin_manifest() -> PluginManifest {
    let canonical = vcp_mobile_cli_manifest();
    PluginManifest {
        manifest_version: canonical.manifest_version,
        name: canonical.name,
        version: canonical.version,
        display_name: canonical.display_name,
        description: canonical.description,
        author: canonical.author,
        plugin_type: canonical.plugin_type,
        entry_point: PluginEntryPoint {
            kind: canonical.entry_point.kind,
            command: canonical.entry_point.command,
        },
        communication: PluginCommunication {
            protocol: canonical.communication.protocol,
            timeout: canonical.communication.timeout,
            poll_interval_secs: None,
        },
        config_schema: BTreeMap::new(),
        capabilities: PluginCapabilities {
            system_prompt_placeholders: Vec::new(),
            invocation_commands: canonical
                .capabilities
                .invocation_commands
                .into_iter()
                .map(|cmd| PluginInvocationCommand {
                    command_identifier: cmd.command_identifier,
                    description: cmd.description,
                    example: cmd.example,
                    parameters: Vec::new(),
                })
                .collect(),
        },
        jev: None,
        permissions: Vec::new(),
    }
}

/// Builds the exact canonical JSON `RawValue` for Distributed `register_tools`.
pub fn builtin_cli_wire_manifest() -> Result<Box<RawValue>, String> {
    let canonical = serialize_vcp_mobile_cli_manifest()
        .map_err(|error| format!("cannot serialize canonical VCPMobileCLI manifest: {error}"))?;
    RawValue::from_string(canonical)
        .map_err(|error| format!("cannot build canonical VCPMobileCLI manifest: {error}"))
}

/// Evaluates platform and managed state availability for UI summaries.
pub fn builtin_cli_availability(app: &AppHandle) -> (bool, Option<String>) {
    if !cfg!(target_os = "android") {
        return (
            false,
            Some("VCPMobileCLI 仅支持 Android PRoot 容器运行时".to_string()),
        );
    }
    if app.try_state::<MobileCliRuntimeState>().is_none() {
        return (false, Some("VCPMobileCLI 运行时状态尚未挂载".to_string()));
    }
    (true, None)
}

/// Builds `InstalledPluginSummary` for the single built-in `VCPMobileCLI` plugin.
pub fn builtin_cli_summary(app: &AppHandle, enabled: bool) -> InstalledPluginSummary {
    let manifest = builtin_cli_plugin_manifest();
    let vcp_prompt = Some(render_vcp_tool_prompt(&manifest));
    let manifest_json = serialize_vcp_mobile_cli_manifest().ok();
    let (publishable, unavailable_reason) = builtin_cli_availability(app);
    InstalledPluginSummary {
        name: manifest.name,
        display_name: manifest.display_name,
        version: manifest.version,
        description: manifest.description,
        author: manifest.author,
        plugin_type: manifest.plugin_type,
        runtime_kind: manifest.entry_point.kind,
        protocol: manifest.communication.protocol,
        source: PluginSourceKind::Builtin,
        enabled,
        publishable,
        unavailable_reason,
        placeholders: manifest.capabilities.system_prompt_placeholders,
        commands: manifest.capabilities.invocation_commands,
        permissions: manifest.permissions,
        config_schema: BTreeMap::new(),
        config_values: BTreeMap::new(),
        editable: false,
        vcp_prompt,
        manifest_json,
    }
}

/// Ensures the Android ProcessHost & Alpine assets are provisioned before Distributed registration.
pub async fn ensure_builtin_cli_publishable(app: &AppHandle) -> Result<bool, String> {
    if !cfg!(target_os = "android") {
        return Ok(false);
    }
    let runtime = app.try_state::<MobileCliRuntimeState>().ok_or_else(|| {
        "runtime_unavailable: managed VCPMobileCLI Runtime is missing".to_string()
    })?;
    runtime.ensure_ready_for_registration(app).await?;
    Ok(true)
}

/// Deterministic Distributed operation ID for idempotent `requestId` replay and `cancel_tool`.
pub fn distributed_cli_operation_id(remote_identity: &str, request_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(remote_identity.as_bytes());
    hasher.update([0]);
    hasher.update(request_id.as_bytes());
    format!("dist:{}", hex::encode(hasher.finalize()))
}

fn distributed_cli_session_id(remote_identity: &str) -> String {
    format!(
        "dist-session:{}",
        hex::encode(Sha256::digest(remote_identity.as_bytes()))
    )
}

/// Fire-and-forget cancellation for Distributed `cancel_tool`.
pub async fn cancel_distributed_cli_operation(
    app: &AppHandle,
    remote_identity: &str,
    request_id: &str,
) -> Result<(), String> {
    let Some(runtime) = app.try_state::<MobileCliRuntimeState>() else {
        return Ok(());
    };
    let operation_id = distributed_cli_operation_id(remote_identity, request_id);
    runtime.cancel_operation(app, &operation_id).await
}

/// Executes `VCPMobileCLI` from either Distributed WS (`!is_local_chat`), Local Chat ToolLoop
/// (`is_local_chat == true`), or local UI debug test (`context.is_none()`).
pub async fn execute_builtin_cli(
    app: &AppHandle,
    args: Value,
    context: Option<PluginExecutionContext>,
) -> Result<Value, String> {
    if !cfg!(target_os = "android") {
        return Err("runtime_unavailable: VCPMobileCLI 需要 Android 容器运行时".to_string());
    }

    let is_local = context.as_ref().is_none_or(|ctx| ctx.is_local_chat);
    let (operation_id, session_id) = if is_local {
        let session = if context.is_some() {
            "local-chat".to_string()
        } else {
            "local-debug".to_string()
        };
        (format!("local:{}", Uuid::new_v4()), Some(session))
    } else {
        let ctx = context.ok_or_else(|| {
            "invalid_request: authenticated Distributed execution context is required".to_string()
        })?;
        validate_distributed_context(&ctx)?;
        (
            distributed_cli_operation_id(&ctx.remote_identity, &ctx.request_id),
            Some(distributed_cli_session_id(&ctx.remote_identity)),
        )
    };

    let normalized_args = if is_local && args.is_null() {
        serde_json::json!({ "action": "list" })
    } else {
        args
    };

    let action = parse_cli_action(&normalized_args, is_local)?;

    let runtime = app.try_state::<MobileCliRuntimeState>().ok_or_else(|| {
        "runtime_unavailable: managed VCPMobileCLI Runtime is missing".to_string()
    })?;
    let response = runtime
        .execute(
            app,
            ExecuteVcpMobileCliRequest {
                operation_id: operation_id.clone(),
                action,
                session_id,
            },
        )
        .await
        .map_err(|error| format!("internal_error: Runtime execution failed: {error}"))?;
    if response.operation_id != operation_id {
        return Err("internal_error: Runtime response operation identity mismatch".to_string());
    }
    project_vcp_plugin_outcome(response.envelope)
}

fn parse_cli_action(args: &Value, allow_structured: bool) -> Result<VcpCliAction, String> {
    if allow_structured {
        if let Ok(structured) = serde_json::from_value::<VcpCliAction>(args.clone()) {
            return validate_structured_vcp_cli_action(structured).map_err(format_protocol_error);
        }
    }
    validate_distributed_vcp_cli_args(args)
        .map(|validated| validated.action)
        .map_err(format_protocol_error)
}

fn validate_distributed_context(context: &PluginExecutionContext) -> Result<(), String> {
    if context.request_id.is_empty() || context.request_id.len() > MAX_REQUEST_ID_BYTES {
        return Err("invalid_request: requestId must contain 1..=128 UTF-8 bytes".to_string());
    }
    if context.remote_identity.is_empty()
        || context.remote_identity.len() > MAX_REMOTE_IDENTITY_BYTES
        || !context.remote_identity.is_ascii()
    {
        return Err("invalid_request: remote identity must be bounded non-empty ASCII".to_string());
    }
    if context.connection_epoch == 0 || context.server_id.is_empty() || context.client_id.is_empty()
    {
        return Err("remote_disconnected: Distributed ACK identity is incomplete".to_string());
    }
    Ok(())
}

fn format_protocol_error(error: VcpCliProtocolError) -> String {
    format!("{}: {error}", error.code.as_str())
}
