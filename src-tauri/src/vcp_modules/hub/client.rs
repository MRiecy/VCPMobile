//! HTTP client and reverse-proxy-safe URL builder for VChat Mobile Hub.
//!
//! All endpoint paths are appended via `vcp_http_endpoint::append_url_segments`
//! so reverse-proxy subpaths (e.g. `https://host/vcp`) are never truncated.
//! Authentication uses `Authorization: Bearer <token>` headers exclusively.

use super::types::{
    HubBootstrapResponse, HubBulkRequest, HubChangesResponse, HubErrorEnvelope, HubHealthResponse,
    HubInfoResponse, HubSearchRequest, HubSearchResponse, HubTopicMessagesResponse,
};
use crate::vcp_modules::agent::avatar_service::MAX_AVATAR_BYTES;
use crate::vcp_modules::infra::utils::calculate_sha256;
use crate::vcp_modules::infra::vcp_http_endpoint::{append_url_segments, validate_http_url};
use crate::vcp_modules::topic_types::TopicKey;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use reqwest::{Client, Response, StatusCode};
use serde::de::DeserializeOwned;
use std::fmt;
use std::io::Read;
use std::time::Duration;
use url::Url;

const MAX_JSON_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub enum HubClientError {
    InvalidEndpoint(String),
    Unauthorized(String),
    CdsUnavailable(String),
    NotFound(String),
    BadRequest(String),
    Http {
        status: u16,
        code: Option<String>,
        message: String,
        #[allow(dead_code)] // Inspected by M1.4 / Step 2+ retry policies
        retryable: bool,
    },
    Transport(String),
    Decode(String),
}

impl HubClientError {
    #[allow(dead_code)] // Consumed by M1.4 / Step 2+ retry policies
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::CdsUnavailable(_) | Self::Transport(_) => true,
            Self::Http { retryable, status, .. } => *retryable || *status >= 500,
            Self::InvalidEndpoint(_)
            | Self::Unauthorized(_)
            | Self::NotFound(_)
            | Self::BadRequest(_)
            | Self::Decode(_) => false,
        }
    }

    #[allow(dead_code)] // Consumed by M1.4 navigation hydration
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    pub fn is_cds_unavailable(&self) -> bool {
        matches!(self, Self::CdsUnavailable(_))
    }
}

impl fmt::Display for HubClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEndpoint(msg) => write!(f, "中枢地址无效: {msg}"),
            Self::Unauthorized(msg) => write!(f, "中枢鉴权失败 (401): {msg}"),
            Self::CdsUnavailable(msg) => write!(f, "桌面数据服务暂不可用 (503): {msg}"),
            Self::NotFound(msg) => write!(f, "目标资源不存在 (404): {msg}"),
            Self::BadRequest(msg) => write!(f, "请求参数无效 (400): {msg}"),
            Self::Http {
                status,
                code,
                message,
                ..
            } => {
                if let Some(code) = code {
                    write!(f, "中枢返回 HTTP {status} ({code}): {message}")
                } else {
                    write!(f, "中枢返回 HTTP {status}: {message}")
                }
            }
            Self::Transport(msg) => write!(f, "中枢网络请求失败: {msg}"),
            Self::Decode(msg) => write!(f, "中枢响应解析失败: {msg}"),
        }
    }
}

impl std::error::Error for HubClientError {}

#[derive(Debug, Clone)]
pub enum HubMessagesQuery {
    Latest {
        limit: usize,
    },
    BeforeOrdinal {
        before_ordinal: i64,
        limit: usize,
    },
    AfterOrdinal {
        after_ordinal: i64,
        limit: usize,
    },
    AroundMsgId {
        anchor_msg_id: String,
        before: usize,
        after: usize,
    },
    SinceSeq {
        since_seq: i64,
        tail_hi: Option<i64>,
        limit: usize,
    },
}

#[derive(Debug, Clone)]
pub enum HubAvatarFetch {
    NotModified,
    NotFound,
    Fetched {
        bytes: Vec<u8>,
        mime_type: String,
        #[allow(dead_code)] // Retained for diagnostics / ETag logging
        etag: Option<String>,
    },
}

#[derive(Clone)]
pub struct HubClient {
    http: Client,
    base_url: Url,
    token: String,
}

