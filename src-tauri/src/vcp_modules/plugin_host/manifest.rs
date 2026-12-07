//! Canonical VCP `PluginManifest` validation, VCPToolBox wire serialization,
//! local chat `<<<[TOOL_REQUEST]>>>` prompt rendering, and Host API permission checks.

use serde_json::value::RawValue;
use serde_json::{json, Map, Value};

use super::types::{
    PluginInvocationCommand, PluginManifest, PluginParameterSpec, PluginParameterType,
};

const MAX_PLUGIN_NAME_LEN: usize = 64;
const MAX_COMMAND_ID_LEN: usize = 64;

pub const VALID_PLUGIN_TYPES: &[&str] = &["synchronous", "asynchronous", "static"];
pub const JS_RUNTIME_KINDS: &[&str] = &["js", "quickjs", "javascript"];
pub const STDIO_RUNTIME_KINDS: &[&str] = &["nodejs", "python", "shell", "binary", "stdio"];
pub const VALID_PROTOCOLS: &[&str] = &["direct", "stdio", "http", "mobile"];

/// Returns true if `name` matches `^[A-Za-z0-9_-]{1,64}$`.
pub fn is_valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PLUGIN_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validates a relative script filename / path inside a plugin directory (no `..`, no root, no drive prefix).
pub fn validate_safe_relative_script_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("插件入口脚本文件名不能为空".to_string());
    }
    if trimmed.contains('\0') {
        return Err("插件入口脚本路径不能包含空字节 (NUL)".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains(':') {
        return Err(format!("插件入口脚本必须是相对路径，非法路径: '{trimmed}'"));
    }
    let normalized = trimmed.replace('\\', "/");
    let mut parts = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            return Err(format!("插件入口脚本路径包含空段或 '.': '{trimmed}'"));
        }
        if segment == ".." {
            return Err(format!("插件入口脚本路径禁止包含 '..': '{trimmed}'"));
        }
        if segment
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(format!("插件入口脚本路径包含非法字符: '{trimmed}'"));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err("插件入口脚本文件名不能为空".to_string());
    }
    Ok(parts.join("/"))
}

