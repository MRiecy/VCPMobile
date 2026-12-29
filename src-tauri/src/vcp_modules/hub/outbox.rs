//! Unified local-first Outbox engine for VChat Mobile Hub (Step 3 + Step 4).
//!
//! All non-streaming write mutations commit locally to SQLite first and enqueue
//! a semantic patch into `offline_outbox` inside the SAME transaction whenever
//! `hub.enabled == true`. A background `Notify`-driven drainer flushes up to 3
//! scopes concurrently with strict FIFO ordering per `scope_key` and
//! owner-before-topic causality.

use super::client::HubClientError;
use super::manager::HubConnectionManager;
use super::types::{
    HubOutboxItemDto, HubOutboxRejectedEvent, HubOutboxStatusDto,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::utils::{is_valid_cas_hash, now_millis};
use crate::vcp_modules::topic_types::TopicKey;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio::sync::{Mutex, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

const MAX_CONCURRENT_SCOPES: usize = 3;
const MAX_ONLINE_RETRIES: i32 = 12;
const INITIAL_BACKOFF_MS: i64 = 1_000;
const MAX_BACKOFF_MS: i64 = 60_000;

/// Strongly typed Outbox operation taxonomy (Step 3 + Step 4, zero SQL CHECK).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutboxOpType {
    #[serde(rename = "attachment.upload")]
    AttachmentUpload,
    #[serde(rename = "message.patch")]
    MessagePatch,
    #[serde(rename = "message.delete")]
    MessageDelete,
    #[serde(rename = "messages.truncate_after")]
    MessagesTruncateAfter,
    #[serde(rename = "attachment.set_hidden")]
    AttachmentSetHidden,
    #[serde(rename = "attachment.delete")]
    AttachmentDelete,
    #[serde(rename = "owner.create")]
    OwnerCreate,
    #[serde(rename = "owner.patch")]
    OwnerPatch,
    #[serde(rename = "owner.delete")]
    OwnerDelete,
    #[serde(rename = "avatar.upload")]
    AvatarUpload,
    #[serde(rename = "topic.create")]
    TopicCreate,
    #[serde(rename = "topic.patch")]
    TopicPatch,
    #[serde(rename = "topic.delete")]
    TopicDelete,
    #[serde(rename = "topic.branch")]
    TopicBranch,
    #[serde(rename = "topic.archive")]
    TopicArchive,
    #[serde(rename = "topic.unarchive")]
    TopicUnarchive,
}

impl OutboxOpType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AttachmentUpload => "attachment.upload",
            Self::MessagePatch => "message.patch",
            Self::MessageDelete => "message.delete",
            Self::MessagesTruncateAfter => "messages.truncate_after",
            Self::AttachmentSetHidden => "attachment.set_hidden",
            Self::AttachmentDelete => "attachment.delete",
            Self::OwnerCreate => "owner.create",
            Self::OwnerPatch => "owner.patch",
            Self::OwnerDelete => "owner.delete",
            Self::AvatarUpload => "avatar.upload",
            Self::TopicCreate => "topic.create",
            Self::TopicPatch => "topic.patch",
            Self::TopicDelete => "topic.delete",
            Self::TopicBranch => "topic.branch",
            Self::TopicArchive => "topic.archive",
            Self::TopicUnarchive => "topic.unarchive",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "attachment.upload" => Some(Self::AttachmentUpload),
            "message.patch" => Some(Self::MessagePatch),
            "message.delete" => Some(Self::MessageDelete),
            "messages.truncate_after" => Some(Self::MessagesTruncateAfter),
            "attachment.set_hidden" => Some(Self::AttachmentSetHidden),
            "attachment.delete" => Some(Self::AttachmentDelete),
            "owner.create" => Some(Self::OwnerCreate),
            "owner.patch" => Some(Self::OwnerPatch),
            "owner.delete" => Some(Self::OwnerDelete),
            "avatar.upload" => Some(Self::AvatarUpload),
            "topic.create" => Some(Self::TopicCreate),
            "topic.patch" => Some(Self::TopicPatch),
            "topic.delete" => Some(Self::TopicDelete),
            "topic.branch" => Some(Self::TopicBranch),
            "topic.archive" => Some(Self::TopicArchive),
            "topic.unarchive" => Some(Self::TopicUnarchive),
            _ => None,
        }
    }
}

pub fn owner_scope_key(owner_type: &str, owner_id: &str) -> String {
    format!("owner:{owner_type}:{owner_id}")
}

pub fn topic_scope_key(key: &TopicKey) -> String {
    format!("topic:{}:{}:{}", key.owner_type, key.owner_id, key.topic_id)
}

#[derive(Debug, Clone)]
pub enum OutboxFlushError {
    Cancelled,
    Offline(String),
    Rejected(String),
    Other(String),
}

impl std::fmt::Display for OutboxFlushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "请求已取消"),
            Self::Offline(msg) => write!(f, "{msg}"),
            Self::Rejected(msg) => write!(f, "{msg}"),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Debug, Clone)]
struct OutboxRow {
    seq: i64,
    op_id: String,
    scope_key: String,
    op_type: String,
    owner_type: String,
    owner_id: String,
    topic_id: String,
    target_id: String,
    payload_json: String,
    retry_count: i32,
}

// ============================================================================
// Atomic Enqueue Helpers (invoked inside the caller's SQLite write tx)
// ============================================================================

pub fn is_hub_enabled_for_app<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<HubConnectionManager>()
        .is_some_and(|hub| hub.is_enabled())
}

pub fn notify_outbox_for_app<R: Runtime>(app: &AppHandle<R>) {
    if let Some(hub) = app.try_state::<HubConnectionManager>() {
        hub.notify_outbox();
    }
}

async fn insert_outbox_row_in_tx(
    tx: &mut SqliteConnection,
    scope_key: &str,
    op_type: OutboxOpType,
    owner_type: &str,
    owner_id: &str,
    topic_id: &str,
    target_id: &str,
    payload: &Value,
) -> Result<(), String> {
    let now = now_millis();
    let op_id = uuid::Uuid::new_v4().to_string();
    let payload_json = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO offline_outbox (
            op_id, scope_key, op_type, owner_type, owner_id, topic_id, target_id,
            payload_json, status, retry_count, next_retry_at, created_at, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'pending', 0, 0, ?, ?)",
    )
    .bind(op_id)
    .bind(scope_key)
    .bind(op_type.as_str())
    .bind(owner_type)
    .bind(owner_id)
    .bind(topic_id)
    .bind(target_id)
    .bind(payload_json)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("写入 offline_outbox({}) 失败: {e}", op_type.as_str()))?;
    Ok(())
}

