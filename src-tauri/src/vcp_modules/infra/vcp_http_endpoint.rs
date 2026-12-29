//! Pure HTTP endpoint rules shared by VCP Chat and its companion services.
//! Chat query parameters stay on Chat/model requests. Companion service URLs
//! deliberately use only the resolved deployment prefix; authentication belongs
//! to their request owners.

use super::settings_manager::ChatEndpointMode;
use url::Url;

const STANDARD_CHAT_SUFFIX: &str = "/v1/chat/completions";
const VCP_TOOLS_CHAT_SUFFIX: &str = "/v1/chatvcp/completions";
const MODELS_SUFFIX: &str = "/v1/models";
pub const MODEL_DISCOVERY_UNAVAILABLE: &str = "MODEL_DISCOVERY_UNAVAILABLE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRequestPurpose {
    Interactive,
    Auxiliary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpEndpointError {
    Missing,
    Invalid(String),
    UnavailableRaw,
}

impl std::fmt::Display for HttpEndpointError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => formatter.write_str("尚未配置 VCP Server URL，请在 设置 → 服务器连接 中填写。"),
            Self::Invalid(message) => formatter.write_str(message),
            Self::UnavailableRaw => formatter.write_str(
                "原始 URL 无法推导 VCP 服务根地址；请在 设置 → 服务器连接 中使用服务器根地址、/v1 或已知聊天端点。",
            ),
        }
    }
}

impl std::error::Error for HttpEndpointError {}

struct ValidatedHttpEndpoint {
    url: Url,
    explicit_default_port: Option<u16>,
}

fn explicit_port_from_raw(raw_url: &str) -> Option<u16> {
    let (_, after_scheme) = raw_url.split_once("://")?;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let port = if authority.starts_with('[') {
        let closing_bracket = authority.find(']')?;
        authority.get(closing_bracket + 1..)?.strip_prefix(':')?
    } else {
        authority.rsplit_once(':')?.1
    };
    port.parse().ok()
}

pub fn validate_http_url(raw_url: &str) -> Result<Url, HttpEndpointError> {
    Ok(validate_http_endpoint(raw_url)?.url)
}

