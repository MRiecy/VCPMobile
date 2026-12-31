//! Tauri IPC command entrypoints for VChat Mobile Hub.
//!
//! Hard invariants:
//! - Zero `.unwrap()` / `.expect()` in any command handler (Rust R2);
//! - Registered centrally in `src-tauri/src/commands.rs`;
//! - Dead command `hub_get_status` removed (status flows via `get_system_snapshot`
//!   + `vcp-hub-status-changed` with monotonic `statusRevision`);
//! - `hub_get_cache_summary` derives fullness through canonical `TopicCacheState::is_fully_loaded`.

use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::outbox::OutboxEngine;
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::state::{TopicCacheState, TopicDbColumns};
use crate::vcp_modules::hub::transport::HubClient;
use crate::vcp_modules::hub::types::{
    HubAttachmentDownloadResult, HubBulkProgress, HubCacheSummary, HubConnectionTestResult,
    HubOutboxStatusDto,
};
use sqlx::Row;
use std::time::Instant;
use tauri::{AppHandle, State};

#[tauri::command]
pub async fn hub_test_connection(
    url: String,
    token: String,
) -> Result<HubConnectionTestResult, String> {
    let started = Instant::now();
    let client = match HubClient::new(&url, &token) {
        Ok(c) => c,
        Err(error) => {
            return Ok(HubConnectionTestResult {
                ok: false,
                health_ok: false,
                info_ok: false,
                protocol_version: None,
                cds_ready: None,
                hub_epoch: None,
                latest_seq: None,
                capabilities: Vec::new(),
                latency_ms: started.elapsed().as_millis() as u64,
                message: error.to_string(),
            });
        }
    };

    let health = match client.health().await {
        Ok(h) if h.ok => h,
        Ok(_) => {
            return Ok(HubConnectionTestResult {
                ok: false,
                health_ok: false,
                info_ok: false,
                protocol_version: None,
                cds_ready: None,
                hub_epoch: None,
                latest_seq: None,
                capabilities: Vec::new(),
                latency_ms: started.elapsed().as_millis() as u64,
                message: "中枢探活返回非就绪状态".to_string(),
            });
        }
        Err(error) => {
            return Ok(HubConnectionTestResult {
                ok: false,
                health_ok: false,
                info_ok: false,
                protocol_version: None,
                cds_ready: None,
                hub_epoch: None,
                latest_seq: None,
                capabilities: Vec::new(),
                latency_ms: started.elapsed().as_millis() as u64,
                message: error.to_string(),
            });
        }
    };

    match client.info().await {
        Ok(info) => {
            let msg = if info.cds_ready {
                format!(
                    "连接成功（协议 v{}，水位 seq={}）",
                    info.protocol_version, info.latest_seq
                )
            } else {
                "中枢网关可达且鉴权通过，但桌面数据服务 (CDS) 暂未就绪".to_string()
            };
            Ok(HubConnectionTestResult {
                ok: info.cds_ready,
                health_ok: true,
                info_ok: true,
                protocol_version: Some(info.protocol_version),
                cds_ready: Some(info.cds_ready),
                hub_epoch: Some(info.hub_epoch),
                latest_seq: Some(info.latest_seq),
                capabilities: info.capabilities,
                latency_ms: started.elapsed().as_millis() as u64,
                message: msg,
            })
        }
        Err(error) => Ok(HubConnectionTestResult {
            ok: false,
            health_ok: true,
            info_ok: false,
            protocol_version: Some(health.protocol_version),
            cds_ready: None,
            hub_epoch: None,
            latest_seq: None,
            capabilities: Vec::new(),
            latency_ms: started.elapsed().as_millis() as u64,
            message: error.to_string(),
        }),
    }
}

#[tauri::command]
pub async fn hub_start_bulk_cache(
    app: AppHandle,
    hub: State<'_, HubRuntime>,
) -> Result<HubBulkProgress, String> {
    hub.start_bulk_cache(app).await
}

#[tauri::command]
pub async fn hub_cancel_bulk_cache(
    app: AppHandle,
    hub: State<'_, HubRuntime>,
) -> Result<HubBulkProgress, String> {
    Ok(hub.cancel_bulk_cache(&app).await)
}

#[tauri::command]
pub async fn hub_get_bulk_progress(
    hub: State<'_, HubRuntime>,
) -> Result<HubBulkProgress, String> {
    Ok(hub.bulk_progress().await)
}

