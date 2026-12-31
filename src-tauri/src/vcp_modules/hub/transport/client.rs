//! Slim HTTP transport client for VChat Mobile Hub.
//!
//! Improvements over legacy `hub/client.rs`:
//! - Process-wide shared `reqwest::Client` (`OnceLock`) reusing connection pool & TLS sessions;
//! - Two generic request kernels (`send_json`, `send_stream`) eliminating per-endpoint boilerplate;
//! - Bounded streaming body reader (`bytes_stream()`) preventing OOM on oversized/chunked payloads;
//! - Off-runtime `spawn_blocking` zstd decompression (obeying Rust R3);
//! - Both `401` and `403` map uniformly to `HubClientError::Unauthorized`;
//! - Aligned with slimmed wire protocol: `since_seq` + `hub_epoch`, `changes` + `hub_epoch`,
//!   `bulk` body + `hub_epoch`, keeping `latest | before_ordinal | after_ordinal | around_msg_id`
//!   and removing `tail_hi`.

use crate::vcp_modules::agent::avatar_service::MAX_AVATAR_BYTES;
use crate::vcp_modules::hub::types::{
    HubArchivedTopicMessagesResponse, HubArchivedTopicsResponse, HubAttachmentUploadResponse,
    HubAvatarUploadResponse, HubBootstrapResponse, HubBulkRequest, HubChangesResponse,
    HubChatStopRequest, HubChatStopResponse, HubChatSubmitRequest, HubChatSubmitResponse,
    HubChatWithdrawRequest, HubErrorEnvelope, HubForkAppendRequest, HubForkAppendResponse,
    HubHealthResponse, HubInfoResponse, HubMutateResponse, HubOkResponse, HubOwnerCreateResponse,
    HubSearchRequest, HubSearchResponse, HubTopicArchiveResponse, HubTopicBranchResponse,
    HubTopicCreateResponse, HubTopicDeleteResponse, HubTopicMessagesResponse, HubTurnAppendRequest,
    HubTurnAppendResponse,
};
use crate::vcp_modules::infra::utils::{calculate_sha256, finalize_sha256_hex, is_valid_cas_hash};
use crate::vcp_modules::infra::vcp_http_endpoint::{append_url_segments, validate_http_url};
use crate::vcp_modules::topic_types::TopicKey;
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING,
    CONTENT_LENGTH, CONTENT_TYPE, IF_NONE_MATCH,
};
use reqwest::{Body as ReqwestBody, Client, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tokio_util::io::ReaderStream;
use url::Url;

const MAX_JSON_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ERROR_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_HUB_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const WRITE_REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const ATTACHMENT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

static SHARED_HUB_CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();

fn shared_http_client() -> Result<Client, HubClientError> {
    SHARED_HUB_CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .tcp_keepalive(Duration::from_secs(20))
                .pool_idle_timeout(Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("创建 Hub HTTP 客户端失败: {e}"))
        })
        .clone()
        .map_err(HubClientError::Transport)
}

pub type HubApiError = HubClientError;

#[derive(Debug, Clone)]
pub enum HubClientError {
    InvalidEndpoint(String),
    Unauthorized(String),
    CdsUnavailable(String),
    NotFound(String),
    BadRequest(String),
    Conflict {
        code: Option<String>,
        message: String,
    },
    AttachmentMissing {
        missing_hashes: Vec<String>,
        message: String,
    },
    PayloadTooLarge(String),
    UnsupportedMediaType(String),
    Http {
        status: u16,
        code: Option<String>,
        message: String,
        retryable: bool,
    },
    Transport(String),
    Decode(String),
}

impl HubClientError {
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::CdsUnavailable(_) | Self::Transport(_) => true,
            Self::Http {
                retryable, status, ..
            } => *retryable || *status >= 500 || *status == 429,
            Self::InvalidEndpoint(_)
            | Self::Unauthorized(_)
            | Self::NotFound(_)
            | Self::BadRequest(_)
            | Self::Conflict { .. }
            | Self::AttachmentMissing { .. }
            | Self::PayloadTooLarge(_)
            | Self::UnsupportedMediaType(_)
            | Self::Decode(_) => false,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized(_))
    }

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
            Self::Unauthorized(msg) => write!(f, "中枢鉴权失败 (401/403): {msg}"),
            Self::CdsUnavailable(msg) => write!(f, "桌面数据服务暂不可用 (503): {msg}"),
            Self::NotFound(msg) => write!(f, "目标资源不存在 (404): {msg}"),
            Self::BadRequest(msg) => write!(f, "请求参数无效 (400): {msg}"),
            Self::Conflict { code, message } => {
                if let Some(code) = code {
                    write!(f, "桌面操作冲突 (409 {code}): {message}")
                } else {
                    write!(f, "桌面操作冲突 (409): {message}")
                }
            }
            Self::AttachmentMissing { message, .. } => {
                write!(f, "桌面缺少附件文件 (422): {message}")
            }
            Self::PayloadTooLarge(msg) => write!(f, "附件超过大小上限 (413): {msg}"),
            Self::UnsupportedMediaType(msg) => write!(f, "附件类型校验未通过 (415): {msg}"),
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
        hub_epoch: String,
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
    },
}

