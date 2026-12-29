//! Shared, cancellable JEV transport. It does not own group queues or messages.

use super::jev_protocol::{
    encoded_json_len, JevDecisionRequest, JevDecisionResponse, MAX_REQUEST_BYTES,
};
use crate::vcp_modules::infra::settings_manager::types::{
    value_or_preset, JevConfig, JevProvider, JEV_APP_TITLE_PRESET,
};
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Client, Url};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

// Decision responses are small numeric maps. Bound decompressed response and
// serialized request memory independently of the group's message count window.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);
const MAX_KEY_POOLS: usize = 16;

#[derive(Debug)]
pub struct JevClientError {
    pub code: &'static str,
    pub status: Option<u16>,
    pub retryable: bool,
    retry_exhausted: bool,
    message: String,
}

impl JevClientError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            status: None,
            retryable: false,
            retry_exhausted: false,
            message: message.into(),
        }
    }

    fn cancelled() -> Self {
        Self::new("JEV_CANCELLED", "Jev 仲裁已取消。")
    }

    pub fn is_cancelled(&self) -> bool {
        self.code == "JEV_CANCELLED"
    }

    pub fn is_retry_exhausted(&self) -> bool {
        self.retry_exhausted
    }
}

impl std::fmt::Display for JevClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for JevClientError {}

struct CachedTransport {
    proxy_url: String,
    client: Client,
}

struct KeyPoolCursor {
    // Never retain or log the Key text in the process-wide rotation registry.
    fingerprint: [u8; 32],
    next: usize,
}

#[derive(Default)]
pub struct JevClient {
    transport: Mutex<Option<CachedTransport>>,
    key_pools: Mutex<VecDeque<KeyPoolCursor>>,
}

static CLIENT: OnceLock<JevClient> = OnceLock::new();

pub async fn decide(
    config: &JevConfig,
    request: Arc<JevDecisionRequest>,
    cancellation: CancellationToken,
) -> Result<JevDecisionResponse, JevClientError> {
    CLIENT
        .get_or_init(JevClient::default)
        .decide(config, request, cancellation)
        .await
}

struct AttemptFailure {
    error: JevClientError,
    retry_after: Option<Duration>,
}

