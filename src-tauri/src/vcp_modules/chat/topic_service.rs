// TopicService: 处理会话话题生命周期的模块
// 职责: 完全面向 SQLite 数据库的话题管理，不依赖本地文件系统

use super::chat_focus::DeleteScope;
use super::chat_navigation::observe_target_deletion;
use super::voice_service::VoiceCallState;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_types::GroupChatMode;
use crate::vcp_modules::infra::vcp_http_endpoint::ChatRequestPurpose;
use crate::vcp_modules::settings_manager::SettingsState;
use crate::vcp_modules::sync_hash::HashAggregator;
use crate::vcp_modules::sync_service::{SyncCommand, SyncState};
use crate::vcp_modules::sync_types::{DeleteTarget, SYNC_TOMBSTONE_HASH};
use crate::vcp_modules::topic_types::{MessageKey, Topic, TopicKey};
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteRow, Row};
use std::collections::HashMap;
use tauri::{ipc::Channel, AppHandle, Manager, State};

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
         WHERE t.owner_id = ? AND t.owner_type = ? AND t.deleted_at IS NULL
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
         WHERE deleted_at IS NULL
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
    _app_handle: AppHandle,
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

    // 触发聚合哈希冒泡 (初始化 Topic Hash 并更新 Agent/Group 的 ContentHash)
    let key = TopicKey::new(&owner_type, &owner_id, &id);
    HashAggregator::bubble_from_topic(&mut tx, &key).await?;
    tx.commit().await.map_err(|e| e.to_string())?;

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
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    msg_id: String,
) -> Result<Topic, String> {
    create_topic_branch_in_db(&db_state, owner_id, owner_type, topic_id, msg_id).await
}

