//! Embedded Pure-Rust JavaScript Plugin Engine (`boa_engine` v0.22).
//!
//! Executes cross-platform (Android + iOS) JS plugins inside `spawn_blocking`
//! with strict `RuntimeLimits` (loop iteration, recursion depth, stack slots),
//! wall-clock timeout, and an injected `globalThis.vcp` SDK (`vcp.call`,
//! `vcp.http.fetch`, `vcp.kv.get/set/remove`, `vcp.config`, and `console.*`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use boa_engine::builtins::promise::PromiseState;
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::{
    js_string, Context, JsArgs, JsError, JsNativeError, JsResult, JsValue, NativeFunction, Source,
};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use crate::vcp_modules::host_api::types::{HostApiCallRequest, HostApiCallResponse};

use super::manifest::check_host_api_permission;
use super::storage::{read_plugin_kv_map, write_plugin_kv_entry};
use super::types::{PluginExecutionContext, PluginManifest};

const MIN_TIMEOUT_MS: u64 = 500;
const MAX_TIMEOUT_MS: u64 = 120_000;
const LOOP_ITERATION_LIMIT: u64 = 200_000;
const RECURSION_LIMIT: usize = 256;
const STACK_SIZE_LIMIT: usize = 4096;
const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PROMISE_JOB_ROUNDS: usize = 512;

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

thread_local! {
    static CURRENT_JS_HOST_ENV: RefCell<Option<JsHostEnv>> = const { RefCell::new(None) };
}

struct HostEnvGuard;

impl HostEnvGuard {
    fn install(env: JsHostEnv) -> Self {
        CURRENT_JS_HOST_ENV.with(|slot| {
            *slot.borrow_mut() = Some(env);
        });
        Self
    }
}