impl From<JevClientError> for AttemptFailure {
    fn from(error: JevClientError) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

impl JevClient {
    fn transport(&self, proxy_url: &str) -> Result<Client, JevClientError> {
        let mut cached = self
            .transport
            .lock()
            .map_err(|_| JevClientError::new("JEV_INTERNAL_ERROR", "Jev 网络状态不可用。"))?;
        if let Some(cached) = cached
            .as_ref()
            .filter(|cached| cached.proxy_url == proxy_url)
        {
            return Ok(cached.client.clone());
        }
        // An explicit configurable proxy is a client-level policy, so this
        // bounded subsystem cache cannot use the fixed AdminApi profile. In-
        // flight clones keep their existing pool when the proxy setting changes.
        let mut builder = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none());
        if !proxy_url.is_empty() {
            let parsed = Url::parse(proxy_url).map_err(|_| {
                JevClientError::new(
                    "JEV_INVALID_PROXY_URL",
                    "Jev 代理地址必须是完整的 HTTP(S) URL。",
                )
            })?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(JevClientError::new(
                    "JEV_INVALID_PROXY_URL",
                    "Jev 代理地址必须是完整的 HTTP(S) URL。",
                ));
            }
            builder = builder.proxy(reqwest::Proxy::all(proxy_url).map_err(|_| {
                JevClientError::new("JEV_INVALID_PROXY_URL", "无法建立 Jev 代理连接配置。")
            })?);
        }
        let client = builder
            .build()
            .map_err(|_| JevClientError::new("JEV_CLIENT_ERROR", "无法初始化 Jev 网络客户端。"))?;
        *cached = Some(CachedTransport {
            proxy_url: proxy_url.to_owned(),
            client: client.clone(),
        });
        Ok(client)
    }

    fn select_key<'a>(&self, keys: &[&'a str]) -> Result<&'a str, JevClientError> {
        let mut hash = Sha256::new();
        for key in keys {
            hash.update(key.len().to_be_bytes());
            hash.update(key.as_bytes());
        }
        let fingerprint: [u8; 32] = hash.finalize().into();
        let mut pools = self
            .key_pools
            .lock()
            .map_err(|_| JevClientError::new("JEV_INTERNAL_ERROR", "Jev 密钥轮询状态不可用。"))?;
        if let Some(pool) = pools
            .iter_mut()
            .find(|pool| pool.fingerprint == fingerprint)
        {
            let index = pool.next % keys.len();
            pool.next = (index + 1) % keys.len();
            return Ok(keys[index]);
        }
        if pools.len() == MAX_KEY_POOLS {
            pools.pop_front();
        }
        pools.push_back(KeyPoolCursor {
            fingerprint,
            next: 1 % keys.len(),
        });
        Ok(keys[0])
    }

    pub async fn decide(
        &self,
        config: &JevConfig,
        request: Arc<JevDecisionRequest>,
        cancellation: CancellationToken,
    ) -> Result<JevDecisionResponse, JevClientError> {
        if cancellation.is_cancelled() {
            return Err(JevClientError::cancelled());
        }
        if !config.enabled {
            return Err(JevClientError::new(
                "JEV_DISABLED",
                "请先在设置中启用 Jev 服务。",
            ));
        }
        request
            .validate()
            .map_err(|message| JevClientError::new("JEV_INVALID_REQUEST", message))?;
        if !(1000..=300000).contains(&config.timeout_ms)
            || config.max_retries > 10
            || !(1..=30000).contains(&config.retry_base_delay_ms)
        {
            return Err(JevClientError::new(
                "JEV_INVALID_CONFIG",
                "Jev 超时或重试设置超出有效范围。",
            ));
        }
        let provider = config.active_provider();
        let url = endpoint(config)?;
        let model = value_or_preset(&provider.model, config.provider.model_preset());
        let keys: Vec<_> = provider
            .api_key
            .split([',', '，', '|'])
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .collect();
        if keys.is_empty() {
            return Err(JevClientError::new(
                "JEV_NOT_CONFIGURED",
                "请配置当前 Jev 服务的 API Key。",
            ));
        }
        let encode_request = request.clone();
        let encode_cancellation = cancellation.clone();
        let encode_model = model.to_owned();
        let encoding = tokio::task::spawn_blocking(move || {
            encode_body(&encode_model, &encode_request, &encode_cancellation)
        });
        let body = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(JevClientError::cancelled()),
            encoded = encoding => Bytes::from(encoded.map_err(|_| {
                JevClientError::new("JEV_INTERNAL_ERROR", "Jev 请求编码任务失败。")
            })??),
        };
        let client = self.transport(config.proxy_url.trim())?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if config.provider == JevProvider::Openrouter {
            for (name, value) in [
                ("http-referer", config.http_referer.trim()),
                (
                    "x-openrouter-title",
                    value_or_preset(&config.app_title, JEV_APP_TITLE_PRESET),
                ),
            ] {
                if !value.is_empty() {
                    headers.insert(
                        name,
                        HeaderValue::from_str(value).map_err(|_| {
                            JevClientError::new(
                                "JEV_INVALID_CONFIG",
                                "Jev 应用标识包含无效的 HTTP header 字符。",
                            )
                        })?,
                    );
                }
            }
        }
        // Select exactly once per logical decision; all its retries use this Key.
        let key = self.select_key(&keys)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| JevClientError::new("JEV_INVALID_CONFIG", "Jev API Key 包含无效字符。"))?;
        authorization.set_sensitive(true);
        headers.insert(AUTHORIZATION, authorization);
        let timeout = Duration::from_millis(u64::from(config.timeout_ms));

        for attempt in 0..=config.max_retries {
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(JevClientError::cancelled()),
                result = tokio::time::timeout(timeout, perform_attempt(&client, &url, &headers, &body, &request)) => {
                    result.unwrap_or_else(|_| Err(AttemptFailure::from(JevClientError {
                        code: "JEV_TIMEOUT", status: None, retryable: true, retry_exhausted: false,
                        message: "Jev 请求超时。".into(),
                    })))
                }
            };
            match result {
                Ok(response) => return Ok(response),
                Err(mut failure) => {
                    if !failure.error.retryable {
                        return Err(failure.error);
                    }
                    if attempt == config.max_retries {
                        failure.error.retry_exhausted = true;
                        return Err(failure.error);
                    }
                    let backoff_ms = u64::from(config.retry_base_delay_ms)
                        .saturating_mul(1u64 << attempt)
                        .min(30000);
                    let delay = failure
                        .retry_after
                        .unwrap_or(Duration::from_millis(backoff_ms));
                    // Do not retry earlier than the server requests. A very long
                    // Retry-After ends this finite attempt instead of parking a
                    // mobile group session indefinitely.
                    if delay > MAX_RETRY_DELAY {
                        return Err(failure.error);
                    }
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return Err(JevClientError::cancelled()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
        Err(JevClientError::new(
            "JEV_INTERNAL_ERROR",
            "Jev 请求未取得结果。",
        ))
    }
}

fn endpoint(config: &JevConfig) -> Result<Url, JevClientError> {
    let value = value_or_preset(
        &config.active_provider().api_url,
        config.provider.api_url_preset(),
    );
    let error = || {
        JevClientError::new(
            "JEV_INVALID_URL",
            "Jev API 地址必须是完整的 HTTP(S) URL，不能内嵌用户名、密码或 fragment。",
        )
    };
    let url = Url::parse(value.trim()).map_err(|_| error())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(error());
    }
    Ok(url)
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    #[serde(flatten)]
    request: &'a JevDecisionRequest,
}