#[derive(Debug, Clone)]
pub struct DownloadedAttachmentStream {
    pub size: u64,
    pub sha256: String,
    pub content_type: Option<String>,
}

#[derive(Clone)]
pub struct HubClient {
    http: Client,
    base_url: Url,
    token: String,
    bearer_header: Result<HeaderValue, HubClientError>,
}

impl fmt::Debug for HubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubClient")
            .field("base_url", &self.base_url.as_str())
            .field("has_bearer", &self.bearer_header.is_ok())
            .finish()
    }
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
        let http = shared_http_client()?;
        let trimmed_token = token.trim().to_string();
        let bearer_header = if trimmed_token.is_empty() {
            Err(HubClientError::Unauthorized(
                "未配置 VChat 中枢访问令牌".to_string(),
            ))
        } else {
            HeaderValue::from_str(&format!("Bearer {trimmed_token}"))
                .map_err(|_| HubClientError::Unauthorized("中枢访问令牌包含非法字符".to_string()))
        };
        Ok(Self {
            http,
            base_url,
            token: trimmed_token,
            bearer_header,
        })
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
        self.bearer_header.clone()
    }

    fn auth_headers(&self) -> Result<HeaderMap, HubClientError> {
        let mut headers = HeaderMap::with_capacity(2);
        headers.insert(AUTHORIZATION, self.bearer_header()?);
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("zstd, gzip"));
        Ok(headers)
    }

    fn auth_headers_with_op_id(&self, op_id: Option<&str>) -> Result<HeaderMap, HubClientError> {
        let mut headers = self.auth_headers()?;
        if let Some(id) = op_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(val) = HeaderValue::from_str(id) {
                headers.insert("x-hub-op-id", val);
            }
        }
        Ok(headers)
    }

    // ========================================================================
    // Two Generic Request Kernels (`send_json`, `send_stream`)
    // ========================================================================

    async fn send_json<T: DeserializeOwned>(
        &self,
        builder: RequestBuilder,
        timeout: Duration,
    ) -> Result<T, HubClientError> {
        let resp = builder
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        Self::decode_json_response(resp).await
    }

    async fn send_stream(&self, builder: RequestBuilder) -> Result<Response, HubClientError> {
        let resp = builder
            .send()
            .await
            .map_err(|error| HubClientError::Transport(error.to_string()))?;
        if !resp.status().is_success() {
            return Err(Self::classify_error_response(resp).await);
        }
        Ok(resp)
    }

    // ========================================================================
    // Read / Stream Endpoints
    // ========================================================================

    /// `GET /hub/health` (unauthenticated liveness probe).
    pub async fn health(&self) -> Result<HubHealthResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "health"])?;
        let req = self
            .http
            .get(url)
            .header(ACCEPT_ENCODING, HeaderValue::from_static("zstd, gzip"));
        self.send_json(req, Duration::from_secs(6)).await
    }

    /// `GET /hub/info` (authenticated).
    pub async fn info(&self) -> Result<HubInfoResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "info"])?;
        let req = self.http.get(url).headers(self.auth_headers()?);
        self.send_json(req, Duration::from_secs(10)).await
    }

    /// `GET /hub/live/stream` (long-lived authenticated HTTP SSE, uncompressed, no total timeout).
    pub async fn live_stream(&self) -> Result<Response, HubClientError> {
        let url = self.endpoint_url(&["hub", "live", "stream"])?;
        let mut headers = HeaderMap::with_capacity(3);
        headers.insert(AUTHORIZATION, self.bearer_header()?);
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        self.send_stream(self.http.get(url).headers(headers)).await
    }

    /// `GET /hub/bootstrap?tailLimit=0` (directory-only atomic snapshot).
    pub async fn bootstrap(&self) -> Result<HubBootstrapResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "bootstrap"])?;
        let req = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&[("tailLimit", "0")]);
        self.send_json(req, Duration::from_secs(30)).await
    }

    /// `GET /hub/changes?after_seq=<n>&hub_epoch=<e>` (directory-only incremental feed).
    pub async fn changes(
        &self,
        after_seq: i64,
        hub_epoch: Option<&str>,
    ) -> Result<HubChangesResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "changes"])?;
        let mut params = vec![("after_seq", after_seq.to_string())];
        if let Some(ep) = hub_epoch.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(("hub_epoch", ep.to_string()));
        }
        let req = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&params);
        self.send_json(req, DEFAULT_REQUEST_TIMEOUT).await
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
                hub_epoch,
                limit,
            } => {
                params.push(("since_seq", since_seq.to_string()));
                let trimmed = hub_epoch.trim();
                if !trimmed.is_empty() {
                    params.push(("hub_epoch", trimmed.to_string()));
                }
                params.push(("limit", (*limit).clamp(1, 100).to_string()));
            }
        }
        let req = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&params);
        self.send_json(req, DEFAULT_REQUEST_TIMEOUT).await
    }

    /// `GET /hub/avatars/:ownerType/:ownerId` with `If-None-Match` (`304`) & bounded stream read.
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
        let header_mime = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
        let bytes = read_body_bounded(resp, MAX_AVATAR_BYTES).await?;
        if bytes.is_empty() {
            return Err(HubClientError::Decode("头像内容为空".to_string()));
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
        Ok(HubAvatarFetch::Fetched { bytes, mime_type })
    }

    /// `POST /hub/search/messages` with caller-controlled timeout.
    pub async fn search_messages(
        &self,
        request: &HubSearchRequest,
        timeout: Duration,
    ) -> Result<HubSearchResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "search", "messages"])?;
        let req = self.http.post(url).headers(self.auth_headers()?).json(request);
        self.send_json(req, timeout).await
    }

    /// `POST /hub/bulk/messages` returning the raw streaming `Response`
    /// (`Content-Type: application/x-ndjson+zstd`, no total timeout).
    pub async fn bulk_messages_stream(
        &self,
        request: &HubBulkRequest,
    ) -> Result<Response, HubClientError> {
        let url = self.endpoint_url(&["hub", "bulk", "messages"])?;
        let mut headers = self.auth_headers()?;
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        self.send_stream(self.http.post(url).headers(headers).json(request))
            .await
    }

    /// `POST /hub/attachments` — stream local CAS file bytes directly to Desktop CAS.
    pub async fn upload_attachment(
        &self,
        file_path: &Path,
        expected_hash: &str,
        original_name: &str,
        mime_type: &str,
        known_size: Option<u64>,
    ) -> Result<HubAttachmentUploadResponse, HubClientError> {
        let normalized_hash = expected_hash.trim().to_ascii_lowercase();
        if !is_valid_cas_hash(&normalized_hash) {
            return Err(HubClientError::BadRequest(
                "待上传附件缺少有效的 64 位 SHA-256 哈希".to_string(),
            ));
        }
        let file = tokio::fs::File::open(file_path)
            .await
            .map_err(|error| HubClientError::Transport(format!("无法读取本地附件文件: {error}")))?;
        let size = match known_size {
            Some(sz) => sz,
            None => {
                let meta = file.metadata().await.map_err(|error| {
                    HubClientError::Transport(format!("无法读取本地附件元数据: {error}"))
                })?;
                if !meta.is_file() {
                    return Err(HubClientError::BadRequest(
                        "本地附件路径不是常规文件".to_string(),
                    ));
                }
                meta.len()
            }
        };
        if size == 0 {
            return Err(HubClientError::BadRequest(
                "附件内容为空，无法上传".to_string(),
            ));
        }
        if size > MAX_HUB_ATTACHMENT_BYTES {
            return Err(HubClientError::PayloadTooLarge(format!(
                "文件大小 ({size} 字节) 超过桌面端 64 MiB 上限"
            )));
        }

        let safe_name = sanitize_upload_filename(original_name, &normalized_hash, mime_type);
        let url = self.endpoint_url(&["hub", "attachments"])?;
        let mut headers = self.auth_headers()?;
        let normalized_mime = normalize_chatcore_mime(mime_type)
            .unwrap_or_else(|| "application/octet-stream".to_string());
        if let Ok(ct) = HeaderValue::from_str(&normalized_mime) {
            headers.insert(CONTENT_TYPE, ct);
        }
        headers.insert(CONTENT_LENGTH, HeaderValue::from(size));

        let query_pairs = [("name", safe_name), ("type", normalized_mime)];
        let stream = ReaderStream::with_capacity(file, 256 * 1024);
        let req = self
            .http
            .post(url)
            .headers(headers)
            .query(&query_pairs)
            .body(ReqwestBody::wrap_stream(stream));

        let uploaded: HubAttachmentUploadResponse =
            self.send_json(req, ATTACHMENT_UPLOAD_TIMEOUT).await?;
        if !uploaded.ok {
            return Err(HubClientError::Decode(
                "中枢附件上传返回 ok=false".to_string(),
            ));
        }
        if !uploaded
            .attachment
            .hash
            .eq_ignore_ascii_case(&normalized_hash)
        {
            return Err(HubClientError::Decode(format!(
                "桌面端返回的附件哈希与本地不一致 (expected {}, got {})",
                normalized_hash, uploaded.attachment.hash
            )));
        }
        Ok(uploaded)
    }

    /// `GET /hub/attachments/{hash}` — stream desktop CAS bytes into `dest_temp_path`,
    /// verifying SHA-256 and `<= MAX_HUB_ATTACHMENT_BYTES` on the fly.
    pub async fn download_attachment_to_path<F>(
        &self,
        expected_hash: &str,
        dest_temp_path: &Path,
        mut on_progress: F,
    ) -> Result<DownloadedAttachmentStream, HubClientError>
    where
        F: FnMut(u64, Option<u64>),
    {
        let normalized_hash = expected_hash.trim().to_ascii_lowercase();
        if !is_valid_cas_hash(&normalized_hash) {
            return Err(HubClientError::BadRequest(
                "待下载附件缺少有效的 64 位 SHA-256 哈希".to_string(),
            ));
        }
        let url = self.endpoint_url(&["hub", "attachments", &normalized_hash])?;
        let mut headers = self.auth_headers()?;
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

        let resp = self.send_stream(self.http.get(url).headers(headers)).await?;
        let total_bytes = resp.content_length();
        if let Some(len) = total_bytes {
            if len == 0 {
                return Err(HubClientError::Decode("桌面端返回了空附件".to_string()));
            }
            if len > MAX_HUB_ATTACHMENT_BYTES {
                return Err(HubClientError::PayloadTooLarge(format!(
                    "桌面附件超过下载上限 ({len} > {MAX_HUB_ATTACHMENT_BYTES})"
                )));
            }
        }
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let dest_owned = dest_temp_path.to_path_buf();
        let expected_hash_owned = normalized_hash.clone();
        let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(8);

        let writer_handle =
            tokio::task::spawn_blocking(move || -> Result<(u64, String), HubClientError> {
                let file = std::fs::File::create(&dest_owned).map_err(|error| {
                    HubClientError::Transport(format!("无法创建附件下载暂存文件: {error}"))
                })?;
                let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
                let mut hasher = Sha256::new();
                let mut written: u64 = 0;

                while let Some(chunk) = chunk_rx.blocking_recv() {
                    written = written.saturating_add(chunk.len() as u64);
                    if written > MAX_HUB_ATTACHMENT_BYTES {
                        return Err(HubClientError::PayloadTooLarge(format!(
                            "附件流大小超过上限 {MAX_HUB_ATTACHMENT_BYTES} 字节"
                        )));
                    }
                    hasher.update(&chunk);
                    writer.write_all(&chunk).map_err(|error| {
                        HubClientError::Transport(format!("写入附件下载暂存文件失败: {error}"))
                    })?;
                }
                if written == 0 {
                    return Err(HubClientError::Decode("桌面端返回的附件流为空".to_string()));
                }
                writer.flush().map_err(|error| {
                    HubClientError::Transport(format!("刷新附件下载暂存文件失败: {error}"))
                })?;
                let computed = finalize_sha256_hex(hasher);
                if computed != expected_hash_owned {
                    return Err(HubClientError::Decode(format!(
                        "下载内容校验失败：SHA-256 不匹配 (expected {expected_hash_owned}, got {computed})"
                    )));
                }
                Ok((written, computed))
            });

        let feed_result: Result<(), HubClientError> = async {
            let mut downloaded: u64 = 0;
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|error| {
                    HubClientError::Transport(format!("附件下载流中断: {error}"))
                })?;
                if chunk.is_empty() {
                    continue;
                }
                downloaded = downloaded.saturating_add(chunk.len() as u64);
                if downloaded > MAX_HUB_ATTACHMENT_BYTES {
                    return Err(HubClientError::PayloadTooLarge(format!(
                        "附件流大小超过上限 {MAX_HUB_ATTACHMENT_BYTES} 字节"
                    )));
                }
                if chunk_tx.send(chunk).await.is_err() {
                    break;
                }
                on_progress(downloaded, total_bytes);
            }
            Ok(())
        }
        .await;
        drop(chunk_tx);

        let writer_res = writer_handle
            .await
            .map_err(|error| HubClientError::Transport(format!("附件下载写入任务异常: {error}")));
        let write_result = match (feed_result, writer_res) {
            (Err(err), _) => Err(err),
            (Ok(()), Err(err)) => Err(err),
            (Ok(()), Ok(inner)) => inner,
        };

        match write_result {
            Ok((size, sha256)) => Ok(DownloadedAttachmentStream {
                size,
                sha256,
                content_type,
            }),
            Err(error) => {
                let _ = tokio::fs::remove_file(dest_temp_path).await;
                Err(error)
            }
        }
    }

    // ========================================================================
    // Bucket A: Online Chat Submit / Control
    // ========================================================================

    pub async fn chat_submit(
        &self,
        request: &HubChatSubmitRequest,
    ) -> Result<HubChatSubmitResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "chat", "submit"])?;
        let req = self.http.post(url).headers(self.auth_headers()?).json(request);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn chat_stop(
        &self,
        request: &HubChatStopRequest,
    ) -> Result<HubChatStopResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "chat", "stop"])?;
        let req = self.http.post(url).headers(self.auth_headers()?).json(request);
        self.send_json(req, DEFAULT_REQUEST_TIMEOUT).await
    }

    pub async fn chat_withdraw(
        &self,
        request: &HubChatWithdrawRequest,
    ) -> Result<HubOkResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "chat", "withdraw"])?;
        let req = self.http.post(url).headers(self.auth_headers()?).json(request);
        self.send_json(req, DEFAULT_REQUEST_TIMEOUT).await
    }

    // ========================================================================
    // Bucket B: Message Atomic Mutations
    // ========================================================================

    pub async fn patch_message(
        &self,
        op_id: &str,
        key: &TopicKey,
        msg_id: &str,
        content: &str,
        updated_at: Option<i64>,
    ) -> Result<HubMutateResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "messages",
            msg_id,
        ])?;
        let mut body = serde_json::json!({ "content": content });
        if let Some(ts) = updated_at {
            body["updatedAt"] = serde_json::json!(ts);
        }
        let req = self
            .http
            .patch(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&body);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn delete_messages(
        &self,
        op_id: &str,
        key: &TopicKey,
        msg_ids: &[String],
    ) -> Result<HubMutateResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "messages",
        ])?;
        let req = self
            .http
            .delete(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&serde_json::json!({ "msgIds": msg_ids }));
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn truncate_after(
        &self,
        op_id: &str,
        key: &TopicKey,
        anchor_msg_id: &str,
    ) -> Result<HubMutateResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "truncate-after",
        ])?;
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&serde_json::json!({ "anchorMsgId": anchor_msg_id }));
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn set_attachment_hidden(
        &self,
        op_id: &str,
        key: &TopicKey,
        msg_id: &str,
        hash: &str,
        hidden: bool,
        attachment_order: Option<i32>,
    ) -> Result<HubMutateResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "messages",
            msg_id,
            "attachments",
            hash,
            "visibility",
        ])?;
        let mut body = serde_json::json!({ "hidden": hidden });
        if let Some(order) = attachment_order {
            body["attachmentOrder"] = serde_json::json!(order);
        }
        let req = self
            .http
            .patch(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&body);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn delete_attachment(
        &self,
        op_id: &str,
        key: &TopicKey,
        msg_id: &str,
        hash: &str,
        attachment_order: Option<i32>,
    ) -> Result<HubMutateResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "messages",
            msg_id,
            "attachments",
            hash,
        ])?;
        let mut body = serde_json::json!({});
        if let Some(order) = attachment_order {
            body["attachmentOrder"] = serde_json::json!(order);
        }
        let req = self
            .http
            .delete(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&body);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    // ========================================================================
    // Bucket B: Owners / Topics / Branch / Archive / Avatars / Turns Append
    // ========================================================================

    pub async fn create_owner(
        &self,
        op_id: &str,
        owner_type: &str,
        owner_id: &str,
        name: &str,
        config: Option<&serde_json::Value>,
    ) -> Result<HubOwnerCreateResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "owners", owner_type])?;
        let mut body = serde_json::json!({
            "ownerId": owner_id,
            "name": name,
        });
        if let Some(cfg) = config {
            body["config"] = cfg.clone();
        }
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&body);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn patch_owner(
        &self,
        op_id: &str,
        owner_type: &str,
        owner_id: &str,
        patch: &serde_json::Value,
    ) -> Result<HubOkResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "owners", owner_type, owner_id])?;
        let req = self
            .http
            .patch(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(patch);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn delete_owner(
        &self,
        op_id: &str,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<HubOkResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "owners", owner_type, owner_id])?;
        let req = self
            .http
            .delete(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn upload_avatar(
        &self,
        op_id: &str,
        owner_type: &str,
        owner_id: &str,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> Result<HubAvatarUploadResponse, HubClientError> {
        if bytes.is_empty() || bytes.len() > MAX_AVATAR_BYTES {
            return Err(HubClientError::PayloadTooLarge(format!(
                "头像大小超出范围 ({})",
                bytes.len()
            )));
        }
        let url = self.endpoint_url(&["hub", "avatars", owner_type, owner_id])?;
        let mut headers = self.auth_headers_with_op_id(Some(op_id))?;
        let normalized_mime =
            normalize_chatcore_mime(mime_type).unwrap_or_else(|| "image/png".to_string());
        if let Ok(ct) = HeaderValue::from_str(&normalized_mime) {
            headers.insert(CONTENT_TYPE, ct);
        }
        headers.insert(CONTENT_LENGTH, HeaderValue::from(bytes.len() as u64));
        let req = self.http.put(url).headers(headers).body(bytes);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn create_topic(
        &self,
        op_id: &str,
        owner_type: &str,
        owner_id: &str,
        topic_id: &str,
        title: &str,
    ) -> Result<HubTopicCreateResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "topics", owner_type, owner_id])?;
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&serde_json::json!({
                "topicId": topic_id,
                "title": title,
            }));
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn patch_topic(
        &self,
        op_id: &str,
        key: &TopicKey,
        patch: &serde_json::Value,
    ) -> Result<HubOkResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
        ])?;
        let req = self
            .http
            .patch(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(patch);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn delete_topic(
        &self,
        op_id: &str,
        key: &TopicKey,
    ) -> Result<HubTopicDeleteResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
        ])?;
        let req = self
            .http
            .delete(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn branch_topic(
        &self,
        op_id: &str,
        owner_type: &str,
        owner_id: &str,
        source_topic_id: &str,
        up_to_msg_id: &str,
        new_topic_id: &str,
        title: &str,
    ) -> Result<HubTopicBranchResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            owner_type,
            owner_id,
            source_topic_id,
            "branch",
        ])?;
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(&serde_json::json!({
                "upToMsgId": up_to_msg_id,
                "newTopicId": new_topic_id,
                "title": title,
            }));
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn archive_topic(
        &self,
        op_id: &str,
        key: &TopicKey,
    ) -> Result<HubTopicArchiveResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "archive",
        ])?;
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn unarchive_topic(
        &self,
        op_id: &str,
        key: &TopicKey,
    ) -> Result<HubOkResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "unarchive",
        ])?;
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn append_topic_turn(
        &self,
        op_id: &str,
        key: &TopicKey,
        request: &HubTurnAppendRequest,
    ) -> Result<HubTurnAppendResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "turns",
            "append",
        ])?;
        let req = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(request);
        self.send_json(req, WRITE_REQUEST_TIMEOUT).await
    }

    pub async fn fork_append_topic(
        &self,
        op_id: &str,
        req: &HubForkAppendRequest,
    ) -> Result<HubForkAppendResponse, HubApiError> {
        let url = self.endpoint_url(&["hub", "topics", "fork-append"])?;
        let builder = self
            .http
            .post(url)
            .headers(self.auth_headers_with_op_id(Some(op_id))?)
            .json(req);
        self.send_json(builder, WRITE_REQUEST_TIMEOUT).await
    }

    // ========================================================================
    // Archived Read Endpoints
    // ========================================================================

    pub async fn archived_topics(
        &self,
        owner_type: Option<&str>,
        owner_id: Option<&str>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<HubArchivedTopicsResponse, HubClientError> {
        let url = self.endpoint_url(&["hub", "archived-topics"])?;
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(ot) = owner_type.filter(|s| !s.is_empty()) {
            params.push(("ownerType", ot.to_string()));
        }
        if let Some(oid) = owner_id.filter(|s| !s.is_empty()) {
            params.push(("ownerId", oid.to_string()));
        }
        if let Some(l) = limit {
            params.push(("limit", l.clamp(1, 500).to_string()));
        }
        if let Some(o) = offset {
            params.push(("offset", o.to_string()));
        }
        let req = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&params);
        self.send_json(req, DEFAULT_REQUEST_TIMEOUT).await
    }

    pub async fn archived_topic_messages(
        &self,
        key: &TopicKey,
        limit: usize,
        before_ordinal: Option<i64>,
    ) -> Result<HubArchivedTopicMessagesResponse, HubClientError> {
        let url = self.endpoint_url(&[
            "hub",
            "archived-topics",
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            "messages",
        ])?;
        let mut params: Vec<(&str, String)> = vec![("limit", limit.clamp(1, 100).to_string())];
        if let Some(before) = before_ordinal {
            params.push(("before_ordinal", before.to_string()));
        }
        let req = self
            .http
            .get(url)
            .headers(self.auth_headers()?)
            .query(&params);
        self.send_json(req, DEFAULT_REQUEST_TIMEOUT).await
    }

    // ========================================================================
    // Bounded Streaming Response Decoding + Off-Runtime Zstd Decompression
    // ========================================================================

    async fn decode_json_response<T: DeserializeOwned>(
        resp: Response,
    ) -> Result<T, HubClientError> {
        if !resp.status().is_success() {
            return Err(Self::classify_error_response(resp).await);
        }
        let is_zstd = is_zstd_encoded(&resp);
        let raw = read_body_bounded(resp, MAX_JSON_RESPONSE_BYTES).await?;
        let payload = if is_zstd {
            tokio::task::spawn_blocking(move || {
                decompress_zstd_bounded(&raw, MAX_JSON_RESPONSE_BYTES)
            })
            .await
            .map_err(|e| HubClientError::Decode(format!("zstd 解压任务异常: {e}")))??
        } else {
            raw
        };
        serde_json::from_slice(&payload)
            .map_err(|error| HubClientError::Decode(format!("JSON 反序列化失败: {error}")))
    }

    async fn classify_error_response(resp: Response) -> HubClientError {
        let status = resp.status();
        let is_zstd = is_zstd_encoded(&resp);
        let raw = read_body_bounded(resp, MAX_ERROR_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        let decoded = if is_zstd && !raw.is_empty() {
            tokio::task::spawn_blocking(move || {
                decompress_zstd_bounded(&raw, MAX_ERROR_RESPONSE_BYTES).unwrap_or_default()
            })
            .await
            .unwrap_or_default()
        } else {
            raw
        };
        let parsed = serde_json::from_slice::<HubErrorEnvelope>(&decoded).ok();
        let (code, message, retryable, missing_hashes) = match parsed {
            Some(env) => (
                Some(env.error.code),
                env.error.message,
                env.error.retryable,
                env.error.missing_hashes,
            ),
            None => (
                None,
                String::from_utf8_lossy(&decoded)
                    .chars()
                    .take(200)
                    .collect::<String>(),
                status.is_server_error(),
                Vec::new(),
            ),
        };
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                HubClientError::Unauthorized(if message.is_empty() {
                    "令牌无效或访问被拒绝".to_string()
                } else {
                    message
                })
            }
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
            StatusCode::CONFLICT => HubClientError::Conflict {
                code,
                message: if message.is_empty() {
                    "目标状态与桌面冲突".to_string()
                } else {
                    message
                },
            },
            StatusCode::UNPROCESSABLE_ENTITY
                if code.as_deref() == Some("attachment_missing") =>
            {
                HubClientError::AttachmentMissing {
                    missing_hashes,
                    message: if message.is_empty() {
                        "桌面缺少所需附件文件".to_string()
                    } else {
                        message
                    },
                }
            }
            StatusCode::PAYLOAD_TOO_LARGE => {
                HubClientError::PayloadTooLarge(if message.is_empty() {
                    "附件超过大小上限".to_string()
                } else {
                    message
                })
            }
            StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                HubClientError::UnsupportedMediaType(if message.is_empty() {
                    "附件类型校验未通过".to_string()
                } else {
                    message
                })
            }
            _ => HubClientError::Http {
                status: status.as_u16(),
                code,
                message,
                retryable,
            },
        }
    }
}

