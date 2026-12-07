//! Embedded Precompiled QuickJS-NG JavaScript Plugin Engine (`vcp-quickjs` / `quickjs-ng` v0.18.0).
//!
//! Executes cross-platform (Android + iOS) JS plugins inside `spawn_blocking`
//! with VM-enforced memory/stack/interrupt ceilings, wall-clock timeout,
//! and an injected `globalThis.vcp` SDK (`vcp.call`, `vcp.http.fetch`,
//! `vcp.kv.get/set/remove`, `vcp.config`, and `console.*`).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use vcp_quickjs::{execute_sandboxed, QuickJsEntryMode, QuickJsRunSpec, QuickJsSandboxLimits};

use crate::vcp_modules::host_api::types::{HostApiCallRequest, HostApiCallResponse};

use super::manifest::check_host_api_permission;
use super::storage::{read_plugin_kv_map, write_plugin_kv_entry};
use super::types::{PluginExecutionContext, PluginManifest};

const MIN_TIMEOUT_MS: u64 = 500;
const MAX_TIMEOUT_MS: u64 = 120_000;
const MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;
const MAX_INTERRUPT_TICKS: u64 = 50_000;
const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PROMISE_JOB_ROUNDS: u32 = 1024;

pub type HostApiDispatchFn = Arc<
    dyn Fn(HostApiCallRequest) -> Pin<Box<dyn Future<Output = HostApiCallResponse> + Send>>
        + Send
        + Sync,
>;

/// Builds the production Host API dispatcher bound to `crate::vcp_modules::host_api::dispatch`.
pub fn app_host_api_dispatcher(app: tauri::AppHandle) -> HostApiDispatchFn {
    Arc::new(move |request: HostApiCallRequest| {
        let app = app.clone();
        Box::pin(async move { crate::vcp_modules::host_api::dispatch(&app, request).await })
    })
}

