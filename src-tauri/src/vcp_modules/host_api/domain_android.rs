//! `android.*` domain handlers: Android L1 (Accessibility, NotificationListener,
//! Shizuku) & L2 (Root) system takeover capabilities.

use serde_json::{json, Value};
use tauri::AppHandle;

#[cfg(target_os = "android")]
use super::domain_device::classify_native_error;
#[cfg(not(target_os = "android"))]
use super::domain_device::current_platform;
use super::types::HostApiError;
#[cfg(target_os = "android")]
use tauri_plugin_vcp_mobile::takeover::{
    self, AccessibilityActionRequest, AccessibilityDumpRequest, AccessibilityGestureRequest,
    AccessibilityNodeSelector,
};

pub async fn handle(app: &AppHandle, method: &str, params: &Value) -> Result<Value, HostApiError> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, params);
        if !matches!(
            method,
            "android.accessibility.status"
                | "android.accessibility.open_settings"
                | "android.accessibility.dump_tree"
                | "android.accessibility.action"
                | "android.accessibility.gesture"
                | "android.notifications.status"
                | "android.notifications.open_settings"
                | "android.notifications.list"
                | "android.notifications.reply"
                | "android.notifications.dismiss"
                | "android.shizuku.status"
                | "android.shizuku.exec"
                | "android.root.status"
                | "android.root.exec"
                | "android.root.open_manager"
        ) {
            return Err(HostApiError::unknown_method(method));
        }
        Err(HostApiError::unsupported_platform(
            method,
            current_platform(),
        ))
    }

    #[cfg(target_os = "android")]
    {
        match method {
            "android.accessibility.status" => {
                let status = takeover::get_accessibility_status(app)
                    .await
                    .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(status)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            "android.accessibility.open_settings" => {
                takeover::open_accessibility_settings(app)
                    .await
                    .map_err(|e| classify_native_error(method, e))?;
                Ok(json!({ "opened": true, "target": "accessibility" }))
            }
            "android.accessibility.dump_tree" => {
                let max_depth = match params.get("maxDepth") {
                    None | Some(Value::Null) => 12u32,
                    Some(v) => v
                        .as_u64()
                        .ok_or_else(|| {
                            HostApiError::invalid_request("参数 'maxDepth' 必须为正整数")
                        })?
                        .clamp(1, 20) as u32,
                };
                let max_nodes = match params.get("maxNodes") {
                    None | Some(Value::Null) => 200u32,
                    Some(v) => v
                        .as_u64()
                        .ok_or_else(|| {
                            HostApiError::invalid_request("参数 'maxNodes' 必须为正整数")
                        })?
                        .clamp(1, 500) as u32,
                };
                let interactive_only = params
                    .get("interactiveOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                takeover::dump_accessibility_tree(
                    app,
                    &AccessibilityDumpRequest {
                        max_depth,
                        max_nodes,
                        interactive_only,
                    },
                )
                .await
                .map_err(|e| classify_native_error(method, e))
            }
            "android.accessibility.action" => {
                let action = params
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'action'"))?
                    .to_string();

                let selector = match params.get("selector") {
                    None | Some(Value::Null) => None,
                    Some(sel_obj) if sel_obj.is_object() => {
                        let view_id = sel_obj
                            .get("viewId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let text = sel_obj
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let index = match sel_obj.get("index") {
                            None | Some(Value::Null) => None,
                            Some(v) => Some(
                                v.as_i64()
                                    .ok_or_else(|| {
                                        HostApiError::invalid_request(
                                            "selector.index 必须为非负整数",
                                        )
                                    })?
                                    .max(0) as i32,
                            ),
                        };
                        Some(AccessibilityNodeSelector {
                            view_id,
                            text,
                            index,
                        })
                    }
                    Some(_) => {
                        return Err(HostApiError::invalid_request(
                            "参数 'selector' 必须为 JSON 对象",
                        ))
                    }
                };

                let argument_text = params
                    .get("argumentText")
                    .or_else(|| params.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_string);

                takeover::perform_accessibility_action(
                    app,
                    &AccessibilityActionRequest {
                        selector,
                        action,
                        argument_text,
                    },
                )
                .await
                .map_err(|e| classify_native_error(method, e))
            }
            "android.accessibility.gesture" => {
                let kind = params
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'kind'"))?
                    .to_string();
                let x = params
                    .get("x")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填坐标参数 'x'"))?
                    as f32;
                let y = params
                    .get("y")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填坐标参数 'y'"))?
                    as f32;
                let end_x = params.get("endX").and_then(Value::as_f64).map(|v| v as f32);
                let end_y = params.get("endY").and_then(Value::as_f64).map(|v| v as f32);
                let duration_ms = params
                    .get("durationMs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);

                takeover::dispatch_accessibility_gesture(
                    app,
                    &AccessibilityGestureRequest {
                        kind,
                        x,
                        y,
                        end_x,
                        end_y,
                        duration_ms,
                    },
                )
                .await
                .map_err(|e| classify_native_error(method, e))
            }
            "android.notifications.status" => {
                let status = takeover::get_notification_listener_status(app)
                    .await
                    .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(status)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            "android.notifications.open_settings" => {
                takeover::open_notification_listener_settings(app)
                    .await
                    .map_err(|e| classify_native_error(method, e))?;
                Ok(json!({ "opened": true, "target": "notification_listener" }))
            }
            "android.notifications.list" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(30)
                    .clamp(1, 50) as usize;
                takeover::list_active_notifications(app, limit)
                    .await
                    .map_err(|e| classify_native_error(method, e))
            }
            "android.notifications.reply" => {
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'key'"))?;
                let reply_text = params
                    .get("replyText")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'replyText'"))?;
                takeover::reply_to_notification(app, key, reply_text)
                    .await
                    .map_err(|e| classify_native_error(method, e))
            }
            "android.notifications.dismiss" => {
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'key'"))?;
                takeover::dismiss_notification(app, key)
                    .await
                    .map_err(|e| classify_native_error(method, e))
            }
            "android.shizuku.status" => {
                let status = takeover::get_shizuku_status(app)
                    .await
                    .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(status)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            "android.shizuku.exec" => {
                let command = params
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'command'"))?;
                let timeout_ms = params.get("timeoutMs").and_then(Value::as_u64);
                let result = takeover::exec_shizuku_command(app, command, timeout_ms)
                    .await
                    .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(result)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            "android.root.status" => {
                let app_clone = app.clone();
                let status = tauri::async_runtime::spawn_blocking(move || {
                    tauri_plugin_vcp_mobile::system::check_root_access(app_clone)
                })
                .await
                .map_err(|e| HostApiError::execution_failed(format!("Root 状态查询异常: {e}")))?
                .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(status)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            "android.root.exec" => {
                let command = params
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostApiError::invalid_request("缺少必填参数 'command'"))?
                    .to_string();
                let app_clone = app.clone();
                let result = tauri::async_runtime::spawn_blocking(move || {
                    tauri_plugin_vcp_mobile::system::run_root_command(app_clone, command)
                })
                .await
                .map_err(|e| HostApiError::execution_failed(format!("Root 执行任务异常: {e}")))?
                .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(result)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            "android.root.open_manager" => {
                let app_clone = app.clone();
                let result = tauri::async_runtime::spawn_blocking(move || {
                    tauri_plugin_vcp_mobile::system::launch_root_manager(app_clone)
                })
                .await
                .map_err(|e| HostApiError::execution_failed(format!("Root 管理器拉起异常: {e}")))?
                .map_err(|e| classify_native_error(method, e))?;
                serde_json::to_value(result)
                    .map_err(|e| HostApiError::execution_failed(e.to_string()))
            }
            _ => Err(HostApiError::unknown_method(method)),
        }
    }
}

/// Consolidated takeover status snapshot across L1 & L2 capabilities.
pub async fn get_consolidated_takeover_status(app: &AppHandle) -> Value {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        json!({
            "supported": false,
            "platform": current_platform(),
            "accessibility": {
                "enabled": false,
                "connected": false,
            },
            "notificationListener": {
                "enabled": false,
                "connected": false,
            },
            "shizuku": {
                "installed": false,
                "daemonRunning": false,
                "available": false,
                "bridgePath": Value::Null,
                "reason": "仅 Android 平台支持 Shizuku 接管",
            },
            "root": {
                "isRoot": false,
            },
        })
    }

    #[cfg(target_os = "android")]
    {
        let accessibility = match takeover::get_accessibility_status(app).await {
            Ok(s) => json!({ "enabled": s.enabled, "connected": s.connected }),
            Err(e) => json!({ "enabled": false, "connected": false, "error": e }),
        };
        let notification_listener = match takeover::get_notification_listener_status(app).await {
            Ok(s) => json!({ "enabled": s.enabled, "connected": s.connected }),
            Err(e) => json!({ "enabled": false, "connected": false, "error": e }),
        };
        let shizuku = match takeover::get_shizuku_status(app).await {
            Ok(s) => serde_json::to_value(s).unwrap_or_else(|_| {
                json!({ "installed": false, "available": false, "reason": "serialization_error" })
            }),
            Err(e) => json!({
                "installed": false,
                "daemonRunning": false,
                "available": false,
                "reason": e,
            }),
        };
        let app_clone = app.clone();
        let is_root = tauri::async_runtime::spawn_blocking(move || {
            tauri_plugin_vcp_mobile::system::check_root_access(app_clone)
                .map(|r| r.is_root)
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);

        json!({
            "supported": true,
            "platform": "android",
            "accessibility": accessibility,
            "notificationListener": notification_listener,
            "shizuku": shizuku,
            "root": {
                "isRoot": is_root,
            },
        })
    }
}
