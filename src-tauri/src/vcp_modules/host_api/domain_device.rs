//! `device.*` domain handlers: Cross-platform L0 device telemetry, sensors,
//! clipboard, local notification, and URL / App intent launching.
//!
//! All responses are strictly structured JSON (never human-sentence strings).

use serde_json::{json, Value};
use tauri::AppHandle;

use super::types::HostApiError;

pub(crate) const fn current_platform() -> &'static str {
    #[cfg(target_os = "android")]
    {
        "android"
    }
    #[cfg(target_os = "ios")]
    {
        "ios"
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        std::env::consts::OS
    }
}

pub(crate) fn classify_native_error(method: &str, err: String) -> HostApiError {
    if err.contains("invalid_request:") {
        HostApiError::invalid_request(err)
    } else if err.contains("permission_denied:") {
        HostApiError::permission_denied(err)
    } else if err.contains("unsupported:") {
        HostApiError::unsupported_platform(method, current_platform())
    } else {
        HostApiError::execution_failed(err)
    }
}

pub async fn handle(app: &AppHandle, method: &str, params: &Value) -> Result<Value, HostApiError> {
    match method {
        "device.info.get" => handle_device_info(app).await,
        "device.battery.get" => handle_battery(app).await,
        "device.network.get" => handle_network(app).await,
        "device.storage.get" => handle_storage(app).await,
        "device.sensors.sample" => handle_sensors_sample(app, params).await,
        "device.clipboard.read" => handle_clipboard_read(app).await,
        "device.clipboard.write" => handle_clipboard_write(app, params).await,
        "device.notification.send" => handle_notification_send(app, params).await,
        "device.intent.open_url" => handle_open_url(app, params).await,
        "device.intent.launch_app" => handle_launch_app(app, params).await,
        _ => Err(HostApiError::unknown_method(method)),
    }
}

async fn handle_device_info(app: &AppHandle) -> Result<Value, HostApiError> {
    #[cfg(target_os = "android")]
    {
        let info = tauri_plugin_vcp_mobile::takeover::get_android_device_info(app)
            .await
            .map_err(|e| classify_native_error("device.info.get", e))?;
        let app_for_extra = app.clone();
        let (thermal, gpu) = tauri::async_runtime::spawn_blocking(move || {
            let thermal =
                tauri_plugin_vcp_mobile::system::get_cpu_thermal_status(app_for_extra.clone()).ok();
            let gpu = tauri_plugin_vcp_mobile::system::get_gpu_status(app_for_extra).ok();
            (thermal, gpu)
        })
        .await
        .unwrap_or((None, None));

        return Ok(json!({
            "os": "android",
            "arch": std::env::consts::ARCH,
            "brand": info.brand,
            "manufacturer": info.manufacturer,
            "model": info.model,
            "device": info.device,
            "systemVersion": info.release,
            "sdkInt": info.sdk_int,
            "abi": info.abi,
            "supportedAbis": info.supported_abis,
            "thermalStatus": thermal,
            "gpu": gpu,
        }));
    }
    #[cfg(target_os = "ios")]
    {
        let app_clone = app.clone();
        let snapshot = tauri::async_runtime::spawn_blocking(move || {
            tauri_plugin_vcp_mobile::system::get_device_snapshot(app_clone)
        })
        .await
        .map_err(|e| HostApiError::execution_failed(format!("iOS 设备快照线程异常: {e}")))?
        .map_err(|e| classify_native_error("device.info.get", e))?;

        return Ok(json!({
            "os": "ios",
            "arch": snapshot.architecture,
            "brand": "Apple",
            "manufacturer": "Apple",
            "model": snapshot.model,
            "systemName": snapshot.system_name,
            "systemVersion": snapshot.system_version,
            "hardwareIdentifier": snapshot.hardware_identifier,
            "processorCount": snapshot.processor_count,
            "activeProcessorCount": snapshot.active_processor_count,
            "physicalMemoryBytes": snapshot.physical_memory_bytes,
            "processAvailableMemoryBytes": snapshot.process_available_memory_bytes,
            "thermalState": snapshot.thermal_state,
            "snapshot": snapshot,
        }));
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Ok(json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "family": std::env::consts::FAMILY,
            "brand": Value::Null,
            "manufacturer": Value::Null,
            "model": "host-dev-scaffold",
            "systemVersion": Value::Null,
        }))
    }
}

async fn handle_battery(app: &AppHandle) -> Result<Value, HostApiError> {
    let app_clone = app.clone();
    let status = tauri::async_runtime::spawn_blocking(move || {
        tauri_plugin_vcp_mobile::system::get_battery_status(app_clone)
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("电池状态查询异常: {e}")))?
    .map_err(|e| classify_native_error("device.battery.get", e))?;

    Ok(json!({
        "level": status.level,
        "status": status.status,
        "temperature": status.temperature,
        "isPowerSaveMode": status.is_power_save_mode,
        "unavailable": status.unavailable,
    }))
}