/// Validates and normalizes a `PluginManifest`.
pub fn validate_plugin_manifest(raw: &PluginManifest) -> Result<PluginManifest, String> {
    let mut manifest = raw.clone();

    manifest.name = manifest.name.trim().to_string();
    if !is_valid_plugin_name(&manifest.name) {
        return Err(format!(
            "插件名称 '{}' 非法：必须为 1..=64 位 ASCII 字母、数字、下划线或连字符 (^[A-Za-z0-9_-]{{1,64}}$)",
            manifest.name
        ));
    }

    if manifest.manifest_version.trim().is_empty() {
        manifest.manifest_version = "1.0.0".to_string();
    } else {
        manifest.manifest_version = manifest.manifest_version.trim().to_string();
    }

    if manifest.version.trim().is_empty() {
        manifest.version = "1.0.0".to_string();
    } else {
        manifest.version = manifest.version.trim().to_string();
    }

    if manifest.display_name.trim().is_empty() {
        manifest.display_name = manifest.name.clone();
    } else {
        manifest.display_name = manifest.display_name.trim().to_string();
    }

    manifest.description = manifest.description.trim().to_string();
    if manifest.author.trim().is_empty() {
        manifest.author = "User".to_string();
    } else {
        manifest.author = manifest.author.trim().to_string();
    }

    manifest.plugin_type = manifest.plugin_type.trim().to_ascii_lowercase();
    if !VALID_PLUGIN_TYPES.contains(&manifest.plugin_type.as_str()) {
        return Err(format!(
            "不支持的 pluginType '{}'：必须为 synchronous、asynchronous 或 static",
            manifest.plugin_type
        ));
    }

    manifest.entry_point.kind = manifest.entry_point.kind.trim().to_ascii_lowercase();
    manifest.entry_point.command = manifest.entry_point.command.trim().to_string();
    if manifest.entry_point.kind.is_empty() {
        return Err("entryPoint.type 不能为空".to_string());
    }
    if manifest.entry_point.command.is_empty() {
        return Err("entryPoint.command 不能为空".to_string());
    }

    if manifest.communication.protocol.trim().is_empty() {
        manifest.communication.protocol =
            if STDIO_RUNTIME_KINDS.contains(&manifest.entry_point.kind.as_str()) {
                "stdio".to_string()
            } else if manifest.entry_point.kind == "http" {
                "http".to_string()
            } else {
                "direct".to_string()
            };
    } else {
        manifest.communication.protocol =
            manifest.communication.protocol.trim().to_ascii_lowercase();
    }

    if !VALID_PROTOCOLS.contains(&manifest.communication.protocol.as_str()) {
        return Err(format!(
            "不支持的 communication.protocol '{}'：必须为 direct、stdio、http 或 mobile",
            manifest.communication.protocol
        ));
    }

    let is_http = manifest.communication.protocol == "http" || manifest.entry_point.kind == "http";
    let is_js = JS_RUNTIME_KINDS.contains(&manifest.entry_point.kind.as_str())
        && manifest.communication.protocol != "stdio"
        && !is_http;
    let is_stdio = manifest.communication.protocol == "stdio"
        || STDIO_RUNTIME_KINDS.contains(&manifest.entry_point.kind.as_str());
    let is_mobile_native = manifest.entry_point.kind == "mobile";

    if !is_http && !is_js && !is_stdio && !is_mobile_native {
        return Err(format!(
            "不支持的 entryPoint.type '{}'：支持 js/quickjs/javascript、nodejs/python/shell/binary/stdio 或 http",
            manifest.entry_point.kind
        ));
    }

    if is_http {
        let parsed = url::Url::parse(&manifest.entry_point.command).map_err(|err| {
            format!(
                "HTTP 插件 entryPoint.command 必须是合法 URL ('{}'): {err}",
                manifest.entry_point.command
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "HTTP 插件 URL 协议必须为 http 或 https，实际为 '{}'",
                parsed.scheme()
            ));
        }
    } else if is_js {
        manifest.entry_point.command =
            validate_safe_relative_script_path(&manifest.entry_point.command)?;
    } else if is_stdio {
        validate_stdio_command(&manifest.entry_point.command)?;
    }

    if manifest.communication.timeout == 0 {
        manifest.communication.timeout = 30_000;
    }

    // Capabilities validation
    if manifest.plugin_type == "static"
        && manifest.capabilities.system_prompt_placeholders.is_empty()
    {
        return Err(
            "static 类型插件必须在 capabilities.systemPromptPlaceholders 中至少声明一个占位符"
                .to_string(),
        );
    }

    for item in &mut manifest.capabilities.system_prompt_placeholders {
        item.placeholder = item.placeholder.trim().to_string();
        if item.placeholder.is_empty() || item.placeholder.contains('\0') {
            return Err("systemPromptPlaceholders 中的 placeholder 不能为空".to_string());
        }
    }

    for cmd in &mut manifest.capabilities.invocation_commands {
        cmd.command_identifier = cmd.command_identifier.trim().to_string();
        if cmd.command_identifier.is_empty()
            || cmd.command_identifier.len() > MAX_COMMAND_ID_LEN
            || cmd.command_identifier.contains('\0')
        {
            return Err(format!(
                "invocationCommands.commandIdentifier '{}' 非法：长度须为 1..={MAX_COMMAND_ID_LEN}",
                cmd.command_identifier
            ));
        }
        let mut seen_params = std::collections::HashSet::new();
        for param in &mut cmd.parameters {
            param.name = param.name.trim().to_string();
            if param.name.is_empty() || param.name.contains('\0') {
                return Err(format!(
                    "命令 '{}' 的参数名不能为空",
                    cmd.command_identifier
                ));
            }
            if !seen_params.insert(param.name.clone()) {
                return Err(format!(
                    "命令 '{}' 包含重复参数声明 '{}'",
                    cmd.command_identifier, param.name
                ));
            }
        }
    }

    manifest.permissions = manifest
        .permissions
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();

    Ok(manifest)
}