fn is_zstd_encoded(resp: &Response) -> bool {
    resp.headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"))
}

/// Stream response chunks with strict incremental byte-budget enforcement to prevent OOM.
async fn read_body_bounded(resp: Response, max_bytes: usize) -> Result<Vec<u8>, HubClientError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(HubClientError::Decode(format!(
                "响应体超过最大允许长度 ({len} > {max_bytes})"
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes).min(256 * 1024))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial_cap);
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|error| HubClientError::Transport(error.to_string()))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HubClientError::Decode(format!(
                "响应体流超过最大允许长度 ({max_bytes} 字节)"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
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

/// Mirror of Desktop ChatCore `checked_type`: validates canonical `family/subtype` MIME.
fn normalize_chatcore_mime(declared: &str) -> Option<String> {
    let kind = declared
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let valid_token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    match kind.split_once('/') {
        Some((family, sub)) if kind.len() <= 127 && valid_token(family) && valid_token(sub) => {
            Some(kind)
        }
        _ => None,
    }
}

/// Mirror of Node `path.extname` / ChatCore `attachments::extension`.
pub fn chatcore_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 => &name[at..],
        _ => "",
    }
}

/// Exact mirror of Desktop ChatCore `attachments::checked_name`.
pub fn is_valid_chatcore_filename(name: &str) -> bool {
    const MAX_NAME_CHARS: usize = 255;
    const MAX_EXT_CHARS: usize = 32;
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return false;
    }
    if name == "."
        || name == ".."
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return false;
    }
    let tail: Vec<char> = chatcore_extension(name).chars().skip(1).collect();
    let plain = tail
        .iter()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'));
    !name.ends_with(['.', ' ']) && tail.len() <= MAX_EXT_CHARS && plain
}

