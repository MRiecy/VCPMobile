//! Loopback HTTP Bridge & `CliNativeBridge` implementation for `VCPMobileCLI`.
//!
//! Binds an ephemeral `127.0.0.1:<port>` HTTP/1.1 endpoint protected by a
//! per-process 256-bit bearer token, and injects `VCP_BRIDGE_ADDR` +
//! `VCP_BRIDGE_TOKEN` into PRoot container environments so shell/curl/Python
//! scripts can invoke any VCPMobile Host API seamlessly.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{json, Value};
use tauri::AppHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::types::{HostApiCallRequest, HostApiCallResponse, HostApiError};
use crate::vcp_modules::cli::native_bridge::{
    CliBridgePrivilegeTier, CliNativeBridge, CliNativeBridgeRequest, CliNativeBridgeResponse,
    CliNativeCapability,
};

const BRIDGE_HTTP_PATH: &str = "/v1/host-api";
const BRIDGE_CATALOG_PATH: &str = "/v1/host-api/catalog";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(15);

pub struct HostApiCliBridge {
    app: AppHandle,
    addr: SocketAddr,
    endpoint_url: String,
    token: String,
    privilege_tier: CliBridgePrivilegeTier,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for HostApiCliBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostApiCliBridge")
            .field("addr", &self.addr)
            .field("endpoint_url", &self.endpoint_url)
            .field("privilege_tier", &self.privilege_tier)
            .finish()
    }
}

impl Drop for HostApiCliBridge {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl HostApiCliBridge {
    pub async fn start(app: AppHandle) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("无法绑定 Host API 本地回环端口: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("无法读取 Host API 本地回环地址: {e}"))?;

        let mut token_bytes = [0u8; 32];
        OsRng.fill_bytes(&mut token_bytes);
        let token = hex::encode(token_bytes);
        let endpoint_url = format!("http://127.0.0.1:{}{}", addr.port(), BRIDGE_HTTP_PATH);
        let privilege_tier = detect_current_privilege_tier(&app).await;
        let shutdown = CancellationToken::new();

        let bridge = Arc::new(Self {
            app: app.clone(),
            addr,
            endpoint_url,
            token: token.clone(),
            privilege_tier,
            shutdown: shutdown.clone(),
        });

        spawn_accept_loop(listener, app, token, shutdown);
        Ok(bridge)
    }

    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }
}