pub struct JsExecutionRequest {
    pub manifest: PluginManifest,
    pub plugin_dir: PathBuf,
    pub script_source: String,
    pub config_values: BTreeMap<String, Value>,
    pub kv_lock: Arc<std::sync::Mutex<()>>,
    pub host_dispatcher: HostApiDispatchFn,
    pub execution_context: Option<PluginExecutionContext>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsEntryMode {
    Execute,
    Poll,
}

struct JsHostEnv {
    plugin_name: String,
    plugin_dir: PathBuf,
    permissions: Vec<String>,
    kv_lock: Arc<std::sync::Mutex<()>>,
    host_dispatcher: HostApiDispatchFn,
    tokio_handle: tokio::runtime::Handle,
    deadline: Instant,
}

fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent("VCPMobile-PluginHost/1.0")
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|err| format!("初始化插件 HTTP 客户端失败: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

const BOOTSTRAP_SDK_SCRIPT: &str = r#"
(function(rawInvoke, rawConfig) {
  function deepFreeze(obj) {
    if (obj && typeof obj === 'object' && !Object.isFrozen(obj)) {
      Object.freeze(obj);
      const keys = Object.keys(obj);
      for (let i = 0; i < keys.length; i++) {
        deepFreeze(obj[keys[i]]);
      }
    }
    return obj;
  }

  const wrapPromise = (fn) => (...args) => new Promise((resolve, reject) => {
    try {
      resolve(fn(...args));
    } catch (err) {
      reject(err instanceof Error ? err : new Error(String(err)));
    }
  });

  const invokeHost = (op, payload) => rawInvoke(op, JSON.stringify(payload));
  const frozenConfig = deepFreeze(rawConfig && typeof rawConfig === 'object' ? rawConfig : {});

  const kvApi = Object.freeze({
    get: (key) => invokeHost('kv_get', { key: String(key) }),
    set: (key, value) => invokeHost('kv_set', { key: String(key), value: value === undefined ? null : value }),
    remove: (key) => invokeHost('kv_remove', { key: String(key) }),
    delete: (key) => invokeHost('kv_remove', { key: String(key) }),
  });

  const httpApi = Object.freeze({
    fetchSync: (url, options) => invokeHost('http_fetch', { url: String(url), options: options === undefined ? {} : options }),
    fetch: wrapPromise((url, options) => invokeHost('http_fetch', { url: String(url), options: options === undefined ? {} : options })),
  });

  const vcpSdk = Object.freeze({
    config: frozenConfig,
    callSync: (method, params) => invokeHost('call', { method: String(method), params: params === undefined ? {} : params }),
    call: wrapPromise((method, params) => invokeHost('call', { method: String(method), params: params === undefined ? {} : params })),
    http: httpApi,
    kv: kvApi,
  });

  Object.defineProperty(globalThis, 'vcp', {
    value: vcpSdk,
    writable: false,
    configurable: false,
    enumerable: true,
  });

  const formatConsoleArgs = (items) => items.map((item) => {
    if (typeof item === 'string') return item;
    if (item instanceof Error) return item.message || String(item);
    try {
      const encoded = JSON.stringify(item);
      return encoded === undefined ? String(item) : encoded;
    } catch (_) {
      return String(item);
    }
  }).join(' ');

  globalThis.console = Object.freeze({
    log: (...args) => invokeHost('log', { level: 'info', message: formatConsoleArgs(args) }),
    info: (...args) => invokeHost('log', { level: 'info', message: formatConsoleArgs(args) }),
    debug: (...args) => invokeHost('log', { level: 'debug', message: formatConsoleArgs(args) }),
    warn: (...args) => invokeHost('log', { level: 'warn', message: formatConsoleArgs(args) }),
    error: (...args) => invokeHost('log', { level: 'error', message: formatConsoleArgs(args) }),
  });

  globalThis.module = { exports: {} };
  globalThis.exports = globalThis.module.exports;
})
"#;

/// Executes a `synchronous` or `asynchronous` JS plugin (`execute(args, ctx)`).
pub async fn execute_js_plugin(req: JsExecutionRequest, args: Value) -> Result<Value, String> {
    run_js_invocation(req, JsEntryMode::Execute, args).await
}

/// Polls a `static` JS plugin (`poll(ctx)`) and maps the return value to placeholder strings.
pub async fn poll_js_static_plugin(
    req: JsExecutionRequest,
) -> Result<HashMap<String, String>, String> {
    let manifest_snapshot = req.manifest.clone();
    let raw_output = run_js_invocation(req, JsEntryMode::Poll, json!({})).await?;
    normalize_static_poll_output(&manifest_snapshot, raw_output)
}

pub fn normalize_static_poll_output(
    manifest: &PluginManifest,
    output: Value,
) -> Result<HashMap<String, String>, String> {
    let declared: Vec<String> = manifest
        .capabilities
        .system_prompt_placeholders
        .iter()
        .map(|p| p.placeholder.clone())
        .collect();

    let mut resolved = HashMap::new();
    match output {
        Value::String(text) => {
            let key = declared
                .first()
                .cloned()
                .unwrap_or_else(|| format!("{{{{{}}}}}", manifest.name));
            resolved.insert(key, text);
        }
        Value::Number(num) => {
            let key = declared
                .first()
                .cloned()
                .unwrap_or_else(|| format!("{{{{{}}}}}", manifest.name));
            resolved.insert(key, num.to_string());
        }
        Value::Bool(b) => {
            let key = declared
                .first()
                .cloned()
                .unwrap_or_else(|| format!("{{{{{}}}}}", manifest.name));
            resolved.insert(key, b.to_string());
        }
        Value::Object(obj) => {
            for (raw_key, val) in obj {
                let text = match val {
                    Value::String(s) => s,
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                let normalized_key = if raw_key.starts_with("{{") && raw_key.ends_with("}}") {
                    raw_key
                } else {
                    let wrapped = format!("{{{{{raw_key}}}}}");
                    if declared.contains(&wrapped) {
                        wrapped
                    } else {
                        raw_key
                    }
                };
                resolved.insert(normalized_key, text);
            }
        }
        Value::Null => {
            for key in declared {
                resolved.insert(key, String::new());
            }
        }
        other => {
            return Err(format!(
                "static 插件 '{}' 的 poll() 必须返回字符串或占位符键值对象，实际返回: {}",
                manifest.name, other
            ));
        }
    }
    Ok(resolved)
}

async fn run_js_invocation(
    req: JsExecutionRequest,
    mode: JsEntryMode,
    args: Value,
) -> Result<Value, String> {
    let timeout_ms = req
        .manifest
        .communication
        .timeout
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let timeout_duration = Duration::from_millis(timeout_ms);
    let deadline = Instant::now() + timeout_duration;
    let plugin_name_for_err = req.manifest.name.clone();
    let tokio_handle = tokio::runtime::Handle::current();

    let join_handle = tokio::task::spawn_blocking(move || {
        run_js_blocking(req, mode, args, tokio_handle, deadline)
    });

    match tokio::time::timeout(timeout_duration, join_handle).await {
        Ok(Ok(result)) => result,
        Ok(Err(join_err)) => Err(format!(
            "JS 插件 '{}' 执行线程异常终止: {join_err}",
            plugin_name_for_err
        )),
        Err(_) => Err(format!(
            "JS 插件 '{}' 执行超时 ({}ms)",
            plugin_name_for_err, timeout_ms
        )),
    }
}

fn run_js_blocking(
    req: JsExecutionRequest,
    mode: JsEntryMode,
    args: Value,
    tokio_handle: tokio::runtime::Handle,
    deadline: Instant,
) -> Result<Value, String> {
    let plugin_name = req.manifest.name.clone();
    let ctx_payload = json!({
        "pluginName": req.manifest.name,
        "pluginVersion": req.manifest.version,
        "requestId": req.execution_context.as_ref().map(|c| c.request_id.as_str()).unwrap_or("local"),
        "isLocalChat": req.execution_context.as_ref().is_none_or(|c| c.is_local_chat),
        "config": req.config_values,
    });
    let config_json =
        serde_json::to_string(&req.config_values).unwrap_or_else(|_| "{}".to_string());
    let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
    let ctx_json = serde_json::to_string(&ctx_payload).unwrap_or_else(|_| "{}".to_string());

    let env = JsHostEnv {
        plugin_name: plugin_name.clone(),
        plugin_dir: req.plugin_dir,
        permissions: req.manifest.permissions,
        kv_lock: req.kv_lock,
        host_dispatcher: req.host_dispatcher,
        tokio_handle,
        deadline,
    };

    let qjs_mode = match mode {
        JsEntryMode::Execute => QuickJsEntryMode::Execute,
        JsEntryMode::Poll => QuickJsEntryMode::Poll,
    };

    execute_sandboxed(
        QuickJsRunSpec {
            plugin_name: &plugin_name,
            bootstrap_js: BOOTSTRAP_SDK_SCRIPT,
            config_json: &config_json,
            script_source: &req.script_source,
            args_json: &args_json,
            ctx_json: &ctx_json,
            entry_mode: qjs_mode,
            limits: QuickJsSandboxLimits {
                memory_limit_bytes: MEMORY_LIMIT_BYTES,
                max_stack_bytes: MAX_STACK_BYTES,
                max_interrupt_ticks: MAX_INTERRUPT_TICKS,
                max_job_rounds: MAX_PROMISE_JOB_ROUNDS,
            },
        },
        |op, payload_json| dispatch_host_op(&env, op, payload_json),
        || Instant::now() >= env.deadline,
    )
}

// ============================================================
// Host Operations Bound into `globalThis.vcp`
// ============================================================

fn dispatch_host_op(env: &JsHostEnv, op: &str, payload_json: &str) -> Result<Vec<u8>, String> {
    if Instant::now() >= env.deadline {
        return Err(format!("插件 '{}' 执行已超时", env.plugin_name));
    }

    let payload: Value = if payload_json.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(payload_json).map_err(|e| format!("解析 JS Host 桥接参数失败: {e}"))?
    };

    match op {
        "call" => handle_host_call(env, &payload),
        "http_fetch" => handle_http_fetch(env, &payload),
        "kv_get" => handle_kv_get(env, &payload),
        "kv_set" => handle_kv_set(env, &payload),
        "kv_remove" => handle_kv_remove(env, &payload),
        "log" => {
            handle_console_log(env, &payload);
            Ok(b"null".to_vec())
        }
        other => Err(format!("未知的 VCP Host 桥接操作: '{other}'")),
    }
}

fn handle_host_call(env: &JsHostEnv, payload: &Value) -> Result<Vec<u8>, String> {
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));

