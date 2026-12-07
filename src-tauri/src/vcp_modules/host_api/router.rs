//! Central dispatcher for VCPMobile Unified Semantic Host API requests.

use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tauri::AppHandle;

use super::types::{HostApiCallRequest, HostApiCallResponse, HostApiError, HostApiErrorCode};
use super::{domain_android, domain_app, domain_device};

const MAX_DISPATCH_TIMEOUT: Duration = Duration::from_secs(65);

pub async fn dispatch_request(app: &AppHandle, request: HostApiCallRequest) -> HostApiCallResponse {
    let started = Instant::now();
    let method = request.method.trim();
    if method.is_empty() {
        return HostApiCallResponse::failure(
            HostApiError::invalid_request("Host API method 不能为空"),
            started.elapsed().as_millis() as u64,
        );
    }

    let normalized_params = match request.params {
        Value::Null => Value::Object(Map::new()),
        Value::Object(map) => Value::Object(map),
        _ => {
            return HostApiCallResponse::failure(
                HostApiError::invalid_request("Host API params 必须为 JSON 对象或 null"),
                started.elapsed().as_millis() as u64,
            );
        }
    };

    let future = async {
        if method.starts_with("app.") {
            domain_app::handle(app, method, &normalized_params).await
        } else if method.starts_with("device.") {
            domain_device::handle(app, method, &normalized_params).await
        } else if method.starts_with("android.") {
            domain_android::handle(app, method, &normalized_params).await
        } else {
            Err(HostApiError::unknown_method(method))
        }
    };

    let outcome = match tokio::time::timeout(MAX_DISPATCH_TIMEOUT, future).await {
        Ok(res) => res,
        Err(_) => Err(HostApiError::new(
            HostApiErrorCode::Timeout,
            format!(
                "Host API '{method}' 执行超过 {} 秒超时上限",
                MAX_DISPATCH_TIMEOUT.as_secs()
            ),
        )),
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(data) => HostApiCallResponse::success(data, duration_ms),
        Err(err) => HostApiCallResponse::failure(err, duration_ms),
    }
}