impl HubClient {
    /// Normalize and validate the Hub root URL (preserving reverse-proxy subpaths).
    pub fn normalize_base_url(raw_url: &str) -> Result<Url, HubClientError> {
        let mut url = validate_http_url(raw_url.trim())
            .map_err(|error| HubClientError::InvalidEndpoint(error.to_string()))?;
        if url.query().is_some() {
            return Err(HubClientError::InvalidEndpoint(
                "中枢地址不能包含查询参数，访问令牌请填写在下方令牌栏".to_string(),
            ));
        }
        let trimmed_path = url.path().trim_end_matches('/');
        let normalized_path = if trimmed_path.is_empty() {
            "/".to_string()
        } else {
            format!("{trimmed_path}/")
        };
        url.set_path(&normalized_path);
        url.set_query(None);
        Ok(url)
    }

    pub fn new(raw_url: &str, token: &str) -> Result<Self, HubClientError> {
        let base_url = Self::normalize_base_url(raw_url)?;
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| HubClientError::Transport(format!("创建 HTTP 客户端失败: {error}")))?;
        Ok(Self {
            http,
            base_url,
            token: token.trim().to_string(),
        })
    }

    #[allow(dead_code)] // Exposed for M1.4 endpoint preview / diagnostics
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn url_fingerprint(&self) -> String {
        calculate_sha256(self.base_url.as_str().as_bytes())
    }

    /// Derive the `/ws-hub` WebSocket URL preserving any reverse-proxy subpath prefix.
    pub fn derive_ws_url(&self) -> Result<Url, HubClientError> {
        let mut ws_url = self.base_url.clone();
        let ws_scheme = match ws_url.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => {
                return Err(HubClientError::InvalidEndpoint(format!(
                    "不支持的协议方案: {other}"
                )))
            }
        };
        ws_url
            .set_scheme(ws_scheme)
            .map_err(|_| HubClientError::InvalidEndpoint("无法推导 WebSocket 地址".to_string()))?;
        append_url_segments(&mut ws_url, &["ws-hub"])
            .map_err(|error| HubClientError::InvalidEndpoint(error.to_string()))?;
        Ok(ws_url)
    }

    pub fn endpoint_url(&self, segments: &[&str]) -> Result<Url, HubClientError> {
        let mut url = self.base_url.clone();
        append_url_segments(&mut url, segments)
            .map_err(|error| HubClientError::InvalidEndpoint(error.to_string()))?;
        Ok(url)
    }

    fn bearer_header(&self) -> Result<HeaderValue, HubClientError> {
        if self.token.is_empty() {
            return Err(HubClientError::Unauthorized(
                "未配置 VChat 中枢访问令牌".to_string(),
            ));
        }
        HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|_| HubClientError::Unauthorized("中枢访问令牌包含非法字符".to_string()))
    }

    fn auth_headers(&self) -> Result<HeaderMap, HubClientError> {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, self.bearer_header()?);
        Ok(headers)
    }

    /// `GET /hub/health` (unauthenticated liveness probe).
    pub async fn health(&self) -> Result<HubHealthResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "health"])?;
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    /// `GET /hub/info` (authenticated).
    pub async fn info(&self) -> Result<HubInfoResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "info"])?;
        let resp = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    /// `GET /hub/bootstrap?tailLimit=0` (directory-only atomic snapshot).
    pub async fn bootstrap(&self) -> Result<HubBootstrapResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "bootstrap"])?;
        let resp = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&[("tailLimit", "0")])
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    /// `GET /hub/changes?after_seq=<n>` (directory-only incremental feed).
    pub async fn changes(&self, after_seq: i64) -> Result<HubChangesResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "changes"])?;
        let resp = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&[("after_seq", after_seq.to_string())])
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    /// `GET /hub/topics/:ownerType/:ownerId/:topicId/messages`
    pub async fn topic_messages(
        &self,
        key: &TopicKey,
        query: &HubMessagesQuery,
    ) -> Result<HubTopicMessagesResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "messages",
        ])?;
        let mut params: Vec<(&str, String)> = Vec::with_capacity(4);
        match query {
            HubMessagesQuery::Latest { limit } => {
                params.push(("mode", "latest".to_string()));
                params.push(("limit", (*limit).clamp(1, 100).to_string()));
            }
            HubMessagesQuery::BeforeOrdinal {
                before_ordinal,
                limit,
            } => {
                params.push(("before_ordinal", before_ordinal.to_string()));
                params.push(("limit", (*limit).clamp(1, 100).to_string()));
            }
            HubMessagesQuery::AfterOrdinal {
                after_ordinal,
                limit,
            } => {
                params.push(("after_ordinal", after_ordinal.to_string()));
                params.push(("limit", (*limit).clamp(1, 100).to_string()));
            }
            HubMessagesQuery::AroundMsgId {
                anchor_msg_id,
                before,
                after,
            } => {
                params.push(("around_msg_id", anchor_msg_id.clone()));
                params.push(("before", (*before).min(50).to_string()));
                params.push(("after", (*after).min(50).to_string()));
            }
            HubMessagesQuery::SinceSeq {
                since_seq,
                tail_hi,
                limit,
            } => {
                params.push(("since_seq", since_seq.to_string()));
                if let Some(hi) = tail_hi {
                    params.push(("tail_hi", hi.to_string()));
                }
                params.push(("limit", (*limit).clamp(1, 100).to_string()));
            }
        }
        let resp = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&params)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    /// `GET /hub/avatars/:ownerType/:ownerId` with `If-None-Match` (`304`) support.
    pub async fn avatar(
        &self,
        owner_type: &str,
        owner_id: &str,
        etag: Option<&str>,
    ) -> Result<HubAvatarFetch, HubClientError> {
        let url = self.endpoint_url(&["hub", "avatars", owner_type, owner_id])?;
        let mut headers = self.auth_headers()?;
        if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
            let quoted = if tag.starts_with('"') && tag.ends_with('"') {
                tag.to_string()
            } else {
                format!("\"{tag}\"")
            };
            if let Ok(val) = HeaderValue::from_str(&quoted) {
                headers.insert(IF_NONE_MATCH, val);
            }
        }
        let resp = self
            .http
            .get(url)
            .headers(headers)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        let status = resp.status();
        if status == StatusCode::NOT_MODIFIED {
            return Ok(HubAvatarFetch::NotModified);
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(HubAvatarFetch::NotFound);
        }
        if !status.is_success() {
            return Err(Self::classify_error_response(resp).await);
        }
        if let Some(len) = resp.content_length() {
            if len > MAX_AVATAR_BYTES as u64 {
                return Err(HubClientError::Decode(format!(
                    "头像超过大小上限 ({len} > {MAX_AVATAR_BYTES})"
                )));
            }
        }
        let resp_etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(strip_etag_quotes);
        let header_mime = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
        let bytes = resp
            .bytes()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?
            .to_vec();
        if bytes.is_empty() || bytes.len() > MAX_AVATAR_BYTES {
            return Err(HubClientError::Decode(format!(
                "头像字节长度无效 ({})",
                bytes.len()
            )));
        }
        let detected_mime = infer::get(&bytes).map(|kind| kind.mime_type().to_string());
        let mime_type = match detected_mime.as_deref() {
            Some("image/png" | "image/jpeg" | "image/gif" | "image/webp") => {
                detected_mime.unwrap_or_else(|| "image/png".to_string())
            }
            _ => match header_mime.as_deref() {
                Some("image/png" | "image/jpeg" | "image/gif" | "image/webp") => {
                    return Err(HubClientError::Decode(
                        "头像内容魔数校验未通过".to_string(),
                    ));
                }
                _ => {
                    return Err(HubClientError::Decode(
                        "头像格式不受支持（仅支持 PNG/JPEG/GIF/WebP）".to_string(),
                    ));
                }
            },
        };
        Ok(HubAvatarFetch::Fetched {
            bytes,
            mime_type,
            etag: resp_etag,
        })
    }

    /// `POST /hub/search/messages` with caller-controlled short timeout (e.g. 2.5s).
    #[allow(dead_code)] // Wired in M1.4 Q6 dual-channel search
    pub async fn search_messages(
        &self,
        request: &HubSearchRequest,
        timeout: Duration,
    ) -> Result<HubSearchResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "search", "messages"])?;
        let resp = self
            .http
            .post(url)
            .headers(self.auth_headers()?)
            .json(request)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    /// `POST /hub/bulk/messages` returning the raw streaming `Response`
    /// (`Content-Type: application/x-ndjson+zstd`, no total request timeout).
    pub async fn bulk_messages_stream(
        &self,
        request: &HubBulkRequest,
    ) -> Result<Response, HubClientError> {
        let url = self.endpoint_url(&["hub", "bulk", "messages"])?;
        let mut headers = self.auth_headers()?;
        // Request raw stream untouched by HTTP layer compression so our streaming zstd
        // decoder processes the continuous `application/x-ndjson+zstd` stream directly.
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        let resp = self
            .http
            .post(url)
            .headers(headers)
            .json(request)
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        if !resp.status().is_success() {
            return Err(Self::classify_error_response(resp).await);
        }
        Ok(resp)
    }

    async fn decode_json_response<T: DeserializeOwned>(
        resp: Response,
    ) -> Result<T, HubClientError> {
        if !resp.status().is_success() {
            return Err(Self::classify_error_response(resp).await);
        }
        let is_zstd = resp
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"));
        let raw = resp
            .bytes()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        let payload = if is_zstd {
            decompress_zstd_bounded(&raw, MAX_JSON_RESPONSE_BYTES)?
        } else {
            if raw.len() > MAX_JSON_RESPONSE_BYTES {
                return Err(HubClientError::Decode(
                    "JSON 响应超过最大允许长度".to_string(),
                ));
            }
            raw.to_vec()
        };
        serde_json::from_slice(&payload)
            .map_err(|error| HubClientError::Decode(format!("JSON 反序列化失败: {error}")))
    }

    async fn classify_error_response(resp: Response) -> HubClientError {
        let status = resp.status();
        let is_zstd = resp
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"));
        let raw = resp.bytes().await.unwrap_or_default();
        let decoded = if is_zstd {
            decompress_zstd_bounded(&raw, 1024 * 1024).unwrap_or_default()
        } else {
            raw.to_vec()
        };
        let parsed = serde_json::from_slice::<HubErrorEnvelope>(&decoded).ok();
        let (code, message, retryable) = match parsed {
            Some(env) => (Some(env.error.code), env.error.message, env.error.retryable),
            None => (
                None,
                String::from_utf8_lossy(&decoded)
                    .chars()
                    .take(200)
                    .collect::<String>(),
                status.is_server_error(),
            ),
        };
        match status {
            StatusCode::UNAUTHORIZED => HubClientError::Unauthorized(if message.is_empty() {
                "令牌无效或未授权".to_string()
            } else {
                message
            }),
            StatusCode::SERVICE_UNAVAILABLE => {
                HubClientError::CdsUnavailable(if message.is_empty() {
                    "桌面数据服务尚未就绪".to_string()
                } else {
                    message
                })
            }
            StatusCode::NOT_FOUND => HubClientError::NotFound(if message.is_empty() {
                "资源不存在".to_string()
            } else {
                message
            }),
            StatusCode::BAD_REQUEST => HubClientError::BadRequest(if message.is_empty() {
                "请求参数无效".to_string()
            } else {
                message
            }),
            _ => HubClientError::Http {
                status: status.as_u16(),
                code,
                message,
                retryable,
            },
        }
    }
}