async fn create_topic_branch_in_db(
    db_state: &DbState,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    msg_id: String,
) -> Result<Topic, String> {
    let source_key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    if !source_key.is_valid() || msg_id.is_empty() {
        return Err("创建分支需要有效的会话、话题与消息标识".to_string());
    }

    let mut tx = db_state.write_transaction("identity.topic.branch").await?;

    let source_title: String = sqlx::query_scalar(
        "SELECT title FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "源话题不存在或已删除".to_string())?;

    let target_timestamp: i64 = sqlx::query_scalar(
        "SELECT timestamp FROM messages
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
    let n = usize::try_from(branch_msg_count).map_err(|_| "分支消息数量超出范围".to_string())?;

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
    let new_title = branch_topic_title(branch_base_title(&source_title), n, &time_label);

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
        "INSERT INTO messages_fts (msg_id, topic_id, content, owner_type, owner_id)
         SELECT msg_id, topic_id, content, owner_type, owner_id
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
    let activity = HashAggregator::bubble_from_topic(&mut tx, &new_key).await?;
    tx.commit().await.map_err(|e| e.to_string())?;

    Ok(Topic {
        id: new_topic_id,
        name: new_title,
        created_at: now,
        locked: true,
        unread: false,
        unread_count: 0,
        msg_count: activity.msg_count,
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
    let deletion = delete_topic_data_inner(&db_state, &key, now, Some(replacement))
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
    for message_key in deletion.active_messages {
        crate::vcp_modules::vcp_client::discard_deleted_generation(&app_handle, &message_key).await;
    }

    if let Some(sync_state) = app_handle.try_state::<SyncState>() {
        let _ = sync_state.ws_sender.send(SyncCommand::NotifyDelete {
            target: DeleteTarget::Topic(key),
            deleted_at: now,
        });
    }

    Ok(deletion.replacement)
}

pub(crate) struct TopicDeletionResult {
    pub active_messages: Vec<MessageKey>,
    pub deleted: bool,
    pub replacement: Option<Topic>,
}

pub(crate) async fn delete_topic_data(
    db_state: &DbState,
    key: &TopicKey,
    deleted_at: i64,
) -> Result<Option<TopicDeletionResult>, String> {
    delete_topic_data_inner(db_state, key, deleted_at, None).await
}

async fn delete_topic_data_inner(
    db_state: &DbState,
    key: &TopicKey,
    deleted_at: i64,
    replacement_if_last: Option<Topic>,
) -> Result<Option<TopicDeletionResult>, String> {
    if key.owner_type.is_empty()
        || key.owner_id.is_empty()
        || key.topic_id.is_empty()
        || deleted_at < 0
    {
        return Err("Topic delete requires an exact identity and non-negative deletedAt".into());
    }

    let is_sync_delete = replacement_if_last.is_none();
    let writer_kind = if is_sync_delete {
        "sync.delete.topic"
    } else {
        "identity.topic.delete"
    };
    let mut tx = db_state.write_transaction(writer_kind).await?;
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
        if is_sync_delete {
            sqlx::query(
                "INSERT INTO topics (
                    owner_type, owner_id, topic_id, title, created_at, updated_at,
                    config_hash, content_hash, deleted_at
                 ) VALUES (?, ?, ?, '', 0, ?, ?, ?, ?)",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .bind(deleted_at)
            .bind(SYNC_TOMBSTONE_HASH)
            .bind(SYNC_TOMBSTONE_HASH)
            .bind(deleted_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(Some(TopicDeletionResult {
                active_messages: Vec::new(),
                deleted: true,
                replacement: None,
            }));
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(None);
    };
    let stored_deleted_at: Option<i64> = stored_topic
        .try_get("deleted_at")
        .map_err(|error| format!("Topic {} tombstone decode failed: {error}", key.topic_id))?;
    if let Some(stored_deleted_at) = stored_deleted_at {
        if is_sync_delete && deleted_at > stored_deleted_at {
            sqlx::query(
                "UPDATE topics
                 SET deleted_at = ?, updated_at = MAX(updated_at, ?),
                     config_hash = ?, content_hash = ?
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
            )
            .bind(deleted_at)
            .bind(deleted_at)
            .bind(SYNC_TOMBSTONE_HASH)
            .bind(SYNC_TOMBSTONE_HASH)
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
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
               AND deleted_at IS NULL",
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
        HashAggregator::bubble_topic_hash(
            &mut tx,
            &TopicKey::new(&topic.owner_type, &topic.owner_id, &topic.id),
        )
        .await?;
    }

    match key.owner_type.as_str() {
        "agent" => HashAggregator::bubble_agent_hash(&mut tx, &key.owner_id).await?,
        "group" => HashAggregator::bubble_group_hash(&mut tx, &key.owner_id).await?,
        other => {
            return Err(format!(
                "Topic {} has unsupported owner_type {other}",
                key.topic_id
            ));
        }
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
    _app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    title: String,
    expected_title: Option<String>,
) -> Result<Option<i64>, String> {
    let now = crate::vcp_modules::infra::utils::now_millis();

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
        HashAggregator::bubble_from_topic(&mut tx, &key).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;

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
    _app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    locked: bool,
) -> Result<Option<i64>, String> {
    let now = crate::vcp_modules::infra::utils::now_millis();

    let mut tx = db_state.write_transaction("identity.topic.lock").await?;
    let changed = sqlx::query(
        "UPDATE topics SET locked = ?, updated_at = ?
         WHERE owner_type = 'agent' AND owner_id = ? AND topic_id = ?
           AND deleted_at IS NULL AND locked IS NOT ?",
    )
    .bind(locked)
    .bind(now)
    .bind(&owner_id)
    .bind(&topic_id)
    .bind(locked)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if changed.rows_affected() == 1 {
        let key = TopicKey::new(owner_type, owner_id, topic_id);
        HashAggregator::bubble_from_topic(&mut tx, &key).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;

    Ok((changed.rows_affected() == 1).then_some(now))
}

#[tauri::command]
pub async fn set_topic_unread(
    _app_handle: AppHandle,
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    unread: bool,
) -> Result<Option<i64>, String> {
    let key = TopicKey::new(owner_type, owner_id, topic_id);
    set_topic_unread_in_db(&db_state, &key, unread).await
}

fn validate_agent_topic_key(key: &TopicKey) -> Result<(), String> {
    if key.owner_type != "agent" || !key.is_valid() {
        return Err("Unread state requires an exact Agent Topic identity".to_string());
    }
    Ok(())
}

async fn set_topic_unread_in_db(
    db_state: &DbState,
    key: &TopicKey,
    unread: bool,
) -> Result<Option<i64>, String> {
    validate_agent_topic_key(key)?;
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
        HashAggregator::bubble_from_topic(&mut tx, key).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;

    Ok((changed.rows_affected() == 1).then_some(now))
}

#[tauri::command]
pub async fn increment_topic_unread_count(
    db_state: State<'_, DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
) -> Result<TopicUnreadMutationDto, String> {
    let key = TopicKey::new(owner_type, owner_id, topic_id);
    validate_agent_topic_key(&key)?;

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
            "Agent Topic {}/{}/{} is missing or deleted",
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
        HashAggregator::bubble_from_topic(&mut tx, &key).await?;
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

    // 1. 以后端完整历史为准，找到目标回复之前最后一条用户消息。
    let pool = &db_state.pool;
    let target_order: (i64, String) = sqlx::query_as(
        "SELECT timestamp, msg_id FROM messages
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

    let row = sqlx::query(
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
    .bind(target_order.0)
    .bind(target_order.0)
    .bind(&target_order.1)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| format!("No user message precedes response {target_response_msg_id}"))?;

    use sqlx::Row;
    let target_user_msg_id: String = row.get("msg_id");
    let user_msg: String = row.get("content");
    let timestamp: i64 = row.get("timestamp");

    // 2. 构造逻辑上的 ChatMessage 对象 (用于传给内部生成函数)
    let chat_msg = crate::vcp_modules::chat_manager::ChatMessage {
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
        live_references: None,
        blocks: None,
        shell: None,
        content_hash: None,
    };

    // 3. 在写入任何墓碑前完成可确定的生成前检查。检查失败时前端重新加载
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

    // 4. 生成前检查通过后，才按稳定顺序截断旧回复。
    let deletion = crate::vcp_modules::message_service::truncate_history_after_message(
        &db_state,
        &key,
        &target_user_msg_id,
    )
    .await?;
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
    crate::vcp_modules::chat_manager::notify_message_deletions(&app_handle, &key, &deletion);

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
                connection,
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    #[tokio::test]
    async fn topic_list_updated_at_uses_live_messages_and_exact_fallbacks() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .expect("create current baseline schema");
        sqlx::raw_sql(include_str!(
            "../../../migrations/0109_hub_foundation.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply hub foundation schema");
        sqlx::raw_sql(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'agent', 'Agent', 'model', 1);
             INSERT INTO topics (
                topic_id, owner_type, owner_id, title, created_at, updated_at
             ) VALUES
                ('message-newer', 'agent', 'agent', 'Message', 100, 150),
                ('metadata-newer', 'agent', 'agent', 'Metadata', 300, 450),
                ('created-fallback', 'agent', 'agent', 'Created', 500, 0),
                ('tie-b', 'agent', 'agent', 'Tie B', 50, 50),
                ('tie-a', 'agent', 'agent', 'Tie A', 50, 50);
             INSERT INTO messages (
                owner_type, owner_id, topic_id, msg_id, role, content, timestamp,
                created_at, updated_at, deleted_at
             ) VALUES
                ('agent', 'agent', 'message-newer', 'live', 'user', 'live', 600, 600, 700, NULL),
                ('agent', 'agent', 'message-newer', 'deleted', 'user', 'deleted', 800, 800, 900, 901);",
        )
        .execute(&pool)
        .await
        .expect("seed topic activity");

        let rows = sqlx::query(TOPIC_LIST_QUERY)
            .bind("agent")
            .bind("agent")
            .bind(TopicSortMode::Created.query_code())
            .fetch_all(&pool)
            .await
            .expect("load topic list");
        let items: Vec<TopicListItemDto> = rows
            .iter()
            .map(|row| topic_list_item_from_row(row, "agent", "agent"))
            .collect();

        assert_eq!(
            items
                .iter()
                .map(|item| item.topic.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "created-fallback",
                "metadata-newer",
                "message-newer",
                "tie-b",
                "tie-a",
            ]
        );
        assert_eq!(items[0].updated_at, 500);
        assert_eq!(items[1].updated_at, 450);
        assert_eq!(items[2].updated_at, 700);

        let rows = sqlx::query(TOPIC_LIST_QUERY)
            .bind("agent")
            .bind("agent")
            .bind(TopicSortMode::Updated.query_code())
            .fetch_all(&pool)
            .await
            .expect("load topic list by activity");
        let updated_items: Vec<TopicListItemDto> = rows
            .iter()
            .map(|row| topic_list_item_from_row(row, "agent", "agent"))
            .collect();
        assert_eq!(
            updated_items
                .iter()
                .map(|item| item.topic.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "message-newer",
                "created-fallback",
                "metadata-newer",
                "tie-b",
                "tie-a",
            ]
        );

        sqlx::query(
            "UPDATE messages SET deleted_at = 1000
             WHERE owner_type = 'agent' AND owner_id = 'agent'
               AND topic_id = 'message-newer' AND msg_id = 'live'",
        )
        .execute(&pool)
        .await
        .expect("tombstone latest live message");

        let rows = sqlx::query(TOPIC_LIST_QUERY)
            .bind("agent")
            .bind("agent")
            .bind(TopicSortMode::Updated.query_code())
            .fetch_all(&pool)
            .await
            .expect("reload topic list after tombstone");
        let item = rows
            .iter()
            .map(|row| topic_list_item_from_row(row, "agent", "agent"))
            .find(|item| item.topic.id == "message-newer")
            .expect("message topic remains live");
        assert_eq!(item.updated_at, 150);

        let mut tx = pool.begin().await.expect("begin projection repair");
        HashAggregator::bubble_topic_hash(
            &mut tx,
            &TopicKey::new("agent", "agent", "message-newer"),
        )
        .await
        .expect("repair activity after deletion");
        tx.commit().await.expect("commit projection repair");
        let repaired: i64 = sqlx::query_scalar(
            "SELECT last_message_updated_at FROM topics
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND topic_id = 'message-newer'",
        )
        .fetch_one(&pool)
        .await
        .expect("read repaired activity");
        assert_eq!(repaired, 0);
    }

    #[tokio::test]
    async fn agent_topic_unread_change_advances_config_and_bubbles_owner() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .expect("create current baseline schema");
        sqlx::raw_sql(include_str!(
            "../../../migrations/0109_hub_foundation.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply hub foundation schema");
        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'agent', 'Agent', 'model', 1);
             INSERT INTO topics (
                topic_id, owner_type, owner_id, title, created_at, updated_at, unread
             ) VALUES ('topic', 'agent', 'agent', 'Topic', 1, 1, 0);",
        )
        .execute(&pool)
        .await
        .expect("seed owner and topic");
        let mut tx = pool.begin().await.expect("begin hash initialization");
        let key = TopicKey::new("agent", "agent", "topic");
        HashAggregator::bubble_from_topic(&mut tx, &key)
            .await
            .expect("initialize hashes");
        tx.commit().await.expect("commit hash initialization");
        let db_state = DbState::new(pool.clone(), std::path::PathBuf::new());

        let before: (String, String, String, i64) = sqlx::query_as(
            "SELECT t.config_hash, t.content_hash, a.content_hash, t.updated_at
             FROM topics t JOIN agents a ON a.agent_id = t.owner_id
             WHERE t.topic_id = 'topic'",
        )
        .fetch_one(&pool)
        .await
        .expect("read initial state");

        set_topic_unread_in_db(&db_state, &key, true)
            .await
            .expect("mark topic unread");
        let changed: (String, String, String, i64) = sqlx::query_as(
            "SELECT t.config_hash, t.content_hash, a.content_hash, t.updated_at
             FROM topics t JOIN agents a ON a.agent_id = t.owner_id
             WHERE t.topic_id = 'topic'",
        )
        .fetch_one(&pool)
        .await
        .expect("read changed state");
        assert_ne!(changed.0, before.0);
        assert_eq!(changed.1, before.1);
        assert_ne!(changed.2, before.2);
        assert!(changed.3 > before.3);

        set_topic_unread_in_db(&db_state, &key, true)
            .await
            .expect("repeat unread state");
        let repeated: (String, String, String, i64) = sqlx::query_as(
            "SELECT t.config_hash, t.content_hash, a.content_hash, t.updated_at
             FROM topics t JOIN agents a ON a.agent_id = t.owner_id
             WHERE t.topic_id = 'topic'",
        )
        .fetch_one(&pool)
        .await
        .expect("read repeated state");
        assert_eq!(repeated, changed);
    }

    #[tokio::test]
    async fn local_last_topic_delete_replaces_identity_but_sync_delete_stays_exact() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .expect("create current baseline schema");
        sqlx::raw_sql(include_str!(
            "../../../migrations/0109_hub_foundation.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply hub foundation schema");
        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'agent', 'Agent', 'model', 1);
             INSERT INTO topics (
                topic_id, owner_type, owner_id, title, created_at, updated_at
             ) VALUES ('default', 'agent', 'agent', 'Default', 1, 1);",
        )
        .execute(&pool)
        .await
        .expect("seed owner and last topic");
        let db_state = DbState::new(pool.clone(), std::path::PathBuf::new());

        let deleted_key = TopicKey::new("agent", "agent", "default");
        let replacement = Topic {
            id: "topic_10".to_string(),
            name: "主要对话".to_string(),
            created_at: 10,
            locked: true,
            unread: false,
            unread_count: 0,
            msg_count: 0,
            owner_id: "agent".to_string(),
            owner_type: "agent".to_string(),
        };
        let local_delete =
            delete_topic_data_inner(&db_state, &deleted_key, 10, Some(replacement.clone()))
                .await
                .expect("delete local last topic")
                .expect("existing topic deletion");
        let actual_replacement = local_delete.replacement.expect("replacement topic");
        assert_eq!(actual_replacement.id, replacement.id);
        assert_eq!(actual_replacement.owner_id, replacement.owner_id);
        assert_eq!(actual_replacement.owner_type, replacement.owner_type);

        let states: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT topic_id, deleted_at FROM topics
             WHERE owner_type = 'agent' AND owner_id = 'agent'
             ORDER BY topic_id",
        )
        .fetch_all(&pool)
        .await
        .expect("read topic states");
        assert_eq!(
            states,
            vec![
                ("default".to_string(), Some(10)),
                ("topic_10".to_string(), None),
            ]
        );

        let exact_delete =
            delete_topic_data(&db_state, &TopicKey::new("agent", "agent", "topic_10"), 20)
                .await
                .expect("apply exact synchronized deletion")
                .expect("replacement topic exists");
        assert!(exact_delete.replacement.is_none());
        let live_topics: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM topics
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND deleted_at IS NULL",
        )
        .fetch_one(&pool)
        .await
        .expect("count live topics");
        assert_eq!(live_topics, 0);
    }

    #[test]
    fn branch_title_strips_only_valid_branch_suffix_and_preserves_bare_suffix() {
        assert_eq!(branch_base_title("聊天"), "聊天");
        assert_eq!(branch_base_title("聊天（12分支 11-28 18:52）"), "聊天");
        assert_eq!(branch_base_title("X（备注）"), "X（备注）");
        assert_eq!(
            branch_base_title("（2分支 11-28 18:52）"),
            "（2分支 11-28 18:52）"
        );
        assert_eq!(
            branch_topic_title(
                branch_base_title("聊天（12分支 11-28 18:52）"),
                4,
                "11-28 19:00"
            ),
            "聊天（4分支 11-28 19:00）"
        );
    }

    #[tokio::test]
    async fn create_topic_branch_copies_prefix_messages_render_cache_and_fts() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .expect("create current baseline schema");
        sqlx::raw_sql(include_str!(
            "../../../migrations/0108_attachment_hidden_in_context.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply attachment hidden schema");
        sqlx::raw_sql(include_str!(
            "../../../migrations/0109_hub_foundation.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply hub foundation schema");
        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'agent', 'Agent', 'model', 1);
             INSERT INTO topics (
                topic_id, owner_type, owner_id, title, created_at, updated_at
             ) VALUES ('src_topic', 'agent', 'agent', '原话题', 1, 1);
             INSERT INTO messages (
                owner_type, owner_id, topic_id, msg_id, role, content, timestamp,
                content_hash, created_at, updated_at
             ) VALUES
                ('agent', 'agent', 'src_topic', 'm1', 'user', '第一条消息', 100, 'h1', 100, 100),
                ('agent', 'agent', 'src_topic', 'm2', 'assistant', '第二条消息', 200, 'h2', 200, 200),
                ('agent', 'agent', 'src_topic', 'm3', 'user', '第三条消息', 300, 'h3', 300, 300);
             INSERT INTO render_cache (
                owner_type, owner_id, topic_id, msg_id, render_content, updated_at, content_hash, renderer_schema_version
             ) VALUES
                ('agent', 'agent', 'src_topic', 'm1', X'01', 100, 'h1', 1),
                ('agent', 'agent', 'src_topic', 'm2', X'02', 200, 'h2', 1),
                ('agent', 'agent', 'src_topic', 'm3', X'03', 300, 'h3', 1);
             INSERT INTO message_live_references (
                owner_type, owner_id, topic_id, msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
             ) VALUES
                ('agent', 'agent', 'src_topic', 'm2', 0, 'spec.md', 'ws:spec.md', 'workspace', 0),
                ('agent', 'agent', 'src_topic', 'm3', 0, 'skip.md', 'ws:skip.md', 'workspace', 0);",
        )
        .execute(&pool)
        .await
        .expect("seed branch source topic");
        let db_state = DbState::new(pool.clone(), std::path::PathBuf::new());

        let branch = create_topic_branch_in_db(
            &db_state,
            "agent".to_string(),
            "agent".to_string(),
            "src_topic".to_string(),
            "m2".to_string(),
        )
        .await
        .expect("create topic branch");

        assert_eq!(branch.msg_count, 2);
        assert!(branch.name.starts_with("原话题（2分支 "));
        assert!(branch.name.ends_with('）'));

        let copied_msg_ids: Vec<String> = sqlx::query_scalar(
            "SELECT msg_id FROM messages
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND topic_id = ? AND deleted_at IS NULL
             ORDER BY timestamp, msg_id",
        )
        .bind(&branch.id)
        .fetch_all(&pool)
        .await
        .expect("read copied messages");
        assert_eq!(copied_msg_ids, vec!["m1".to_string(), "m2".to_string()]);

        let render_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM render_cache
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND topic_id = ?",
        )
        .bind(&branch.id)
        .fetch_one(&pool)
        .await
        .expect("count copied render cache");
        assert_eq!(render_count, 2);

        let fts_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages_fts
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND topic_id = ?",
        )
        .bind(&branch.id)
        .fetch_one(&pool)
        .await
        .expect("count copied fts rows");
        assert_eq!(fts_count, 2);

        let copied_live_refs: Vec<String> = sqlx::query_scalar(
            "SELECT display_name FROM message_live_references
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND topic_id = ?
             ORDER BY msg_id, ref_order",
        )
        .bind(&branch.id)
        .fetch_all(&pool)
        .await
        .expect("read copied live references");
        assert_eq!(copied_live_refs, vec!["spec.md".to_string()]);

        let stored_msg_count: i32 = sqlx::query_scalar(
            "SELECT msg_count FROM topics
             WHERE owner_type = 'agent' AND owner_id = 'agent' AND topic_id = ?",
        )
        .bind(&branch.id)
        .fetch_one(&pool)
        .await
        .expect("read stored topic msg_count");
        assert_eq!(stored_msg_count, 2);
    }
}
