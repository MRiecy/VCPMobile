// TopicService: 处理会话话题生命周期的模块
// 职责: 完全面向 SQLite 数据库的话题管理，不依赖本地文件系统

use super::chat_focus::DeleteScope;
use super::chat_navigation::observe_target_deletion;
use super::voice_service::VoiceCallState;
use crate::vcp_modules::agent_types::AgentConfig;
use crate::vcp_modules::chat_manager::{Attachment, ChatMessage, LiveReferenceMeta};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_types::GroupChatMode;
use crate::vcp_modules::hub::outbox::{
    enqueue_attachment_upload_in_tx, enqueue_topic_archive_in_tx, enqueue_topic_branch_in_tx,
    enqueue_topic_create_in_tx, enqueue_topic_delete_in_tx, enqueue_topic_patch_in_tx,
    enqueue_topic_unarchive_in_tx, enqueue_turn_append_in_tx, is_hub_tracking_enabled_for_app,
    notify_outbox_for_app, pending_unarchived_or_deleted_topic_ids, OutboxFlushError,
};
use crate::vcp_modules::hub::stream_bridge::{
    await_hub_turn, build_submit_receipt, submit_chat_with_attachment_heal, HubTurnOutcome,
};
use crate::vcp_modules::hub::surface::{
    build_agent_surface_spec, build_group_surface_spec, surface_to_submit_options,
};
use crate::vcp_modules::hub::types::{
    is_fully_loaded, parse_loaded_ranges, HubChatSubmitRequest, HubMessageDto, HubTopicRef,
};
use crate::vcp_modules::hub::HubConnectionManager;
use crate::vcp_modules::infra::vcp_http_endpoint::ChatRequestPurpose;
use crate::vcp_modules::infra::vcp_ws_activity::ChatActivityGuard;
use crate::vcp_modules::message_repository::compile_render_async;
use crate::vcp_modules::pre_renderer::precompute_shell;
use crate::vcp_modules::settings_manager::SettingsState;
use crate::vcp_modules::topic_types::{refresh_topic_activity, MessageKey, Topic, TopicKey};
use serde_json::{json, Map, Value};
use sqlx::{sqlite::SqliteRow, Row};
use std::collections::{HashMap, HashSet};
use tauri::{ipc::Channel, AppHandle, Manager, State};
use tokio_util::sync::CancellationToken;

pub(super) const TOPIC_LIST_QUERY: &str = "WITH topic_list AS (
         SELECT t.topic_id, t.title, t.created_at, t.locked, t.unread, t.unread_count, t.msg_count,
            MAX(
                COALESCE(NULLIF(t.updated_at, 0), t.created_at),
                t.last_message_updated_at,
                COALESCE(MAX(m.updated_at), 0)
            ) AS list_updated_at
         FROM topics t
         LEFT JOIN messages m
           ON m.owner_type = t.owner_type AND m.owner_id = t.owner_id
          AND m.topic_id = t.topic_id AND m.deleted_at IS NULL
         WHERE t.owner_id = ? AND t.owner_type = ? AND t.deleted_at IS NULL AND t.is_archived = 0
         GROUP BY t.owner_type, t.owner_id, t.topic_id
     )
     SELECT * FROM topic_list
     ORDER BY CASE ? WHEN 1 THEN list_updated_at ELSE created_at END DESC,
              created_at DESC, topic_id DESC";

#[derive(Debug, serde::Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TopicSortMode {
    #[default]
    Created,
    Updated,
}