/// Sanitize a mobile attachment filename so it strictly satisfies ChatCore's
/// `checked_name` contract.
pub fn sanitize_upload_filename(raw_name: &str, hash: &str, mime_type: &str) -> String {
    const MAX_NAME_CHARS: usize = 255;
    const MAX_EXT_CHARS: usize = 32;

    let leaf = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();

    let cleaned: String = leaf
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']).trim();

    let fallback_ext = match mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "application/pdf" => ".pdf",
        "audio/mpeg" => ".mp3",
        "audio/wav" => ".wav",
        "video/mp4" => ".mp4",
        "text/plain" => ".txt",
        _ => "",
    };

    let fallback_name = |ext_suffix: &str| {
        let short = &hash[..hash.len().min(12)];
        format!("attachment_{short}{ext_suffix}")
    };

    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return fallback_name(fallback_ext);
    }

    let (stem, ext) = match trimmed.rfind('.') {
        Some(at) if at > 0 => {
            let raw_ext = &trimmed[at + 1..];
            let safe_ext: String = raw_ext
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
                .take(MAX_EXT_CHARS)
                .collect();
            if safe_ext.is_empty() {
                (trimmed[..at].trim_end_matches(['.', ' ']), String::new())
            } else {
                (&trimmed[..at], format!(".{safe_ext}"))
            }
        }
        _ => (trimmed, String::new()),
    };

    let safe_stem = stem.trim_end_matches(['.', ' ']);
    if safe_stem.is_empty() || safe_stem == "." || safe_stem == ".." {
        let final_ext = if ext.is_empty() {
            fallback_ext
        } else {
            ext.as_str()
        };
        return fallback_name(final_ext);
    }

    let ext_chars = ext.chars().count();
    let max_stem_chars = MAX_NAME_CHARS.saturating_sub(ext_chars).max(1);
    let truncated_stem: String = safe_stem.chars().take(max_stem_chars).collect();
    let final_stem = truncated_stem.trim_end_matches(['.', ' ']);
    let mut candidate = if final_stem.is_empty() {
        fallback_name(&ext)
    } else {
        format!("{final_stem}{ext}")
    };

    if !is_valid_chatcore_filename(&candidate) {
        let flattened_stem: String = final_stem
            .chars()
            .enumerate()
            .map(|(idx, c)| if idx > 0 && c == '.' { '_' } else { c })
            .collect();
        let flattened_stem = flattened_stem.trim_end_matches(['.', ' ']);
        candidate = if flattened_stem.is_empty()
            || flattened_stem == "."
            || flattened_stem == ".."
        {
            let final_ext = if ext.is_empty() {
                fallback_ext
            } else {
                ext.as_str()
            };
            fallback_name(final_ext)
        } else {
            format!("{flattened_stem}{ext}")
        };
        if !is_valid_chatcore_filename(&candidate) {
            let final_ext = if ext.is_empty() {
                fallback_ext
            } else {
                ext.as_str()
            };
            candidate = fallback_name(final_ext);
        }
    }

    candidate
}
