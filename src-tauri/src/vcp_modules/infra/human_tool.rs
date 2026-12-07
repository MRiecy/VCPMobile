//! Shared HumanTool (`/v1/human/tool`) endpoint resolution, credential isolation,
//! HTTP diagnostics, and zero-side-effect connectivity probe.
//!
//! Security boundary (VCPSafe / `localHumanTool.js`):
//! - Default mode (`human_tool_legacy_compat == false`): strictly requires an
//!   independent `human_tool_token` (`VcpToolKey`) and never falls back to the
//!   main Chat `api_key`.
//! - When `human_tool_url` is blank:
//!   - Direct server URL with an explicit non-default port (e.g. `:6005`) ->
//!     `port + 2` at root `/v1/human/tool` (matching VCPToolBox's `PORT + 2`).
//!   - Reverse-proxy URL with omitted/default 80/443 port (e.g. `https://vcp.example.com`)
//!     -> same-origin `<service_base>/v1/human/tool`.
//! - Explicit `human_tool_url` always overrides automatic derivation.
//! - Explicit legacy compatibility mode (`human_tool_legacy_compat == true`):
//!   opts into pre-VCPSafe servers where `/v1/human/tool` lives on the main
//!   service base and authenticates with the main Chat `api_key`.

use super::http_clients::{client, HttpProfile};
use super::settings_manager::{ChatEndpointMode, Settings};
use super::vcp_http_endpoint::{
    append_url_segments, resolve_service_base, validate_http_url, HttpEndpointError,
};
use reqwest::{header, redirect::Policy, Client, RequestBuilder, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;
use std::fmt;
use std::time::Duration;

const HUMAN_TOOL_SUFFIX: &str = "/v1/human/tool";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROBE_ERROR_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumanToolErrorKind {
    ConfigMissing,
    InvalidUrl,
    InvalidCredential,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanToolError {
    pub kind: HumanToolErrorKind,
    pub message: String,
}

impl HumanToolError {
    fn new(kind: HumanToolErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for HumanToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HumanToolError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanToolTarget {
    pub url: Url,
    pub token: String,
    pub legacy_compat: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HumanToolEndpointPreview {
    pub final_url: String,
    pub derived_from_main: bool,
    pub legacy_compat: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HumanToolTestResult {
    pub success: bool,
    pub status: u16,
    pub message: String,
    pub resolved_url: String,
}

fn map_endpoint_error(error: HttpEndpointError) -> HumanToolError {
    let kind = match &error {
        HttpEndpointError::Missing => HumanToolErrorKind::ConfigMissing,
        HttpEndpointError::Invalid(_) | HttpEndpointError::UnavailableRaw => {
            HumanToolErrorKind::InvalidUrl
        }
    };
    HumanToolError::new(kind, error.to_string())
}

fn normalize_explicit_human_tool_url(raw: &str) -> Result<Url, HumanToolError> {
    let mut url = validate_http_url(raw).map_err(map_endpoint_error)?;
    let trimmed = url.path().trim_end_matches('/');
    let next_path = if trimmed.ends_with(HUMAN_TOOL_SUFFIX) {
        trimmed.to_string()
    } else if let Some(prefix) = trimmed.strip_suffix("/v1") {
        format!("{prefix}{HUMAN_TOOL_SUFFIX}")
    } else {
        format!("{trimmed}{HUMAN_TOOL_SUFFIX}")
    };
    url.set_path(&next_path);
    Ok(url)
}

/// Resolve the target `/v1/human/tool` URL from server settings.
/// Returns `(url, derived_from_main)`.
pub fn resolve_human_tool_url(
    server_url: &str,
    endpoint_mode: ChatEndpointMode,
    human_tool_url: &str,
    legacy_compat: bool,
) -> Result<(Url, bool), HumanToolError> {
    if legacy_compat {
        let mut base = resolve_service_base(server_url, endpoint_mode).map_err(map_endpoint_error)?;
        append_url_segments(&mut base, &["v1", "human", "tool"]).map_err(map_endpoint_error)?;
        return Ok((base, true));
    }

    if !human_tool_url.trim().is_empty() {
        let explicit = normalize_explicit_human_tool_url(human_tool_url)?;
        return Ok((explicit, false));
    }

    let mut base = resolve_service_base(server_url, endpoint_mode).map_err(map_endpoint_error)?;
    if let Some(port) = base.port() {
        let Some(human_port) = port.checked_add(2) else {
            return Err(HumanToolError::new(
                HumanToolErrorKind::InvalidUrl,
                "主服务端口过大，无法自动推导 +2 的 HumanTool 端口；请手动填写 HumanTool 独立地址。",
            ));
        };
        base.set_port(Some(human_port)).map_err(|()| {
            HumanToolError::new(
                HumanToolErrorKind::InvalidUrl,
                "无法设置推导后的 HumanTool 端口，请手动填写 HumanTool 独立地址。",
            )
        })?;
        // Independent PORT+2 HumanTool listener always serves directly at /v1/human/tool.
        base.set_path(HUMAN_TOOL_SUFFIX);
        base.set_query(None);
        return Ok((base, true));
    }

    // Standard 80/443 reverse-proxy deployment: keep same-origin service base.
    append_url_segments(&mut base, &["v1", "human", "tool"]).map_err(map_endpoint_error)?;
    Ok((base, true))
}

fn validate_bearer_token(raw: &str, label: &str) -> Result<String, HumanToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HumanToolError::new(
            HumanToolErrorKind::ConfigMissing,
            format!("未填写 {label}"),
        ));
    }
    let header_value = format!("Bearer {trimmed}");
    if header::HeaderValue::from_str(&header_value).is_err() {
        return Err(HumanToolError::new(
            HumanToolErrorKind::InvalidCredential,
            format!("{label} 包含非法 HTTP 头字符，请检查是否误粘贴了换行或非 ASCII 字符。"),
        ));
    }
    Ok(trimmed.to_string())
}

/// Resolve the complete HumanTool target (URL + Bearer credential) for a feature.
/// Never silently falls back to the main Chat API Key in default isolated mode.
pub fn resolve_human_tool_target(
    settings: &Settings,
    feature_label: &str,
) -> Result<HumanToolTarget, HumanToolError> {
    let legacy_compat = settings.server.human_tool_legacy_compat;
    let (url, _) = resolve_human_tool_url(
        &settings.server.url,
        settings.server.endpoint_mode,
        &settings.server.human_tool_url,
        legacy_compat,
    )?;

    if legacy_compat {
        if settings.server.api_key.trim().is_empty() {
            return Err(HumanToolError::new(
                HumanToolErrorKind::ConfigMissing,
                format!(
                    "{feature_label}已开启兼容旧版后端，但未配置主 API Key，请在 设置 → 服务器连接 中填写。"
                ),
            ));
        }
        let token = validate_bearer_token(&settings.server.api_key, "API Key")?;
        return Ok(HumanToolTarget {
            url,
            token,
            legacy_compat: true,
        });
    }

    if settings.server.human_tool_token.trim().is_empty() {
        return Err(HumanToolError::new(
            HumanToolErrorKind::ConfigMissing,
            format!(
                "{feature_label}需要 HumanTool 独立令牌（VcpToolKey）。请在 设置 → 服务器连接 中填写；若后端尚未升级到 VCPSafe，可手动开启「兼容旧版后端」。"
            ),
        ));
    }
    let token = validate_bearer_token(&settings.server.human_tool_token, "HumanTool 独立令牌")?;
    Ok(HumanToolTarget {
        url,
        token,
        legacy_compat: false,
    })
}

/// Build an authenticated `POST /v1/human/tool` request carrying plain-text `TOOL_REQUEST` body.
pub fn build_tool_request(
    http_client: &Client,
    target: &HumanToolTarget,
    body: String,
) -> RequestBuilder {
    http_client
        .post(target.url.clone())
        .bearer_auth(&target.token)
        .header(header::CONTENT_TYPE, "text/plain;charset=UTF-8")
        .header(header::ACCEPT, "application/json")
        .body(body)
}

/// Build an authenticated `POST /v1/human/tool` request using the shared AdminApi HTTP profile.
pub fn shared_tool_request(target: &HumanToolTarget, body: String) -> RequestBuilder {
    build_tool_request(client(HttpProfile::AdminApi), target, body)
}

/// Format a safe host[:port] label without leaking paths, queries, or credentials.
pub fn target_endpoint_label(url: &Url) -> String {
    let host = url.host_str().unwrap_or("unknown");
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// Extract a sanitized JSON `error`/`message` diagnostic from a server error body.
pub fn extract_error_detail(body: Option<&[u8]>) -> Option<String> {
    let bytes = body?;
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let object = value.as_object()?;
    for key in ["error", "message"] {
        if let Some(message) = object.get(key).and_then(Value::as_str) {
            let clean: String = message.chars().filter(|ch| !ch.is_control()).collect();
            let trimmed = clean.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Map HumanTool HTTP failure status codes to actionable user-facing guidance.
pub fn describe_http_status_error(
    status: StatusCode,
    body: Option<&[u8]>,
    legacy_compat: bool,
) -> String {
    let detail = extract_error_detail(body);
    match status {
        StatusCode::UNAUTHORIZED => {
            if legacy_compat {
                "旧版 HumanTool 鉴权失败（401），请检查主 API Key；若后端已升级到 VCPSafe，请关闭「兼容旧版后端」并填写独立令牌。".to_string()
            } else if detail
                .as_deref()
                .is_some_and(|text| text.contains("Bearer token required"))
            {
                "HumanTool 鉴权失败（401）：当前请求可能命中了主服务端口而非独立 HumanTool 端口，请检查 HumanTool 独立地址或反代配置。".to_string()
            } else {
                "HumanTool 独立令牌校验失败（401），请检查 设置 → 服务器连接 中的 HumanTool 独立令牌（不要填写主 API Key）。".to_string()
            }
        }
        StatusCode::FORBIDDEN => {
            "后端拒绝执行该工具或子命令（403）。请检查后端 VCPSafe 保险库 humanTool 白名单（需放行 DailyNote/create、LightMemo、VCPForum/CreatePost 或设为 \"all\"）。".to_string()
        }
        StatusCode::NOT_FOUND => {
            if legacy_compat {
                "主服务未找到 /v1/human/tool（404）。后端可能已升级至新版 VCPSafe，请关闭「兼容旧版后端」并配置独立令牌。".to_string()
            } else {
                "目标地址未提供 /v1/human/tool（404）。请检查 HumanTool 独立地址、反代规则或后端是否已启用 humanTool 监听。".to_string()
            }
        }
        StatusCode::PAYLOAD_TOO_LARGE => {
            "请求内容超过新版 HumanTool 256KB 上限（413），请精简内容后重试。".to_string()
        }
        StatusCode::TOO_MANY_REQUESTS => {
            "请求过于频繁，已被服务器临时限制，请稍后再试。".to_string()
        }
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => detail
            .map(|text| format!("HumanTool 请求格式错误（{}）: {text}", status.as_u16()))
            .unwrap_or_else(|| "HumanTool 请求格式不符合服务端契约。".to_string()),
        _ if status.is_redirection() => {
            format!(
                "HumanTool 服务器返回重定向（{}），已拒绝携带令牌跟随，请检查配置地址。",
                status.as_u16()
            )
        }
        _ if status.is_server_error() => detail
            .map(|text| format!("HumanTool 工具执行失败（{}）: {text}", status.as_u16()))
            .unwrap_or_else(|| format!("HumanTool 工具执行失败（HTTP {}）。", status.as_u16())),
        _ => detail
            .map(|text| format!("HumanTool 请求失败（{}）: {text}", status.as_u16()))
            .unwrap_or_else(|| format!("HumanTool 请求失败（HTTP {}）。", status.as_u16())),
    }
}

/// Map transport errors to actionable HumanTool guidance without leaking secrets.
pub fn describe_transport_error(url: &Url, is_timeout: bool, legacy_compat: bool) -> String {
    let endpoint = target_endpoint_label(url);
    if is_timeout {
        return format!(
            "连接 HumanTool 服务（{endpoint}）超时，请检查网络连通性、端口放行或反向代理配置。"
        );
    }
    if legacy_compat {
        format!("无法连接旧版 HumanTool 服务（{endpoint}），请检查主服务器地址与网络状态。")
    } else {
        format!(
            "无法连接 HumanTool 服务（{endpoint}）。请检查后端 VCPSafe 是否已启用 humanTool 监听，以及独立端口或反代是否正确放行。"
        )
    }
}

/// Preview the effective HumanTool URL for live display in Settings.
#[tauri::command]
pub fn preview_human_tool_endpoint(
    vcp_url: String,
    chat_endpoint_mode: ChatEndpointMode,
    human_tool_url: String,
    human_tool_legacy_compat: bool,
) -> Result<HumanToolEndpointPreview, String> {
    let (url, derived_from_main) = resolve_human_tool_url(
        &vcp_url,
        chat_endpoint_mode,
        &human_tool_url,
        human_tool_legacy_compat,
    )
    .map_err(|error| error.to_string())?;
    Ok(HumanToolEndpointPreview {
        final_url: url.to_string(),
        derived_from_main,
        legacy_compat: human_tool_legacy_compat,
    })
}

/// Probe HumanTool endpoint reachability and Bearer credential validity without
/// triggering any tool execution.
///
/// Both `localHumanTool.js` and legacy `/v1/human/tool` verify the Bearer token
/// before validating the request body; sending `{}` yields `401` on invalid
/// tokens and `400` once authentication succeeds.
#[tauri::command]
pub async fn test_human_tool_connection(
    vcp_url: String,
    vcp_api_key: String,
    chat_endpoint_mode: ChatEndpointMode,
    human_tool_url: String,
    human_tool_token: String,
    human_tool_legacy_compat: bool,
) -> Result<HumanToolTestResult, String> {
    let mut settings = Settings::default();
    settings.server.url = vcp_url;
    settings.server.api_key = vcp_api_key;
    settings.server.endpoint_mode = chat_endpoint_mode;
    settings.server.human_tool_url = human_tool_url;
    settings.server.human_tool_token = human_tool_token;
    settings.server.human_tool_legacy_compat = human_tool_legacy_compat;

    let target =
        resolve_human_tool_target(&settings, "HumanTool 测试").map_err(|error| error.to_string())?;

    // Transient single-use client per http_clients.rs rule 4 to avoid stale pooled connections.
    let probe_client = Client::builder()
        .connect_timeout(PROBE_TIMEOUT)
        .timeout(PROBE_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .map_err(|error| format!("无法初始化连接测试客户端: {error}"))?;

    let response = probe_client
        .post(target.url.clone())
        .bearer_auth(&target.token)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body("{}")
        .send()
        .await
        .map_err(|error| {
            describe_transport_error(&target.url, error.is_timeout(), target.legacy_compat)
        })?;

    let status = response.status();
    let body = response
        .bytes()
        .await
        .ok()
        .filter(|bytes| bytes.len() <= MAX_PROBE_ERROR_BYTES);
    let body_slice = body.as_deref();
    let resolved_url = target.url.to_string();

    let (success, message) = match status {
        StatusCode::BAD_REQUEST | StatusCode::OK => (
            true,
            if target.legacy_compat {
                "连接成功！旧版主服务 HumanTool 端点可达且主 API Key 校验通过".to_string()
            } else {
                "连接成功！HumanTool 独立端点可达且令牌校验通过".to_string()
            },
        ),
        StatusCode::FORBIDDEN => (
            true,
            "端点可达且令牌有效（403：请注意后端白名单需放行对应工具）".to_string(),
        ),
        _ => (
            false,
            describe_http_status_error(status, body_slice, target.legacy_compat),
        ),
    };

    Ok(HumanToolTestResult {
        success,
        status: status.as_u16(),
        message,
        resolved_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::settings_manager::ServerConfig;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;

    #[test]
    fn url_resolution_handles_direct_port_plus_two_reverse_proxy_explicit_and_legacy() {
        // 1) Direct connection with explicit port -> port + 2 at root /v1/human/tool
        for (input, expected) in [
            (
                "http://192.168.1.10:6005",
                "http://192.168.1.10:6007/v1/human/tool",
            ),
            (
                "http://192.168.1.10:6005/v1/chatvcp/completions?tenant=mobile",
                "http://192.168.1.10:6007/v1/human/tool",
            ),
            (
                "https://[2001:db8::1]:8443/proxy/v1/chat/completions",
                "https://[2001:db8::1]:8445/v1/human/tool",
            ),
        ] {
            let (url, derived) =
                resolve_human_tool_url(input, ChatEndpointMode::VcpTools, "", false).unwrap();
            assert!(derived);
            assert_eq!(url.as_str(), expected);
        }

        // 2) Reverse proxy (default 80/443 port omitted) -> same-origin /v1/human/tool
        for (input, expected) in [
            (
                "https://vcp.vcpmobile.cn",
                "https://vcp.vcpmobile.cn/v1/human/tool",
            ),
            (
                "https://vcp.vcpmobile.cn/v1/chatvcp/completions",
                "https://vcp.vcpmobile.cn/v1/human/tool",
            ),
            (
                "https://vcp.vcpmobile.cn/sub/v1/chat/completions",
                "https://vcp.vcpmobile.cn/sub/v1/human/tool",
            ),
            (
                "http://vcp.local:80/v1/chat/completions",
                "http://vcp.local/v1/human/tool",
            ),
        ] {
            let (url, derived) =
                resolve_human_tool_url(input, ChatEndpointMode::Standard, "", false).unwrap();
            assert!(derived);
            assert_eq!(url.as_str(), expected);
        }

        // 3) Explicit human_tool_url always overrides main URL (even in Raw mode or empty main URL)
        for (explicit, expected) in [
            (
                "https://vcp.vcpmobile.cn/v1/human/tool",
                "https://vcp.vcpmobile.cn/v1/human/tool",
            ),
            (
                "https://vcp.vcpmobile.cn/v1/human/tool/",
                "https://vcp.vcpmobile.cn/v1/human/tool",
            ),
            (
                "https://vcp.vcpmobile.cn",
                "https://vcp.vcpmobile.cn/v1/human/tool",
            ),
            (
                "https://vcp.vcpmobile.cn/v1",
                "https://vcp.vcpmobile.cn/v1/human/tool",
            ),
            (
                "http://192.168.1.10:6007",
                "http://192.168.1.10:6007/v1/human/tool",
            ),
            (
                "https://vcp.vcpmobile.cn/edge/proxy",
                "https://vcp.vcpmobile.cn/edge/proxy/v1/human/tool",
            ),
        ] {
            let (url, derived) =
                resolve_human_tool_url("", ChatEndpointMode::Raw, explicit, false).unwrap();
            assert!(!derived);
            assert_eq!(url.as_str(), expected);
        }

        // 4) Port overflow rejected cleanly
        let overflow = resolve_human_tool_url(
            "http://127.0.0.1:65534",
            ChatEndpointMode::Standard,
            "",
            false,
        )
        .unwrap_err();
        assert_eq!(overflow.kind, HumanToolErrorKind::InvalidUrl);

        // 5) Legacy compat ignores human_tool_url and uses main service base
        let (legacy_url, derived) = resolve_human_tool_url(
            "http://192.168.1.10:6005/proxy/v1/chatvcp/completions",
            ChatEndpointMode::VcpTools,
            "https://ignored.example/v1/human/tool",
            true,
        )
        .unwrap();
        assert!(derived);
        assert_eq!(
            legacy_url.as_str(),
            "http://192.168.1.10:6005/proxy/v1/human/tool"
        );
    }

    #[test]
    fn credential_isolation_never_falls_back_to_main_api_key_silently() {
        let mut settings = Settings {
            server: ServerConfig {
                url: "https://vcp.vcpmobile.cn".into(),
                api_key: "main-chat-key".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        // Isolated default mode rejects missing human_tool_token even when api_key is set
        let missing = resolve_human_tool_target(&settings, "日记中心").unwrap_err();
        assert_eq!(missing.kind, HumanToolErrorKind::ConfigMissing);
        assert!(missing.message.contains("VcpToolKey"));

        // Filling human_tool_token uses ONLY human_tool_token
        settings.server.human_tool_token = "independent-tool-token".into();
        let isolated = resolve_human_tool_target(&settings, "日记中心").unwrap();
        assert_eq!(isolated.token, "independent-tool-token");
        assert!(!isolated.legacy_compat);

        // Explicit legacy compat opt-in switches to main api_key and main endpoint
        settings.server.url = "http://127.0.0.1:6005".into();
        settings.server.human_tool_legacy_compat = true;
        let legacy = resolve_human_tool_target(&settings, "日记中心").unwrap();
        assert_eq!(legacy.token, "main-chat-key");
        assert_eq!(legacy.url.as_str(), "http://127.0.0.1:6005/v1/human/tool");
        assert!(legacy.legacy_compat);
    }

    #[tokio::test]
    async fn probe_distinguishes_valid_token_invalid_token_and_missing_route() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/v1/human/tool",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok());
                if auth == Some("Bearer good-human-token") {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Function name must be a non-empty string." })),
                    )
                } else {
                    (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Unauthorized" })))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let ok_res = test_human_tool_connection(
            "https://vcp.example.invalid".into(),
            "main-key".into(),
            ChatEndpointMode::Standard,
            format!("http://{address}/v1/human/tool"),
            "good-human-token".into(),
            false,
        )
        .await
        .unwrap();
        assert!(ok_res.success);
        assert_eq!(ok_res.status, 400);

        let bad_res = test_human_tool_connection(
            "https://vcp.example.invalid".into(),
            "main-key".into(),
            ChatEndpointMode::Standard,
            format!("http://{address}"),
            "wrong-token".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!bad_res.success);
        assert_eq!(bad_res.status, 401);

        let not_found_res = test_human_tool_connection(
            "https://vcp.example.invalid".into(),
            "main-key".into(),
            ChatEndpointMode::Standard,
            format!("http://{address}/missing"),
            "good-human-token".into(),
            false,
        )
        .await
        .unwrap();
        assert!(!not_found_res.success);
        assert_eq!(not_found_res.status, 404);

        server.abort();
    }
}