impl Drop for HostEnvGuard {
    fn drop(&mut self) {
        CURRENT_JS_HOST_ENV.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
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
(function(nativeCall, nativeHttpFetch, nativeKvGet, nativeKvSet, nativeKvRemove, nativeLog, rawConfig) {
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

  const frozenConfig = deepFreeze(rawConfig && typeof rawConfig === 'object' ? rawConfig : {});

  const kvApi = Object.freeze({
    get: (key) => nativeKvGet(String(key)),
    set: (key, value) => nativeKvSet(String(key), value === undefined ? null : value),
    remove: (key) => nativeKvRemove(String(key)),
    delete: (key) => nativeKvRemove(String(key)),
  });

  const httpApi = Object.freeze({
    fetchSync: (url, options) => nativeHttpFetch(String(url), options === undefined ? {} : options),
    fetch: wrapPromise((url, options) => nativeHttpFetch(String(url), options === undefined ? {} : options)),
  });

  const vcpSdk = Object.freeze({
    config: frozenConfig,
    callSync: (method, params) => nativeCall(String(method), params === undefined ? {} : params),
    call: wrapPromise((method, params) => nativeCall(String(method), params === undefined ? {} : params)),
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
    log: (...args) => nativeLog('info', formatConsoleArgs(args)),
    info: (...args) => nativeLog('info', formatConsoleArgs(args)),
    debug: (...args) => nativeLog('debug', formatConsoleArgs(args)),
    warn: (...args) => nativeLog('warn', formatConsoleArgs(args)),
    error: (...args) => nativeLog('error', formatConsoleArgs(args)),
  });

  globalThis.module = { exports: {} };
  globalThis.exports = globalThis.module.exports;
})
"#;

const RESOLVE_EXECUTE_FN_SCRIPT: &str = r#"
(function() {
  if (typeof execute === 'function') return execute;
  if (typeof globalThis.execute === 'function') return globalThis.execute;
  if (globalThis.module && globalThis.module.exports) {
    if (typeof globalThis.module.exports.execute === 'function') return globalThis.module.exports.execute;
    if (typeof globalThis.module.exports === 'function') return globalThis.module.exports;
  }
  if (globalThis.exports && typeof globalThis.exports.execute === 'function') return globalThis.exports.execute;
  return undefined;
})()
"#;

const RESOLVE_POLL_FN_SCRIPT: &str = r#"
(function() {
  if (typeof poll === 'function') return poll;
  if (typeof globalThis.poll === 'function') return globalThis.poll;
  if (globalThis.module && globalThis.module.exports) {
    if (typeof globalThis.module.exports.poll === 'function') return globalThis.module.exports.poll;
    if (typeof globalThis.module.exports.execute === 'function') return globalThis.module.exports.execute;
    if (typeof globalThis.module.exports === 'function') return globalThis.module.exports;
  }
  if (globalThis.exports && typeof globalThis.exports.poll === 'function') return globalThis.exports.poll;
  if (typeof execute === 'function') return execute;
  if (typeof globalThis.execute === 'function') return globalThis.execute;
  return undefined;
})()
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
    let config_json_val = serde_json::to_value(&req.config_values).unwrap_or_else(|_| json!({}));

    let _env_guard = HostEnvGuard::install(JsHostEnv {
        plugin_name: plugin_name.clone(),
        plugin_dir: req.plugin_dir,
        permissions: req.manifest.permissions,
        kv_lock: req.kv_lock,
        host_dispatcher: req.host_dispatcher,
        tokio_handle,
        deadline,
    });

    let mut context = Context::default();
    context
        .runtime_limits_mut()
        .set_loop_iteration_limit(LOOP_ITERATION_LIMIT);
    context
        .runtime_limits_mut()
        .set_recursion_limit(RECURSION_LIMIT);
    context
        .runtime_limits_mut()
        .set_stack_size_limit(STACK_SIZE_LIMIT);

    install_vcp_sdk(&mut context, &config_json_val, &plugin_name)?;

    // Evaluate plugin script source
    context
        .eval(Source::from_bytes(req.script_source.as_bytes()))
        .map_err(|err| {
            let base = format_js_error(&plugin_name, "脚本加载", err, &mut context);
            if req.script_source.contains("export ") && base.contains("SyntaxError") {
                format!(
                    "{base}（提示：请直接定义 `async function execute(args, ctx)` 或使用 `module.exports = {{ execute }}`，无需 ES Module `export` 关键字）"
                )
            } else {
                base
            }
        })?;

    context
        .run_jobs()
        .map_err(|err| format_js_error(&plugin_name, "初始化微任务", err, &mut context))?;

    let resolver_src = match mode {
        JsEntryMode::Execute => RESOLVE_EXECUTE_FN_SCRIPT,
        JsEntryMode::Poll => RESOLVE_POLL_FN_SCRIPT,
    };
    let entry_val = context
        .eval(Source::from_bytes(resolver_src.as_bytes()))
        .map_err(|err| format_js_error(&plugin_name, "解析入口函数", err, &mut context))?;

    let callable = entry_val.as_callable().ok_or_else(|| match mode {
        JsEntryMode::Execute => format!(
            "JS 插件 '{plugin_name}' 未导出可调用的 execute(args, ctx) 函数（支持顶层 `async function execute(args, ctx)`、`globalThis.execute` 或 `module.exports = {{ execute }}`）"
        ),
        JsEntryMode::Poll => format!(
            "static JS 插件 '{plugin_name}' 未导出可调用的 poll(ctx) 函数（支持顶层 `async function poll(ctx)` 或 `module.exports = {{ poll }}`）"
        ),
    })?;

    let js_ctx = JsValue::from_json(&ctx_payload, &mut context)
        .map_err(|err| format_js_error(&plugin_name, "构造上下文参数", err, &mut context))?;

    let call_result = match mode {
        JsEntryMode::Execute => {
            let js_args = JsValue::from_json(&args, &mut context)
                .map_err(|err| format_js_error(&plugin_name, "构造调用参数", err, &mut context))?;
            callable
                .call(&JsValue::undefined(), &[js_args, js_ctx], &mut context)
                .map_err(|err| format_js_error(&plugin_name, "执行 execute()", err, &mut context))?
        }
        JsEntryMode::Poll => callable
            .call(&JsValue::undefined(), &[js_ctx], &mut context)
            .map_err(|err| format_js_error(&plugin_name, "执行 poll()", err, &mut context))?,
    };

    if let Some(promise) = call_result.as_promise() {
        for _ in 0..MAX_PROMISE_JOB_ROUNDS {
            if !matches!(promise.state(), PromiseState::Pending) {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!("JS 插件 '{plugin_name}' 执行超时"));
            }
            context
                .run_jobs()
                .map_err(|err| format_js_error(&plugin_name, "异步微任务", err, &mut context))?;
            if matches!(promise.state(), PromiseState::Pending) {
                break;
            }
        }

        match promise.state() {
            PromiseState::Fulfilled(resolved_val) => {
                js_value_to_json(&plugin_name, &resolved_val, &mut context)
            }
            PromiseState::Rejected(reason) => {
                let reason_text = format_js_value(&reason, &mut context);
                Err(format!("JS 插件 '{plugin_name}' 执行异常: {reason_text}"))
            }
            PromiseState::Pending => Err(format!(
                "JS 插件 '{plugin_name}' 返回的 Promise 未能完成 (存在未决的悬空 Promise)"
            )),
        }
    } else {
        context
            .run_jobs()
            .map_err(|err| format_js_error(&plugin_name, "收尾微任务", err, &mut context))?;
        js_value_to_json(&plugin_name, &call_result, &mut context)
    }
}