    check_host_api_permission(&env.permissions, &method)?;
    let remaining = env
        .deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| format!("插件 '{}' 调用 '{}' 前已超时", env.plugin_name, method))?;

    let request = HostApiCallRequest {
        method: method.clone(),
        params,
        caller_plugin: Some(env.plugin_name.clone()),
    };
    let fut = (env.host_dispatcher)(request);
    let response = env
        .tokio_handle
        .block_on(async move { tokio::time::timeout(remaining, fut).await })
        .map_err(|_| format!("调用 Host API '{method}' 超时"))?;

    if response.ok {
        let data = response.data.unwrap_or(Value::Null);
        serde_json::to_vec(&data).map_err(|e| format!("序列化 Host API 返回值失败: {e}"))
    } else if let Some(err) = response.error {
        Err(err.message)
    } else {
        Err(format!("Host API '{method}' 调用失败"))
    }
}

fn handle_http_fetch(env: &JsHostEnv, payload: &Value) -> Result<Vec<u8>, String> {
    let url_str = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let options_val = payload.get("options").cloned().unwrap_or_else(|| json!({}));

    let parsed_url = url::Url::parse(&url_str)
        .map_err(|err| format!("vcp.http.fetch URL 非法 ('{url_str}'): {err}"))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(format!(
            "vcp.http.fetch 仅支持 http/https 协议，实际为 '{}'",
            parsed_url.scheme()
        ));
    }

    let remaining = env
        .deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| "vcp.http.fetch 请求前已超时".to_string())?;

    let opts = options_val.as_object();
    let method_str = opts
        .and_then(|o| o.get("method"))
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .trim()
        .to_ascii_uppercase();
    let req_method = reqwest::Method::from_bytes(method_str.as_bytes())
        .map_err(|_| format!("不支持的 HTTP 方法: '{method_str}'"))?;

    let req_timeout = opts
        .and_then(|o| o.get("timeout"))
        .and_then(Value::as_u64)
        .map(Duration::from_millis)
        .map_or(remaining, |custom| custom.min(remaining));

    let client = shared_http_client()?;
    let mut builder = client.request(req_method, parsed_url).timeout(req_timeout);

    if let Some(headers_obj) = opts
        .and_then(|o| o.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in headers_obj {
            let val_str = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            builder = builder.header(k.as_str(), val_str);
        }
    }

    if let Some(body_val) = opts.and_then(|o| o.get("body")) {
        if !body_val.is_null() {
            match body_val {
                Value::String(s) => {
                    builder = builder.body(s.clone());
                }
                other => {
                    let encoded = serde_json::to_string(other)
                        .map_err(|e| format!("序列化 HTTP 请求体失败: {e}"))?;
                    builder = builder
                        .header("content-type", "application/json")
                        .body(encoded);
                }
            }
        }
    }

    let response_json = env.tokio_handle.block_on(async move {
        let fut = async {
            let resp = builder
                .send()
                .await
                .map_err(|err| format!("HTTP 请求失败: {err}"))?;
            let status = resp.status().as_u16();
            let ok = resp.status().is_success();
            let mut headers_map = Map::new();
            for (name, value) in resp.headers() {
                if let Ok(v_str) = value.to_str() {
                    headers_map.insert(name.as_str().to_string(), Value::String(v_str.to_string()));
                }
            }

            let mut body_bytes = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|err| format!("读取 HTTP 响应流失败: {err}"))?;
                if body_bytes.len().saturating_add(chunk.len()) > MAX_HTTP_RESPONSE_BYTES {
                    return Err("HTTP 响应体超过 2MB 安全上限".to_string());
                }
                body_bytes.extend_from_slice(&chunk);
            }

            let text = String::from_utf8_lossy(&body_bytes).into_owned();
            let parsed_json = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);

            Ok(json!({
                "status": status,
                "ok": ok,
                "headers": headers_map,
                "text": text,
                "json": parsed_json,
            }))
        };

        tokio::time::timeout(req_timeout, fut)
            .await
            .map_err(|_| "vcp.http.fetch 请求超时".to_string())?
    })?;

    serde_json::to_vec(&response_json).map_err(|e| format!("序列化 HTTP 响应失败: {e}"))
}