fn validate_http_endpoint(raw_url: &str) -> Result<ValidatedHttpEndpoint, HttpEndpointError> {
    if raw_url.chars().any(char::is_control) {
        return Err(HttpEndpointError::Invalid("URL 不能包含控制字符".into()));
    }
    if raw_url.trim().is_empty() {
        return Err(HttpEndpointError::Missing);
    }

    let url = Url::parse(raw_url)
        .map_err(|error| HttpEndpointError::Invalid(format!("URL 解析失败: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(HttpEndpointError::Invalid(
            "URL 仅支持 HTTP 或 HTTPS".into(),
        ));
    }
    if url.host_str().is_none() {
        return Err(HttpEndpointError::Invalid("URL 必须包含主机名".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(HttpEndpointError::Invalid(
            "URL 不能包含用户名或密码".into(),
        ));
    }
    if url.fragment().is_some() {
        return Err(HttpEndpointError::Invalid("URL 不能包含 fragment".into()));
    }
    let explicit_default_port = explicit_port_from_raw(raw_url)
        .filter(|port| url.port().is_none() && url.port_or_known_default() == Some(*port));
    Ok(ValidatedHttpEndpoint {
        url,
        explicit_default_port,
    })
}

fn strip_known_chat_suffix(path: &str) -> Option<&str> {
    let path = path.trim_end_matches('/');
    [STANDARD_CHAT_SUFFIX, VCP_TOOLS_CHAT_SUFFIX]
        .into_iter()
        .find_map(|suffix| path.strip_suffix(suffix))
}

fn known_service_prefix(path: &str) -> Option<&str> {
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        Some("")
    } else {
        strip_known_chat_suffix(path).or_else(|| path.strip_suffix("/v1"))
    }
}

fn service_prefix(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    known_service_prefix(path)
        .unwrap_or(path)
        .trim_end_matches('/')
}

fn derive_known_api_endpoint(endpoint: ValidatedHttpEndpoint, suffix: &str) -> String {
    let ValidatedHttpEndpoint {
        mut url,
        explicit_default_port,
    } = endpoint;
    let prefix = service_prefix(url.path());
    url.set_path(&format!("{prefix}{suffix}"));
    let mut derived = url.to_string();
    if let Some(port) = explicit_default_port {
        if let Some(after_scheme) = derived.find("://").map(|index| index + 3) {
            let authority_len = derived[after_scheme..]
                .find(['/', '?', '#'])
                .unwrap_or(derived.len() - after_scheme);
            derived.insert_str(after_scheme + authority_len, &format!(":{port}"));
        }
    }
    derived
}

/// Resolve a deployment directory for VCP companion services. Their URLs do not
/// inherit Chat query parameters. Unknown Raw paths are complete endpoints, so
/// they cannot be treated as directories by guessing.
pub fn resolve_service_base(raw: &str, mode: ChatEndpointMode) -> Result<Url, HttpEndpointError> {
    let mut url = validate_http_endpoint(raw)?.url;
    if mode == ChatEndpointMode::Raw && known_service_prefix(url.path()).is_none() {
        return Err(HttpEndpointError::UnavailableRaw);
    }
    let prefix = service_prefix(url.path());
    let directory = format!("{prefix}/");
    url.set_path(&directory);
    url.set_query(None);
    Ok(url)
}

/// An explicit origin-only operation for resources deployed at the server root.
/// It does not change the prefix rules used by Chat or companion API requests.
pub fn resolve_http_origin(raw: &str) -> Result<Url, HttpEndpointError> {
    let mut url = validate_http_endpoint(raw)?.url;
    url.set_path("/");
    url.set_query(None);
    Ok(url)
}

/// Append raw path segments, encoding each once without replacing the existing
/// deployment prefix. Reject navigation segments before mutating the address.
pub fn append_url_segments(url: &mut Url, segments: &[&str]) -> Result<(), HttpEndpointError> {
    if segments
        .iter()
        .any(|segment| matches!(*segment, "." | ".."))
    {
        return Err(HttpEndpointError::Invalid(
            "URL 路径段不能是 . 或 ..".into(),
        ));
    }
    let mut path = url
        .path_segments_mut()
        .map_err(|_| HttpEndpointError::Invalid("URL 不能作为分层 HTTP 地址".into()))?;
    path.pop_if_empty();
    for segment in segments {
        path.push(segment);
    }
    Ok(())
}

pub fn resolve_chat_endpoint(
    raw_url: &str,
    mode: ChatEndpointMode,
    purpose: ChatRequestPurpose,
) -> Result<String, String> {
    let endpoint = validate_http_endpoint(raw_url).map_err(|error| error.to_string())?;
    if mode == ChatEndpointMode::Raw {
        // Raw requests retain the exact configured endpoint after validation.
        return Ok(raw_url.to_string());
    }

    let suffix = match (mode, purpose) {
        (ChatEndpointMode::VcpTools, ChatRequestPurpose::Interactive) => VCP_TOOLS_CHAT_SUFFIX,
        _ => STANDARD_CHAT_SUFFIX,
    };
    Ok(derive_known_api_endpoint(endpoint, suffix))
}

pub fn resolve_model_discovery_endpoint(
    raw_url: &str,
    mode: ChatEndpointMode,
) -> Result<Option<String>, String> {
    let endpoint = validate_http_endpoint(raw_url).map_err(|error| error.to_string())?;
    // Preserve the existing, narrower Raw discovery contract: only an explicit
    // known Chat endpoint enables automatic models discovery.
    if mode == ChatEndpointMode::Raw && strip_known_chat_suffix(endpoint.url.path()).is_none() {
        return Ok(None);
    }
    Ok(Some(derive_known_api_endpoint(endpoint, MODELS_SUFFIX)))
}