async fn handle_network(app: &AppHandle) -> Result<Value, HostApiError> {
    let app_clone = app.clone();
    let status = tauri::async_runtime::spawn_blocking(move || {
        tauri_plugin_vcp_mobile::system::get_network_status(app_clone)
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("网络状态查询异常: {e}")))?
    .map_err(|e| classify_native_error("device.network.get", e))?;

    Ok(json!({
        "connected": status.connected,
        "networkType": status.r#type,
        "ip": status.ip,
        "downSpeedKbps": status.down_speed_kbps,
        "upSpeedKbps": status.up_speed_kbps,
        "isExpensive": status.is_expensive,
        "isConstrained": status.is_constrained,
        "unavailable": status.unavailable,
    }))
}

async fn handle_storage(app: &AppHandle) -> Result<Value, HostApiError> {
    let app_clone = app.clone();
    let info = tauri::async_runtime::spawn_blocking(move || {
        tauri_plugin_vcp_mobile::system::get_free_disk_space(app_clone)
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("磁盘空间查询异常: {e}")))?
    .map_err(|e| classify_native_error("device.storage.get", e))?;

    let used_bytes = info.total_bytes.saturating_sub(info.free_bytes);
    Ok(json!({
        "totalBytes": info.total_bytes,
        "freeBytes": info.free_bytes,
        "usedBytes": used_bytes,
        "totalGb": info.total_gb,
        "freeGb": info.free_gb,
        "volume": info.volume,
    }))
}

async fn handle_sensors_sample(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let loc_opt = params.get("location").and_then(Value::as_bool);
    let mot_opt = params.get("motion").and_then(Value::as_bool);
    let amb_opt = params.get("ambient").and_then(Value::as_bool);

    let (location, motion, ambient) = if loc_opt.is_none() && mot_opt.is_none() && amb_opt.is_none()
    {
        (false, true, true)
    } else {
        (
            loc_opt.unwrap_or(false),
            mot_opt.unwrap_or(false),
            amb_opt.unwrap_or(false),
        )
    };

    if !location && !motion && !ambient {
        return Err(HostApiError::invalid_request(
            "location、motion、ambient 至少需要启用一项进行采样",
        ));
    }

    let sample =
        tauri_plugin_vcp_mobile::system::sample_sensor_data(app.clone(), location, motion, ambient)
            .await
            .map_err(|e| classify_native_error("device.sensors.sample", e))?;

    Ok(json!({
        "requested": {
            "location": location,
            "motion": motion,
            "ambient": ambient,
        },
        "location": sample.location,
        "motion": sample.motion,
        "ambient": sample.ambient,
    }))
}

async fn handle_clipboard_read(app: &AppHandle) -> Result<Value, HostApiError> {
    let app_clone = app.clone();
    let content = tauri::async_runtime::spawn_blocking(move || {
        tauri_plugin_vcp_mobile::system::read_clipboard_native(app_clone)
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("剪贴板读取任务异常: {e}")))?
    .map_err(|e| classify_native_error("device.clipboard.read", e))?;

    Ok(json!({ "content": content }))
}

async fn handle_clipboard_write(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'content'"))?
        .to_string();
    let byte_length = content.len();
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        tauri_plugin_vcp_mobile::system::write_clipboard_native(app_clone, content)
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("剪贴板写入任务异常: {e}")))?
    .map_err(|e| classify_native_error("device.clipboard.write", e))?;

    Ok(json!({
        "written": true,
        "byteLength": byte_length,
    }))
}

async fn handle_notification_send(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let title = params
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'title'"))?
        .to_string();
    let body = params
        .get("body")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'body'"))?
        .to_string();

    let app_clone = app.clone();
    let t_copy = title.clone();
    let b_copy = body.clone();
    tauri::async_runtime::spawn_blocking(move || {
        tauri_plugin_vcp_mobile::system::send_notification_native(app_clone, t_copy, b_copy)
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("通知发送任务异常: {e}")))?
    .map_err(|e| classify_native_error("device.notification.send", e))?;

    Ok(json!({
        "sent": true,
        "title": title,
        "body": body,
    }))
}

async fn handle_open_url(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'url'"))?;

    let lower = url.to_ascii_lowercase();
    if !lower.contains("://") && !lower.starts_with("mailto:") && !lower.starts_with("tel:") {
        return Err(HostApiError::invalid_request(
            "参数 'url' 必须包含协议方案（例如 https://）",
        ));
    }
    if lower.starts_with("file:")
        || lower.starts_with("content:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
    {
        return Err(HostApiError::invalid_request(
            "禁止通过 open_url 打开 file:/content:/javascript:/data: 协议",
        ));
    }

    #[cfg(target_os = "android")]
    {
        return tauri_plugin_vcp_mobile::takeover::open_url_native(app, url)
            .await
            .map_err(|e| classify_native_error("device.intent.open_url", e));
    }

    #[cfg(not(target_os = "android"))]
    {
        use tauri_plugin_opener::OpenerExt;
        app.opener()
            .open_url(url, Option::<String>::None)
            .map_err(|e| HostApiError::execution_failed(format!("打开外部链接失败: {e}")))?;
        Ok(json!({
            "opened": true,
            "url": url,
        }))
    }
}

async fn handle_launch_app(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let package_name = params
        .get("packageName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'packageName'"))?;

    #[cfg(target_os = "android")]
    {
        return tauri_plugin_vcp_mobile::takeover::launch_app_native(app, package_name)
            .await
            .map_err(|e| classify_native_error("device.intent.launch_app", e));
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, package_name);
        Err(HostApiError::unsupported_platform(
            "device.intent.launch_app",
            current_platform(),
        ))
    }
}