fn handle_kv_get(env: &JsHostEnv, payload: &Value) -> Result<Vec<u8>, String> {
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let _guard = env
        .kv_lock
        .lock()
        .map_err(|_| "插件 KV 状态锁已损坏".to_string())?;
    let map = read_plugin_kv_map(&env.plugin_dir)?;
    let val = map.get(key).cloned().unwrap_or(Value::Null);
    serde_json::to_vec(&val).map_err(|e| format!("序列化 KV 读取结果失败: {e}"))
}

fn handle_kv_set(env: &JsHostEnv, payload: &Value) -> Result<Vec<u8>, String> {
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let value = payload.get("value").cloned().unwrap_or(Value::Null);
    let _guard = env
        .kv_lock
        .lock()
        .map_err(|_| "插件 KV 状态锁已损坏".to_string())?;
    write_plugin_kv_entry(&env.plugin_dir, key, Some(value))?;
    Ok(b"true".to_vec())
}

fn handle_kv_remove(env: &JsHostEnv, payload: &Value) -> Result<Vec<u8>, String> {
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let _guard = env
        .kv_lock
        .lock()
        .map_err(|_| "插件 KV 状态锁已损坏".to_string())?;
    write_plugin_kv_entry(&env.plugin_dir, key, None)?;
    Ok(b"true".to_vec())
}