/// Deduped `attachment.upload` enqueue for committed user-message attachments.
pub async fn enqueue_attachment_upload_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    hash: &str,
    name: &str,
    mime_type: Option<&str>,
) -> Result<(), String> {
    let normalized = hash.trim().to_ascii_lowercase();
    if !is_valid_cas_hash(&normalized) || !key.is_valid() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ? AND op_type = 'attachment.upload' AND target_id = ?
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&scope)
    .bind(&normalized)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if exists {
        return Ok(());
    }
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::AttachmentUpload,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &normalized,
        &json!({
            "hash": normalized,
            "name": name,
            "mimeType": mime_type,
        }),
    )
    .await
}

/// Coalesced `message.patch` enqueue (ONLY call when target has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_message_patch_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
    content: &str,
    updated_at: i64,
) -> Result<(), String> {
    if !key.is_valid() || msg_id.is_empty() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    sqlx::query(
        "DELETE FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'message.patch' AND target_id = ?
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .bind(msg_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::MessagePatch,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        msg_id,
        &json!({
            "msgId": msg_id,
            "content": content,
            "updatedAt": updated_at,
        }),
    )
    .await
}

/// Coalesced `message.delete` enqueue for messages with `remote_ordinal IS NOT NULL`.
pub async fn enqueue_message_delete_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    remote_msg_ids: &[String],
) -> Result<(), String> {
    if !key.is_valid() || remote_msg_ids.is_empty() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    for msg_id in remote_msg_ids {
        sqlx::query(
            "DELETE FROM offline_outbox
             WHERE scope_key = ? AND target_id = ?
               AND op_type IN ('message.patch', 'attachment.set_hidden', 'attachment.delete')
               AND status IN ('pending', 'retry_wait')",
        )
        .bind(&scope)
        .bind(msg_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    let target = remote_msg_ids.first().map(String::as_str).unwrap_or("");
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::MessageDelete,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        target,
        &json!({ "msgIds": remote_msg_ids }),
    )
    .await
}

/// Coalesced `messages.truncate_after` enqueue (ONLY call when anchor has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_messages_truncate_after_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    anchor_msg_id: &str,
    deleted_msg_ids: &[String],
) -> Result<(), String> {
    if !key.is_valid() || anchor_msg_id.is_empty() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    for msg_id in deleted_msg_ids {
        sqlx::query(
            "DELETE FROM offline_outbox
             WHERE scope_key = ? AND target_id = ?
               AND op_type IN ('message.patch', 'attachment.set_hidden', 'attachment.delete')
               AND status IN ('pending', 'retry_wait')",
        )
        .bind(&scope)
        .bind(msg_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::MessagesTruncateAfter,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        anchor_msg_id,
        &json!({ "anchorMsgId": anchor_msg_id }),
    )
    .await
}

/// Coalesced `attachment.set_hidden` enqueue (ONLY call when message has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_attachment_set_hidden_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
    hash: &str,
    attachment_order: i32,
    hidden: bool,
) -> Result<(), String> {
    let normalized_hash = hash.trim().to_ascii_lowercase();
    if !key.is_valid() || msg_id.is_empty() || !is_valid_cas_hash(&normalized_hash) {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    let existing = sqlx::query(
        "SELECT seq, payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'attachment.set_hidden' AND target_id = ?
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .bind(msg_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for row in existing {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            let same_hash = val
                .get("hash")
                .and_then(Value::as_str)
                .is_some_and(|h| h.eq_ignore_ascii_case(&normalized_hash));
            let same_order = val
                .get("attachmentOrder")
                .and_then(Value::as_i64)
                .is_none_or(|o| o == i64::from(attachment_order));
            if same_hash && same_order {
                sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
                    .bind(seq)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::AttachmentSetHidden,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        msg_id,
        &json!({
            "msgId": msg_id,
            "hash": normalized_hash,
            "attachmentOrder": attachment_order,
            "hidden": hidden,
        }),
    )
    .await
}

/// Coalesced `attachment.delete` enqueue (ONLY call when message has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_attachment_delete_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
    hash: &str,
    attachment_order: i32,
) -> Result<(), String> {
    let normalized_hash = hash.trim().to_ascii_lowercase();
    if !key.is_valid() || msg_id.is_empty() || !is_valid_cas_hash(&normalized_hash) {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    let existing = sqlx::query(
        "SELECT seq, payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'attachment.set_hidden' AND target_id = ?
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .bind(msg_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for row in existing {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            let same_hash = val
                .get("hash")
                .and_then(Value::as_str)
                .is_some_and(|h| h.eq_ignore_ascii_case(&normalized_hash));
            let same_order = val
                .get("attachmentOrder")
                .and_then(Value::as_i64)
                .is_none_or(|o| o == i64::from(attachment_order));
            if same_hash && same_order {
                sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
                    .bind(seq)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::AttachmentDelete,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        msg_id,
        &json!({
            "msgId": msg_id,
            "hash": normalized_hash,
            "attachmentOrder": attachment_order,
        }),
    )
    .await
}

pub async fn enqueue_owner_create_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    name: &str,
    config: Value,
) -> Result<(), String> {
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() {
        return Ok(());
    }
    let scope = owner_scope_key(owner_type, owner_id);
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::OwnerCreate,
        owner_type,
        owner_id,
        "",
        owner_id,
        &json!({
            "ownerId": owner_id,
            "name": name,
            "config": config,
        }),
    )
    .await
}

pub async fn enqueue_owner_patch_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    patch: Map<String, Value>,
) -> Result<(), String> {
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() || patch.is_empty() {
        return Ok(());
    }
    let scope = owner_scope_key(owner_type, owner_id);
    let existing = sqlx::query(
        "SELECT seq, payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'owner.patch' AND target_id = ?
           AND status IN ('pending', 'retry_wait')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(&scope)
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if let Some(row) = existing {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
        let mut merged = serde_json::from_str::<Map<String, Value>>(&raw).unwrap_or_default();
        for (k, v) in patch {
            merged.insert(k, v);
        }
        let encoded = serde_json::to_string(&merged).map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE offline_outbox SET payload_json = ?, updated_at = ? WHERE seq = ?",
        )
        .bind(encoded)
        .bind(now_millis())
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::OwnerPatch,
        owner_type,
        owner_id,
        "",
        owner_id,
        &Value::Object(patch),
    )
    .await
}

pub async fn enqueue_owner_delete_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
) -> Result<(), String> {
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() {
        return Ok(());
    }
    let scope = owner_scope_key(owner_type, owner_id);
    let had_unpushed_create: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ? AND op_type = 'owner.create'
               AND status IN ('pending', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    // Drop all pending/retry_wait mutations for this owner and all its topics.
    sqlx::query(
        "DELETE FROM offline_outbox
         WHERE owner_type = ? AND owner_id = ?
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(owner_type)
    .bind(owner_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if had_unpushed_create {
        return Ok(());
    }

    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::OwnerDelete,
        owner_type,
        owner_id,
        "",
        owner_id,
        &json!({ "ownerId": owner_id }),
    )
    .await
}

pub async fn enqueue_avatar_upload_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    avatar_hash: &str,
    mime_type: &str,
) -> Result<(), String> {
    if !matches!(owner_type, "agent" | "group" | "user") || owner_id.is_empty() {
        return Ok(());
    }
    let scope = owner_scope_key(owner_type, owner_id);
    sqlx::query(
        "DELETE FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'avatar.upload'
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::AvatarUpload,
        owner_type,
        owner_id,
        "",
        owner_id,
        &json!({
            "ownerType": owner_type,
            "ownerId": owner_id,
            "avatarHash": avatar_hash,
            "mimeType": mime_type,
        }),
    )
    .await
}

pub async fn enqueue_topic_create_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    title: &str,
) -> Result<(), String> {
    if !key.is_valid() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::TopicCreate,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &json!({
            "topicId": key.topic_id,
            "title": title,
        }),
    )
    .await
}

pub async fn enqueue_topic_patch_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    patch: Map<String, Value>,
) -> Result<(), String> {
    if !key.is_valid() || patch.is_empty() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    let existing = sqlx::query(
        "SELECT seq, payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'topic.patch' AND target_id = ?
           AND status IN ('pending', 'retry_wait')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(&scope)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if let Some(row) = existing {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
        let mut merged = serde_json::from_str::<Map<String, Value>>(&raw).unwrap_or_default();
        for (k, v) in patch {
            merged.insert(k, v);
        }
        let encoded = serde_json::to_string(&merged).map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE offline_outbox SET payload_json = ?, updated_at = ? WHERE seq = ?",
        )
        .bind(encoded)
        .bind(now_millis())
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::TopicPatch,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &Value::Object(patch),
    )
    .await
}

pub async fn enqueue_topic_delete_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<(), String> {
    if !key.is_valid() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    let had_unpushed_create: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ? AND op_type IN ('topic.create', 'topic.branch')
               AND status IN ('pending', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "DELETE FROM offline_outbox
         WHERE scope_key = ? AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if had_unpushed_create {
        return Ok(());
    }

    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::TopicDelete,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &json!({ "topicId": key.topic_id }),
    )
    .await
}

pub async fn enqueue_topic_branch_in_tx(
    tx: &mut SqliteConnection,
    new_key: &TopicKey,
    source_topic_id: &str,
    up_to_msg_id: &str,
    title: &str,
) -> Result<(), String> {
    if !new_key.is_valid() || source_topic_id.is_empty() || up_to_msg_id.is_empty() {
        return Ok(());
    }
    let scope = topic_scope_key(new_key);
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::TopicBranch,
        &new_key.owner_type,
        &new_key.owner_id,
        &new_key.topic_id,
        &new_key.topic_id,
        &json!({
            "sourceTopicId": source_topic_id,
            "upToMsgId": up_to_msg_id,
            "newTopicId": new_key.topic_id,
            "title": title,
        }),
    )
    .await
}