async fn detect_current_privilege_tier(app: &AppHandle) -> CliBridgePrivilegeTier {
    #[cfg(target_os = "android")]
    {
        let app_clone = app.clone();
        let is_root = tauri::async_runtime::spawn_blocking(move || {
            tauri_plugin_vcp_mobile::system::check_root_access(app_clone)
                .map(|r| r.is_root)
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if is_root {
            return CliBridgePrivilegeTier::Root;
        }
        if let Ok(shizuku) = tauri_plugin_vcp_mobile::takeover::get_shizuku_status(app).await {
            if shizuku.available {
                return CliBridgePrivilegeTier::Shizuku;
            }
        }
        CliBridgePrivilegeTier::AppSandbox
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        CliBridgePrivilegeTier::AppSandbox
    }
}

#[async_trait]
impl CliNativeBridge for HostApiCliBridge {
    fn privilege_tier(&self) -> CliBridgePrivilegeTier {
        self.privilege_tier
    }

    fn capabilities(&self) -> Vec<CliNativeCapability> {
        vec![
            CliNativeCapability::DeviceStatus,
            CliNativeCapability::Clipboard,
            CliNativeCapability::Notification,
            CliNativeCapability::FileShare,
            CliNativeCapability::HostShell,
        ]
    }

    fn container_env(&self) -> Vec<(String, String)> {
        vec![
            ("VCP_BRIDGE_ADDR".to_string(), self.endpoint_url.clone()),
            ("VCP_BRIDGE_TOKEN".to_string(), self.token.clone()),
        ]
    }

    async fn dispatch(
        &self,
        request: CliNativeBridgeRequest,
    ) -> Result<CliNativeBridgeResponse, String> {
        let method = resolve_cli_bridge_method(request.capability, &request.action)?;
        let response = super::dispatch(
            &self.app,
            HostApiCallRequest {
                method,
                params: request.args,
                caller_plugin: Some("vcp-mobile-cli".to_string()),
            },
        )
        .await;

        if response.ok {
            let stdout = serde_json::to_string_pretty(&response.data.unwrap_or(Value::Null))
                .map_err(|e| format!("序列化 Host API 响应失败: {e}"))?;
            Ok(CliNativeBridgeResponse {
                ok: true,
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        } else {
            let err_msg = response
                .error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "execution_failed: unknown host api error".to_string());
            Ok(CliNativeBridgeResponse {
                ok: false,
                stdout: String::new(),
                stderr: err_msg,
                exit_code: 1,
            })
        }
    }
}

fn resolve_cli_bridge_method(
    capability: CliNativeCapability,
    action: &str,
) -> Result<String, String> {
    let trimmed = action.trim();
    if trimmed.is_empty() {
        return Err("CLI native bridge action 不能为空".to_string());
    }
    if trimmed.starts_with("app.")
        || trimmed.starts_with("device.")
        || trimmed.starts_with("android.")
    {
        return Ok(trimmed.to_string());
    }

    let mapped = match (capability, trimmed) {
        (CliNativeCapability::DeviceStatus, "info" | "device") => "device.info.get",
        (CliNativeCapability::DeviceStatus, "battery") => "device.battery.get",
        (CliNativeCapability::DeviceStatus, "network") => "device.network.get",
        (CliNativeCapability::DeviceStatus, "storage" | "disk") => "device.storage.get",
        (CliNativeCapability::DeviceStatus, "sensors") => "device.sensors.sample",
        (CliNativeCapability::Clipboard, "read" | "get") => "device.clipboard.read",
        (CliNativeCapability::Clipboard, "write" | "set") => "device.clipboard.write",
        (CliNativeCapability::Notification, "send") => "device.notification.send",
        (CliNativeCapability::Notification, "list") => "android.notifications.list",
        (CliNativeCapability::Notification, "reply") => "android.notifications.reply",
        (CliNativeCapability::Notification, "dismiss") => "android.notifications.dismiss",
        (CliNativeCapability::FileShare, "list") => "app.workspace.list",
        (CliNativeCapability::FileShare, "read") => "app.workspace.read_text",
        (CliNativeCapability::FileShare, "write") => "app.workspace.write_text",
        (CliNativeCapability::FileShare, "open_url") => "device.intent.open_url",
        (CliNativeCapability::HostShell, "shizuku" | "shizuku_exec") => "android.shizuku.exec",
        (CliNativeCapability::HostShell, "shizuku_status") => "android.shizuku.status",
        (CliNativeCapability::HostShell, "root" | "root_exec") => "android.root.exec",
        (CliNativeCapability::HostShell, "root_status") => "android.root.status",
        _ => {
            return Err(format!(
                "不支持的 CLI 桥接动作 '{trimmed}' (capability: {:?})",
                capability
            ))
        }
    };
    Ok(mapped.to_string())
}

fn spawn_accept_loop(
    listener: TcpListener,
    app: AppHandle,
    expected_token: String,
    shutdown: CancellationToken,
) {
    tokio::spawn(async move {
        let expected_token = Arc::new(expected_token);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    break;
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _peer)) => {
                            let app_clone = app.clone();
                            let token_clone = Arc::clone(&expected_token);
                            tokio::spawn(async move {
                                let _ = handle_http_connection(stream, app_clone, &token_clone).await;
                            });
                        }
                        Err(error) => {
                            log::warn!("[HostApiBridge] Loopback accept error: {error}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    });
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    auth_header: Option<String>,
    body: Vec<u8>,
}

enum HttpParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
    Timeout,
    Io,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_bearer_header(header_value: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = header_value else {
        return false;
    };
    let trimmed = raw.trim();
    let Some((scheme, provided)) = trimmed.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return false;
    }
    constant_time_eq(provided.trim().as_bytes(), expected_token.as_bytes())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest, HttpParseError> {
    tokio::time::timeout(SOCKET_READ_TIMEOUT, async {
        let mut buffer = Vec::with_capacity(4096);
        let mut temp = [0u8; 4096];

        let header_end = loop {
            if let Some(pos) = find_header_end(&buffer) {
                break pos;
            }
            if buffer.len() >= MAX_HEADER_BYTES {
                return Err(HttpParseError::PayloadTooLarge);
            }
            let n = stream
                .read(&mut temp)
                .await
                .map_err(|_| HttpParseError::Io)?;
            if n == 0 {
                return Err(HttpParseError::BadRequest(
                    "empty or incomplete HTTP headers",
                ));
            }
            buffer.extend_from_slice(&temp[..n]);
        };

        let header_str = std::str::from_utf8(&buffer[..header_end])
            .map_err(|_| HttpParseError::BadRequest("invalid UTF-8 in HTTP headers"))?;
        let mut lines = header_str.split("\r\n");
        let request_line = lines
            .next()
            .ok_or(HttpParseError::BadRequest("missing HTTP request line"))?;
        let mut parts = request_line.split_whitespace();
        let method = parts
            .next()
            .ok_or(HttpParseError::BadRequest("missing HTTP method"))?
            .to_ascii_uppercase();
        let raw_target = parts
            .next()
            .ok_or(HttpParseError::BadRequest("missing HTTP target"))?;
        let path = raw_target
            .split('?')
            .next()
            .unwrap_or(raw_target)
            .to_string();

        let mut auth_header: Option<String> = None;
        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;

        for line in lines {
            if line.is_empty() {
                continue;
            }
            let Some((name, val)) = line.split_once(':') else {
                return Err(HttpParseError::BadRequest("malformed HTTP header"));
            };
            let name = name.trim();
            let val = val.trim();
            if name.eq_ignore_ascii_case("authorization") {
                auth_header = Some(val.to_string());
            } else if name.eq_ignore_ascii_case("content-length") {
                let len = val
                    .parse::<usize>()
                    .map_err(|_| HttpParseError::BadRequest("invalid Content-Length"))?;
                if len > MAX_BODY_BYTES {
                    return Err(HttpParseError::PayloadTooLarge);
                }
                content_length = Some(len);
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }

        let body_start = header_end + 4;
        let mut remainder = buffer[body_start..].to_vec();

        let body = if is_chunked {
            read_chunked_body(stream, &mut remainder).await?
        } else if let Some(expected_len) = content_length {
            if remainder.len() > expected_len {
                remainder.truncate(expected_len);
            }
            while remainder.len() < expected_len {
                let needed = (expected_len - remainder.len()).min(temp.len());
                let n = stream
                    .read(&mut temp[..needed])
                    .await
                    .map_err(|_| HttpParseError::Io)?;
                if n == 0 {
                    return Err(HttpParseError::BadRequest(
                        "unexpected EOF while reading HTTP body",
                    ));
                }
                remainder.extend_from_slice(&temp[..n]);
            }
            remainder
        } else {
            Vec::new()
        };

        Ok(ParsedHttpRequest {
            method,
            path,
            auth_header,
            body,
        })
    })
    .await
    .map_err(|_| HttpParseError::Timeout)?
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> Result<Vec<u8>, HttpParseError> {
    let mut decoded = Vec::new();
    let mut temp = [0u8; 4096];

    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if buf.len() > MAX_BODY_BYTES + 1024 {
                return Err(HttpParseError::PayloadTooLarge);
            }
            let n = stream
                .read(&mut temp)
                .await
                .map_err(|_| HttpParseError::Io)?;
            if n == 0 {
                return Err(HttpParseError::BadRequest(
                    "unexpected EOF in chunked encoding",
                ));
            }
            buf.extend_from_slice(&temp[..n]);
        };

        let size_line = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| HttpParseError::BadRequest("invalid chunk size header"))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| HttpParseError::BadRequest("invalid hex chunk size"))?;
        buf.drain(..line_end + 2);

        if chunk_size == 0 {
            break;
        }
        if decoded.len().saturating_add(chunk_size) > MAX_BODY_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }

        while buf.len() < chunk_size + 2 {
            let n = stream
                .read(&mut temp)
                .await
                .map_err(|_| HttpParseError::Io)?;
            if n == 0 {
                return Err(HttpParseError::BadRequest(
                    "unexpected EOF in chunk payload",
                ));
            }
            buf.extend_from_slice(&temp[..n]);
        }

        decoded.extend_from_slice(&buf[..chunk_size]);
        if &buf[chunk_size..chunk_size + 2] != b"\r\n" {
            return Err(HttpParseError::BadRequest(
                "missing CRLF after chunk payload",
            ));
        }
        buf.drain(..chunk_size + 2);
    }

    Ok(decoded)
}

async fn write_json_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    payload: &impl serde::Serialize,
) -> Result<(), std::io::Error> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| {
        b"{\"ok\":false,\"error\":{\"code\":\"execution_failed\",\"message\":\"serialization_failed\"},\"durationMs\":0}".to_vec()
    });
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        status_code,
        reason,
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}

