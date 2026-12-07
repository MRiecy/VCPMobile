//! Declarative parameter validation, default injection, and VCP text-protocol coercion.
//!
//! VCP `<<<[TOOL_REQUEST]>>>` markers transmit all fields as strings (`"42"`, `"true"`,
//! `"[\"a\",\"b\"]"`). Before passing `args` into a user plugin, this module matches the
//! target `PluginInvocationCommand`, applies defaults, rejects missing required fields,
//! and coerces string scalars/JSON payloads into typed JSON values.

use serde_json::{Number, Value};

use super::types::{
    PluginInvocationCommand, PluginManifest, PluginParameterSpec, PluginParameterType,
};

/// Coerces and validates `raw_args` against the matched command's `parameters` in `manifest`.
pub fn coerce_plugin_arguments(
    manifest: &PluginManifest,
    raw_args: Value,
) -> Result<Value, String> {
    let normalized = if raw_args.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        raw_args
    };

    let Some(command_spec) = select_invocation_command(manifest, &normalized)? else {
        return Ok(normalized);
    };

    if command_spec.parameters.is_empty() {
        return Ok(normalized);
    }

    let mut map = normalized.as_object().cloned().ok_or_else(|| {
        format!(
            "invalid_arguments: 插件 '{}' 参数必须是 JSON 对象",
            manifest.name
        )
    })?;

    for param in &command_spec.parameters {
        let existing = map.get(&param.name).cloned();
        let is_effectively_missing = match &existing {
            None | Some(Value::Null) => true,
            Some(Value::String(s))
                if s.trim().is_empty() && param.param_type != PluginParameterType::String =>
            {
                true
            }
            _ => false,
        };

        if is_effectively_missing {
            if let Some(default_val) = &param.default {
                let coerced_default =
                    coerce_single_value(&param.name, param.param_type, default_val)?;
                map.insert(param.name.clone(), coerced_default);
            } else if param.required {
                return Err(format!(
                    "invalid_arguments: 缺少必填参数 '{}' (期望类型: {})",
                    param.name,
                    type_name(param.param_type)
                ));
            } else {
                map.remove(&param.name);
            }
            continue;
        }

        if let Some(val) = existing {
            let coerced = coerce_single_value(&param.name, param.param_type, &val)?;
            map.insert(param.name.clone(), coerced);
        }
    }

    Ok(Value::Object(map))
}

fn select_invocation_command<'a>(
    manifest: &'a PluginManifest,
    args: &Value,
) -> Result<Option<&'a PluginInvocationCommand>, String> {
    let commands = &manifest.capabilities.invocation_commands;
    if commands.is_empty() {
        return Ok(None);
    }

    if let Some(obj) = args.as_object() {
        if let Some(requested_cmd) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(exact) = commands
                .iter()
                .find(|c| c.command_identifier == requested_cmd)
            {
                return Ok(Some(exact));
            }
            if let Some(ci) = commands
                .iter()
                .find(|c| c.command_identifier.eq_ignore_ascii_case(requested_cmd))
            {
                return Ok(Some(ci));
            }
            if commands.len() > 1 {
                let valid_ids: Vec<&str> = commands
                    .iter()
                    .map(|c| c.command_identifier.as_str())
                    .collect();
                return Err(format!(
                    "invalid_arguments: 未知的插件命令 '{requested_cmd}'（可用命令: {}）",
                    valid_ids.join(", ")
                ));
            }
        }

        if let Some(requested_action) = obj
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(matched) = commands
                .iter()
                .find(|c| c.command_identifier.eq_ignore_ascii_case(requested_action))
            {
                return Ok(Some(matched));
            }
        }
    }

    if commands.len() == 1 {
        return Ok(Some(&commands[0]));
    }

    if let Some(default_cmd) = commands
        .iter()
        .find(|c| c.command_identifier.eq_ignore_ascii_case(&manifest.name))
    {
        return Ok(Some(default_cmd));
    }

    Ok(None)
}