impl TopicSortMode {
    pub(super) fn query_code(self) -> i32 {
        match self {
            Self::Created => 0,
            Self::Updated => 1,
        }
    }
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TopicListItemDto {
    #[serde(flatten)]
    pub topic: Topic,
    pub updated_at: i64,
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TopicUnreadMutationDto {
    pub unread_count: i32,
    pub updated_at: Option<i64>,
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TopicArchiveResultDto {
    pub archived_at: i64,
    pub replacement: Option<Topic>,
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedTopicListItemDto {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    pub owner_type: String,
    pub created_at: i64,
    pub archived_at: i64,
    pub updated_at: i64,
    pub msg_count: i32,
    pub remote_msg_count: Option<i64>,
    pub locked: bool,
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedTopicsResponseDto {
    pub items: Vec<ArchivedTopicListItemDto>,
    pub total: usize,
    pub source: String,
}

#[derive(Debug, serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedTopicMessagesDto {
    pub remote_msg_count: i64,
    pub range_start: Option<i64>,
    pub range_end: Option<i64>,
    pub has_more_older: bool,
    pub messages: Vec<ChatMessage>,
    pub source: String,
}

fn topic_list_item_from_row(row: &SqliteRow, owner_id: &str, owner_type: &str) -> TopicListItemDto {
    TopicListItemDto {
        topic: Topic {
            id: row.get("topic_id"),
            name: row.get("title"),
            created_at: row.get("created_at"),
            locked: row.get::<i32, _>("locked") != 0,
            unread: row.get::<i32, _>("unread") != 0,
            unread_count: row.get("unread_count"),
            msg_count: row.get("msg_count"),
            owner_id: owner_id.to_string(),
            owner_type: owner_type.to_string(),
        },
        updated_at: row.get("list_updated_at"),
    }
}

/// 批量获取所有 owner 的未读计数，替代前端的 N+1 查询
#[tauri::command]
pub async fn get_unread_counts(
    db_state: State<'_, DbState>,
) -> Result<HashMap<String, i32>, String> {
    let start_time = std::time::Instant::now();
    let pool = &db_state.pool;
    let rows = sqlx::query(
        "SELECT owner_type, owner_id,
                CAST(COALESCE(SUM(unread_count), 0) AS INTEGER) as total_count,
                MAX(CASE WHEN unread = 1 THEN 1 ELSE 0 END) as has_unread
         FROM topics 
         WHERE deleted_at IS NULL AND is_archived = 0
         GROUP BY owner_type, owner_id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    let mut result = HashMap::new();
    for row in rows {
        let owner_type: String = row.get("owner_type");
        let owner_id: String = row.get("owner_id");
        let total_count: i64 = row.get("total_count");
        let has_unread: i32 = row.get("has_unread");

        let value = if total_count > 0 {
            total_count as i32
        } else if has_unread != 0 {
            -1
        } else {
            0
        };

        if value != 0 {
            result.insert(format!("{owner_type}:{owner_id}"), value);
        }
    }

    log::info!(
        "[Profile] get_unread_counts finished. Total: {}ms",
        start_time.elapsed().as_millis()
    );

    Ok(result)
}

#[tauri::command]
pub async fn get_topics(
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    sort_mode: Option<TopicSortMode>,
) -> Result<Vec<TopicListItemDto>, String> {
    let pool = &db_state.pool;
    sqlx::query(TOPIC_LIST_QUERY)
        .bind(&owner_id)
        .bind(&owner_type)
        .bind(sort_mode.unwrap_or_default().query_code())
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())
        .map(|rows| {
            rows.iter()
                .map(|row| topic_list_item_from_row(row, &owner_id, &owner_type))
                .collect()
        })
}

#[tauri::command]
pub async fn get_topics_streamed(
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    sort_mode: Option<TopicSortMode>,
    on_chunk: Channel<Vec<TopicListItemDto>>,
) -> Result<(), String> {
    let pool = &db_state.pool;
    let mut rows = sqlx::query(TOPIC_LIST_QUERY)
        .bind(&owner_id)
        .bind(&owner_type)
        .bind(sort_mode.unwrap_or_default().query_code())
        .fetch(pool);

    use futures_util::StreamExt;
    let mut chunk = Vec::new();
    let chunk_size = 15;

    while let Some(row_result) = rows.next().await {
        let row = row_result.map_err(|e| e.to_string())?;
        chunk.push(topic_list_item_from_row(&row, &owner_id, &owner_type));

        if chunk.len() >= chunk_size {
            on_chunk.send(chunk.clone()).map_err(|e| e.to_string())?;
            chunk.clear();
        }
    }

    if !chunk.is_empty() {
        on_chunk.send(chunk).map_err(|e| e.to_string())?;
    }

    Ok(())
}

#[tauri::command]
pub async fn create_topic(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    name: String,
) -> Result<Topic, String> {
    let now = crate::vcp_modules::infra::utils::now_millis();

    let id = if owner_type == "group" {
        format!("group_topic_{}", now)
    } else {
        format!("topic_{}", now)
    };

    let topic = Topic {
        id: id.clone(),
        name: name.clone(),
        created_at: now,
        locked: true,
        unread: false,
        unread_count: 0,
        msg_count: 0,
        owner_id: owner_id.clone(),
        owner_type: owner_type.clone(),
    };

    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let mut tx = db_state.write_transaction("identity.topic.create").await?;
    sqlx::query(
        "INSERT INTO topics (topic_id, owner_id, owner_type, title, created_at, updated_at, msg_count, locked, unread, unread_count)
         VALUES (?, ?, ?, ?, ?, ?, 0, 1, 0, 0)",
    )
    .bind(&id)
    .bind(&owner_id)
    .bind(&owner_type)
    .bind(&name)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("[CreateTopic] DB initialization failed: {}", e))?;

    let key = TopicKey::new(&owner_type, &owner_id, &id);
    refresh_topic_activity(&mut tx, &key).await?;
    if hub_tracking {
        enqueue_topic_create_in_tx(&mut tx, &key, &name).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    if hub_tracking {
        notify_outbox_for_app(&app_handle);
    }

    Ok(topic)
}

fn is_branch_suffix_body(body: &str) -> bool {
    let Some((count_part, time_part)) = body.split_once("分支 ") else {
        return false;
    };
    if count_part.is_empty() || !count_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let bytes = time_part.as_bytes();
    bytes.len() == 11
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b'-'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
        && bytes[5] == b' '
        && bytes[6].is_ascii_digit()
        && bytes[7].is_ascii_digit()
        && bytes[8] == b':'
        && bytes[9].is_ascii_digit()
        && bytes[10].is_ascii_digit()
}

fn branch_base_title(title: &str) -> &str {
    let Some(without_close) = title.strip_suffix('）') else {
        return title;
    };
    let Some(open_idx) = without_close.rfind('（') else {
        return title;
    };
    let body = &without_close[open_idx + '（'.len_utf8()..];
    if !is_branch_suffix_body(body) {
        return title;
    }
    let base = without_close[..open_idx].trim_end();
    if base.is_empty() {
        title
    } else {
        base
    }
}

fn branch_topic_title(base: &str, n: usize, time_label: &str) -> String {
    format!("{base}（{n}分支 {time_label}）")
}

#[tauri::command]
pub async fn create_topic_branch(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    msg_id: String,
    allow_partial: Option<bool>,
) -> Result<Topic, String> {
    let source_key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let hub_online = if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
        if hub
            .stream_bridge()
            .has_active_streams_in_topic(&source_key)
            .await
        {
            return Err("分支范围内仍有消息正在生成，请稍后再试".to_string());
        }
        hub.is_online().await
    } else {
        false
    };

    let topic = create_topic_branch_in_db(
        &db_state,
        owner_id,
        owner_type,
        topic_id,
        msg_id,
        hub_tracking,
        hub_online,
        allow_partial.unwrap_or(false),
    )
    .await?;

    if hub_tracking {
        notify_outbox_for_app(&app_handle);
    }
    Ok(topic)
}

#[allow(clippy::too_many_arguments)]
async fn create_topic_branch_in_db(
    db_state: &DbState,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    msg_id: String,
    hub_tracking: bool,
    hub_online: bool,
    allow_partial: bool,
) -> Result<Topic, String> {
    let source_key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    if !source_key.is_valid() || msg_id.is_empty() {
        return Err("创建分支需要有效的会话、话题与消息标识".to_string());
    }

    let mut tx = db_state.write_transaction("identity.topic.branch").await?;

    let (source_title, source_remote_msg_count, source_loaded_ranges_json): (
        String,
        Option<i64>,
        String,
    ) = sqlx::query_as(
        "SELECT title, remote_msg_count, loaded_ranges_json FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "源话题不存在或已删除".to_string())?;

    let (target_timestamp, target_remote_ordinal): (i64, Option<i64>) = sqlx::query_as(
        "SELECT timestamp, remote_ordinal FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
           AND deleted_at IS NULL",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .bind(&msg_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "选定消息不存在或已删除".to_string())?;

    let is_remote_hub_source = source_remote_msg_count.is_some() && target_remote_ordinal.is_some();

    // Step 4 Q3-A: offline partial-cache guard. When online, desktop branches authoritatively
    // from full history; when offline and missing prefix `[0, target_ordinal]`, require explicit
    // confirmation (`allow_partial: true`) before branching over cached subset only.
    if !hub_online && source_remote_msg_count.unwrap_or(0) > 0 {
        let ranges = parse_loaded_ranges(&source_loaded_ranges_json);
        let prefix_covered = match target_remote_ordinal {
            Some(ord) if ord >= 0 => ranges
                .first()
                .is_some_and(|first| first.lo() == 0 && first.hi() >= ord),
            _ => is_fully_loaded(&ranges, source_remote_msg_count.unwrap_or(0)),
        };
        if !prefix_covered && !allow_partial {
            return Err(
                "PARTIAL_CACHE:离线状态下该话题仅缓存了部分历史消息，继续分支将仅包含已缓存的消息；是否仍要基于已缓存部分创建分支？"
                    .to_string(),
            );
        }
    }

    let branch_msg_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
           AND (timestamp < ? OR (timestamp = ? AND msg_id <= ?))",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .bind(target_timestamp)
    .bind(target_timestamp)
    .bind(&msg_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if branch_msg_count <= 0 {
        return Err("没有可用于创建分支的消息".to_string());
    }
    let authoritative_count = if hub_online && is_remote_hub_source {
        target_remote_ordinal
            .and_then(|ord| usize::try_from(ord.saturating_add(1)).ok())
            .filter(|&count| count > 0)
            .unwrap_or(branch_msg_count as usize)
    } else {
        usize::try_from(branch_msg_count).map_err(|_| "分支消息数量超出范围".to_string())?
    };

    let has_active_generation: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM active_generations ag
            JOIN messages m
              ON m.owner_type = ag.owner_type
             AND m.owner_id = ag.owner_id
             AND m.topic_id = ag.topic_id
             AND m.msg_id = ag.msg_id
            WHERE ag.owner_type = ? AND ag.owner_id = ? AND ag.topic_id = ?
              AND m.deleted_at IS NULL
              AND (m.timestamp < ? OR (m.timestamp = ? AND m.msg_id <= ?))
        )",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .bind(target_timestamp)
    .bind(target_timestamp)
    .bind(&msg_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if has_active_generation {
        return Err("分支范围内仍有消息正在生成，请稍后再试".to_string());
    }

    let now = crate::vcp_modules::infra::utils::now_millis();
    let new_topic_id = if owner_type == "group" {
        format!("group_topic_{now}")
    } else {
        format!("topic_{now}")
    };
    let time_label = chrono::Local::now().format("%m-%d %H:%M").to_string();
    let new_title = branch_topic_title(
        branch_base_title(&source_title),
        authoritative_count,
        &time_label,
    );

    sqlx::query(
        "INSERT INTO topics (topic_id, owner_id, owner_type, title, created_at, updated_at, msg_count, locked, unread, unread_count)
         VALUES (?, ?, ?, ?, ?, ?, 0, 1, 0, 0)",
    )
    .bind(&new_topic_id)
    .bind(&owner_id)
    .bind(&owner_type)
    .bind(&new_title)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("[CreateTopicBranch] DB initialization failed: {e}"))?;

    let copied_messages = sqlx::query(
        "INSERT INTO messages (
            owner_type, owner_id, topic_id, msg_id, role, name, agent_id, content, timestamp,
            is_group_message, group_id, finish_reason, content_hash, created_at, updated_at,
            deleted_at, sync_origin, remote_ordinal
         )
         SELECT
            owner_type, owner_id, ?, msg_id, role, name, agent_id, content, timestamp,
            is_group_message, group_id, finish_reason, content_hash, created_at, updated_at,
            NULL, 'local', NULL
         FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
           AND (timestamp < ? OR (timestamp = ? AND msg_id <= ?))",
    )
    .bind(&new_topic_id)
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .bind(target_timestamp)
    .bind(target_timestamp)
    .bind(&msg_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if copied_messages.rows_affected() != branch_msg_count as u64 {
        return Err("复制分支消息时数量不一致".to_string());
    }

    sqlx::query(
        "INSERT INTO render_cache (
            owner_type, owner_id, topic_id, msg_id, render_content, updated_at, content_hash, renderer_schema_version
         )
         SELECT
            rc.owner_type, rc.owner_id, ?, rc.msg_id, rc.render_content, rc.updated_at, rc.content_hash, rc.renderer_schema_version
         FROM render_cache rc
         JOIN messages m
           ON m.owner_type = rc.owner_type
          AND m.owner_id = rc.owner_id
          AND m.topic_id = ?
          AND m.msg_id = rc.msg_id
          AND m.deleted_at IS NULL
         WHERE rc.owner_type = ? AND rc.owner_id = ? AND rc.topic_id = ?",
    )
    .bind(&new_topic_id)
    .bind(&new_topic_id)
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "INSERT INTO message_attachments (
            owner_type, owner_id, topic_id, msg_id, hash, attachment_order, display_name, src, status, created_at, hidden_in_context
         )
         SELECT
            ma.owner_type, ma.owner_id, ?, ma.msg_id, ma.hash, ma.attachment_order, ma.display_name, ma.src, ma.status, ma.created_at, ma.hidden_in_context
         FROM message_attachments ma
         JOIN messages m
           ON m.owner_type = ma.owner_type
          AND m.owner_id = ma.owner_id
          AND m.topic_id = ?
          AND m.msg_id = ma.msg_id
          AND m.deleted_at IS NULL
         WHERE ma.owner_type = ? AND ma.owner_id = ? AND ma.topic_id = ?",
    )
    .bind(&new_topic_id)
    .bind(&new_topic_id)
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "INSERT INTO message_live_references (
            owner_type, owner_id, topic_id, msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
         )
         SELECT
            lr.owner_type, lr.owner_id, ?, lr.msg_id, lr.ref_order, lr.display_name, lr.source_path, lr.live_source, lr.hidden_in_context
         FROM message_live_references lr
         JOIN messages m
           ON m.owner_type = lr.owner_type
          AND m.owner_id = lr.owner_id
          AND m.topic_id = ?
          AND m.msg_id = lr.msg_id
          AND m.deleted_at IS NULL
         WHERE lr.owner_type = ? AND lr.owner_id = ? AND lr.topic_id = ?",
    )
    .bind(&new_topic_id)
    .bind(&new_topic_id)
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
         SELECT rowid, msg_id, topic_id, content, owner_type, owner_id
         FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&new_topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let new_key = TopicKey::new(&owner_type, &owner_id, &new_topic_id);
    let activity = refresh_topic_activity(&mut tx, &new_key).await?;
    if hub_tracking {
        if is_remote_hub_source {
            enqueue_topic_branch_in_tx(&mut tx, &new_key, &topic_id, &msg_id, &new_title).await?;
        } else {
            // Step 5 offline gap (c): branching an offline topic or at an offline message
            // replays as `topic.create` + local CAS `attachment.upload` + `turn.append`.
            enqueue_topic_create_in_tx(&mut tx, &new_key, &new_title).await?;
            let copied_attachments: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "SELECT DISTINCT ma.hash, ma.display_name, a.mime_type
                 FROM message_attachments ma
                 JOIN attachments a ON a.hash = ma.hash
                 WHERE ma.owner_type = ? AND ma.owner_id = ? AND ma.topic_id = ?
                   AND ma.status = 'ready'",
            )
            .bind(&new_key.owner_type)
            .bind(&new_key.owner_id)
            .bind(&new_key.topic_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            for (hash, display_name, mime_type) in copied_attachments {
                enqueue_attachment_upload_in_tx(
                    &mut tx,
                    &new_key,
                    &hash,
                    &display_name,
                    mime_type.as_deref(),
                )
                .await?;
            }
            let copied_msg_ids: Vec<String> = sqlx::query_scalar(
                "SELECT msg_id FROM messages
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
                 ORDER BY timestamp ASC, msg_id ASC",
            )
            .bind(&new_key.owner_type)
            .bind(&new_key.owner_id)
            .bind(&new_key.topic_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            if !copied_msg_ids.is_empty() {
                enqueue_turn_append_in_tx(&mut tx, &new_key, &copied_msg_ids, None).await?;
            }
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;

    let reported_count = if hub_online && is_remote_hub_source {
        i32::try_from(authoritative_count).unwrap_or(activity.msg_count)
    } else {
        activity.msg_count
    };

    Ok(Topic {
        id: new_topic_id,
        name: new_title,
        created_at: now,
        locked: true,
        unread: false,
        unread_count: 0,
        msg_count: reported_count,
        owner_id,
        owner_type,
    })
}

#[tauri::command]
pub async fn delete_topic(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
) -> Result<Option<Topic>, String> {
    let now = chrono::Utc::now().timestamp_millis();
    let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    let scope = DeleteScope::Topic(key.clone());
    let calls = app_handle.state::<VoiceCallState>();
    let reservation = calls.reserve_local_delete(scope.clone())?;
    let replacement = Topic {
        id: if owner_type == "group" {
            format!("group_topic_{now}")
        } else {
            format!("topic_{now}")
        },
        name: if owner_type == "group" {
            "主要群聊".to_string()
        } else {
            "主要对话".to_string()
        },
        created_at: now,
        locked: true,
        unread: false,
        unread_count: 0,
        msg_count: 0,
        owner_id: owner_id.clone(),
        owner_type: owner_type.clone(),
    };
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let deletion = delete_topic_data_inner(&db_state, &key, now, Some(replacement), hub_tracking)
        .await?
        .ok_or_else(|| format!("Topic {topic_id} does not exist"))?;
    observe_target_deletion(&app_handle, &scope).await;
    drop(reservation);
    if !deletion.deleted {
        return Ok(None);
    }

    // 仲裁阶段可能尚未创建活动消息，不能只靠下方 active_messages 取消。
    if let Some(turns) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
    {
        turns.cancel(&key);
    }
    if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
        let bridge = hub.stream_bridge();
        let _ = bridge
            .cancel_preparing_turns_in_topic(&app_handle, hub.inner(), &key, None)
            .await;
        if key.owner_type == "group" {
            let _ = bridge
                .interrupt_hub_group_turn(&app_handle, hub.inner(), &key)
                .await;
        }
    }
    for message_key in deletion.active_messages {
        crate::vcp_modules::vcp_client::discard_deleted_generation(&app_handle, &message_key).await;
    }

    if hub_tracking {
        notify_outbox_for_app(&app_handle);
    }

    Ok(deletion.replacement)
}

pub(crate) struct TopicDeletionResult {
    pub active_messages: Vec<MessageKey>,
    pub deleted: bool,
    pub replacement: Option<Topic>,
}

async fn delete_topic_data_inner(
    db_state: &DbState,
    key: &TopicKey,
    deleted_at: i64,
    replacement_if_last: Option<Topic>,
    hub_tracking: bool,
) -> Result<Option<TopicDeletionResult>, String> {
    if key.owner_type.is_empty()
        || key.owner_id.is_empty()
        || key.topic_id.is_empty()
        || deleted_at < 0
    {
        return Err("Topic delete requires an exact identity and non-negative deletedAt".into());
    }

    let mut tx = db_state.write_transaction("identity.topic.delete").await?;
    let Some(stored_topic) = sqlx::query(
        "SELECT deleted_at FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    else {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(None);
    };
    let stored_deleted_at: Option<i64> = stored_topic
        .try_get("deleted_at")
        .map_err(|error| format!("Topic {} tombstone decode failed: {error}", key.topic_id))?;
    if stored_deleted_at.is_some() {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(Some(TopicDeletionResult {
            active_messages: Vec::new(),
            deleted: false,
            replacement: None,
        }));
    }

    let replacement = if let Some(candidate) = replacement_if_last {
        let live_siblings: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM topics
             WHERE owner_type = ? AND owner_id = ? AND topic_id <> ?
               AND deleted_at IS NULL AND is_archived = 0",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        (live_siblings == 0).then_some(candidate)
    } else {
        None
    };

    let active_ids: Vec<String> = sqlx::query_scalar(
        "SELECT msg_id FROM active_generations
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let deleted = sqlx::query(
        "UPDATE topics SET deleted_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(deleted_at)
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if deleted.rows_affected() != 1 {
        return Err(format!("Topic {} disappeared during delete", key.topic_id));
    }

    // 级联将该话题下的所有消息标记为逻辑删除
    sqlx::query(
        "UPDATE messages SET deleted_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(deleted_at)
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "DELETE FROM message_attachments
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "DELETE FROM render_cache
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    // 级联清除活跃生成注册表，杜绝已删除消息复活
    sqlx::query(
        "DELETE FROM active_generations
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if let Some(topic) = &replacement {
        sqlx::query(
            "INSERT INTO topics (
                topic_id, owner_id, owner_type, title, created_at, updated_at,
                msg_count, locked, unread, unread_count
             ) VALUES (?, ?, ?, ?, ?, ?, 0, 1, 0, 0)",
        )
        .bind(&topic.id)
        .bind(&topic.owner_id)
        .bind(&topic.owner_type)
        .bind(&topic.name)
        .bind(topic.created_at)
        .bind(topic.created_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let replacement_key = TopicKey::new(&topic.owner_type, &topic.owner_id, &topic.id);
        refresh_topic_activity(&mut tx, &replacement_key).await?;
        if hub_tracking {
            enqueue_topic_create_in_tx(&mut tx, &replacement_key, &topic.name).await?;
        }
    }

    if hub_tracking {
        enqueue_topic_delete_in_tx(&mut tx, key).await?;
    }

    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Some(TopicDeletionResult {
        active_messages: active_ids
            .into_iter()
            .map(|msg_id| MessageKey::new(key.clone(), msg_id))
            .collect(),
        deleted: true,
        replacement,
    }))
}

#[tauri::command]
pub async fn update_topic_title(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    title: String,
    expected_title: Option<String>,
) -> Result<Option<i64>, String> {
    let now = crate::vcp_modules::infra::utils::now_millis();
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);

    let mut tx = db_state.write_transaction("identity.topic.title").await?;
    let changed = sqlx::query(
        "UPDATE topics SET title = ?, updated_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND deleted_at IS NULL AND title IS NOT ?
           AND (? IS NULL OR title = ?)",
    )
    .bind(&title)
    .bind(now)
    .bind(&owner_type)
    .bind(&owner_id)
    .bind(&topic_id)
    .bind(&title)
    .bind(&expected_title)
    .bind(&expected_title)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if changed.rows_affected() == 1 {
        let key = TopicKey::new(owner_type, owner_id, topic_id);
        refresh_topic_activity(&mut tx, &key).await?;
        if hub_tracking {
            let mut patch = Map::new();
            patch.insert("title".to_string(), json!(title));
            enqueue_topic_patch_in_tx(&mut tx, &key, patch).await?;
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    if changed.rows_affected() == 1 && hub_tracking {
        notify_outbox_for_app(&app_handle);
    }

    Ok((changed.rows_affected() == 1).then_some(now))
}

#[tauri::command]
pub async fn summarize_topic(
    app_handle: AppHandle,
    settings_state: State<'_, SettingsState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    agent_name: String,
) -> Result<String, String> {
    crate::vcp_modules::topic_summary_service::summarize_topic(
        app_handle,
        settings_state,
        owner_id,
        owner_type,
        topic_id,
        agent_name,
    )
    .await
}

#[tauri::command]
pub async fn toggle_topic_lock(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    locked: bool,
) -> Result<Option<i64>, String> {
    if !matches!(owner_type.as_str(), "agent" | "group") {
        return Err(format!("Unsupported owner_type for topic lock: {owner_type}"));
    }
    let now = crate::vcp_modules::infra::utils::now_millis();
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);

    let mut tx = db_state.write_transaction("identity.topic.lock").await?;
    let changed = sqlx::query(
        "UPDATE topics SET locked = ?, updated_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND deleted_at IS NULL AND locked IS NOT ?",
    )
    .bind(locked)
    .bind(now)
    .bind(&owner_type)
    .bind(&owner_id)
    .bind(&topic_id)
    .bind(locked)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if changed.rows_affected() == 1 {
        let key = TopicKey::new(owner_type, owner_id, topic_id);
        refresh_topic_activity(&mut tx, &key).await?;
        if hub_tracking {
            // Step 4 Q5-A: `locked` maps to desktop `marker.deleteProtected`.
            let mut patch = Map::new();
            patch.insert("deleteProtected".to_string(), json!(locked));
            enqueue_topic_patch_in_tx(&mut tx, &key, patch).await?;
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    if changed.rows_affected() == 1 && hub_tracking {
        notify_outbox_for_app(&app_handle);
    }

    Ok((changed.rows_affected() == 1).then_some(now))
}

#[tauri::command]
pub async fn set_topic_unread(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    unread: bool,
) -> Result<Option<i64>, String> {
    let key = TopicKey::new(owner_type, owner_id, topic_id);
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let updated = set_topic_unread_in_db(&db_state, &key, unread, hub_tracking).await?;
    if updated.is_some() && hub_tracking {
        notify_outbox_for_app(&app_handle);
    }
    Ok(updated)
}

fn validate_unread_topic_key(key: &TopicKey) -> Result<(), String> {
    if !matches!(key.owner_type.as_str(), "agent" | "group") || !key.is_valid() {
        return Err("Unread state requires an exact Agent or Group Topic identity".to_string());
    }
    Ok(())
}

async fn set_topic_unread_in_db(
    db_state: &DbState,
    key: &TopicKey,
    unread: bool,
    hub_tracking: bool,
) -> Result<Option<i64>, String> {
    validate_unread_topic_key(key)?;
    let unread_int = if unread { 1 } else { 0 };
    let mut tx = db_state.write_transaction("identity.topic.unread").await?;

    if !unread {
        sqlx::query(
            "UPDATE topics SET unread_count = 0
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND deleted_at IS NULL AND unread_count != 0",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }

    let now = crate::vcp_modules::infra::utils::now_millis();
    let changed = sqlx::query(
        "UPDATE topics SET unread = ?, updated_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND deleted_at IS NULL AND unread IS NOT ?",
    )
    .bind(unread_int)
    .bind(now)
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(unread_int)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if changed.rows_affected() == 1 {
        refresh_topic_activity(&mut tx, key).await?;
        if hub_tracking {
            let mut patch = Map::new();
            patch.insert("unread".to_string(), json!(unread));
            enqueue_topic_patch_in_tx(&mut tx, key, patch).await?;
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;

    Ok((changed.rows_affected() == 1).then_some(now))
}

#[tauri::command]
pub async fn increment_topic_unread_count(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
) -> Result<TopicUnreadMutationDto, String> {
    let key = TopicKey::new(owner_type, owner_id, topic_id);
    validate_unread_topic_key(&key)?;
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);

    let mut tx = db_state
        .write_transaction("identity.topic.unread-count")
        .await?;
    let incremented = sqlx::query(
        "UPDATE topics SET unread_count = unread_count + 1
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if incremented.rows_affected() != 1 {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Err(format!(
            "Topic {}/{}/{} is missing or deleted",
            key.owner_type, key.owner_id, key.topic_id
        ));
    }

    let now = crate::vcp_modules::infra::utils::now_millis();
    let promoted = sqlx::query(
        "UPDATE topics SET unread = 1, updated_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND deleted_at IS NULL AND unread IS NOT 1",
    )
    .bind(now)
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if promoted.rows_affected() == 1 {
        refresh_topic_activity(&mut tx, &key).await?;
        if hub_tracking {
            let mut patch = Map::new();
            patch.insert("unread".to_string(), json!(true));
            enqueue_topic_patch_in_tx(&mut tx, &key, patch).await?;
        }
    }

    let unread_count = sqlx::query_scalar::<_, i32>(
        "SELECT unread_count FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    tx.commit().await.map_err(|e| e.to_string())?;
    if promoted.rows_affected() == 1 && hub_tracking {
        notify_outbox_for_app(&app_handle);
    }
    Ok(TopicUnreadMutationDto {
        unread_count,
        updated_at: (promoted.rows_affected() == 1).then_some(now),
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn regenerate_topic_response(
    app_handle: AppHandle,
    agent_state: State<'_, crate::vcp_modules::agent_service::AgentConfigState>,
    group_state: State<'_, crate::vcp_modules::group_service::GroupManagerState>,
    db_state: State<'_, DbState>,
    active_requests: State<'_, crate::vcp_modules::vcp_client::ActiveRequests>,
    active_group_turns: State<'_, crate::vcp_modules::vcp_client::ActiveGroupTurns>,
    settings_state: State<'_, SettingsState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    target_response_msg_id: String,
    stream_channel: Channel<crate::vcp_modules::vcp_client::StreamEvent>,
) -> Result<Value, String> {
    let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    log::info!(
        "[TopicService] Regenerating response for topic: {}, target msg: {}",
        topic_id,
        target_response_msg_id
    );

    // 1. 查询目标回复消息（含发言者与远端序号，以便决定走在线 Hub 还是离线本地路径）。
    let pool = &db_state.pool;
    let target_row: (i64, String, Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT timestamp, msg_id, agent_id, remote_ordinal FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
           AND role = 'assistant' AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(&target_response_msg_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| format!("Response message {target_response_msg_id} is missing or deleted"))?;

    let (target_ts, target_msg_id, target_agent_id, target_remote_ordinal) = target_row;

    let preceding_user_row = sqlx::query(
        "SELECT msg_id, content, timestamp, role, name, agent_id, group_id, is_group_message
         FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND role = 'user' AND deleted_at IS NULL
           AND (timestamp < ? OR (timestamp = ? AND msg_id < ?))
         ORDER BY timestamp DESC, msg_id DESC
         LIMIT 1",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(target_ts)
    .bind(target_ts)
    .bind(&target_msg_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;

    // 2. 在线 VChat Hub 路径（Step 3 单聊 removeFrom / Step 4 群聊全模式单成员 remove + speakers）。
    //    严禁在在线模式下预先本地截断或强依赖本地 VCP 直连配置。
    if target_remote_ordinal.is_some() {
        if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
            let cancel = CancellationToken::new();
            if let Some(client) = hub
                .resolve_online_chat_client(&db_state, &key, &cancel)
                .await
            {
                let _activity = ChatActivityGuard::acquire(&app_handle);
                let origin_user_msg_id = preceding_user_row
                    .as_ref()
                    .map(|r| r.get::<String, _>("msg_id"));
                let bridge = hub.stream_bridge();
                let (request_id, done_rx) = bridge
                    .begin_preparing_turn(
                        &app_handle,
                        key.clone(),
                        origin_user_msg_id,
                        Some(stream_channel.clone()),
                        cancel.clone(),
                    )
                    .await;

                if let Err(err) = hub
                    .outbox()
                    .flush_scope(&app_handle, hub.inner(), &key, &cancel)
                    .await
                {
                    match err {
                        OutboxFlushError::Cancelled => {
                            bridge
                                .finish_preparing(request_id, HubTurnOutcome::Cancelled)
                                .await;
                            let msg_count: i32 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM messages
                                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                            )
                            .bind(&key.owner_type)
                            .bind(&key.owner_id)
                            .bind(&key.topic_id)
                            .fetch_one(pool)
                            .await
                            .unwrap_or(0);
                            return Ok(json!({
                                "generation": { "status": "cancelled" },
                                "msgCount": msg_count,
                            }));
                        }
                        other => {
                            bridge
                                .finish_preparing(
                                    request_id,
                                    HubTurnOutcome::Failed(other.to_string()),
                                )
                                .await;
                            return Err(format!("重新生成前同步失败: {other}"));
                        }
                    }
                }

                let now = crate::vcp_modules::infra::utils::now_millis();
                let submit_req = match owner_type.as_str() {
                    "agent" => {
                        let agent_config = match crate::vcp_modules::agent_service::read_agent_config_internal(
                            &app_handle,
                            &agent_state,
                            &owner_id,
                            Some(true),
                        )
                        .await
                        {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                                    .await;
                                return Err(err);
                            }
                        };
                        let surface = match build_agent_surface_spec(
                            &db_state,
                            &key,
                            &agent_config,
                            None,
                        )
                        .await
                        {
                            Ok(s) => s,
                            Err(err) => {
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                                    .await;
                                return Err(err);
                            }
                        };
                        let options = match surface_to_submit_options(surface) {
                            Ok(o) => Some(o),
                            Err(err) => {
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                                    .await;
                                return Err(err);
                            }
                        };
                        let receipt = build_submit_receipt(
                            &key,
                            "regen",
                            &format!("{target_response_msg_id}:{now}"),
                            &format!("regen:{target_response_msg_id}:{now}"),
                        );
                        HubChatSubmitRequest {
                            topic: HubTopicRef::from(&key),
                            message: None,
                            remove_from: Some(target_response_msg_id.clone()),
                            remove: None,
                            trigger: Some("reply".to_string()),
                            prompt: None,
                            immediate: Some(true),
                            speakers: None,
                            opening: None,
                            receipt,
                            options,
                        }
                    }
                    "group" => {
                        let speaker_id = match target_agent_id.filter(|s| !s.trim().is_empty()) {
                            Some(id) => id,
                            None => {
                                let msg = "该群聊回复缺少发言成员标识，无法重新生成".to_string();
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(msg.clone()))
                                    .await;
                                return Err(msg);
                            }
                        };
                        let group_config = match crate::vcp_modules::group_service::read_group_config(
                            app_handle.clone(),
                            group_state.clone(),
                            owner_id.clone(),
                        )
                        .await
                        {
                            Ok(cfg) => cfg,
                            Err(err) => {
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                                    .await;
                                return Err(err);
                            }
                        };
                        let mut members = Vec::new();
                        for member_id in &group_config.members {
                            if let Ok(cfg) = crate::vcp_modules::agent_service::read_agent_config_internal(
                                &app_handle,
                                &agent_state,
                                member_id,
                                Some(false),
                            )
                            .await
                            {
                                members.push(cfg);
                            }
                        }
                        let surface = match build_group_surface_spec(
                            &db_state,
                            &key,
                            &group_config,
                            &members,
                            None,
                        )
                        .await
                        {
                            Ok(s) => s,
                            Err(err) => {
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                                    .await;
                                return Err(err);
                            }
                        };
                        let options = match surface_to_submit_options(surface) {
                            Ok(o) => Some(o),
                            Err(err) => {
                                bridge
                                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                                    .await;
                                return Err(err);
                            }
                        };
                        let receipt = build_submit_receipt(
                            &key,
                            "group_regen",
                            &format!("{target_response_msg_id}:{speaker_id}:{now}"),
                            &format!("group_regen:{target_response_msg_id}:{speaker_id}:{now}"),
                        );
                        HubChatSubmitRequest {
                            topic: HubTopicRef::from(&key),
                            message: None,
                            remove_from: None,
                            remove: Some(target_response_msg_id.clone()),
                            trigger: Some("reply".to_string()),
                            prompt: None,
                            immediate: Some(true),
                            speakers: Some(vec![speaker_id]),
                            opening: None,
                            receipt,
                            options,
                        }
                    }
                    other => {
                        let msg = format!("Unsupported conversation owner type: {other}");
                        bridge
                            .finish_preparing(request_id, HubTurnOutcome::Failed(msg.clone()))
                            .await;
                        return Err(msg);
                    }
                };

                let submitted = match submit_chat_with_attachment_heal(
                    &app_handle,
                    hub.inner(),
                    &client,
                    &submit_req,
                )
                .await
                {
                    Ok(resp) => resp,
                    Err(err) => {
                        let msg = format!("在线重新生成提交失败: {err}");
                        bridge
                            .finish_preparing(request_id, HubTurnOutcome::Failed(msg.clone()))
                            .await;
                        return Err(msg);
                    }
                };
                bridge.mark_submitted(request_id, submitted.entry_id).await;

                let outcome =
                    await_hub_turn(&app_handle, hub.inner(), &key, request_id, done_rx, &cancel)
                        .await;
                let generation_result = match outcome {
                    HubTurnOutcome::Settled {
                        reply_id,
                        finish_reason,
                    } => json!({
                        "status": "completed",
                        "messageId": reply_id,
                        "finishReason": finish_reason,
                    }),
                    HubTurnOutcome::Cancelled => json!({ "status": "cancelled" }),
                    HubTurnOutcome::OrphanReconciled | HubTurnOutcome::Detached => {
                        json!({ "status": "completed" })
                    }
                    HubTurnOutcome::Failed(err) => return Err(err),
                };

                let msg_count: i32 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM messages
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string())?;

                return Ok(json!({
                    "generation": generation_result,
                    "msgCount": msg_count,
                }));
            }
        }
    }

    // 3. 离线 / 本地直连回退路径（保持既有行为）
    let row = preceding_user_row
        .ok_or_else(|| format!("No user message precedes response {target_response_msg_id}"))?;

    let target_user_msg_id: String = row.get("msg_id");
    let user_msg: String = row.get("content");
    let timestamp: i64 = row.get("timestamp");

    let chat_msg = ChatMessage {
        id: target_user_msg_id.clone(),
        role: row.get("role"),
        name: row.get("name"),
        content: user_msg,
        timestamp: timestamp as u64,
        updated_at: None,
        is_thinking: Some(false),
        agent_id: row.get("agent_id"),
        group_id: row.get("group_id"),
        topic_id: Some(topic_id.clone()),
        is_group_message: Some(row.get::<i64, _>("is_group_message") != 0),
        finish_reason: None,
        attachments: None, // 重新生成时，上下文组装会自动从数据库重新拉取附件
        remote_ordinal: None,
        sync_origin: None,
        live_references: None,
        blocks: None,
        shell: None,
        content_hash: None,
    };

    // 在写入任何墓碑前完成可确定的生成前检查。检查失败时前端重新加载
    // 历史即可恢复乐观隐藏的旧消息，无需设计墓碑撤销机制。
    let settings =
        crate::vcp_modules::settings_manager::read_config(app_handle.clone(), settings_state)
            .await?;
    let connection = crate::vcp_modules::vcp_client::freeze_chat_connection(
        &settings,
        ChatRequestPurpose::Interactive,
    )?;

    match owner_type.as_str() {
        "agent" => {
            crate::vcp_modules::agent_service::read_agent_config_internal(
                &app_handle,
                &agent_state,
                &owner_id,
                Some(false),
            )
            .await?;
        }
        "group" => {
            let group_config = crate::vcp_modules::group_service::read_group_config(
                app_handle.clone(),
                group_state.clone(),
                owner_id.clone(),
            )
            .await?;
            match group_config.effective_mode() {
                GroupChatMode::Sequential | GroupChatMode::NaturalRandom => {}
                GroupChatMode::InviteOnly => {
                    return Err("邀请发言群组不能使用自动重新生成，请直接邀请成员发言".to_string())
                }
                GroupChatMode::Jev => {
                    return Err("JEV 群聊暂不支持重新生成，请继续群聊或邀请成员发言".into())
                }
            }

            let has_live_member: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM group_members gm
                    JOIN agents a
                      ON a.owner_type = 'agent' AND a.agent_id = gm.agent_id
                     AND a.deleted_at IS NULL
                    WHERE gm.group_id = ?
                 )",
            )
            .bind(&owner_id)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
            if !has_live_member {
                return Err("群组没有可发言的有效成员".to_string());
            }
        }
        other => return Err(format!("Unsupported conversation owner type: {other}")),
    }

    // 4. 生成前检查通过后，才按稳定顺序截断旧回复（Step 5 offline gap a: 按 Hub 追踪状态入队 truncate_after / 裁剪待发 turn.append）。
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let deletion = crate::vcp_modules::message_service::truncate_history_after_message_with_outbox(
        &db_state,
        &key,
        &target_user_msg_id,
        hub_tracking,
    )
    .await?;
    if hub_tracking {
        notify_outbox_for_app(&app_handle);
    }
    if let Err(error) = crate::vcp_modules::chat::voice_service::stop_bubble_for_messages(
        &app_handle,
        &key,
        &deletion.deleted_ids,
    )
    .await
    {
        log::warn!(
            "[TopicService] Regeneration truncation committed; narration cleanup failed: {error}"
        );
    }
    for msg_id in &deletion.active_ids {
        crate::vcp_modules::vcp_client::discard_deleted_generation(
            &app_handle,
            &MessageKey::new(key.clone(), msg_id),
        )
        .await;
    }

    // 5. 发起生成。网络失败由既有 Finalizer 落成一条带错误原因的终态消息。
    let generation_result = if owner_type == "agent" {
        crate::vcp_modules::agent_chat_application_service::internal_process_agent_chat_message(
            app_handle,
            agent_state,
            db_state.clone(),
            active_requests,
            crate::vcp_modules::agent_chat_application_service::AgentChatPayload {
                agent_id: owner_id,
                topic_id: topic_id.clone(),
                user_message: chat_msg,
            },
            connection,
            stream_channel,
            false, // skip append_user_msg
        )
        .await?
    } else {
        crate::vcp_modules::group_chat_application_service::internal_process_group_chat_message(
            app_handle,
            group_state,
            agent_state,
            db_state.clone(),
            active_requests,
            active_group_turns,
            crate::vcp_modules::group_chat_application_service::GroupChatParams {
                group_id: owner_id,
                topic_id: topic_id.clone(),
                user_message: chat_msg,
                connection: Some(connection),
                stream_channel: Some(stream_channel),
            },
            false, // skip append_user_msg
        )
        .await?
    };

    if generation_result["status"].as_str() == Some("no_ai_response") {
        let reason = generation_result["reason"].as_str().unwrap_or("unknown");
        return Err(format!("重新生成未能启动回复: {reason}"));
    }

    let msg_count: i32 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(json!({
        "generation": generation_result,
        "msgCount": msg_count,
    }))
}

// ============================================================================
// Step 4: Topic Archive / Unarchive / Read-Only Archived Preview
// ============================================================================

#[tauri::command]
pub async fn archive_topic(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
) -> Result<TopicArchiveResultDto, String> {
    if !matches!(owner_type.as_str(), "agent" | "group") {
        return Err(format!("不支持归档该会话类型: {owner_type}"));
    }
    let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    if !key.is_valid() {
        return Err("归档话题需要完整的会话与话题标识".to_string());
    }

    // 1. 活跃生成守卫（本地流 / 群组回合 / Hub 实时流 / 语音通话）
    if let Some(requests) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveRequests>()
    {
        if requests.0.iter().any(|entry| entry.key().topic == key) {
            return Err("当前话题仍有消息正在生成，请先停止后再归档".to_string());
        }
    }
    if let Some(turns) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
    {
        if turns.is_active(&key) {
            return Err("当前群聊回合正在进行，请先停止后再归档".to_string());
        }
    }
    if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
        if hub.stream_bridge().has_active_streams_in_topic(&key).await {
            return Err("当前话题仍有在线流正在生成，请先停止后再归档".to_string());
        }
    }

    let scope = DeleteScope::Topic(key.clone());
    let calls = app_handle.state::<VoiceCallState>();
    let reservation = calls.reserve_local_delete(scope.clone())?;

    let now = crate::vcp_modules::infra::utils::now_millis();
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let candidate_replacement = Topic {
        id: if owner_type == "group" {
            format!("group_topic_{now}")
        } else {
            format!("topic_{now}")
        },
        name: if owner_type == "group" {
            "主要群聊".to_string()
        } else {
            "主要对话".to_string()
        },
        created_at: now,
        locked: true,
        unread: false,
        unread_count: 0,
        msg_count: 0,
        owner_id: owner_id.clone(),
        owner_type: owner_type.clone(),
    };

    let mut tx = db_state.write_transaction("identity.topic.archive").await?;
    let existing: Option<(Option<i64>, i64, Option<i64>)> = sqlx::query_as(
        "SELECT deleted_at, is_archived, archived_at FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let Some((deleted_at, is_archived, existing_archived_at)) = existing else {
        return Err(format!("话题 {topic_id} 不存在"));
    };
    if deleted_at.is_some() {
        return Err(format!("话题 {topic_id} 已删除"));
    }
    if is_archived != 0 {
        tx.commit().await.map_err(|e| e.to_string())?;
        drop(reservation);
        return Ok(TopicArchiveResultDto {
            archived_at: existing_archived_at.unwrap_or(now),
            replacement: None,
        });
    }

    let active_gen_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM active_generations
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if active_gen_count > 0 {
        return Err("当前话题仍有消息正在生成，请先停止后再归档".to_string());
    }

    sqlx::query(
        "UPDATE topics
         SET is_archived = 1, archived_at = ?, updated_at = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(now)
    .bind(now)
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let live_siblings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id <> ?
           AND deleted_at IS NULL AND is_archived = 0",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let replacement = if live_siblings == 0 {
        sqlx::query(
            "INSERT INTO topics (
                topic_id, owner_id, owner_type, title, created_at, updated_at,
                msg_count, locked, unread, unread_count, is_archived, archived_at
             ) VALUES (?, ?, ?, ?, ?, ?, 0, 1, 0, 0, 0, NULL)",
        )
        .bind(&candidate_replacement.id)
        .bind(&candidate_replacement.owner_id)
        .bind(&candidate_replacement.owner_type)
        .bind(&candidate_replacement.name)
        .bind(candidate_replacement.created_at)
        .bind(candidate_replacement.created_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let rep_key = TopicKey::new(
            &candidate_replacement.owner_type,
            &candidate_replacement.owner_id,
            &candidate_replacement.id,
        );
        refresh_topic_activity(&mut tx, &rep_key).await?;
        if hub_tracking {
            enqueue_topic_create_in_tx(&mut tx, &rep_key, &candidate_replacement.name).await?;
        }
        Some(candidate_replacement)
    } else {
        None
    };

    if hub_tracking {
        enqueue_topic_archive_in_tx(&mut tx, &key).await?;
    }

    tx.commit().await.map_err(|e| e.to_string())?;
    observe_target_deletion(&app_handle, &scope).await;
    drop(reservation);
    if hub_tracking {
        notify_outbox_for_app(&app_handle);
    }

    Ok(TopicArchiveResultDto {
        archived_at: now,
        replacement,
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn unarchive_topic(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    title: Option<String>,
    created_at: Option<i64>,
) -> Result<Topic, String> {
    if !matches!(owner_type.as_str(), "agent" | "group") {
        return Err(format!("不支持恢复该会话类型: {owner_type}"));
    }
    let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    if !key.is_valid() {
        return Err("恢复归档话题需要完整的会话与话题标识".to_string());
    }

    let now = crate::vcp_modules::infra::utils::now_millis();
    let hub_tracking = is_hub_tracking_enabled_for_app(&app_handle);
    let fallback_title = title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("已恢复话题")
        .to_string();

    let mut tx = db_state.write_transaction("identity.topic.unarchive").await?;
    let existing: Option<(String,)> = sqlx::query_as(
        "SELECT title FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if existing.is_some() {
        sqlx::query(
            "UPDATE topics
             SET is_archived = 0,
                 archived_at = NULL,
                 deleted_at = NULL,
                 title = CASE WHEN TRIM(title) = '' THEN ? ELSE title END,
                 updated_at = ?,
                 remote_msg_count = CASE
                     WHEN ? = 1 THEN COALESCE(remote_msg_count, 0)
                     ELSE remote_msg_count
                 END
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(&fallback_title)
        .bind(now)
        .bind(if hub_tracking { 1_i32 } else { 0_i32 })
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    } else {
        let created = created_at.filter(|&v| v > 0).unwrap_or(now);
        let remote_msg_count: Option<i64> = hub_tracking.then_some(0);
        sqlx::query(
            "INSERT INTO topics (
                topic_id, owner_id, owner_type, title, created_at, updated_at,
                msg_count, locked, unread, unread_count, is_archived, archived_at,
                remote_msg_count, loaded_ranges_json
             ) VALUES (?, ?, ?, ?, ?, ?, 0, 0, 0, 0, 0, NULL, ?, '[]')",
        )
        .bind(&key.topic_id)
        .bind(&key.owner_id)
        .bind(&key.owner_type)
        .bind(&fallback_title)
        .bind(created)
        .bind(now)
        .bind(remote_msg_count)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }

    refresh_topic_activity(&mut tx, &key).await?;
    if hub_tracking {
        enqueue_topic_unarchive_in_tx(&mut tx, &key).await?;
    }

    let row = sqlx::query(
        "SELECT topic_id, title, created_at, locked, unread, unread_count, msg_count
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let topic = Topic {
        id: row.get("topic_id"),
        name: row.get("title"),
        created_at: row.get("created_at"),
        locked: row.get::<i32, _>("locked") != 0,
        unread: row.get::<i32, _>("unread") != 0,
        unread_count: row.get("unread_count"),
        msg_count: row.get("msg_count"),
        owner_id,
        owner_type,
    };

    tx.commit().await.map_err(|e| e.to_string())?;
    if hub_tracking {
        notify_outbox_for_app(&app_handle);
    }

    Ok(topic)
}

#[tauri::command]
pub async fn get_archived_topics(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<ArchivedTopicsResponseDto, String> {
    if !matches!(owner_type.as_str(), "agent" | "group") || owner_id.trim().is_empty() {
        return Err("查询归档列表需要有效的会话类型与 ID".to_string());
    }

    let pool = &db_state.pool;
    let suppressed =
        pending_unarchived_or_deleted_topic_ids(pool, &owner_type, &owner_id).await?;

    let local_rows = sqlx::query(
        "SELECT topic_id, title, created_at, updated_at, archived_at, msg_count, remote_msg_count, locked
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND deleted_at IS NULL AND is_archived = 1
         ORDER BY COALESCE(archived_at, updated_at, created_at) DESC, created_at DESC",
    )
    .bind(&owner_type)
    .bind(&owner_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    let mut merged: HashMap<String, ArchivedTopicListItemDto> = HashMap::new();
    for row in local_rows {
        let id: String = row.get("topic_id");
        if suppressed.contains(&id) {
            continue;
        }
        let created_at: i64 = row.get("created_at");
        let updated_at: i64 = row.get("updated_at");
        let archived_at: i64 = row
            .try_get::<Option<i64>, _>("archived_at")
            .ok()
            .flatten()
            .unwrap_or_else(|| updated_at.max(created_at));
        let remote_msg_count: Option<i64> = row.try_get("remote_msg_count").ok().flatten();
        let local_msg_count: i32 = row.get("msg_count");
        let msg_count = remote_msg_count
            .and_then(|c| i32::try_from(c).ok())
            .unwrap_or(local_msg_count);
        merged.insert(
            id.clone(),
            ArchivedTopicListItemDto {
                id,
                name: row.get("title"),
                owner_id: owner_id.clone(),
                owner_type: owner_type.clone(),
                created_at,
                archived_at,
                updated_at,
                msg_count,
                remote_msg_count,
                locked: row.get::<i32, _>("locked") != 0,
            },
        );
    }

    let mut source = "local".to_string();
    let mut remote_total: Option<usize> = None;
    let clamped_limit = limit.unwrap_or(100).clamp(1, 200);
    let clamped_offset = offset.unwrap_or(0);

    if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
        if let Some(client) = hub.online_client().await {
            match client
                .archived_topics(
                    Some(&owner_type),
                    Some(&owner_id),
                    Some(clamped_limit),
                    Some(clamped_offset),
                )
                .await
            {
                Ok(resp) => {
                    source = "hub_merged".to_string();
                    remote_total = Some(resp.total);
                    let mut remote_archived_ids = HashSet::with_capacity(resp.items.len());
                    let is_complete_catalog = clamped_offset == 0 && resp.items.len() >= resp.total;
                    for item in resp.items {
                        if item.deleted_at.is_some() || suppressed.contains(&item.topic_id) {
                            continue;
                        }
                        remote_archived_ids.insert(item.topic_id.clone());
                        let created_at = item.created_at.unwrap_or(item.updated_at);
                        let archived_at = item
                            .metadata
                            .get("archivedAt")
                            .and_then(Value::as_i64)
                            .unwrap_or_else(|| item.updated_at.max(created_at));
                        let title = item
                            .display_name
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| {
                                item.metadata
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                            .unwrap_or_else(|| item.topic_id.clone());
                        let locked = item
                            .locked
                            .or_else(|| {
                                item.metadata
                                    .get("marker")
                                    .and_then(|m| m.get("deleteProtected"))
                                    .and_then(Value::as_bool)
                            })
                            .unwrap_or(false);
                        merged.insert(
                            item.topic_id.clone(),
                            ArchivedTopicListItemDto {
                                id: item.topic_id,
                                name: title,
                                owner_id: item.owner_id,
                                owner_type: item.owner_type,
                                created_at,
                                archived_at,
                                updated_at: item.updated_at,
                                msg_count: i32::try_from(item.msg_count).unwrap_or(i32::MAX),
                                remote_msg_count: Some(item.msg_count),
                                locked,
                            },
                        );
                    }
                    // MOB-G3: when Desktop returned the complete archived list for this owner,
                    // prune stale local Hub archived rows that Desktop has deleted/unarchived.
                    if is_complete_catalog {
                        match crate::vcp_modules::hub::apply::prune_stale_local_archived_topics(
                            &db_state,
                            &owner_type,
                            &owner_id,
                            &remote_archived_ids,
                        )
                        .await
                        {
                            Ok(pruned) => {
                                for pruned_id in pruned {
                                    merged.remove(&pruned_id);
                                }
                            }
                            Err(err) => {
                                log::warn!(
                                    "[TopicService] Failed to prune stale archived topics for {owner_type}/{owner_id}: {err}"
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    log::warn!("[TopicService] Fetch remote archived topics failed, falling back to local: {err}");
                }
            }
        }
    }

    let mut items: Vec<ArchivedTopicListItemDto> = merged.into_values().collect();
    items.sort_by(|a, b| {
        b.archived_at
            .cmp(&a.archived_at)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.id.cmp(&a.id))
    });

    let total = remote_total.map(|t| t.max(items.len())).unwrap_or(items.len());
    if source == "local" {
        items = items
            .into_iter()
            .skip(clamped_offset)
            .take(clamped_limit)
            .collect();
    }

    Ok(ArchivedTopicsResponseDto {
        items,
        total,
        source,
    })
}

async fn load_readonly_shell_context(
    app_handle: &AppHandle,
    pool: &sqlx::SqlitePool,
) -> Result<(Vec<AgentConfig>, String, Option<String>), String> {
    let agent_rows = sqlx::query(
        "SELECT a.agent_id, a.name, av.dominant_color
         FROM agents a
         LEFT JOIN avatars av
           ON av.owner_id = a.agent_id AND av.owner_type = 'agent' AND av.deleted_at IS NULL
         WHERE a.owner_type = 'agent' AND a.deleted_at IS NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    let mut agents = Vec::with_capacity(agent_rows.len());
    for row in agent_rows {
        let mut cfg = AgentConfig::default();
        cfg.id = row.try_get("agent_id").map_err(|e| e.to_string())?;
        cfg.name = row.try_get("name").map_err(|e| e.to_string())?;
        cfg.avatar_calculated_color = row.try_get("dominant_color").ok().flatten();
        agents.push(cfg);
    }

    let settings =
        crate::vcp_modules::settings_manager::read_config(app_handle.clone(), app_handle.state())
            .await?;
    let user_name = settings.identity.user_name.clone();
    let user_avatar_color: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT dominant_color FROM avatars
         WHERE owner_type = 'user' AND owner_id = 'user_avatar' AND deleted_at IS NULL",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten();

    Ok((agents, user_name, user_avatar_color))
}

async fn build_readonly_archived_chat_message(
    key: &TopicKey,
    dto: HubMessageDto,
    local_ready_hashes: &HashSet<String>,
    agents: &[AgentConfig],
    user_name: &str,
    user_avatar_color: Option<&str>,
) -> Result<ChatMessage, String> {
    let blocks = if dto.content.trim().is_empty() {
        None
    } else {
        let compiled = compile_render_async(dto.content.clone()).await?;
        serde_json::to_value(&compiled).ok()
    };

    let attachments = if dto.attachments.is_empty() {
        None
    } else {
        Some(
            dto.attachments
                .into_iter()
                .enumerate()
                .map(|(idx, att)| {
                    let normalized = att.hash.trim().to_ascii_lowercase();
                    let status = if local_ready_hashes.contains(&normalized) {
                        "ready"
                    } else {
                        "desktop_only"
                    };
                    Attachment {
                        r#type: att.mime_type,
                        src: String::new(),
                        name: att.name,
                        size: att.size,
                        hash: Some(normalized),
                        status: Some(status.to_string()),
                        attachment_order: Some(idx as i32),
                        internal_path: String::new(),
                        extracted_text: None,
                        image_frames: None,
                        thumbnail_path: None,
                        created_at: att.created_at.and_then(|v| u64::try_from(v).ok()),
                        hidden_in_context: att.hidden_in_context,
                    }
                })
                .collect(),
        )
    };

    let live_references = if dto.live_references.is_empty() {
        None
    } else {
        Some(
            dto.live_references
                .into_iter()
                .enumerate()
                .map(|(idx, lr)| LiveReferenceMeta {
                    ref_order: idx as i32,
                    display_name: lr.name,
                    source_path: lr.source_path,
                    live_source: lr.live_source,
                    hidden_in_context: lr.hidden_in_context,
                })
                .collect(),
        )
    };

    let mut msg = ChatMessage {
        id: dto.id,
        role: dto.role,
        name: dto.name,
        content: dto.content,
        timestamp: u64::try_from(dto.timestamp).unwrap_or(0),
        updated_at: u64::try_from(dto.updated_at).ok(),
        is_thinking: Some(false),
        agent_id: dto.speaker_agent_id.or_else(|| {
            (key.owner_type == "agent").then(|| key.owner_id.clone())
        }),
        group_id: dto
            .group_id
            .or_else(|| (key.owner_type == "group").then(|| key.owner_id.clone())),
        topic_id: Some(key.topic_id.clone()),
        is_group_message: Some(dto.is_group_message || key.owner_type == "group"),
        finish_reason: dto.finish_reason,
        attachments,
        remote_ordinal: Some(dto.remote_ordinal),
        sync_origin: Some("hub".to_string()),
        live_references,
        blocks,
        shell: None,
        content_hash: (!dto.content_hash.is_empty()).then_some(dto.content_hash),
    };
    msg.shell = Some(precompute_shell(&msg, agents, user_name, user_avatar_color));
    Ok(msg)
}

/// 严格只读的归档话题预览（不向本地 SQLite 写入任何消息或 render_cache）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn get_archived_topic_messages(
    app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    limit: Option<usize>,
    before_ordinal: Option<i64>,
) -> Result<ArchivedTopicMessagesDto, String> {
    if !matches!(owner_type.as_str(), "agent" | "group") {
        return Err(format!("不支持预览该会话类型: {owner_type}"));
    }
    let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    if !key.is_valid() {
        return Err("归档预览需要完整的会话与话题标识".to_string());
    }

    let clamped_limit = limit.unwrap_or(50).clamp(1, 100);
    let pool = &db_state.pool;
    let (agents, user_name, user_avatar_color) =
        load_readonly_shell_context(&app_handle, pool).await?;

    // 1. 在线时优先走桌面只读端点 GET /hub/archived-topics/{type}/{owner}/{topic}/messages
    if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
        if let Some(client) = hub.online_client().await {
            match client
                .archived_topic_messages(&key, clamped_limit, before_ordinal)
                .await
            {
                Ok(resp) => {
                    // 只读检查哪些附件哈希已在本地 CAS 就绪，避免误显示下载按钮
                    let mut all_hashes: HashSet<String> = HashSet::new();
                    for msg in &resp.messages {
                        for att in &msg.attachments {
                            let h = att.hash.trim().to_ascii_lowercase();
                            if !h.is_empty() {
                                all_hashes.insert(h);
                            }
                        }
                    }
                    let mut local_ready_hashes = HashSet::new();
                    for h in all_hashes {
                        if let Ok(Some(path)) = sqlx::query_scalar::<_, String>(
                            "SELECT internal_path FROM attachments WHERE hash = ?",
                        )
                        .bind(&h)
                        .fetch_optional(pool)
                        .await
                        {
                            if !path.trim().is_empty() {
                                local_ready_hashes.insert(h);
                            }
                        }
                    }

                    let mut messages = Vec::with_capacity(resp.messages.len());
                    for dto in resp.messages {
                        messages.push(
                            build_readonly_archived_chat_message(
                                &key,
                                dto,
                                &local_ready_hashes,
                                &agents,
                                &user_name,
                                user_avatar_color.as_deref(),
                            )
                            .await?,
                        );
                    }
                    let has_more_older = resp.range_start.is_some_and(|start| start > 0);
                    return Ok(ArchivedTopicMessagesDto {
                        remote_msg_count: resp.remote_msg_count,
                        range_start: resp.range_start,
                        range_end: resp.range_end,
                        has_more_older,
                        messages,
                        source: "hub".to_string(),
                    });
                }
                Err(err) => {
                    log::info!(
                        "[TopicService] Remote archived preview unavailable for {}/{}/{}, trying local read-only fallback: {err}",
                        key.owner_type,
                        key.owner_id,
                        key.topic_id
                    );
                }
            }
        }
    }

    // 2. 离线或本地归档话题：严格只读读取 SQLite 已有缓存消息（零写入）。
    let total_local: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;

    let local_rows = if let Some(before) = before_ordinal {
        sqlx::query(
            "SELECT msg_id, role, name, agent_id, content, timestamp, updated_at,
                    is_group_message, group_id, finish_reason, content_hash, remote_ordinal, sync_origin
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
               AND COALESCE(remote_ordinal, 0) < ?
             ORDER BY COALESCE(remote_ordinal, 9223372036854775807) DESC, timestamp DESC, msg_id DESC
             LIMIT ?",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(before)
        .bind(clamped_limit as i64)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?
    } else {
        sqlx::query(
            "SELECT msg_id, role, name, agent_id, content, timestamp, updated_at,
                    is_group_message, group_id, finish_reason, content_hash, remote_ordinal, sync_origin
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
             ORDER BY COALESCE(remote_ordinal, 9223372036854775807) DESC, timestamp DESC, msg_id DESC
             LIMIT ?",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(clamped_limit as i64)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?
    };

    let mut messages = Vec::with_capacity(local_rows.len());
    for row in local_rows.into_iter().rev() {
        let content: String = row.get("content");
        let blocks = if content.trim().is_empty() {
            None
        } else {
            let compiled = compile_render_async(content.clone()).await?;
            serde_json::to_value(&compiled).ok()
        };
        let content_hash_raw: String = row.get("content_hash");
        let mut msg = ChatMessage {
            id: row.get("msg_id"),
            role: row.get("role"),
            name: row.get("name"),
            content,
            timestamp: u64::try_from(row.get::<i64, _>("timestamp")).unwrap_or(0),
            updated_at: u64::try_from(row.get::<i64, _>("updated_at")).ok(),
            is_thinking: Some(false),
            agent_id: row.get("agent_id"),
            group_id: row.get("group_id"),
            topic_id: Some(key.topic_id.clone()),
            is_group_message: Some(row.get::<i64, _>("is_group_message") != 0),
            finish_reason: row.get("finish_reason"),
            attachments: None,
            remote_ordinal: row.try_get("remote_ordinal").ok().flatten(),
            sync_origin: row.try_get("sync_origin").ok(),
            live_references: None,
            blocks,
            shell: None,
            content_hash: (!content_hash_raw.is_empty()).then_some(content_hash_raw),
        };
        msg.shell = Some(precompute_shell(
            &msg,
            &agents,
            &user_name,
            user_avatar_color.as_deref(),
        ));
        messages.push(msg);
    }

    let range_start = messages.first().and_then(|m| m.remote_ordinal);
    let range_end = messages.last().and_then(|m| m.remote_ordinal);
    let has_more_older = match range_start {
        Some(start) => start > 0,
        None => (messages.len() as i64) < total_local,
    };

    Ok(ArchivedTopicMessagesDto {
        remote_msg_count: total_local,
        range_start,
        range_end,
        has_more_older,
        messages,
        source: "local".to_string(),
    })
}