pub async fn enqueue_topic_archive_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<(), String> {
    if !key.is_valid() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    sqlx::query(
        "DELETE FROM offline_outbox
         WHERE scope_key = ? AND op_type IN ('topic.archive', 'topic.unarchive')
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::TopicArchive,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &json!({ "topicId": key.topic_id }),
    )
    .await
}

pub async fn enqueue_topic_unarchive_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<(), String> {
    if !key.is_valid() {
        return Ok(());
    }
    let scope = topic_scope_key(key);
    sqlx::query(
        "DELETE FROM offline_outbox
         WHERE scope_key = ? AND op_type IN ('topic.archive', 'topic.unarchive')
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(&scope)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    insert_outbox_row_in_tx(
        tx,
        &scope,
        OutboxOpType::TopicUnarchive,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &json!({ "topicId": key.topic_id }),
    )
    .await
}

// ============================================================================
// Shield & Guard Queries (used by hub/apply.rs, topic_service.rs, backends)
// ============================================================================

pub async fn has_pending_owner_outbox(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
) -> Result<bool, String> {
    let scope = owner_scope_key(owner_type, owner_id);
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ?
               AND op_type IN ('owner.create', 'owner.patch', 'owner.delete')
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())
}

pub async fn has_pending_avatar_outbox(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
) -> Result<bool, String> {
    let scope = owner_scope_key(owner_type, owner_id);
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ?
               AND op_type = 'avatar.upload'
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())
}

pub async fn has_pending_topic_meta_outbox(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<bool, String> {
    let scope = topic_scope_key(key);
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ?
               AND op_type IN (
                   'topic.create', 'topic.patch', 'topic.delete',
                   'topic.branch', 'topic.archive', 'topic.unarchive'
               )
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())
}

pub async fn has_pending_topic_destructive_outbox(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<bool, String> {
    let scope = topic_scope_key(key);
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ?
               AND op_type IN ('messages.truncate_after', 'topic.delete', 'topic.branch')
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())
}