fn coerce_single_value(
    name: &str,
    target_type: PluginParameterType,
    value: &Value,
) -> Result<Value, String> {
    match target_type {
        PluginParameterType::String => match value {
            Value::String(s) => Ok(Value::String(s.clone())),
            Value::Number(n) => Ok(Value::String(n.to_string())),
            Value::Bool(b) => Ok(Value::String(b.to_string())),
            _ => Err(format!(
                "invalid_arguments: 参数 '{name}' 期望 string，实际收到 {}",
                value_kind(value)
            )),
        },

        PluginParameterType::Integer => match value {
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    Ok(Value::Number(n.clone()))
                } else if let Some(f) = n.as_f64() {
                    if f.is_finite()
                        && f.fract() == 0.0
                        && f >= (i64::MIN as f64)
                        && f <= (i64::MAX as f64)
                    {
                        Ok(Value::Number(Number::from(f as i64)))
                    } else {
                        Err(format!(
                            "invalid_arguments: 参数 '{name}' 期望整数 (integer)，实际收到小数 {n}"
                        ))
                    }
                } else {
                    Err(format!("invalid_arguments: 参数 '{name}' 不是合法整数"))
                }
            }
            Value::String(s) => {
                let trimmed = s.trim();
                if let Ok(i) = trimmed.parse::<i64>() {
                    Ok(Value::Number(Number::from(i)))
                } else if let Ok(u) = trimmed.parse::<u64>() {
                    Ok(Value::Number(Number::from(u)))
                } else {
                    Err(format!(
                        "invalid_arguments: 参数 '{name}' 期望整数 (integer)，无法解析 '{trimmed}'"
                    ))
                }
            }
            _ => Err(format!(
                "invalid_arguments: 参数 '{name}' 期望整数 (integer)，实际收到 {}",
                value_kind(value)
            )),
        },

        PluginParameterType::Number => match value {
            Value::Number(n) => Ok(Value::Number(n.clone())),
            Value::String(s) => {
                let trimmed = s.trim();
                if let Ok(i) = trimmed.parse::<i64>() {
                    return Ok(Value::Number(Number::from(i)));
                }
                let parsed = trimmed.parse::<f64>().map_err(|_| {
                    format!(
                        "invalid_arguments: 参数 '{name}' 期望数值 (number)，无法解析 '{trimmed}'"
                    )
                })?;
                let num = Number::from_f64(parsed).ok_or_else(|| {
                    format!("invalid_arguments: 参数 '{name}' 数值超出有限 JSON 范围: '{trimmed}'")
                })?;
                Ok(Value::Number(num))
            }
            _ => Err(format!(
                "invalid_arguments: 参数 '{name}' 期望数值 (number)，实际收到 {}",
                value_kind(value)
            )),
        },

        PluginParameterType::Boolean => match value {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::Number(n) => match n.as_i64() {
                Some(1) => Ok(Value::Bool(true)),
                Some(0) => Ok(Value::Bool(false)),
                _ => Err(format!(
                    "invalid_arguments: 参数 '{name}' 期望布尔值 (boolean)，不支持数值 {n}"
                )),
            },
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(Value::Bool(true)),
                "false" | "0" => Ok(Value::Bool(false)),
                other => Err(format!(
                    "invalid_arguments: 参数 '{name}' 期望布尔值 (true/false)，无法解析 '{other}'"
                )),
            },
            _ => Err(format!(
                "invalid_arguments: 参数 '{name}' 期望布尔值 (boolean)，实际收到 {}",
                value_kind(value)
            )),
        },

        PluginParameterType::Array => match value {
            Value::Array(arr) => Ok(Value::Array(arr.clone())),
            Value::String(s) => {
                let parsed: Value = serde_json::from_str(s.trim()).map_err(|err| {
                    format!(
                        "invalid_arguments: 参数 '{name}' 期望 JSON 数组 (array)，解析失败: {err}"
                    )
                })?;
                if parsed.is_array() {
                    Ok(parsed)
                } else {
                    Err(format!(
                        "invalid_arguments: 参数 '{name}' 期望 JSON 数组 (array)，实际解析为 {}",
                        value_kind(&parsed)
                    ))
                }
            }
            _ => Err(format!(
                "invalid_arguments: 参数 '{name}' 期望数组 (array)，实际收到 {}",
                value_kind(value)
            )),
        },

        PluginParameterType::Object => match value {
            Value::Object(obj) => Ok(Value::Object(obj.clone())),
            Value::String(s) => {
                let parsed: Value = serde_json::from_str(s.trim()).map_err(|err| {
                    format!(
                        "invalid_arguments: 参数 '{name}' 期望 JSON 对象 (object)，解析失败: {err}"
                    )
                })?;
                if parsed.is_object() {
                    Ok(parsed)
                } else {
                    Err(format!(
                        "invalid_arguments: 参数 '{name}' 期望 JSON 对象 (object)，实际解析为 {}",
                        value_kind(&parsed)
                    ))
                }
            }
            _ => Err(format!(
                "invalid_arguments: 参数 '{name}' 期望对象 (object)，实际收到 {}",
                value_kind(value)
            )),
        },
    }
}

fn type_name(param_type: PluginParameterSpecTypeAlias) -> &'static str {
    match param_type {
        PluginParameterType::String => "string",
        PluginParameterType::Number => "number",
        PluginParameterType::Integer => "integer",
        PluginParameterType::Boolean => "boolean",
        PluginParameterType::Object => "object",
        PluginParameterType::Array => "array",
    }
}

