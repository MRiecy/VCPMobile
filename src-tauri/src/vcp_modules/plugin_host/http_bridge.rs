//! HTTP Webhook Plugin Bridge (`communication.protocol == "http"`).
//!
//! Dispatches `{ toolName, args, config }` via bounded `reqwest` POST to
//! `entryPoint.command` URL with enforced timeout and response size limits.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use super::js_engine::normalize_static_poll_output;
use super::proot_stdio::parse_stdio_stdout_payload;
use super::types::PluginManifest;

const MIN_HTTP_TIMEOUT_MS: u64 = 500;
const MAX_HTTP_TIMEOUT_MS: u64 = 120_000;
const MAX_HTTP_BRIDGE_BYTES: usize = 4 * 1024 * 1024;

fn http_bridge_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent("VCPMobile-HttpPluginBridge/1.0")
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|err| format!("初始化 HTTP 插件桥客户端失败: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Executes a `synchronous` or `asynchronous` HTTP plugin.
pub async fn execute_http_plugin(
    manifest: &PluginManifest,
    config_values: &BTreeMap<String, Value>,
    args: Value,
) -> Result<Value, String> {
    let payload = json!({
        "toolName": manifest.name,
        "pluginType": manifest.plugin_type,
        "mode": "execute",
        "args": args,
        "config": config_values,
    });
    post_http_plugin_request(manifest, payload).await
}

/// Polls a `static` HTTP plugin and maps response into placeholder values.
pub async fn poll_http_static_plugin(
    manifest: &PluginManifest,
    config_values: &BTreeMap<String, Value>,
) -> Result<HashMap<String, String>, String> {
    let payload = json!({
        "toolName": manifest.name,
        "pluginType": manifest.plugin_type,
        "mode": "poll",
        "args": {},
        "config": config_values,
    });
    let raw = post_http_plugin_request(manifest, payload).await?;
    normalize_static_poll_output(manifest, raw)
}

async fn post_http_plugin_request(
    manifest: &PluginManifest,
    payload: Value,
) -> Result<Value, String> {
    let endpoint = manifest.entry_point.command.trim();
    let parsed_url = url::Url::parse(endpoint).map_err(|err| {
        format!(
            "HTTP 插件 '{}' URL 非法 ('{endpoint}'): {err}",
            manifest.name
        )
    })?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(format!(
            "HTTP 插件 '{}' 仅支持 http/https 协议",
            manifest.name
        ));
    }

    let timeout = Duration::from_millis(
        manifest
            .communication
            .timeout
            .clamp(MIN_HTTP_TIMEOUT_MS, MAX_HTTP_TIMEOUT_MS),
    );
    let client = http_bridge_client()?;

    let resp = client
        .post(parsed_url)
        .timeout(timeout)
        .json(&payload)
        .send()
        .await
        .map_err(|err| format!("HTTP 插件 '{}' 请求失败: {err}", manifest.name))?;

    let status = resp.status();
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|err| format!("HTTP 插件 '{}' 读取响应流失败: {err}", manifest.name))?;
        if body.len().saturating_add(chunk.len()) > MAX_HTTP_BRIDGE_BYTES {
            return Err(format!(
                "HTTP 插件 '{}' 响应超过 4MB 安全上限",
                manifest.name
            ));
        }
        body.extend_from_slice(&chunk);
    }

    let text = String::from_utf8_lossy(&body).into_owned();
    if !status.is_success() {
        let preview: String = text.chars().take(512).collect();
        return Err(format!(
            "HTTP 插件 '{}' 返回非成功状态 HTTP {}: {}",
            manifest.name,
            status.as_u16(),
            preview
        ));
    }

    parse_stdio_stdout_payload(&manifest.name, &text)
}