fn validate_stdio_command(command: &str) -> Result<(), String> {
    if command.contains('\0') || command.contains('\n') || command.contains('\r') {
        return Err("stdio 插件 entryPoint.command 不能包含换行或空字节".to_string());
    }
    for token in command.split_whitespace() {
        let normalized = token.replace('\\', "/");
        if normalized == ".."
            || normalized.starts_with("../")
            || normalized.ends_with("/..")
            || normalized.contains("/../")
        {
            return Err(format!(
                "stdio 插件 entryPoint.command 禁止包含路径穿越 '..': '{command}'"
            ));
        }
    }
    Ok(())
}

/// Resolves the primary editable script filename for a user plugin manifest.
pub fn resolve_primary_script_filename(manifest: &PluginManifest) -> Option<String> {
    if manifest.communication.protocol == "http" || manifest.entry_point.kind == "http" {
        return None;
    }
    let cmd = manifest.entry_point.command.trim();
    if let Ok(rel) = validate_safe_relative_script_path(cmd) {
        if !rel.contains(' ') {
            return Some(rel);
        }
    }
    // Desktop VCPToolBox style e.g. "node index.js" or "python3 main.py"
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    for token in tokens.iter().rev() {
        if token.starts_with('-') {
            continue;
        }
        if let Ok(rel) = validate_safe_relative_script_path(token) {
            return Some(rel);
        }
    }
    None
}

/// Checks whether a plugin with `declared_permissions` is allowed to invoke `method` via `vcp.call`.
///
/// Rules:
/// - If `declared_permissions` is non-empty, `method` must match at least one declared pattern
///   (`"*"`, exact `"device.clipboard"`, wildcard `"device.*"`, or prefix `"device.clipboard"` matching `"device.clipboard.read"`).
/// - If `declared_permissions` is empty, L0 APIs (`app.*`, `device.*`) are allowed, while L1/L2
///   system/root APIs (`android.*`) require explicit declaration in `manifest.permissions`.
pub fn check_host_api_permission(
    declared_permissions: &[String],
    method: &str,
) -> Result<(), String> {
    let trimmed = method.trim();
    if trimmed.is_empty() {
        return Err("invalid_request: Host API method 不能为空".to_string());
    }

    if declared_permissions.is_empty() {
        if trimmed == "android" || trimmed.starts_with("android.") {
            return Err(format!(
                "permission_denied: 调用 L1/L2 系统级 API '{trimmed}' 必须在 plugin-manifest.json 的 permissions 中显式声明（如 \"{trimmed}\" 或 \"android.*\"）"
            ));
        }
        return Ok(());
    }

    let allowed = declared_permissions
        .iter()
        .any(|pattern| permission_pattern_matches(pattern, trimmed));
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "permission_denied: 插件未在 permissions 中声明调用 '{trimmed}' 的权限（已声明: [{}]）",
            declared_permissions.join(", ")
        ))
    }
}

fn permission_pattern_matches(pattern: &str, method: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    if pat == "*" {
        return true;
    }
    if pat == method {
        return true;
    }
    if let Some(prefix) = pat.strip_suffix(".*") {
        return method == prefix
            || (method.starts_with(prefix) && method.as_bytes().get(prefix.len()) == Some(&b'.'));
    }
    // Domain prefix match: declaring "device.clipboard" grants "device.clipboard.read" / "device.clipboard.write"
    method.starts_with(pat) && method.as_bytes().get(pat.len()) == Some(&b'.')
}

fn param_type_label(param_type: PluginParameterType) -> &'static str {
    match param_type {
        PluginParameterType::String => "string",
        PluginParameterType::Number => "number",
        PluginParameterType::Integer => "integer",
        PluginParameterType::Boolean => "boolean",
        PluginParameterType::Object => "object",
        PluginParameterType::Array => "array",
    }
}

