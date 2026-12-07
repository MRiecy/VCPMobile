//! Android PRoot Alpine `stdio` Plugin Bridge.
//!
//! Stages user `stdio` plugins (`nodejs`, `python`, `shell`, `binary`, `stdio`)
//! into `<cli_workspace>/.vcp_plugins/<PluginName>/` and executes them through
//! `MobileCliRuntimeState`, passing `args` via `stdin` and `VCP_PLUGIN_ARGS`
//! environment variable (matching desktop VCPToolBox `stdio` conventions).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::Value;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use crate::vcp_modules::cli::protocol::{
    VcpCliAction, MAX_BOUNDED_READ_BYTES, MAX_POLL_WAIT_MS, MIN_TIMEOUT_MS,
};
use crate::vcp_modules::cli::result::{VcpCliJobResult, VcpCliJobState, VcpCliResultEnvelope};
use crate::vcp_modules::cli::runtime::{ExecuteVcpMobileCliRequest, MobileCliRuntimeState};

use super::js_engine::normalize_static_poll_output;
use super::manifest::validate_safe_relative_script_path;
use super::storage::KV_FILENAME;
use super::types::PluginManifest;

pub const PROOT_UNAVAILABLE_NON_ANDROID: &str =
    "PRoot stdio 插件仅支持 Android 容器运行时；双端通用插件请使用 JS 引擎";

const MAX_STDIO_TIMEOUT_MS: u64 = 120_000;

/// Checks platform and runtime readiness for `stdio` plugins.
pub fn proot_stdio_availability(app: &AppHandle) -> (bool, Option<String>) {
    if !cfg!(target_os = "android") {
        return (false, Some(PROOT_UNAVAILABLE_NON_ANDROID.to_string()));
    }
    if app.try_state::<MobileCliRuntimeState>().is_none() {
        return (false, Some("Android PRoot CLI 运行时未挂载".to_string()));
    }
    (true, None)
}

/// Ensures PRoot runtime is provisioned before publishing a `stdio` plugin to Distributed server.
pub async fn ensure_proot_stdio_publishable(app: &AppHandle) -> Result<bool, String> {
    if !cfg!(target_os = "android") {
        return Ok(false);
    }
    let Some(runtime) = app.try_state::<MobileCliRuntimeState>() else {
        return Ok(false);
    };
    runtime.ensure_ready_for_registration(app).await?;
    Ok(true)
}

/// Executes a `synchronous` or `asynchronous` PRoot `stdio` plugin.
pub async fn execute_proot_stdio_plugin(
    app: &AppHandle,
    manifest: &PluginManifest,
    plugin_dir: &Path,
    config_values: &BTreeMap<String, Value>,
    args: Value,
) -> Result<Value, String> {
    run_proot_stdio_inner(app, manifest, plugin_dir, config_values, args, "execute").await
}

/// Polls a `static` PRoot `stdio` plugin and normalizes stdout into placeholder mappings.
pub async fn poll_proot_stdio_static_plugin(
    app: &AppHandle,
    manifest: &PluginManifest,
    plugin_dir: &Path,
    config_values: &BTreeMap<String, Value>,
) -> Result<HashMap<String, String>, String> {
    let raw = run_proot_stdio_inner(
        app,
        manifest,
        plugin_dir,
        config_values,
        serde_json::json!({}),
        "poll",
    )
    .await?;
    normalize_static_poll_output(manifest, raw)
}