fn handle_console_log(env: &JsHostEnv, payload: &Value) {
    let level = payload
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("info");
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match level {
        "warn" | "error" => log::warn!("[JSPlugin:{}] {message}", env.plugin_name),
        _ => log::info!("[JSPlugin:{}] {message}", env.plugin_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::host_api::types::HostApiError;
    use crate::vcp_modules::plugin_host::types::{
        PluginCapabilities, PluginCommunication, PluginEntryPoint, PluginPlaceholderSpec,
    };

    fn base_manifest(name: &str, permissions: Vec<String>) -> PluginManifest {
        PluginManifest {
            manifest_version: "1.0.0".to_string(),
            name: name.to_string(),
            version: "1.0.0".to_string(),
            display_name: name.to_string(),
            description: "JS Test".to_string(),
            author: "Tester".to_string(),
            plugin_type: "synchronous".to_string(),
            entry_point: PluginEntryPoint {
                kind: "js".to_string(),
                command: "main.js".to_string(),
            },
            communication: PluginCommunication {
                protocol: "direct".to_string(),
                timeout: 5_000,
                poll_interval_secs: None,
            },
            config_schema: BTreeMap::new(),
            capabilities: PluginCapabilities::default(),
            jev: None,
            permissions,
        }
    }

    fn mock_dispatcher() -> HostApiDispatchFn {
        Arc::new(|req: HostApiCallRequest| {
            Box::pin(async move {
                match req.method.as_str() {
                    "device.clipboard.read" => {
                        HostApiCallResponse::success(json!({ "text": "copied-hello" }), 1)
                    }
                    "app.echo" => HostApiCallResponse::success(
                        json!({
                            "caller": req.caller_plugin,
                            "params": req.params,
                        }),
                        1,
                    ),
                    _ => HostApiCallResponse::failure(HostApiError::unknown_method(&req.method), 1),
                }
            })
        })
    }

    #[tokio::test]
    async fn executes_async_js_with_vcp_call_kv_and_frozen_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let kv_lock = Arc::new(std::sync::Mutex::new(()));
        let manifest = base_manifest(
            "ClipCounter",
            vec!["device.clipboard".to_string(), "app.*".to_string()],
        );

        let script = r#"
            async function execute(args, ctx) {
                // Attempt mutating frozen config (silently ignored in non-strict JS, stays immutable)
                vcp.config.prefix = "hacked";
                const prev = vcp.kv.get("runs") || 0;
                vcp.kv.set("runs", prev + 1);

                const clip = await vcp.call("device.clipboard.read");
                const echoed = await vcp.call("app.echo", { value: args.input });
                console.log("Executed run", prev + 1);

                return {
                    prefix: vcp.config.prefix,
                    runCount: vcp.kv.get("runs"),
                    clipboard: clip.text,
                    caller: echoed.caller,
                    echoedValue: echoed.params.value,
                    pluginName: ctx.pluginName,
                };
            }
        "#;

        let make_req = || JsExecutionRequest {
            manifest: manifest.clone(),
            plugin_dir: temp.path().to_path_buf(),
            script_source: script.to_string(),
            config_values: BTreeMap::from([("prefix".to_string(), json!("SAFE"))]),
            kv_lock: kv_lock.clone(),
            host_dispatcher: mock_dispatcher(),
            execution_context: None,
        };

        let first = execute_js_plugin(make_req(), json!({ "input": 42 }))
            .await
            .expect("first run");
        assert_eq!(first["prefix"], "SAFE");
        assert_eq!(first["runCount"], 1);
        assert_eq!(first["clipboard"], "copied-hello");
        assert_eq!(first["caller"], "ClipCounter");
        assert_eq!(first["echoedValue"], 42);

        let second = execute_js_plugin(make_req(), json!({ "input": 99 }))
            .await
            .expect("second run persists kv");
        assert_eq!(second["runCount"], 2);
    }

    #[tokio::test]
    async fn supports_commonjs_exports_static_poll_and_blocks_undeclared_permissions() {
        let temp = tempfile::tempdir().expect("tempdir");
        let kv_lock = Arc::new(std::sync::Mutex::new(()));
        let mut static_manifest =
            base_manifest("StatusProbe", vec!["device.clipboard".to_string()]);
        static_manifest.plugin_type = "static".to_string();
        static_manifest
            .capabilities
            .system_prompt_placeholders
            .push(PluginPlaceholderSpec {
                placeholder: "{{ClipPreview}}".to_string(),
                description: "Clipboard preview".to_string(),
            });

        let poll_script = r#"
            module.exports = {
                async poll() {
                    const clip = await vcp.call("device.clipboard.read");
                    return clip.text;
                }
            };
        "#;

        let map = poll_js_static_plugin(JsExecutionRequest {
            manifest: static_manifest,
            plugin_dir: temp.path().to_path_buf(),
            script_source: poll_script.to_string(),
            config_values: BTreeMap::new(),
            kv_lock: kv_lock.clone(),
            host_dispatcher: mock_dispatcher(),
            execution_context: None,
        })
        .await
        .expect("static poll succeeds");
        assert_eq!(
            map.get("{{ClipPreview}}").map(String::as_str),
            Some("copied-hello")
        );

        // Undeclared permission must reject Promise and fail execution
        let restricted_manifest = base_manifest("Restricted", vec!["device.clipboard".to_string()]);
        let blocked = execute_js_plugin(
            JsExecutionRequest {
                manifest: restricted_manifest,
                plugin_dir: temp.path().to_path_buf(),
                script_source:
                    "async function execute() { return await vcp.call('android.root.exec', { cmd: 'id' }); }"
                        .to_string(),
                config_values: BTreeMap::new(),
                kv_lock,
                host_dispatcher: mock_dispatcher(),
                execution_context: None,
            },
            json!({}),
        )
        .await
        .expect_err("undeclared permission must be blocked");
        assert!(blocked.contains("permission_denied"));
    }

    #[tokio::test]
    async fn runtime_limits_halt_infinite_loops_safely() {
        let temp = tempfile::tempdir().expect("tempdir");
        let manifest = base_manifest("InfiniteLoop", vec![]);
        let err = execute_js_plugin(
            JsExecutionRequest {
                manifest,
                plugin_dir: temp.path().to_path_buf(),
                script_source: "function execute() { while (true) {} }".to_string(),
                config_values: BTreeMap::new(),
                kv_lock: Arc::new(std::sync::Mutex::new(())),
                host_dispatcher: mock_dispatcher(),
                execution_context: None,
            },
            json!({}),
        )
        .await
        .expect_err("infinite loop must hit QuickJS interrupt limit");
        assert!(err.contains("InfiniteLoop"));
    }
}