fn install_vcp_sdk(
    context: &mut Context,
    config_json_val: &Value,
    plugin_name: &str,
) -> Result<(), String> {
    let fn_call = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_vcp_call),
    )
    .length(2)
    .build();

    let fn_http = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_vcp_http_fetch),
    )
    .length(2)
    .build();

    let fn_kv_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_vcp_kv_get),
    )
    .length(1)
    .build();

    let fn_kv_set = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_vcp_kv_set),
    )
    .length(2)
    .build();

    let fn_kv_remove = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_vcp_kv_remove),
    )
    .length(1)
    .build();

    let fn_log = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_vcp_console_log),
    )
    .length(2)
    .build();

    let js_config = JsValue::from_json(config_json_val, context)
        .map_err(|err| format_js_error(plugin_name, "注入 config", err, context))?;

    let bootstrap_val = context
        .eval(Source::from_bytes(BOOTSTRAP_SDK_SCRIPT.as_bytes()))
        .map_err(|err| format_js_error(plugin_name, "初始化 VCP SDK", err, context))?;

    let bootstrap_fn = bootstrap_val
        .as_callable()
        .ok_or_else(|| "内部错误: VCP JS SDK 引导器不可调用".to_string())?;

    bootstrap_fn
        .call(
            &JsValue::undefined(),
            &[
                fn_call.into(),
                fn_http.into(),
                fn_kv_get.into(),
                fn_kv_set.into(),
                fn_kv_remove.into(),
                fn_log.into(),
                js_config,
            ],
            context,
        )
        .map_err(|err| format_js_error(plugin_name, "挂载 globalThis.vcp", err, context))?;

    Ok(())
}

// ============================================================
// Native Functions Bound into `globalThis.vcp`
// ============================================================

fn with_host_env<T>(f: impl FnOnce(&JsHostEnv) -> Result<T, String>) -> JsResult<T> {
    let outcome = CURRENT_JS_HOST_ENV.with(|slot| {
        let borrow = slot.borrow();
        let env = borrow
            .as_ref()
            .ok_or_else(|| "VCP Host 环境未挂载".to_string())?;
        if Instant::now() >= env.deadline {
            return Err(format!("插件 '{}' 执行已超时", env.plugin_name));
        }
        f(env)
    });
    outcome.map_err(|msg| JsNativeError::error().with_message(msg).into())
}

fn native_vcp_call(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let method = args
        .get_or_undefined(0)
        .to_string(context)?
        .to_std_string_lossy()
        .trim()
        .to_string();
    let params = js_arg_to_json(args.get_or_undefined(1), context, json!({}))?;

    let response_data = with_host_env(|env| {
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
            Ok(response.data.unwrap_or(Value::Null))
        } else if let Some(err) = response.error {
            Err(err.message)
        } else {
            Err(format!("Host API '{method}' 调用失败"))
        }
    })?;

    JsValue::from_json(&response_data, context)
}

fn native_vcp_http_fetch(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let url_str = args
        .get_or_undefined(0)
        .to_string(context)?
        .to_std_string_lossy()
        .trim()
        .to_string();
    let options_val = js_arg_to_json(args.get_or_undefined(1), context, json!({}))?;

    let response_json = with_host_env(|env| {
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

        env.tokio_handle.block_on(async move {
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
                        headers_map
                            .insert(name.as_str().to_string(), Value::String(v_str.to_string()));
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
        })
    })?;

    JsValue::from_json(&response_json, context)
}