async fn run_proot_stdio_inner(
    app: &AppHandle,
    manifest: &PluginManifest,
    plugin_dir: &Path,
    config_values: &BTreeMap<String, Value>,
    args: Value,
    mode: &str,
) -> Result<Value, String> {
    if !cfg!(target_os = "android") {
        return Err(PROOT_UNAVAILABLE_NON_ANDROID.to_string());
    }

    let cli_runtime = app
        .try_state::<MobileCliRuntimeState>()
        .ok_or_else(|| "Android PRoot CLI 运行时未挂载".to_string())?;

    let (workspace_root, _) = cli_runtime.workspace_root(app).await?;
    let plugin_name = manifest.name.clone();
    let src_dir = plugin_dir.to_path_buf();
    let staged_host_dir = workspace_root.join(".vcp_plugins").join(&plugin_name);

    tokio::task::spawn_blocking(move || sync_plugin_directory(&src_dir, &staged_host_dir))
        .await
        .map_err(|err| format!("同步 stdio 插件工作区任务失败: {err}"))??;

    let timeout_ms = manifest
        .communication
        .timeout
        .clamp(MIN_TIMEOUT_MS, MAX_STDIO_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    let bash_command = build_stdio_bash_wrapper(manifest, config_values, &args, mode)?;
    let guest_cwd = format!("/workspace/.vcp_plugins/{}", manifest.name);
    let run_op_id = format!("plugin-stdio:{}:{}", manifest.name, Uuid::new_v4());

    let initial = cli_runtime
        .execute(
            app,
            ExecuteVcpMobileCliRequest {
                operation_id: run_op_id,
                action: VcpCliAction::Run {
                    command: bash_command,
                    description: Some(format!("VCP Plugin {} ({mode})", manifest.name)),
                    cwd: Some(guest_cwd),
                    timeout_ms: Some(timeout_ms),
                    run_in_background: Some(false),
                },
                session_id: Some("plugin-host-stdio".to_string()),
            },
        )
        .await?;

    let mut job = extract_job_from_envelope(&manifest.name, initial.envelope)?;
    while is_non_terminal_state(job.state) {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let cancel_op = format!("plugin-stdio-cancel:{}", Uuid::new_v4());
            let _ = cli_runtime
                .execute(
                    app,
                    ExecuteVcpMobileCliRequest {
                        operation_id: cancel_op,
                        action: VcpCliAction::Cancel {
                            job_id: job.id.clone(),
                        },
                        session_id: Some("plugin-host-stdio".to_string()),
                    },
                )
                .await;
            return Err(format!(
                "stdio 插件 '{}' 执行超时 ({}ms)",
                manifest.name, timeout_ms
            ));
        };

        let wait_ms = (remaining.as_millis() as u64).clamp(100, MAX_POLL_WAIT_MS);
        let poll_op = format!("plugin-stdio-poll:{}", Uuid::new_v4());
        let polled = cli_runtime
            .execute(
                app,
                ExecuteVcpMobileCliRequest {
                    operation_id: poll_op,
                    action: VcpCliAction::Poll {
                        job_id: job.id.clone(),
                        cursor: None,
                        max_output_bytes: Some(MAX_BOUNDED_READ_BYTES),
                        wait_ms: Some(wait_ms),
                    },
                    session_id: Some("plugin-host-stdio".to_string()),
                },
            )
            .await?;
        job = extract_job_from_envelope(&manifest.name, polled.envelope)?;
    }

    parse_completed_stdio_job(&manifest.name, &job)
}

fn is_non_terminal_state(state: VcpCliJobState) -> bool {
    matches!(
        state,
        VcpCliJobState::Queued
            | VcpCliJobState::Starting
            | VcpCliJobState::Running
            | VcpCliJobState::Stopping
    )
}

fn extract_job_from_envelope(
    plugin_name: &str,
    envelope: VcpCliResultEnvelope,
) -> Result<VcpCliJobResult, String> {
    match envelope {
        VcpCliResultEnvelope::Success { result } => result
            .job
            .ok_or_else(|| format!("stdio 插件 '{plugin_name}' 未返回有效进程作业记录")),
        VcpCliResultEnvelope::Error { error, code, .. } => Err(format!(
            "stdio 插件 '{plugin_name}' 容器执行失败 ({}): {}",
            code.as_str(),
            error
        )),
    }
}

pub fn parse_stdio_stdout_payload(plugin_name: &str, stdout: &str) -> Result<Value, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Value::String(String::new()));
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if let Some(obj) = parsed.as_object() {
            if let Some(status) = obj.get("status").and_then(Value::as_str) {
                if status.eq_ignore_ascii_case("error") {
                    let err_msg = obj
                        .get("error")
                        .or_else(|| obj.get("message"))
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_else(|| format!("stdio 插件 '{plugin_name}' 返回错误状态"));
                    return Err(err_msg);
                }
                if status.eq_ignore_ascii_case("success") {
                    if let Some(res) = obj.get("result") {
                        return Ok(res.clone());
                    }
                }
            }
        }
        return Ok(parsed);
    }

    Ok(Value::String(trimmed.to_string()))
}

fn parse_completed_stdio_job(plugin_name: &str, job: &VcpCliJobResult) -> Result<Value, String> {
    if job.state != VcpCliJobState::Completed || job.exit_code.unwrap_or(-1) != 0 {
        let stderr_trimmed = job.stderr.trim();
        let detail = if !stderr_trimmed.is_empty() {
            stderr_trimmed.to_string()
        } else if let Some(reason) = &job.reason {
            reason.clone()
        } else if !job.stdout.trim().is_empty() {
            job.stdout.trim().to_string()
        } else {
            format!("state={:?}, exit_code={:?}", job.state, job.exit_code)
        };
        return Err(format!("stdio 插件 '{plugin_name}' 执行失败: {detail}"));
    }

    parse_stdio_stdout_payload(plugin_name, &job.stdout)
}