fn strip_etag_quotes(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_weak = trimmed.strip_prefix("W/").unwrap_or(trimmed).trim();
    without_weak
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(without_weak)
        .to_string()
}

fn decompress_zstd_bounded(bytes: &[u8], limit: usize) -> Result<Vec<u8>, HubClientError> {
    let decoder = zstd::stream::read::Decoder::new(bytes)
        .map_err(|error| HubClientError::Decode(format!("zstd 解压初始化失败: {error}")))?;
    let mut out = Vec::new();
    decoder
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|error| HubClientError::Decode(format!("zstd 解压失败: {error}")))?;
    if out.len() > limit {
        return Err(HubClientError::Decode(
            "zstd 解压后超出大小上限".to_string(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subpath_url_derivation_preserves_reverse_proxy_prefix_and_rejects_query() {
        let client = HubClient::new("https://example.com/vcp/subpath/", "tok-123").unwrap();
        assert_eq!(
            client.endpoint_url(&["hub", "health"]).unwrap().as_str(),
            "https://example.com/vcp/subpath/hub/health"
        );
        assert_eq!(
            client
                .endpoint_url(&["hub", "topics", "agent", "a/b", "t 1", "messages"])
                .unwrap()
                .as_str(),
            "https://example.com/vcp/subpath/hub/topics/agent/a%2Fb/t%201/messages"
        );
        assert_eq!(
            client.derive_ws_url().unwrap().as_str(),
            "wss://example.com/vcp/subpath/ws-hub"
        );

        let lan = HubClient::new("http://192.168.1.10:5976", "tok").unwrap();
        assert_eq!(
            lan.derive_ws_url().unwrap().as_str(),
            "ws://192.168.1.10:5976/ws-hub"
        );

        assert!(HubClient::new("http://127.0.0.1:5976?token=leak", "tok").is_err());
        assert!(HubClient::new("ftp://127.0.0.1:5976", "tok").is_err());
    }

    #[test]
    fn etag_quotes_and_weak_prefix_are_stripped() {
        assert_eq!(strip_etag_quotes("\"abcdef\""), "abcdef");
        assert_eq!(strip_etag_quotes("W/\"abcdef\""), "abcdef");
        assert_eq!(strip_etag_quotes("abcdef"), "abcdef");
    }
}