/// The request must still have an empty recentMessages array. Its exact encoded
/// envelope, provider model and fixed group metadata consume the same wire budget.
pub(crate) fn history_byte_budget(
    config: &JevConfig,
    request: &JevDecisionRequest,
) -> Result<usize, JevClientError> {
    if !request
        .state
        .get("recentMessages")
        .and_then(serde_json::Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        return Err(JevClientError::new(
            "JEV_INVALID_REQUEST",
            "Jev 历史预算必须在装配消息前计算。",
        ));
    }
    let model = value_or_preset(
        &config.active_provider().model,
        config.provider.model_preset(),
    );
    let fixed_bytes =
        encoded_json_len(&Body { model, request }, MAX_REQUEST_BYTES, None).map_err(|_| {
            JevClientError::new("JEV_INVALID_REQUEST", "Jev 固定配置超过 64 MiB 请求上限。")
        })?;
    Ok(MAX_REQUEST_BYTES - fixed_bytes)
}

fn encode_body(
    model: &str,
    request: &JevDecisionRequest,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, JevClientError> {
    struct BoundedBody<'a> {
        bytes: Vec<u8>,
        cancellation: &'a CancellationToken,
    }
    impl Write for BoundedBody<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.cancellation.is_cancelled() {
                return Err(std::io::Error::other("JEV request cancelled"));
            }
            if bytes.len() > MAX_REQUEST_BYTES.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other("JEV request body too large"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut body = BoundedBody {
        bytes: Vec::new(),
        cancellation,
    };
    serde_json::to_writer(&mut body, &Body { model, request }).map_err(|_| {
        if cancellation.is_cancelled() {
            JevClientError::cancelled()
        } else {
            JevClientError::new(
                "JEV_INVALID_REQUEST",
                "Jev 请求无法编码或超过 64 MiB，请缩小仲裁上下文。",
            )
        }
    })?;
    if cancellation.is_cancelled() {
        return Err(JevClientError::cancelled());
    }
    Ok(body.bytes)
}

fn network_error(error: reqwest::Error) -> AttemptFailure {
    // reqwest's Display can include credentials in a URL. Neither URLs, provider
    // response bodies, nor header values enter a returned/loggable error.
    let timeout = error.is_timeout();
    AttemptFailure::from(JevClientError {
        code: if timeout {
            "JEV_TIMEOUT"
        } else {
            "JEV_NETWORK_ERROR"
        },
        status: error.status().map(|status| status.as_u16()),
        retryable: !error.is_builder(),
        retry_exhausted: false,
        message: if timeout {
            "Jev 请求超时。"
        } else {
            "Jev 网络请求失败，请检查连接或代理设置。"
        }
        .into(),
    })
}

fn retry_after(value: Option<&HeaderValue>) -> Option<Duration> {
    let value = value?.to_str().ok()?.trim();
    let seconds = value
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .or_else(|| {
            chrono::DateTime::parse_from_rfc2822(value)
                .ok()
                .map(|date| {
                    (date.with_timezone(&chrono::Utc) - chrono::Utc::now())
                        .num_milliseconds()
                        .max(0) as f64
                        / 1000.0
                })
        })?;
    Some(Duration::from_secs_f64(
        seconds.min(MAX_RETRY_DELAY.as_secs_f64() + 1.0),
    ))
}

async fn perform_attempt(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    body: &Bytes,
    request: &JevDecisionRequest,
) -> Result<JevDecisionResponse, AttemptFailure> {
    let mut response = client
        .post(url.clone())
        .headers(headers.clone())
        .body(body.clone())
        .send()
        .await
        .map_err(network_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(AttemptFailure {
            error: JevClientError {
                code: "JEV_HTTP_ERROR",
                status: Some(status.as_u16()),
                retryable: matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504 | 529),
                retry_exhausted: false,
                message: format!("Jev 请求失败（HTTP {}）。", status.as_u16()),
            },
            retry_after: retry_after(response.headers().get(RETRY_AFTER)),
        });
    }
    let oversize = || {
        AttemptFailure::from(JevClientError::new(
            "JEV_INVALID_RESPONSE",
            "Jev 响应超过 1 MiB。",
        ))
    };
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(oversize());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(bytes.len()) {
            return Err(oversize());
        }
        bytes.extend_from_slice(&chunk);
    }
    let response: JevDecisionResponse = serde_json::from_slice(&bytes).map_err(|_| {
        JevClientError::new("JEV_INVALID_RESPONSE", "Jev 响应不是有效的决策 JSON。")
    })?;
    response
        .validate_for(request)
        .map_err(|message| JevClientError::new("JEV_INVALID_RESPONSE", message))?;
    Ok(response)
}