fn build_stdio_bash_wrapper(
    manifest: &PluginManifest,
    config_values: &BTreeMap<String, Value>,
    args: &Value,
    mode: &str,
) -> Result<String, String> {
    let args_json =
        serde_json::to_string(args).map_err(|err| format!("序列化插件参数失败: {err}"))?;
    let config_json =
        serde_json::to_string(config_values).map_err(|err| format!("序列化插件配置失败: {err}"))?;

    let args_b64 = BASE64_STANDARD.encode(args_json.as_bytes());
    let config_b64 = BASE64_STANDARD.encode(config_json.as_bytes());

    let mut script = String::new();
    script.push_str("set -e\n");
    script.push_str(&format!(
        "export VCP_PLUGIN_NAME='{}'\n",
        shell_single_quote_escape(&manifest.name)
    ));
    script.push_str(&format!(
        "export VCP_PLUGIN_MODE='{}'\n",
        shell_single_quote_escape(mode)
    ));
    script.push_str(&format!(
        "export VCP_PLUGIN_ARGS=\"$(printf '%s' '{args_b64}' | base64 -d)\"\n"
    ));
    script.push_str(&format!(
        "export VCP_PLUGIN_CONFIG=\"$(printf '%s' '{config_b64}' | base64 -d)\"\n"
    ));

    // Export scalar configSchema entries as standard environment variables (desktop VCPToolBox convention)
    for (key, val) in config_values {
        if is_valid_env_identifier(key) {
            let scalar_text = match val {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            };
            if let Some(text) = scalar_text {
                let encoded = BASE64_STANDARD.encode(text.as_bytes());
                script.push_str(&format!(
                    "export {key}=\"$(printf '%s' '{encoded}' | base64 -d)\"\n"
                ));
            }
        }
    }

    // Alpine often provides `python3` without `python` symlink
    script.push_str(
        "if ! command -v python >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then python() { python3 \"$@\"; }; fi\n",
    );

    let invoke_cmd = resolve_guest_invocation_command(manifest)?;
    script.push_str(&format!(
        "printf '%s' \"$VCP_PLUGIN_ARGS\" | ( {invoke_cmd} )\n"
    ));
    Ok(script)
}

fn resolve_guest_invocation_command(manifest: &PluginManifest) -> Result<String, String> {
    let raw_cmd = manifest.entry_point.command.trim();
    if !raw_cmd.contains(char::is_whitespace) {
        let safe_rel = validate_safe_relative_script_path(raw_cmd)?;
        let quoted = shell_single_quote_escape(&safe_rel);
        let cmd = match manifest.entry_point.kind.as_str() {
            "nodejs" => format!("node './{quoted}'"),
            "python" => format!("python3 './{quoted}'"),
            "shell" => format!("bash './{quoted}'"),
            _ => format!("chmod +x './{quoted}' 2>/dev/null || true; './{quoted}'"),
        };
        return Ok(cmd);
    }

    if raw_cmd.contains('\0') || raw_cmd.contains('\n') || raw_cmd.contains('\r') {
        return Err("stdio 入口命令包含非法换行或空字符".to_string());
    }
    Ok(raw_cmd.to_string())
}

fn is_valid_env_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(
            key,
            "PATH" | "HOME" | "LD_PRELOAD" | "LD_LIBRARY_PATH" | "IFS" | "SHELL"
        )
}

fn shell_single_quote_escape(input: &str) -> String {
    input.replace('\'', "'\\''")
}

fn sync_plugin_directory(src_dir: &Path, dst_dir: &Path) -> Result<(), String> {
    if !src_dir.is_dir() {
        return Err(format!("插件源目录不存在: {}", src_dir.display()));
    }
    if dst_dir.exists() {
        fs::remove_dir_all(dst_dir)
            .map_err(|err| format!("清理旧 stdio 插件暂存目录失败: {err}"))?;
    }
    copy_dir_recursive(src_dir, dst_dir)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|err| format!("创建插件容器暂存目录失败 ({}): {err}", dst.display()))?;

    let entries = fs::read_dir(src)
        .map_err(|err| format!("读取插件源目录失败 ({}): {err}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("读取插件目录条目失败: {err}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == KV_FILENAME || name_str.ends_with(".tmp") {
            continue;
        }
        let src_path = entry.path();
        let dst_path = PathBuf::from(dst).join(&name);
        let file_type = entry
            .file_type()
            .map_err(|err| format!("读取文件类型失败: {err}"))?;
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).map_err(|err| {
                format!(
                    "复制插件文件失败 ({} -> {}): {err}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_desktop_vcp_stdio_json_and_text_envelopes() {
        let unwrapped =
            parse_stdio_stdout_payload("PyDemo", r#"{"status":"success","result":{"answer":42}}"#)
                .expect("success envelope");
        assert_eq!(unwrapped, json!({"answer": 42}));

        let err = parse_stdio_stdout_payload(
            "PyDemo",
            r#"{"status":"error","error":"missing dependency"}"#,
        )
        .expect_err("error envelope");
        assert_eq!(err, "missing dependency");

        let plain = parse_stdio_stdout_payload("PyDemo", "hello alpine\n").expect("plain text");
        assert_eq!(plain, json!("hello alpine"));
    }
}