async fn handle_http_connection(
    mut stream: TcpStream,
    app: AppHandle,
    expected_token: &str,
) -> Result<(), std::io::Error> {
    let req = match read_http_request(&mut stream).await {
        Ok(r) => r,
        Err(HttpParseError::PayloadTooLarge) => {
            return write_json_response(
                &mut stream,
                413,
                "Payload Too Large",
                &HostApiCallResponse::failure(
                    HostApiError::invalid_request("HTTP 请求体超过 1 MiB 限制"),
                    0,
                ),
            )
            .await;
        }
        Err(HttpParseError::Timeout) => {
            return write_json_response(
                &mut stream,
                408,
                "Request Timeout",
                &HostApiCallResponse::failure(
                    HostApiError::invalid_request("读取 HTTP 请求超时"),
                    0,
                ),
            )
            .await;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            return write_json_response(
                &mut stream,
                400,
                "Bad Request",
                &HostApiCallResponse::failure(HostApiError::invalid_request(msg), 0),
            )
            .await;
        }
        Err(HttpParseError::Io) => return Ok(()),
    };

    if !verify_bearer_header(req.auth_header.as_deref(), expected_token) {
        return write_json_response(
            &mut stream,
            401,
            "Unauthorized",
            &HostApiCallResponse::failure(
                HostApiError::permission_denied("无效或缺失的 VCP_BRIDGE_TOKEN"),
                0,
            ),
        )
        .await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", BRIDGE_CATALOG_PATH) => {
            let catalog = super::get_catalog();
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "count": catalog.len(),
                    "entries": catalog,
                }),
            )
            .await
        }
        ("POST", BRIDGE_HTTP_PATH) => {
            let mut call_req: HostApiCallRequest = match serde_json::from_slice(&req.body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    return write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &HostApiCallResponse::failure(
                            HostApiError::invalid_request(format!("无效的 JSON 请求体: {err}")),
                            0,
                        ),
                    )
                    .await;
                }
            };
            if call_req.caller_plugin.is_none() {
                call_req.caller_plugin = Some("vcp-mobile-cli-http".to_string());
            }
            let response = super::dispatch(&app, call_req).await;
            write_json_response(&mut stream, 200, "OK", &response).await
        }
        ("POST", _) | ("GET", _) => {
            write_json_response(
                &mut stream,
                404,
                "Not Found",
                &HostApiCallResponse::failure(
                    HostApiError::unknown_method(&format!("HTTP {} {}", req.method, req.path)),
                    0,
                ),
            )
            .await
        }
        _ => {
            write_json_response(
                &mut stream,
                405,
                "Method Not Allowed",
                &HostApiCallResponse::failure(
                    HostApiError::invalid_request(
                        "仅支持 POST /v1/host-api 或 GET /v1/host-api/catalog",
                    ),
                    0,
                ),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_token_validation_is_exact_and_case_insensitive_on_scheme() {
        let secret = "0123456789abcdef0123456789abcdef";
        assert!(verify_bearer_header(
            Some("Bearer 0123456789abcdef0123456789abcdef"),
            secret
        ));
        assert!(verify_bearer_header(
            Some("bearer 0123456789abcdef0123456789abcdef"),
            secret
        ));
        assert!(!verify_bearer_header(
            Some("Bearer 0123456789abcdef0123456789abcde0"),
            secret
        ));
        assert!(!verify_bearer_header(Some("Basic abc"), secret));
        assert!(!verify_bearer_header(None, secret));
    }

    #[test]
    fn cli_capability_shorthand_and_dotted_methods_resolve_cleanly() {
        assert_eq!(
            resolve_cli_bridge_method(CliNativeCapability::DeviceStatus, "battery").ok(),
            Some("device.battery.get".to_string())
        );
        assert_eq!(
            resolve_cli_bridge_method(CliNativeCapability::DeviceStatus, "app.agent.list").ok(),
            Some("app.agent.list".to_string())
        );
        assert!(resolve_cli_bridge_method(CliNativeCapability::Clipboard, "").is_err());
    }
}
