//! Canonical VCP Plugin Manifest & PluginHost DTO contracts.
//!
//! 100% wire-compatible with VCPToolBox's `plugin-manifest.json` specification
//! (`synchronous` | `asynchronous` | `static`, `configSchema`, `capabilities`, `jev`),
//! extended with optional declarative `parameters` for automatic string/JSON coercion
//! and `permissions` declarations for mobile Host API scoping.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn default_manifest_version() -> String {
    "1.0.0".to_string()
}

fn default_plugin_version() -> String {
    "1.0.0".to_string()
}

fn default_author() -> String {
    "User".to_string()
}

fn default_plugin_type() -> String {
    "synchronous".to_string()
}

fn default_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    #[serde(default = "default_manifest_version")]
    pub manifest_version: String,
    pub name: String,
    #[serde(default = "default_plugin_version")]
    pub version: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default = "default_plugin_type")]
    pub plugin_type: String,
    pub entry_point: PluginEntryPoint,
    #[serde(default)]
    pub communication: PluginCommunication,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config_schema: BTreeMap<String, Value>,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jev: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginEntryPoint {
    #[serde(rename = "type")]
    pub kind: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCommunication {
    #[serde(default = "default_protocol")]
    pub protocol: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_secs: Option<u64>,
}

fn default_protocol() -> String {
    "direct".to_string()
}

impl Default for PluginCommunication {
    fn default() -> Self {
        Self {
            protocol: default_protocol(),
            timeout: default_timeout_ms(),
            poll_interval_secs: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCapabilities {
    #[serde(default)]
    pub system_prompt_placeholders: Vec<PluginPlaceholderSpec>,
    #[serde(default)]
    pub invocation_commands: Vec<PluginInvocationCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPlaceholderSpec {
    pub placeholder: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInvocationCommand {
    pub command_identifier: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub example: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<PluginParameterSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginParameterType {
    String,
    Number,
    Integer,
    Boolean,
    Object,
    Array,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginParameterSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: PluginParameterType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginSourceKind {
    Builtin,
    User,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPluginSummary {
    pub name: String,
    pub display_name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub plugin_type: String,
    pub runtime_kind: String,
    pub protocol: String,
    pub source: PluginSourceKind,
    pub enabled: bool,
    pub publishable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub placeholders: Vec<PluginPlaceholderSpec>,
    pub commands: Vec<PluginInvocationCommand>,
    pub permissions: Vec<String>,
    pub config_schema: BTreeMap<String, Value>,
    pub config_values: BTreeMap<String, Value>,
    pub editable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcp_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSourceFiles {
    pub manifest_json: String,
    pub script_filename: String,
    pub script_content: String,
    pub config_values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertUserPluginRequest {
    pub manifest_json: String,
    pub script_filename: String,
    pub script_content: String,
    #[serde(default)]
    pub config_values: BTreeMap<String, Value>,
}

/// Execution provenance passed from Distributed node or Local Chat ToolLoop.
#[derive(Debug, Clone)]
pub struct PluginExecutionContext {
    pub request_id: String,
    pub remote_identity: String,
    pub connection_epoch: u64,
    pub server_id: String,
    pub client_id: String,
    pub vcp_context: Option<Value>,
    pub is_local_chat: bool,
}