fn sample_value_for_param(param: &PluginParameterSpec) -> String {
    if let Some(default_val) = &param.default {
        return match default_val {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    }
    match param.param_type {
        PluginParameterType::String => format!("<{}>", param.name),
        PluginParameterType::Number => "1.0".to_string(),
        PluginParameterType::Integer => "1".to_string(),
        PluginParameterType::Boolean => "true".to_string(),
        PluginParameterType::Object => "{\"key\":\"value\"}".to_string(),
        PluginParameterType::Array => "[\"item\"]".to_string(),
    }
}

fn needs_command_field(manifest: &PluginManifest, cmd: &PluginInvocationCommand) -> bool {
    manifest.capabilities.invocation_commands.len() > 1
        || (cmd.command_identifier != manifest.name && !cmd.command_identifier.is_empty())
}

/// Generates a standard VCP `<<<[TOOL_REQUEST]>>>` example block with `「始」「末」` delimiters.
pub fn build_auto_invocation_example(
    manifest: &PluginManifest,
    cmd: &PluginInvocationCommand,
) -> String {
    let mut lines = Vec::new();
    lines.push("<<<[TOOL_REQUEST]>>>".to_string());
    let mut fields = Vec::new();
    fields.push(format!("tool_name:「始」{}「末」", manifest.name));
    if needs_command_field(manifest, cmd) {
        fields.push(format!("command:「始」{}「末」", cmd.command_identifier));
    }
    for param in &cmd.parameters {
        fields.push(format!(
            "{}:「始」{}「末」",
            param.name,
            sample_value_for_param(param)
        ));
    }
    for (idx, field) in fields.iter().enumerate() {
        if idx + 1 < fields.len() {
            lines.push(format!("{field},"));
        } else {
            lines.push(field.clone());
        }
    }
    lines.push("<<<[END_TOOL_REQUEST]>>>".to_string());
    lines.join("\n")
}

/// Generates a standard VCP command description from declarative `parameters`.
pub fn build_auto_invocation_description(
    manifest: &PluginManifest,
    cmd: &PluginInvocationCommand,
) -> String {
    let mut out = String::new();
    let header_desc = if !manifest.description.trim().is_empty() {
        manifest.description.trim()
    } else {
        manifest.display_name.trim()
    };
    out.push_str(&format!(
        "{} ({}) — {}\n参数说明:\n",
        manifest.name, cmd.command_identifier, header_desc
    ));
    for param in &cmd.parameters {
        let req_tag = if param.required { "必填" } else { "可选" };
        let default_note = param
            .default
            .as_ref()
            .map(|d| format!(", 默认={d}"))
            .unwrap_or_default();
        let desc = if param.description.trim().is_empty() {
            ""
        } else {
            param.description.trim()
        };
        if desc.is_empty() {
            out.push_str(&format!(
                "- {} ({}, {}{})\n",
                param.name,
                param_type_label(param.param_type),
                req_tag,
                default_note
            ));
        } else {
            out.push_str(&format!(
                "- {} ({}, {}{}): {}\n",
                param.name,
                param_type_label(param.param_type),
                req_tag,
                default_note,
                desc
            ));
        }
    }
    out.push_str("\n调用格式:\n");
    out.push_str(&build_auto_invocation_example(manifest, cmd));
    out
}

/// Builds the full-fidelity VCPToolBox wire JSON for `register_tools`, preserving
/// `manifestVersion`, `name`, `version`, `displayName`, `description`, `author`,
/// `pluginType`, `entryPoint`, `communication`, `configSchema`, `capabilities`, and `jev`.
///
/// Auto-fills `invocationCommands[].description` / `example` with standard
/// `<<<[TOOL_REQUEST]>>>` `「始」「末」` blocks ONLY when the author omitted them
/// and provided declarative `parameters`.
pub fn build_vcp_wire_manifest_value(manifest: &PluginManifest) -> Value {
    let display_name = if manifest.display_name.trim().is_empty() {
        &manifest.name
    } else {
        &manifest.display_name
    };

    let placeholders: Vec<Value> = manifest
        .capabilities
        .system_prompt_placeholders
        .iter()
        .map(|p| {
            json!({
                "placeholder": p.placeholder,
                "description": p.description,
            })
        })
        .collect();

    let commands: Vec<Value> = manifest
        .capabilities
        .invocation_commands
        .iter()
        .map(|cmd| {
            let description = if cmd.description.trim().is_empty() && !cmd.parameters.is_empty() {
                build_auto_invocation_description(manifest, cmd)
            } else {
                cmd.description.clone()
            };
            let example = if cmd.example.trim().is_empty() && !cmd.parameters.is_empty() {
                build_auto_invocation_example(manifest, cmd)
            } else {
                cmd.example.clone()
            };
            let mut cmd_map = Map::new();
            cmd_map.insert(
                "commandIdentifier".to_string(),
                Value::String(cmd.command_identifier.clone()),
            );
            cmd_map.insert("description".to_string(), Value::String(description));
            cmd_map.insert("example".to_string(), Value::String(example));
            if !cmd.parameters.is_empty() {
                if let Ok(params_val) = serde_json::to_value(&cmd.parameters) {
                    cmd_map.insert("parameters".to_string(), params_val);
                }
            }
            Value::Object(cmd_map)
        })
        .collect();

    let mut comm_map = Map::new();
    comm_map.insert(
        "protocol".to_string(),
        Value::String(manifest.communication.protocol.clone()),
    );
    comm_map.insert(
        "timeout".to_string(),
        Value::Number(manifest.communication.timeout.into()),
    );
    if let Some(interval) = manifest.communication.poll_interval_secs {
        comm_map.insert(
            "pollIntervalSecs".to_string(),
            Value::Number(interval.into()),
        );
    }

    let mut root = Map::new();
    root.insert(
        "manifestVersion".to_string(),
        Value::String(manifest.manifest_version.clone()),
    );
    root.insert("name".to_string(), Value::String(manifest.name.clone()));
    root.insert(
        "version".to_string(),
        Value::String(manifest.version.clone()),
    );
    root.insert(
        "displayName".to_string(),
        Value::String(display_name.clone()),
    );
    root.insert(
        "description".to_string(),
        Value::String(manifest.description.clone()),
    );
    root.insert("author".to_string(), Value::String(manifest.author.clone()));
    root.insert(
        "pluginType".to_string(),
        Value::String(manifest.plugin_type.clone()),
    );
    root.insert(
        "entryPoint".to_string(),
        json!({
            "type": manifest.entry_point.kind,
            "command": manifest.entry_point.command,
        }),
    );
    root.insert("communication".to_string(), Value::Object(comm_map));
    if !manifest.config_schema.is_empty() {
        if let Ok(schema_val) = serde_json::to_value(&manifest.config_schema) {
            root.insert("configSchema".to_string(), schema_val);
        }
    }
    root.insert(
        "capabilities".to_string(),
        json!({
            "systemPromptPlaceholders": placeholders,
            "invocationCommands": commands,
        }),
    );
    if let Some(jev) = &manifest.jev {
        root.insert("jev".to_string(), jev.clone());
    }

    Value::Object(root)
}

/// Serializes `PluginManifest` into a `Box<RawValue>` ready for VCPToolBox `register_tools`.
pub fn serialize_for_vcp_registration(manifest: &PluginManifest) -> Result<Box<RawValue>, String> {
    let wire_value = build_vcp_wire_manifest_value(manifest);
    let serialized = serde_json::to_string(&wire_value)
        .map_err(|err| format!("序列化 VCP 插件注册清单失败: {err}"))?;
    RawValue::from_string(serialized).map_err(|err| format!("构造 VCP 插件 RawValue 失败: {err}"))
}

/// Renders clean VCP tool instructions and `<<<[TOOL_REQUEST]>>>` examples for local chat injection.
pub fn render_vcp_tool_prompt(manifest: &PluginManifest) -> String {
    let display_name = if manifest.display_name.trim().is_empty() {
        &manifest.name
    } else {
        &manifest.display_name
    };

    let mut sections = Vec::new();
    sections.push(format!("### 工具: {display_name} (`{}`)", manifest.name));
    if !manifest.description.trim().is_empty() {
        sections.push(manifest.description.trim().to_string());
    }

    if manifest.capabilities.invocation_commands.is_empty() {
        if manifest.plugin_type != "static" {
            sections.push(format!(
                "调用示例:\n<<<[TOOL_REQUEST]>>>\ntool_name:「始」{}「末」\n<<<[END_TOOL_REQUEST]>>>",
                manifest.name
            ));
        }
        return sections.join("\n\n");
    }

    for cmd in &manifest.capabilities.invocation_commands {
        let description = if cmd.description.trim().is_empty() && !cmd.parameters.is_empty() {
            build_auto_invocation_description(manifest, cmd)
        } else if !cmd.description.trim().is_empty() {
            cmd.description.trim().to_string()
        } else {
            format!("命令标识符: `{}`", cmd.command_identifier)
        };

        let example = if cmd.example.trim().is_empty() && !cmd.parameters.is_empty() {
            build_auto_invocation_example(manifest, cmd)
        } else if !cmd.example.trim().is_empty() {
            cmd.example.trim().to_string()
        } else {
            build_auto_invocation_example(manifest, cmd)
        };

        if description.contains("<<<[TOOL_REQUEST]>>>") && cmd.example.trim().is_empty() {
            sections.push(description);
        } else {
            sections.push(format!("{description}\n\n示例:\n{example}"));
        }
    }

    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::vcp_modules::plugin_host::types::{
        PluginCapabilities, PluginCommunication, PluginEntryPoint, PluginPlaceholderSpec,
    };

    fn sample_js_manifest() -> PluginManifest {
        PluginManifest {
            manifest_version: "1.0.0".to_string(),
            name: "WeatherLookup".to_string(),
            version: "1.2.3".to_string(),
            display_name: "天气查询".to_string(),
            description: "查询指定城市的实时天气".to_string(),
            author: "Tester".to_string(),
            plugin_type: "synchronous".to_string(),
            entry_point: PluginEntryPoint {
                kind: "js".to_string(),
                command: "main.js".to_string(),
            },
            communication: PluginCommunication {
                protocol: "direct".to_string(),
                timeout: 15_000,
                poll_interval_secs: None,
            },
            config_schema: BTreeMap::from([(
                "apiKey".to_string(),
                json!({ "type": "string", "default": "demo" }),
            )]),
            capabilities: PluginCapabilities {
                system_prompt_placeholders: vec![],
                invocation_commands: vec![PluginInvocationCommand {
                    command_identifier: "WeatherLookup".to_string(),
                    description: String::new(),
                    example: String::new(),
                    parameters: vec![
                        PluginParameterSpec {
                            name: "city".to_string(),
                            param_type: PluginParameterType::String,
                            required: true,
                            description: "城市名称".to_string(),
                            default: None,
                        },
                        PluginParameterSpec {
                            name: "days".to_string(),
                            param_type: PluginParameterType::Integer,
                            required: false,
                            description: "预报天数".to_string(),
                            default: Some(json!(3)),
                        },
                    ],
                }],
            },
            jev: Some(json!({ "mode": "observer", "priority": 2 })),
            permissions: vec!["device.clipboard".to_string(), "app.*".to_string()],
        }
    }

    #[test]
    fn validates_identifier_plugin_type_and_path_safety() {
        let valid = validate_plugin_manifest(&sample_js_manifest()).expect("valid manifest");
        assert_eq!(valid.name, "WeatherLookup");

        let mut bad_name = sample_js_manifest();
        bad_name.name = "bad name!".to_string();
        assert!(validate_plugin_manifest(&bad_name).is_err());

        let mut bad_type = sample_js_manifest();
        bad_type.plugin_type = "streaming".to_string();
        assert!(validate_plugin_manifest(&bad_type).is_err());

        let mut traversal = sample_js_manifest();
        traversal.entry_point.command = "../secret.js".to_string();
        assert!(validate_plugin_manifest(&traversal).is_err());

        let mut static_without_placeholder = sample_js_manifest();
        static_without_placeholder.plugin_type = "static".to_string();
        assert!(validate_plugin_manifest(&static_without_placeholder).is_err());

        static_without_placeholder
            .capabilities
            .system_prompt_placeholders
            .push(PluginPlaceholderSpec {
                placeholder: "{{WeatherNow}}".to_string(),
                description: "当前天气".to_string(),
            });
        assert!(validate_plugin_manifest(&static_without_placeholder).is_ok());
    }

    #[test]
    fn wire_serialization_preserves_full_vcp_fields_and_autofills_only_when_omitted() {
        let manifest = sample_js_manifest();
        let wire = build_vcp_wire_manifest_value(&manifest);

        assert_eq!(wire["manifestVersion"], "1.0.0");
        assert_eq!(wire["name"], "WeatherLookup");
        assert_eq!(wire["version"], "1.2.3");
        assert_eq!(wire["displayName"], "天气查询");
        assert_eq!(wire["author"], "Tester");
        assert_eq!(wire["pluginType"], "synchronous");
        assert_eq!(wire["entryPoint"]["type"], "js");
        assert_eq!(wire["entryPoint"]["command"], "main.js");
        assert_eq!(wire["communication"]["protocol"], "direct");
        assert_eq!(wire["communication"]["timeout"], 15_000);
        assert_eq!(wire["configSchema"]["apiKey"]["default"], "demo");
        assert_eq!(wire["jev"]["mode"], "observer");

        let auto_desc = wire["capabilities"]["invocationCommands"][0]["description"]
            .as_str()
            .expect("auto description");
        let auto_example = wire["capabilities"]["invocationCommands"][0]["example"]
            .as_str()
            .expect("auto example");
        assert!(auto_desc.contains("city (string, 必填)"));
        assert!(auto_example.contains("<<<[TOOL_REQUEST]>>>"));
        assert!(auto_example.contains("tool_name:「始」WeatherLookup「末」"));
        assert!(auto_example.contains("days:「始」3「末」"));

        // When author provided explicit description/example, do NOT overwrite them!
        let mut explicit = sample_js_manifest();
        explicit.capabilities.invocation_commands[0].description = "Custom Desc".to_string();
        explicit.capabilities.invocation_commands[0].example = "Custom Example".to_string();
        let explicit_wire = build_vcp_wire_manifest_value(&explicit);
        assert_eq!(
            explicit_wire["capabilities"]["invocationCommands"][0]["description"],
            "Custom Desc"
        );
        assert_eq!(
            explicit_wire["capabilities"]["invocationCommands"][0]["example"],
            "Custom Example"
        );

        // When author omitted both description/example AND parameters, keep empty strings untouched!
        let mut bare = sample_js_manifest();
        bare.capabilities.invocation_commands[0].parameters.clear();
        let bare_wire = build_vcp_wire_manifest_value(&bare);
        assert_eq!(
            bare_wire["capabilities"]["invocationCommands"][0]["description"],
            ""
        );
        assert_eq!(
            bare_wire["capabilities"]["invocationCommands"][0]["example"],
            ""
        );
    }

    #[test]
    fn enforces_host_api_permission_scoping_and_l1_l2_android_gate() {
        // Empty permissions: L0 allowed, android.* L1/L2 rejected
        assert!(check_host_api_permission(&[], "device.clipboard.read").is_ok());
        assert!(check_host_api_permission(&[], "app.diary.list").is_ok());
        assert!(check_host_api_permission(&[], "android.root.exec").is_err());
        assert!(check_host_api_permission(&[], "android.accessibility.tree").is_err());

        // Non-empty permissions: strict prefix / wildcard matching
        let perms = vec![
            "device.clipboard".to_string(),
            "app.*".to_string(),
            "android.shizuku.exec".to_string(),
        ];
        assert!(check_host_api_permission(&perms, "device.clipboard").is_ok());
        assert!(check_host_api_permission(&perms, "device.clipboard.write").is_ok());
        assert!(check_host_api_permission(&perms, "app.chat.listTopics").is_ok());
        assert!(check_host_api_permission(&perms, "android.shizuku.exec").is_ok());
        assert!(check_host_api_permission(&perms, "device.location").is_err());
        assert!(check_host_api_permission(&perms, "android.root.exec").is_err());

        // Wildcard "*" grants all
        assert!(check_host_api_permission(&["*".to_string()], "android.root.exec").is_ok());
    }
}