fn native_vcp_kv_get(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let key = args
        .get_or_undefined(0)
        .to_string(context)?
        .to_std_string_lossy();

    let val = with_host_env(|env| {
        let _guard = env
            .kv_lock
            .lock()
            .map_err(|_| "插件 KV 状态锁已损坏".to_string())?;
        let map = read_plugin_kv_map(&env.plugin_dir)?;
        Ok(map.get(&key).cloned().unwrap_or(Value::Null))
    })?;

    JsValue::from_json(&val, context)
}

fn native_vcp_kv_set(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let key = args
        .get_or_undefined(0)
        .to_string(context)?
        .to_std_string_lossy();
    let value = js_arg_to_json(args.get_or_undefined(1), context, Value::Null)?;

    with_host_env(|env| {
        let _guard = env
            .kv_lock
            .lock()
            .map_err(|_| "插件 KV 状态锁已损坏".to_string())?;
        write_plugin_kv_entry(&env.plugin_dir, &key, Some(value))?;
        Ok(())
    })?;

    Ok(JsValue::from(true))
}

fn native_vcp_kv_remove(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let key = args
        .get_or_undefined(0)
        .to_string(context)?
        .to_std_string_lossy();

    with_host_env(|env| {
        let _guard = env
            .kv_lock
            .lock()
            .map_err(|_| "插件 KV 状态锁已损坏".to_string())?;
        write_plugin_kv_entry(&env.plugin_dir, &key, None)?;
        Ok(())
    })?;

    Ok(JsValue::from(true))
}

fn native_vcp_console_log(
    _this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let level = args
        .get_or_undefined(0)
        .to_string(context)?
        .to_std_string_lossy();
    let message = args
        .get_or_undefined(1)
        .to_string(context)?
        .to_std_string_lossy();

    CURRENT_JS_HOST_ENV.with(|slot| {
        let plugin_name = slot
            .borrow()
            .as_ref()
            .map(|e| e.plugin_name.clone())
            .unwrap_or_else(|| "unknown".to_string());
        match level.as_str() {
            "warn" | "error" => log::warn!("[JSPlugin:{plugin_name}] {message}"),
            _ => log::info!("[JSPlugin:{plugin_name}] {message}"),
        }
    });

    Ok(JsValue::undefined())
}

// ============================================================
// Value & Error Conversion Helpers
// ============================================================

fn js_arg_to_json(val: &JsValue, context: &mut Context, default: Value) -> JsResult<Value> {
    if val.is_undefined() {
        return Ok(default);
    }
    Ok(val.to_json(context)?.unwrap_or(default))
}

fn js_value_to_json(
    plugin_name: &str,
    val: &JsValue,
    context: &mut Context,
) -> Result<Value, String> {
    if val.is_undefined() {
        return Ok(Value::Null);
    }
    val.to_json(context)
        .map(|opt| opt.unwrap_or(Value::Null))
        .map_err(|err| format_js_error(plugin_name, "序列化返回值", err, context))
}

fn format_js_error(
    plugin_name: &str,
    stage: &str,
    error: JsError,
    context: &mut Context,
) -> String {
    let detail = if let Ok(opaque) = error.try_native(context) {
        opaque.to_string()
    } else {
        match error.into_opaque(context) {
            Ok(val) => format_js_value(&val, context),
            Err(fallback) => fallback.to_string(),
        }
    };
    format!("JS 插件 '{plugin_name}' {stage}失败: {detail}")
}

fn format_js_value(val: &JsValue, context: &mut Context) -> String {
    if let Some(obj) = val.as_object() {
        if let Ok(msg_val) = obj.get(js_string!("message"), context) {
            if !msg_val.is_undefined() {
                if let Ok(msg_str) = msg_val.to_string(context) {
                    let text = msg_str.to_std_string_lossy();
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
        }
    }
    val.to_string(context)
        .map(|s| s.to_std_string_lossy())
        .unwrap_or_else(|_| format!("{val:?}"))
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
        .expect_err("infinite loop must hit Boa RuntimeLimits");
        assert!(err.contains("InfiniteLoop"));
    }
}