type PluginParameterSpecTypeAlias = PluginParameterType;

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[allow(dead_code)]
fn _assert_param_spec_used(_: &PluginParameterSpec) {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::vcp_modules::plugin_host::types::{
        PluginCapabilities, PluginCommunication, PluginEntryPoint,
    };

    fn test_manifest_with_params() -> PluginManifest {
        PluginManifest {
            manifest_version: "1.0.0".to_string(),
            name: "CalcTool".to_string(),
            version: "1.0.0".to_string(),
            display_name: "Calc".to_string(),
            description: "Test".to_string(),
            author: "Test".to_string(),
            plugin_type: "synchronous".to_string(),
            entry_point: PluginEntryPoint {
                kind: "js".to_string(),
                command: "main.js".to_string(),
            },
            communication: PluginCommunication::default(),
            config_schema: BTreeMap::new(),
            capabilities: PluginCapabilities {
                system_prompt_placeholders: vec![],
                invocation_commands: vec![
                    PluginInvocationCommand {
                        command_identifier: "compute".to_string(),
                        description: String::new(),
                        example: String::new(),
                        parameters: vec![
                            PluginParameterSpec {
                                name: "count".to_string(),
                                param_type: PluginParameterType::Integer,
                                required: true,
                                description: String::new(),
                                default: None,
                            },
                            PluginParameterSpec {
                                name: "ratio".to_string(),
                                param_type: PluginParameterType::Number,
                                required: false,
                                description: String::new(),
                                default: Some(json!(1.5)),
                            },
                            PluginParameterSpec {
                                name: "strict".to_string(),
                                param_type: PluginParameterType::Boolean,
                                required: false,
                                description: String::new(),
                                default: Some(json!(false)),
                            },
                            PluginParameterSpec {
                                name: "tags".to_string(),
                                param_type: PluginParameterType::Array,
                                required: false,
                                description: String::new(),
                                default: None,
                            },
                            PluginParameterSpec {
                                name: "meta".to_string(),
                                param_type: PluginParameterType::Object,
                                required: false,
                                description: String::new(),
                                default: None,
                            },
                        ],
                    },
                    PluginInvocationCommand {
                        command_identifier: "echo".to_string(),
                        description: String::new(),
                        example: String::new(),
                        parameters: vec![PluginParameterSpec {
                            name: "text".to_string(),
                            param_type: PluginParameterType::String,
                            required: true,
                            description: String::new(),
                            default: None,
                        }],
                    },
                ],
            },
            jev: None,
            permissions: vec![],
        }
    }

    #[test]
    fn coerces_vcp_string_fields_applies_defaults_and_preserves_extra_fields() {
        let manifest = test_manifest_with_params();
        let raw = json!({
            "command": "compute",
            "count": "42",
            "strict": "true",
            "tags": "[\"alpha\", \"beta\"]",
            "meta": "{\"k\": 99}",
            "maid": "signature-passthrough"
        });

        let coerced = coerce_plugin_arguments(&manifest, raw).expect("coercion succeeds");
        assert_eq!(coerced["count"], json!(42));
        assert_eq!(coerced["ratio"], json!(1.5));
        assert_eq!(coerced["strict"], json!(true));
        assert_eq!(coerced["tags"], json!(["alpha", "beta"]));
        assert_eq!(coerced["meta"], json!({"k": 99}));
        assert_eq!(coerced["maid"], json!("signature-passthrough"));
    }

    #[test]
    fn rejects_missing_required_invalid_types_and_unknown_commands() {
        let manifest = test_manifest_with_params();

        // Missing required 'count'
        let err = coerce_plugin_arguments(&manifest, json!({ "command": "compute" }))
            .expect_err("missing required must fail");
        assert!(err.contains("count"));

        // Invalid integer string
        let err =
            coerce_plugin_arguments(&manifest, json!({ "command": "compute", "count": "3.14" }))
                .expect_err("float for integer must fail");
        assert!(err.contains("count"));

        // Invalid boolean string
        let err = coerce_plugin_arguments(
            &manifest,
            json!({ "command": "compute", "count": 1, "strict": "maybe" }),
        )
        .expect_err("invalid bool must fail");
        assert!(err.contains("strict"));

        // Invalid JSON array (passes JSON object instead of array)
        let err = coerce_plugin_arguments(
            &manifest,
            json!({ "command": "compute", "count": 1, "tags": "{\"not\":\"array\"}" }),
        )
        .expect_err("object for array must fail");
        assert!(err.contains("tags"));

        // Unknown command identifier in multi-command plugin
        let err = coerce_plugin_arguments(&manifest, json!({ "command": "unknownCmd" }))
            .expect_err("unknown command must fail");
        assert!(err.contains("unknownCmd"));
    }
}
