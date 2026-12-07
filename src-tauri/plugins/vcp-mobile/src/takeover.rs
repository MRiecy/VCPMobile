//! Internal Rust wrappers for Android L0/L1 system takeover & device intent bridges.
//!
//! These functions are consumed directly by the app-level `host_api` module via
//! `PluginHandle::run_mobile_plugin_async`, keeping frontend Tauri permissions minimal.

#[cfg(target_os = "android")]
use crate::VcpMobileState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(target_os = "android")]
use tauri::Manager;
use tauri::{AppHandle, Runtime};

#[cfg(not(any(target_os = "android", target_os = "ios")))]
const ANDROID_TAKEOVER_HOST_UNAVAILABLE: &str =
    "unsupported: Android native takeover is only available on physical Android devices";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidDeviceInfo {
    pub brand: String,
    pub manufacturer: String,
    pub model: String,
    pub device: String,
    pub release: String,
    pub sdk_int: i32,
    pub abi: String,
    #[serde(default)]
    pub supported_abis: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceConnectionStatus {
    pub enabled: bool,
    pub connected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessibilityDumpRequest {
    pub max_depth: u32,
    pub max_nodes: u32,
    pub interactive_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessibilityNodeSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessibilityActionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<AccessibilityNodeSelector>,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessibilityGestureRequest {
    pub kind: String,
    pub x: f32,
    pub y: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_y: Option<f32>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShizukuStatus {
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_name: Option<String>,
    #[serde(default)]
    pub daemon_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_path: Option<String>,
    pub available: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShizukuExecResult {
    pub ok: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

pub async fn get_android_device_info<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<AndroidDeviceInfo, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("getAndroidDeviceInfo", serde_json::json!({}))
            .await
            .map_err(|error| format!("getAndroidDeviceInfo failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios_unsupported("get_android_device_info")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn open_url_native<R: Runtime>(app: &AppHandle<R>, url: &str) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("openUrlIntent", serde_json::json!({ "url": url }))
            .await
            .map_err(|error| format!("openUrlIntent failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, url);
        crate::ios_unsupported("open_url_android_intent")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, url);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn launch_app_native<R: Runtime>(
    app: &AppHandle<R>,
    package_name: &str,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async(
                "launchAppIntent",
                serde_json::json!({ "packageName": package_name }),
            )
            .await
            .map_err(|error| format!("launchAppIntent failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, package_name);
        crate::ios_unsupported("launch_app_native")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, package_name);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn launch_custom_intent_native<R: Runtime>(
    app: &AppHandle<R>,
    action: &str,
    data_uri: Option<&str>,
    package_name: Option<&str>,
    mime_type: Option<&str>,
    extras: Option<&Value>,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let extras_json = match extras {
            Some(v) if !v.is_null() => {
                Some(serde_json::to_string(v).map_err(|e| format!("invalid extras JSON: {e}"))?)
            }
            _ => None,
        };
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async(
                "launchCustomIntent",
                serde_json::json!({
                    "action": action,
                    "dataUri": data_uri,
                    "packageName": package_name,
                    "mimeType": mime_type,
                    "extrasJson": extras_json,
                }),
            )
            .await
            .map_err(|error| format!("launchCustomIntent failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, action, data_uri, package_name, mime_type, extras);
        crate::ios_unsupported("launch_custom_intent_native")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, action, data_uri, package_name, mime_type, extras);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn open_takeover_settings<R: Runtime>(
    app: &AppHandle<R>,
    target: &str,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        handle
            .run_mobile_plugin_async::<Value>(
                "openTakeoverSettings",
                serde_json::json!({ "target": target }),
            )
            .await
            .map_err(|error| format!("openTakeoverSettings failed: {error}"))?;
        return Ok(());
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, target);
        crate::ios_unsupported("open_takeover_settings")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, target);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn get_accessibility_status<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<ServiceConnectionStatus, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("getAccessibilityStatus", serde_json::json!({}))
            .await
            .map_err(|error| format!("getAccessibilityStatus failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios_unsupported("get_accessibility_status")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn open_accessibility_settings<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        handle
            .run_mobile_plugin_async::<Value>("openAccessibilitySettings", serde_json::json!({}))
            .await
            .map_err(|error| format!("openAccessibilitySettings failed: {error}"))?;
        return Ok(());
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios_unsupported("open_accessibility_settings")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn dump_accessibility_tree<R: Runtime>(
    app: &AppHandle<R>,
    request: &AccessibilityDumpRequest,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("dumpAccessibilityTree", request)
            .await
            .map_err(|error| format!("dumpAccessibilityTree failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, request);
        crate::ios_unsupported("dump_accessibility_tree")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, request);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn perform_accessibility_action<R: Runtime>(
    app: &AppHandle<R>,
    request: &AccessibilityActionRequest,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("performAccessibilityAction", request)
            .await
            .map_err(|error| format!("performAccessibilityAction failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, request);
        crate::ios_unsupported("perform_accessibility_action")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, request);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn dispatch_accessibility_gesture<R: Runtime>(
    app: &AppHandle<R>,
    request: &AccessibilityGestureRequest,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("dispatchAccessibilityGesture", request)
            .await
            .map_err(|error| format!("dispatchAccessibilityGesture failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, request);
        crate::ios_unsupported("dispatch_accessibility_gesture")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, request);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn get_notification_listener_status<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<ServiceConnectionStatus, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("getNotificationListenerStatus", serde_json::json!({}))
            .await
            .map_err(|error| format!("getNotificationListenerStatus failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios_unsupported("get_notification_listener_status")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn open_notification_listener_settings<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        handle
            .run_mobile_plugin_async::<Value>(
                "openNotificationListenerSettings",
                serde_json::json!({}),
            )
            .await
            .map_err(|error| format!("openNotificationListenerSettings failed: {error}"))?;
        return Ok(());
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios_unsupported("open_notification_listener_settings")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn list_active_notifications<R: Runtime>(
    app: &AppHandle<R>,
    limit: usize,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let bounded = limit.clamp(1, 50);
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async(
                "listActiveNotifications",
                serde_json::json!({ "limit": bounded }),
            )
            .await
            .map_err(|error| format!("listActiveNotifications failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, limit);
        crate::ios_unsupported("list_active_notifications")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, limit);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn reply_to_notification<R: Runtime>(
    app: &AppHandle<R>,
    key: &str,
    reply_text: &str,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async(
                "replyToNotification",
                serde_json::json!({
                    "key": key,
                    "replyText": reply_text,
                }),
            )
            .await
            .map_err(|error| format!("replyToNotification failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, key, reply_text);
        crate::ios_unsupported("reply_to_notification")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, key, reply_text);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn dismiss_notification<R: Runtime>(
    app: &AppHandle<R>,
    key: &str,
) -> Result<Value, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("dismissNotification", serde_json::json!({ "key": key }))
            .await
            .map_err(|error| format!("dismissNotification failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, key);
        crate::ios_unsupported("dismiss_notification")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, key);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn get_shizuku_status<R: Runtime>(app: &AppHandle<R>) -> Result<ShizukuStatus, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async("getShizukuStatus", serde_json::json!({}))
            .await
            .map_err(|error| format!("getShizukuStatus failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = app;
        crate::ios_unsupported("get_shizuku_status")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}

pub async fn exec_shizuku_command<R: Runtime>(
    app: &AppHandle<R>,
    command: &str,
    timeout_ms: Option<u64>,
) -> Result<ShizukuExecResult, String> {
    #[cfg(target_os = "android")]
    {
        let handle = app.state::<VcpMobileState<R>>().mobile_plugin_handle()?;
        return handle
            .run_mobile_plugin_async(
                "execShizukuCommand",
                serde_json::json!({
                    "command": command,
                    "timeoutMs": timeout_ms.unwrap_or(15_000),
                }),
            )
            .await
            .map_err(|error| format!("execShizukuCommand failed: {error}"));
    }
    #[cfg(target_os = "ios")]
    {
        let _ = (app, command, timeout_ms);
        crate::ios_unsupported("exec_shizuku_command")
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = (app, command, timeout_ms);
        Err(ANDROID_TAKEOVER_HOST_UNAVAILABLE.to_string())
    }
}
