//! Unified Semantic Host API contracts for VCPMobile.
//!
//! All mobile capabilities (In-App business domains, cross-platform L0 device APIs,
//! Android L1 Accessibility / NotificationListener / Shizuku, and L2 Root) share
//! these structured JSON schemas and error codes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostApiDomain {
    App,
    Device,
    Android,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostApiTier {
    /// Standard app sandbox / user-granted runtime permissions (Android & iOS).
    L0Sandbox,
    /// Android system-level takeover without root (Accessibility, NotificationListener, Shizuku).
    L1System,
    /// Android UID 0 root shell channel.
    L2Root,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostApiParamSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: String,
    pub required: bool,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostApiCatalogEntry {
    pub id: String,
    pub domain: HostApiDomain,
    pub category: String,
    pub title: String,
    pub summary: String,
    pub tier: HostApiTier,
    pub platforms: Vec<String>,
    pub permissions: Vec<String>,
    pub params: Vec<HostApiParamSpec>,
    pub returns_schema: Value,
    pub js_example: String,
    pub cli_example: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostApiCallRequest {
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_plugin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostApiErrorCode {
    InvalidRequest,
    UnknownMethod,
    UnsupportedPlatform,
    PermissionDenied,
    ExecutionFailed,
    Timeout,
}

impl HostApiErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::UnknownMethod => "unknown_method",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::PermissionDenied => "permission_denied",
            Self::ExecutionFailed => "execution_failed",
            Self::Timeout => "timeout",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostApiError {
    pub code: HostApiErrorCode,
    pub message: String,
}

impl HostApiError {
    pub fn new(code: HostApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(HostApiErrorCode::InvalidRequest, message)
    }

    pub fn unknown_method(method: &str) -> Self {
        Self::new(
            HostApiErrorCode::UnknownMethod,
            format!("未知的 VCPMobile Host API: {method}"),
        )
    }

    pub fn unsupported_platform(method: &str, platform: &str) -> Self {
        Self::new(
            HostApiErrorCode::UnsupportedPlatform,
            format!("API '{method}' 不支持当前平台 ({platform})"),
        )
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(HostApiErrorCode::PermissionDenied, message)
    }

    pub fn execution_failed(message: impl Into<String>) -> Self {
        Self::new(HostApiErrorCode::ExecutionFailed, message)
    }
}

impl std::fmt::Display for HostApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostApiCallResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<HostApiError>,
    pub duration_ms: u64,
}

impl HostApiCallResponse {
    pub fn success(data: Value, duration_ms: u64) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
            duration_ms,
        }
    }

    pub fn failure(error: HostApiError, duration_ms: u64) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(error),
            duration_ms,
        }
    }
}