pub async fn pending_outbox_message_ids(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<HashSet<String>, String> {
    let scope = topic_scope_key(key);
    let rows = sqlx::query(
        "SELECT op_type, target_id, payload_json FROM offline_outbox
         WHERE scope_key = ?
           AND op_type IN ('message.patch', 'message.delete', 'attachment.set_hidden', 'attachment.delete')
           AND status IN ('pending', 'inflight', 'retry_wait')",
    )
    .bind(&scope)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let mut ids = HashSet::new();
    for row in rows {
        let op_type: String = row.try_get("op_type").map_err(|e| e.to_string())?;
        let target_id: String = row.try_get("target_id").map_err(|e| e.to_string())?;
        if !target_id.is_empty() {
            ids.insert(target_id);
        }
        if op_type == "message.delete" {
            let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(arr) = val.get("msgIds").and_then(Value::as_array) {
                    for id in arr.iter().filter_map(Value::as_str) {
                        if !id.is_empty() {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(ids)
}

pub async fn has_pending_topic_create_or_branch(
    pool: &SqlitePool,
    key: &TopicKey,
) -> Result<bool, String> {
    let scope = topic_scope_key(key);
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key = ?
               AND op_type IN ('topic.create', 'topic.branch')
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&scope)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

pub async fn pending_unarchived_or_deleted_topic_ids(
    pool: &SqlitePool,
    owner_type: &str,
    owner_id: &str,
) -> Result<HashSet<String>, String> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT topic_id FROM offline_outbox
         WHERE owner_type = ? AND owner_id = ?
           AND op_type IN ('topic.unarchive', 'topic.delete')
           AND status IN ('pending', 'inflight', 'retry_wait')",
    )
    .bind(owner_type)
    .bind(owner_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().collect())
}

/// Step 3 Q4-A helper: returns `true` when the topic & owner scopes contain ONLY
/// `attachment.upload` rows (or nothing at all), allowing safe fallback to
/// `LocalDirectBackend` if the network drops BEFORE `POST /hub/chat/submit`.
pub async fn scope_allows_pre_submit_local_fallback(
    pool: &SqlitePool,
    key: &TopicKey,
) -> Result<bool, String> {
    let o_scope = owner_scope_key(&key.owner_type, &key.owner_id);
    let t_scope = topic_scope_key(key);
    let has_non_upload: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM offline_outbox
             WHERE scope_key IN (?, ?)
               AND op_type <> 'attachment.upload'
               AND status IN ('pending', 'inflight', 'retry_wait')
         )",
    )
    .bind(&o_scope)
    .bind(&t_scope)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(!has_non_upload)
}

// ============================================================================
// OutboxEngine & Background Drainer
// ============================================================================

pub struct OutboxEngine {
    notify: Arc<Notify>,
    started: AtomicBool,
    scope_locks: DashMap<String, Arc<Mutex<()>>>,
    active_scopes: Mutex<HashSet<String>>,
    concurrency: Arc<Semaphore>,
}

impl Default for OutboxEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboxEngine {
    pub fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            started: AtomicBool::new(false),
            scope_locks: DashMap::new(),
            active_scopes: Mutex::new(HashSet::new()),
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_SCOPES)),
        }
    }

    pub fn notify(&self) {
        self.notify.notify_one();
    }

    fn scope_lock(&self, scope_key: &str) -> Arc<Mutex<()>> {
        self.scope_locks
            .entry(scope_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .value()
            .clone()
    }

    /// Reset any stale `inflight` rows left behind by a previous process crash.
    pub async fn reset_stale_inflight(db: &DbState) -> Result<u64, String> {
        let mut tx = db.write_transaction("hub.outbox.reset_inflight").await?;
        let res = sqlx::query(
            "UPDATE offline_outbox SET status = 'pending', updated_at = ? WHERE status = 'inflight'",
        )
        .bind(now_millis())
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(res.rows_affected())
    }

    /// Spawn the background `Notify`-driven drainer loop once.
    pub fn ensure_started(self: &Arc<Self>, app: AppHandle, hub: HubConnectionManager) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let engine = self.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(db) = app.try_state::<DbState>() {
                if let Err(err) = Self::reset_stale_inflight(db.inner()).await {
                    log::warn!("[HubOutbox] Failed to reset stale inflight rows: {err}");
                }
            }
            engine.drainer_loop(app, hub).await;
        });
    }

    async fn drainer_loop(self: Arc<Self>, app: AppHandle, hub: HubConnectionManager) {
        loop {
            let notified = self.notify.notified();
            if !hub.is_online().await {
                notified.await;
                continue;
            }
            let Some(db_state) = app.try_state::<DbState>() else {
                notified.await;
                continue;
            };
            let db = db_state.inner();
            let now = now_millis();

            let ready_scopes = match self.pick_ready_scopes(&db.pool, now).await {
                Ok(scopes) => scopes,
                Err(err) => {
                    log::warn!("[HubOutbox] Failed to scan ready scopes: {err}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };

            let mut spawned_any = false;
            for scope_key in ready_scopes {
                let Ok(permit) = self.concurrency.clone().try_acquire_owned() else {
                    break;
                };
                {
                    let mut active = self.active_scopes.lock().await;
                    if !active.insert(scope_key.clone()) {
                        drop(permit);
                        continue;
                    }
                }
                spawned_any = true;
                let engine = self.clone();
                let app_c = app.clone();
                let hub_c = hub.clone();
                tauri::async_runtime::spawn(async move {
                    let _permit = permit;
                    let _ = engine
                        .drain_single_scope(&app_c, &hub_c, &scope_key, false, None)
                        .await;
                    engine.active_scopes.lock().await.remove(&scope_key);
                    engine.notify.notify_one();
                });
            }

            if spawned_any {
                continue;
            }

            // Sleep until notified OR until the earliest retry_wait row becomes due.
            let next_retry: Option<i64> = sqlx::query_scalar(
                "SELECT MIN(next_retry_at) FROM offline_outbox WHERE status = 'retry_wait'",
            )
            .fetch_optional(&db.pool)
            .await
            .ok()
            .flatten();

            match next_retry {
                Some(ts) if ts > 0 => {
                    let wait_ms = (ts - now_millis()).clamp(50, MAX_BACKOFF_MS) as u64;
                    tokio::select! {
                        _ = notified => {}
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                    }
                }
                _ => {
                    notified.await;
                }
            }
        }
    }

    async fn pick_ready_scopes(
        &self,
        pool: &SqlitePool,
        now: i64,
    ) -> Result<Vec<String>, String> {
        let rows = sqlx::query(
            "SELECT scope_key, owner_type, owner_id, MIN(seq) AS first_seq
             FROM offline_outbox
             WHERE status = 'pending' OR (status = 'retry_wait' AND next_retry_at <= ?)
             GROUP BY scope_key
             ORDER BY first_seq ASC
             LIMIT 16",
        )
        .bind(now)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;

        let active = self.active_scopes.lock().await;
        let mut selected = Vec::new();
        for row in rows {
            let scope_key: String = row.try_get("scope_key").map_err(|e| e.to_string())?;
            if active.contains(&scope_key) {
                continue;
            }
            // Enforce owner-before-topic causality: do not pick `topic:<ot>:<oid>:*`
            // while `owner:<ot>:<oid>` still has pending/inflight/retry_wait items.
            if scope_key.starts_with("topic:") {
                let owner_type: String = row.try_get("owner_type").map_err(|e| e.to_string())?;
                let owner_id: String = row.try_get("owner_id").map_err(|e| e.to_string())?;
                let o_scope = owner_scope_key(&owner_type, &owner_id);
                let owner_busy: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                         SELECT 1 FROM offline_outbox
                         WHERE scope_key = ?
                           AND status IN ('pending', 'inflight', 'retry_wait')
                     )",
                )
                .bind(&o_scope)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string())?;
                if owner_busy {
                    continue;
                }
            }
            selected.push(scope_key);
            if selected.len() >= MAX_CONCURRENT_SCOPES {
                break;
            }
        }
        Ok(selected)
    }

    /// Pre-submit barrier: drain `owner:<type>:<id>` first, then `topic:<type>:<id>:<tid>`
    /// (ignoring backoff timers so interactive sends flush immediately).
    pub async fn flush_scope(
        self: &Arc<Self>,
        app: &AppHandle,
        hub: &HubConnectionManager,
        key: &TopicKey,
        cancel: &CancellationToken,
    ) -> Result<(), OutboxFlushError> {
        if cancel.is_cancelled() {
            return Err(OutboxFlushError::Cancelled);
        }
        let o_scope = owner_scope_key(&key.owner_type, &key.owner_id);
        self.drain_single_scope(app, hub, &o_scope, true, Some(cancel))
            .await?;
        if cancel.is_cancelled() {
            return Err(OutboxFlushError::Cancelled);
        }
        let t_scope = topic_scope_key(key);
        self.drain_single_scope(app, hub, &t_scope, true, Some(cancel))
            .await?;
        Ok(())
    }

    async fn drain_single_scope(
        self: &Arc<Self>,
        app: &AppHandle,
        hub: &HubConnectionManager,
        scope_key: &str,
        force_immediate: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), OutboxFlushError> {
        let Some(db_state) = app.try_state::<DbState>() else {
            return Err(OutboxFlushError::Other("数据库尚未初始化".to_string()));
        };
        let db = db_state.inner();

        // Zero-lock fast path: check read-only indexed existence before acquiring scope lock
        // or opening a SQLite `BEGIN IMMEDIATE` write transaction in `claim_next_row`.
        let has_work: bool = if force_immediate {
            sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM offline_outbox
                     WHERE scope_key = ? AND status IN ('pending', 'inflight', 'retry_wait')
                 )",
            )
            .bind(scope_key)
            .fetch_one(&db.pool)
            .await
            .unwrap_or(true)
        } else {
            sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM offline_outbox
                     WHERE scope_key = ?
                       AND (status = 'pending' OR (status = 'retry_wait' AND next_retry_at <= ?))
                 )",
            )
            .bind(scope_key)
            .bind(now_millis())
            .fetch_one(&db.pool)
            .await
            .unwrap_or(true)
        };
        if !has_work {
            return Ok(());
        }

        let lock = self.scope_lock(scope_key);
        let _guard = match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(OutboxFlushError::Cancelled),
                g = lock.lock() => g,
            },
            None => lock.lock().await,
        };

        let mut completed_any = false;
        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                if completed_any {
                    self.emit_status_changed(app, db).await;
                }
                return Err(OutboxFlushError::Cancelled);
            }

            let row = self
                .claim_next_row(db, scope_key, force_immediate)
                .await
                .map_err(OutboxFlushError::Other)?;
            let Some(row) = row else {
                if completed_any {
                    self.emit_status_changed(app, db).await;
                }
                return Ok(());
            };

            let Some(client) = hub.online_client().await else {
                let _ = self.requeue_pending(db, row.seq).await;
                if completed_any {
                    self.emit_status_changed(app, db).await;
                }
                return Err(OutboxFlushError::Offline(
                    "VChat 中枢当前未在线".to_string(),
                ));
            };

            // If this is `topic.branch`, ensure its source topic has no pending mutations first.
            if row.op_type == OutboxOpType::TopicBranch.as_str() {
                if let Ok(val) = serde_json::from_str::<Value>(&row.payload_json) {
                    if let Some(src_tid) = val.get("sourceTopicId").and_then(Value::as_str) {
                        if !src_tid.is_empty() && src_tid != row.topic_id {
                            let src_scope = topic_scope_key(&TopicKey::new(
                                &row.owner_type,
                                &row.owner_id,
                                src_tid,
                            ));
                            let src_has_pending: bool = sqlx::query_scalar(
                                "SELECT EXISTS(
                                     SELECT 1 FROM offline_outbox
                                     WHERE scope_key = ?
                                       AND status IN ('pending', 'retry_wait')
                                 )",
                            )
                            .bind(&src_scope)
                            .fetch_one(&db.pool)
                            .await
                            .unwrap_or(false);
                            if src_has_pending {
                                // Drain source topic scope before branching so edits/deletes are reflected.
                                let res = Box::pin(self.drain_single_scope(
                                    app,
                                    hub,
                                    &src_scope,
                                    force_immediate,
                                    cancel,
                                ))
                                .await;
                                if let Err(err) = res {
                                    let _ = self.requeue_pending(db, row.seq).await;
                                    if completed_any {
                                        self.emit_status_changed(app, db).await;
                                    }
                                    return Err(err);
                                }
                            }
                        }
                    }
                }
            }

            let exec_fut = self.execute_op(app, db, hub, &client, &row);
            let outcome = match cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => {
                        let _ = self.requeue_pending(db, row.seq).await;
                        if completed_any {
                            self.emit_status_changed(app, db).await;
                        }
                        return Err(OutboxFlushError::Cancelled);
                    }
                    res = exec_fut => res,
                },
                None => exec_fut.await,
            };

            match outcome {
                Ok(post_action) => {
                    self.complete_row(db, &row, post_action)
                        .await
                        .map_err(OutboxFlushError::Other)?;
                    completed_any = true;
                }
                Err(OpExecError::Reject(message)) => {
                    self.reject_row(app, db, hub, &row, &message)
                        .await
                        .map_err(OutboxFlushError::Other)?;
                    completed_any = false;
                    if force_immediate {
                        return Err(OutboxFlushError::Rejected(message));
                    }
                }
                Err(OpExecError::Retryable(message)) => {
                    if !hub.is_online().await {
                        let _ = self.requeue_pending(db, row.seq).await;
                        if completed_any {
                            self.emit_status_changed(app, db).await;
                        }
                        return Err(OutboxFlushError::Offline(message));
                    }
                    let next_retry = row.retry_count.saturating_add(1);
                    if next_retry >= MAX_ONLINE_RETRIES {
                        self.mark_dead_letter(app, db, &row, &message)
                            .await
                            .map_err(OutboxFlushError::Other)?;
                    } else {
                        let backoff = (INITIAL_BACKOFF_MS
                            .saturating_mul(1_i64 << next_retry.min(10)))
                        .min(MAX_BACKOFF_MS);
                        self.schedule_retry(db, row.seq, next_retry, now_millis() + backoff, &message)
                            .await
                            .map_err(OutboxFlushError::Other)?;
                        self.emit_status_changed(app, db).await;
                    }
                    return Err(OutboxFlushError::Offline(message));
                }
            }
        }
    }

    async fn claim_next_row(
        &self,
        db: &DbState,
        scope_key: &str,
        force_immediate: bool,
    ) -> Result<Option<OutboxRow>, String> {
        let mut tx = db.write_transaction("hub.outbox.claim").await?;
        let now = now_millis();
        let row = if force_immediate {
            sqlx::query(
                "SELECT seq, op_id, scope_key, op_type, owner_type, owner_id, topic_id,
                        target_id, payload_json, retry_count
                 FROM offline_outbox
                 WHERE scope_key = ? AND status IN ('pending', 'retry_wait')
                 ORDER BY seq ASC LIMIT 1",
            )
            .bind(scope_key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?
        } else {
            sqlx::query(
                "SELECT seq, op_id, scope_key, op_type, owner_type, owner_id, topic_id,
                        target_id, payload_json, retry_count
                 FROM offline_outbox
                 WHERE scope_key = ?
                   AND (status = 'pending' OR (status = 'retry_wait' AND next_retry_at <= ?))
                 ORDER BY seq ASC LIMIT 1",
            )
            .bind(scope_key)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?
        };

        let Some(row) = row else {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        };

        let claimed = OutboxRow {
            seq: row.try_get("seq").map_err(|e| e.to_string())?,
            op_id: row.try_get("op_id").map_err(|e| e.to_string())?,
            scope_key: row.try_get("scope_key").map_err(|e| e.to_string())?,
            op_type: row.try_get("op_type").map_err(|e| e.to_string())?,
            owner_type: row.try_get("owner_type").map_err(|e| e.to_string())?,
            owner_id: row.try_get("owner_id").map_err(|e| e.to_string())?,
            topic_id: row.try_get("topic_id").map_err(|e| e.to_string())?,
            target_id: row.try_get("target_id").map_err(|e| e.to_string())?,
            payload_json: row.try_get("payload_json").map_err(|e| e.to_string())?,
            retry_count: row.try_get("retry_count").map_err(|e| e.to_string())?,
        };

        sqlx::query("UPDATE offline_outbox SET status = 'inflight', updated_at = ? WHERE seq = ?")
            .bind(now)
            .bind(claimed.seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Some(claimed))
    }

    async fn requeue_pending(&self, db: &DbState, seq: i64) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.requeue").await?;
        sqlx::query(
            "UPDATE offline_outbox SET status = 'pending', updated_at = ?
             WHERE seq = ? AND status = 'inflight'",
        )
        .bind(now_millis())
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn schedule_retry(
        &self,
        db: &DbState,
        seq: i64,
        retry_count: i32,
        next_retry_at: i64,
        error: &str,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.retry").await?;
        sqlx::query(
            "UPDATE offline_outbox
             SET status = 'retry_wait', retry_count = ?, next_retry_at = ?,
                 last_error = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(retry_count)
        .bind(next_retry_at)
        .bind(error)
        .bind(now_millis())
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn complete_row(
        &self,
        db: &DbState,
        row: &OutboxRow,
        post: PostSuccessAction,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.complete").await?;
        sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
            .bind(row.seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        match post {
            PostSuccessAction::None => {}
            PostSuccessAction::MarkTopicRemoteCreated(key) => {
                // Immediately mark newly created topic as Hub-backed so online chat works without waiting for /hub/changes.
                sqlx::query(
                    "UPDATE topics
                     SET remote_msg_count = COALESCE(remote_msg_count, 0)
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            PostSuccessAction::MarkTopicBranched { key, msg_count } => {
                sqlx::query(
                    "UPDATE topics
                     SET remote_msg_count = ?, loaded_ranges_json = '[]', last_synced_seq = 0
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                )
                .bind(msg_count.max(0))
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            PostSuccessAction::MarkTopicArchived { key, archived_at } => {
                sqlx::query(
                    "UPDATE topics
                     SET is_archived = 1, archived_at = COALESCE(?, archived_at, ?)
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
                )
                .bind((archived_at > 0).then_some(archived_at))
                .bind(now_millis())
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn reject_row(
        &self,
        app: &AppHandle,
        db: &DbState,
        hub: &HubConnectionManager,
        row: &OutboxRow,
        message: &str,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.reject").await?;
        sqlx::query(
            "UPDATE offline_outbox
             SET status = 'rejected', last_error = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(message)
        .bind(now_millis())
        .bind(row.seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;

        let _ = app.emit(
            "vcp-hub-outbox-rejected",
            HubOutboxRejectedEvent {
                op_id: row.op_id.clone(),
                op_type: row.op_type.clone(),
                scope_key: row.scope_key.clone(),
                owner_type: row.owner_type.clone(),
                owner_id: row.owner_id.clone(),
                topic_id: row.topic_id.clone(),
                target_id: row.target_id.clone(),
                message: message.to_string(),
            },
        );
        self.emit_status_changed(app, db).await;

        // Bounce local state back to desktop authority via reconcile.
        let key = (!row.topic_id.is_empty())
            .then(|| TopicKey::new(&row.owner_type, &row.owner_id, &row.topic_id));
        hub.trigger_reconcile_after_rejection(app.clone(), key);
        Ok(())
    }

    async fn mark_dead_letter(
        &self,
        app: &AppHandle,
        db: &DbState,
        row: &OutboxRow,
        message: &str,
    ) -> Result<(), String> {
        let mut tx = db.write_transaction("hub.outbox.dead_letter").await?;
        sqlx::query(
            "UPDATE offline_outbox
             SET status = 'dead_letter', retry_count = ?, last_error = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(MAX_ONLINE_RETRIES)
        .bind(message)
        .bind(now_millis())
        .bind(row.seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        self.emit_status_changed(app, db).await;
        Ok(())
    }

    async fn execute_op(
        &self,
        app: &AppHandle,
        db: &DbState,
        hub: &HubConnectionManager,
        client: &super::client::HubClient,
        row: &OutboxRow,
    ) -> Result<PostSuccessAction, OpExecError> {
        let Some(op_type) = OutboxOpType::from_wire(&row.op_type) else {
            return Err(OpExecError::Reject(format!(
                "未知的 Outbox 操作类型: {}",
                row.op_type
            )));
        };
        let payload: Value = serde_json::from_str(&row.payload_json)
            .map_err(|e| OpExecError::Reject(format!("Outbox 载荷解析失败: {e}")))?;
        let key = TopicKey::new(&row.owner_type, &row.owner_id, &row.topic_id);

        match op_type {
            OutboxOpType::AttachmentUpload => {
                let hash = payload
                    .get("hash")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.target_id);
                let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                let mime = payload.get("mimeType").and_then(Value::as_str);
                match hub
                    .upload_cas_attachment(app, hash, name, mime, false)
                    .await
                {
                    Ok(_) => Ok(PostSuccessAction::None),
                    Err(err) => {
                        if err.contains("413")
                            || err.contains("415")
                            || err.contains("400")
                            || err.contains("SHA-256")
                            || err.contains("无法解析本地 CAS")
                        {
                            Err(OpExecError::Reject(err))
                        } else {
                            Err(OpExecError::Retryable(err))
                        }
                    }
                }
            }
            OutboxOpType::MessagePatch => {
                let msg_id = payload
                    .get("msgId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.target_id);
                let content = payload
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let updated_at = payload.get("updatedAt").and_then(Value::as_i64);
                client
                    .patch_message(&row.op_id, &key, msg_id, content, updated_at)
                    .await
                    .map(|_| PostSuccessAction::None)
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::MessageDelete => {
                let msg_ids: Vec<String> = payload
                    .get("msgIds")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if msg_ids.is_empty() {
                    return Ok(PostSuccessAction::None);
                }
                client
                    .delete_messages(&row.op_id, &key, &msg_ids)
                    .await
                    .map(|_| PostSuccessAction::None)
                    .or_else(|e| {
                        if e.is_not_found() {
                            Ok(PostSuccessAction::None)
                        } else {
                            Err(classify_client_error(e, true))
                        }
                    })
            }
            OutboxOpType::MessagesTruncateAfter => {
                let anchor_msg_id = payload
                    .get("anchorMsgId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.target_id);
                client
                    .truncate_after(&row.op_id, &key, anchor_msg_id)
                    .await
                    .map(|_| PostSuccessAction::None)
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::AttachmentSetHidden => {
                let msg_id = payload
                    .get("msgId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.target_id);
                let hash = payload.get("hash").and_then(Value::as_str).unwrap_or("");
                let order = payload
                    .get("attachmentOrder")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                let hidden = payload
                    .get("hidden")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                client
                    .set_attachment_hidden(&row.op_id, &key, msg_id, hash, hidden, order)
                    .await
                    .map(|_| PostSuccessAction::None)
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::AttachmentDelete => {
                let msg_id = payload
                    .get("msgId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.target_id);
                let hash = payload.get("hash").and_then(Value::as_str).unwrap_or("");
                let order = payload
                    .get("attachmentOrder")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                client
                    .delete_attachment(&row.op_id, &key, msg_id, hash, order)
                    .await
                    .map(|_| PostSuccessAction::None)
                    .or_else(|e| {
                        if e.is_not_found() {
                            Ok(PostSuccessAction::None)
                        } else {
                            Err(classify_client_error(e, true))
                        }
                    })
            }
            OutboxOpType::OwnerCreate => {
                let owner_id = payload
                    .get("ownerId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.owner_id);
                let name = payload.get("name").and_then(Value::as_str).unwrap_or(owner_id);
                let config = payload.get("config");
                client
                    .create_owner(&row.op_id, &row.owner_type, owner_id, name, config)
                    .await
                    .map(|_| PostSuccessAction::None)
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::OwnerPatch => client
                .patch_owner(&row.op_id, &row.owner_type, &row.owner_id, &payload)
                .await
                .map(|_| PostSuccessAction::None)
                .map_err(|e| classify_client_error(e, false)),
            OutboxOpType::OwnerDelete => client
                .delete_owner(&row.op_id, &row.owner_type, &row.owner_id)
                .await
                .map(|_| PostSuccessAction::None)
                .or_else(|e| {
                    if e.is_not_found() {
                        Ok(PostSuccessAction::None)
                    } else {
                        Err(classify_client_error(e, true))
                    }
                }),
            OutboxOpType::AvatarUpload => {
                // Read raw avatar bytes from `avatars` table on demand (keeps `offline_outbox` tiny).
                let avatar_row: Option<(String, Vec<u8>)> = sqlx::query_as(
                    "SELECT mime_type, image_data FROM avatars
                     WHERE owner_type = ? AND owner_id = ? AND deleted_at IS NULL",
                )
                .bind(&row.owner_type)
                .bind(&row.owner_id)
                .fetch_optional(&db.pool)
                .await
                .map_err(|e| OpExecError::Retryable(e.to_string()))?;
                let Some((mime_type, bytes)) = avatar_row else {
                    // Avatar removed locally before upload -> nothing to push.
                    return Ok(PostSuccessAction::None);
                };
                client
                    .upload_avatar(
                        &row.op_id,
                        &row.owner_type,
                        &row.owner_id,
                        &mime_type,
                        bytes,
                    )
                    .await
                    .map(|_| PostSuccessAction::None)
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::TopicCreate => {
                let topic_id = payload
                    .get("topicId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.topic_id);
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("新话题");
                client
                    .create_topic(&row.op_id, &row.owner_type, &row.owner_id, topic_id, title)
                    .await
                    .map(|_| {
                        PostSuccessAction::MarkTopicRemoteCreated(TopicKey::new(
                            &row.owner_type,
                            &row.owner_id,
                            topic_id,
                        ))
                    })
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::TopicPatch => client
                .patch_topic(&row.op_id, &key, &payload)
                .await
                .map(|_| PostSuccessAction::None)
                .map_err(|e| classify_client_error(e, false)),
            OutboxOpType::TopicDelete => client
                .delete_topic(&row.op_id, &key)
                .await
                .map(|_| PostSuccessAction::None)
                .or_else(|e| {
                    if e.is_not_found() {
                        Ok(PostSuccessAction::None)
                    } else {
                        Err(classify_client_error(e, true))
                    }
                }),
            OutboxOpType::TopicBranch => {
                let source_topic_id = payload
                    .get("sourceTopicId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let up_to_msg_id = payload
                    .get("upToMsgId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let new_topic_id = payload
                    .get("newTopicId")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.topic_id);
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("分支话题");
                client
                    .branch_topic(
                        &row.op_id,
                        &row.owner_type,
                        &row.owner_id,
                        source_topic_id,
                        up_to_msg_id,
                        new_topic_id,
                        title,
                    )
                    .await
                    .map(|resp| PostSuccessAction::MarkTopicBranched {
                        key: TopicKey::new(&row.owner_type, &row.owner_id, new_topic_id),
                        msg_count: resp.msg_count,
                    })
                    .map_err(|e| classify_client_error(e, false))
            }
            OutboxOpType::TopicArchive => client
                .archive_topic(&row.op_id, &key)
                .await
                .map(|resp| PostSuccessAction::MarkTopicArchived {
                    key,
                    archived_at: resp.archived_at,
                })
                .map_err(|e| classify_client_error(e, false)),
            OutboxOpType::TopicUnarchive => client
                .unarchive_topic(&row.op_id, &key)
                .await
                .map(|_| PostSuccessAction::None)
                .map_err(|e| classify_client_error(e, false)),
        }
    }

    pub async fn get_status(pool: &SqlitePool) -> Result<HubOutboxStatusDto, String> {
        let count_rows = sqlx::query(
            "SELECT status, COUNT(*) AS cnt FROM offline_outbox GROUP BY status",
        )
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut dto = HubOutboxStatusDto::default();
        for row in count_rows {
            let status: String = row.try_get("status").map_err(|e| e.to_string())?;
            let cnt = usize::try_from(row.try_get::<i64, _>("cnt").unwrap_or(0)).unwrap_or(0);
            match status.as_str() {
                "pending" => dto.pending_count = cnt,
                "inflight" => dto.inflight_count = cnt,
                "retry_wait" => dto.retry_wait_count = cnt,
                "rejected" => dto.rejected_count = cnt,
                "dead_letter" => dto.dead_letter_count = cnt,
                _ => {}
            }
        }
        if dto.rejected_count > 0 || dto.dead_letter_count > 0 {
            let items = sqlx::query(
                "SELECT op_id, scope_key, op_type, owner_type, owner_id, topic_id, target_id,
                        status, retry_count, last_error, created_at, updated_at
                 FROM offline_outbox
                 WHERE status IN ('rejected', 'dead_letter')
                 ORDER BY updated_at DESC, seq DESC
                 LIMIT 50",
            )
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
            for row in items {
                dto.rejected_items.push(HubOutboxItemDto {
                    op_id: row.try_get("op_id").map_err(|e| e.to_string())?,
                    scope_key: row.try_get("scope_key").map_err(|e| e.to_string())?,
                    op_type: row.try_get("op_type").map_err(|e| e.to_string())?,
                    owner_type: row.try_get("owner_type").map_err(|e| e.to_string())?,
                    owner_id: row.try_get("owner_id").map_err(|e| e.to_string())?,
                    topic_id: row.try_get("topic_id").map_err(|e| e.to_string())?,
                    target_id: row.try_get("target_id").map_err(|e| e.to_string())?,
                    status: row.try_get("status").map_err(|e| e.to_string())?,
                    retry_count: row.try_get("retry_count").map_err(|e| e.to_string())?,
                    last_error: row.try_get("last_error").map_err(|e| e.to_string())?,
                    created_at: row.try_get("created_at").map_err(|e| e.to_string())?,
                    updated_at: row.try_get("updated_at").map_err(|e| e.to_string())?,
                });
            }
        }
        Ok(dto)
    }

    pub async fn emit_status_changed(&self, app: &AppHandle, db: &DbState) {
        if let Ok(status) = Self::get_status(&db.pool).await {
            let _ = app.emit("vcp-hub-outbox-changed", &status);
        }
    }

    pub async fn clear_rejected(
        &self,
        app: &AppHandle,
        db: &DbState,
        op_id: Option<&str>,
    ) -> Result<HubOutboxStatusDto, String> {
        let mut tx = db.write_transaction("hub.outbox.clear_rejected").await?;
        match op_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                sqlx::query(
                    "DELETE FROM offline_outbox
                     WHERE op_id = ? AND status IN ('rejected', 'dead_letter')",
                )
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            None => {
                sqlx::query(
                    "DELETE FROM offline_outbox WHERE status IN ('rejected', 'dead_letter')",
                )
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        let status = Self::get_status(&db.pool).await?;
        let _ = app.emit("vcp-hub-outbox-changed", &status);
        Ok(status)
    }

    pub async fn retry_rejected(
        &self,
        app: &AppHandle,
        db: &DbState,
        op_id: Option<&str>,
    ) -> Result<HubOutboxStatusDto, String> {
        let mut tx = db.write_transaction("hub.outbox.retry_rejected").await?;
        let now = now_millis();
        match op_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                sqlx::query(
                    "UPDATE offline_outbox
                     SET status = 'pending', retry_count = 0, next_retry_at = 0,
                         last_error = NULL, updated_at = ?
                     WHERE op_id = ? AND status IN ('rejected', 'dead_letter')",
                )
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            None => {
                sqlx::query(
                    "UPDATE offline_outbox
                     SET status = 'pending', retry_count = 0, next_retry_at = 0,
                         last_error = NULL, updated_at = ?
                     WHERE status IN ('rejected', 'dead_letter')",
                )
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        let status = Self::get_status(&db.pool).await?;
        let _ = app.emit("vcp-hub-outbox-changed", &status);
        self.notify();
        Ok(status)
    }
}

enum PostSuccessAction {
    None,
    MarkTopicRemoteCreated(TopicKey),
    MarkTopicBranched { key: TopicKey, msg_count: i64 },
    MarkTopicArchived { key: TopicKey, archived_at: i64 },
}

enum OpExecError {
    Reject(String),
    Retryable(String),
}

fn classify_client_error(err: HubClientError, _is_idempotent_delete: bool) -> OpExecError {
    if err.is_retryable() {
        OpExecError::Retryable(err.to_string())
    } else if matches!(err, HubClientError::Unauthorized(_)) {
        // Auth failure pauses retry until token/reconnect changes instead of permanently discarding edits.
        OpExecError::Retryable(err.to_string())
    } else {
        OpExecError::Reject(err.to_string())
    }
}

// ============================================================================
// Tauri IPC Commands (registered in commands.rs)
// ============================================================================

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
    hub: State<'_, HubConnectionManager>,
    op_id: Option<String>,
) -> Result<HubOutboxStatusDto, String> {
    hub.outbox()
        .clear_rejected(&app, &db_state, op_id.as_deref())
        .await
}

#[tauri::command]
pub async fn hub_retry_rejected_outbox(
    app: AppHandle,
    db_state: State<'_, DbState>,
    hub: State<'_, HubConnectionManager>,
    op_id: Option<String>,
) -> Result<HubOutboxStatusDto, String> {
    hub.outbox()
        .retry_rejected(&app, &db_state, op_id.as_deref())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::hub::apply::tests::create_hub_test_db;

    #[tokio::test]
    async fn outbox_coalescing_for_messages_attachments_and_deletes() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        let hash = "a".repeat(64);

        let mut tx = db.write_transaction("test.outbox").await.unwrap();
        // Repeated attachment.upload dedups
        enqueue_attachment_upload_in_tx(&mut tx, &key, &hash, "a.png", Some("image/png"))
            .await
            .unwrap();
        enqueue_attachment_upload_in_tx(&mut tx, &key, &hash, "a.png", Some("image/png"))
            .await
            .unwrap();
        // Repeated message.patch collapses to latest
        enqueue_message_patch_in_tx(&mut tx, &key, "m1", "v1", 100)
            .await
            .unwrap();
        enqueue_message_patch_in_tx(&mut tx, &key, "m1", "v2", 200)
            .await
            .unwrap();
        // Repeated attachment.set_hidden collapses to latest bool
        enqueue_attachment_set_hidden_in_tx(&mut tx, &key, "m1", &hash, 0, true)
            .await
            .unwrap();
        enqueue_attachment_set_hidden_in_tx(&mut tx, &key, "m1", &hash, 0, false)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let status = OutboxEngine::get_status(&db.pool).await.unwrap();
        assert_eq!(status.pending_count, 3);

        // message.delete drops pending patch & set_hidden for m1
        let mut tx = db.write_transaction("test.outbox.del").await.unwrap();
        enqueue_message_delete_in_tx(&mut tx, &key, &["m1".to_string()])
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let ops: Vec<String> = sqlx::query_scalar(
            "SELECT op_type FROM offline_outbox ORDER BY seq ASC",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(ops, vec!["attachment.upload", "message.delete"]);
    }

    #[tokio::test]
    async fn outbox_unpushed_create_cancelled_by_delete_and_archive_coalesces() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t_new");

        let mut tx = db.write_transaction("test.outbox.topic").await.unwrap();
        enqueue_topic_create_in_tx(&mut tx, &key, "Draft").await.unwrap();
        let mut patch = Map::new();
        patch.insert("title".into(), json!("Renamed"));
        enqueue_topic_patch_in_tx(&mut tx, &key, patch).await.unwrap();
        enqueue_topic_delete_in_tx(&mut tx, &key).await.unwrap();
        tx.commit().await.unwrap();

        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM offline_outbox")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0, "deleting unpushed topic drops create+patch with zero ops left");

        let key2 = TopicKey::new("agent", "a1", "t_existing");
        let mut tx = db.write_transaction("test.outbox.archive").await.unwrap();
        enqueue_topic_archive_in_tx(&mut tx, &key2).await.unwrap();
        enqueue_topic_unarchive_in_tx(&mut tx, &key2).await.unwrap();
        tx.commit().await.unwrap();

        let ops: Vec<String> = sqlx::query_scalar("SELECT op_type FROM offline_outbox")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(ops, vec!["topic.unarchive"]);
    }
}