#[tauri::command]
pub async fn hub_get_cache_summary(
    db_state: State<'_, DbState>,
) -> Result<HubCacheSummary, String> {
    let rows = sqlx::query(
        "SELECT remote_msg_count, remote_epoch, remote_reset_seq, remote_change_seq,
                last_synced_seq, tail_lo, tail_seq, around_lo, around_hi
         FROM topics
         WHERE deleted_at IS NULL AND is_archived = 0",
    )
    .fetch_all(&db_state.pool)
    .await
    .map_err(|e| e.to_string())?;

    let total_active_topics = rows.len();
    let mut fully_cached_topics = 0usize;
    let mut pending_topics = 0usize;

    for row in rows {
        let remote_msg_count: Option<i64> =
            row.try_get("remote_msg_count").map_err(|e| e.to_string())?;
        let Some(remote_count) = remote_msg_count else {
            fully_cached_topics += 1;
            continue;
        };
        let remote_change_seq: i64 =
            row.try_get("remote_change_seq").map_err(|e| e.to_string())?;
        let state = TopicCacheState::from_db(TopicDbColumns {
            remote_msg_count: remote_count,
            remote_epoch: row.try_get("remote_epoch").map_err(|e| e.to_string())?,
            remote_reset_seq: row.try_get("remote_reset_seq").map_err(|e| e.to_string())?,
            last_synced_seq: row.try_get("last_synced_seq").map_err(|e| e.to_string())?,
            tail_lo: row.try_get("tail_lo").map_err(|e| e.to_string())?,
            tail_seq: row.try_get("tail_seq").map_err(|e| e.to_string())?,
            around_lo: row.try_get("around_lo").map_err(|e| e.to_string())?,
            around_hi: row.try_get("around_hi").map_err(|e| e.to_string())?,
        });

        if state.is_fully_loaded()
            && (state.remote_count() == 0 || state.full_synced_seq() >= remote_change_seq)
        {
            fully_cached_topics += 1;
        } else {
            pending_topics += 1;
        }
    }

    let cached_messages: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE deleted_at IS NULL")
            .fetch_one(&db_state.pool)
            .await
            .map_err(|e| e.to_string())?;

    Ok(HubCacheSummary {
        total_active_topics,
        fully_cached_topics,
        pending_topics,
        cached_messages,
    })
}

#[tauri::command]
pub async fn hub_sync_now(
    app: AppHandle,
    hub: State<'_, HubRuntime>,
) -> Result<HubBulkProgress, String> {
    hub.sync_now(app).await
}

#[tauri::command]
pub async fn hub_download_attachment(
    app: AppHandle,
    db_state: State<'_, DbState>,
    hub: State<'_, HubRuntime>,
    hash: String,
    original_name: String,
    mime_type: Option<String>,
) -> Result<HubAttachmentDownloadResult, String> {
    let client = hub.online_session().map(|s| s.client);
    hub.attachments()
        .download_and_upgrade(
            &app,
            db_state.inner(),
            client,
            &hash,
            &original_name,
            mime_type.as_deref(),
        )
        .await
}

#[tauri::command]
pub async fn hub_get_outbox_status(
    db_state: State<'_, DbState>,
) -> Result<HubOutboxStatusDto, String> {
    OutboxEngine::get_status(&db_state.pool).await
}

#[tauri::command]
pub async fn hub_clear_rejected_outbox(
    app: AppHandle,
    db_state: State<'_, DbState>,
    hub: State<'_, HubRuntime>,
    op_id: Option<String>,
) -> Result<HubOutboxStatusDto, String> {
    hub.outbox()
        .clear_rejected(&app, &db_state, hub.inner(), op_id.as_deref())
        .await
}

#[tauri::command]
pub async fn hub_retry_rejected_outbox(
    app: AppHandle,
    db_state: State<'_, DbState>,
    hub: State<'_, HubRuntime>,
    op_id: Option<String>,
) -> Result<HubOutboxStatusDto, String> {
    hub.outbox()
        .retry_rejected(&app, &db_state, hub.inner(), op_id.as_deref())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::hub::types::{HubHealthResponse, HubInfoResponse};
    use axum::http::{HeaderMap, StatusCode};
    use axum::{routing::get, Json, Router};

    #[tokio::test]
    async fn hub_test_connection_probes_health_then_bearer_info_with_subpath() {
        let app = Router::new()
            .route(
                "/sub/hub/health",
                get(|| async {
                    Json(HubHealthResponse {
                        ok: true,
                        protocol_version: 1,
                    })
                }),
            )
            .route(
                "/sub/hub/info",
                get(|headers: HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "Bearer secret-tok" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(serde_json::json!({
                                "error": {
                                    "code": "unauthorized",
                                    "message": "bad token",
                                    "retryable": false
                                }
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::to_value(HubInfoResponse {
                            hub_epoch: "ep-test".into(),
                            protocol_version: 1,
                            latest_seq: 42,
                            cds_ready: true,
                            capabilities: vec!["hub.readonly.v1".into()],
                        })
                        .unwrap()),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}/sub");
        let bad = hub_test_connection(base.clone(), "wrong-tok".into())
            .await
            .unwrap();
        assert!(!bad.ok);
        assert!(bad.health_ok);
        assert!(!bad.info_ok);
        assert!(bad.message.contains("401"));

        let good = hub_test_connection(base, "secret-tok".into())
            .await
            .unwrap();
        assert!(good.ok);
        assert!(good.health_ok);
        assert!(good.info_ok);
        assert_eq!(good.hub_epoch.as_deref(), Some("ep-test"));
        assert_eq!(good.latest_seq, Some(42));
        assert_eq!(good.cds_ready, Some(true));

        server.abort();
    }
}
