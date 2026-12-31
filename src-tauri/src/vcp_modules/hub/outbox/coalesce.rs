//! Atomic `sqlx` Outbox enqueue & safe coalescing helpers.
//!
//! Hard redline: every `*_in_tx` helper executes inside the caller's `sqlx`
//! `DbWriteTransaction` (same transaction as the local business write) and NEVER
//! opens or nests a `rusqlite` connection.
//!
//! Patch coalescing (`owner.patch` / `topic.patch`) uses safe DELETE + tail INSERT
//! (only when the scope's current tail row is the same patch op) so causal order
//! is never inverted and stale `retry_count` / `retry_wait` backoff is never inherited.

use super::ops::{OutboxOpType, OutboxPayload};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::shield::{global_destructive_gen, owner_scope_key, topic_scope_key};
use crate::vcp_modules::hub::state::{TopicCacheState, TopicDbColumns};
use crate::vcp_modules::infra::utils::{is_valid_cas_hash, now_millis};
use crate::vcp_modules::topic_types::TopicKey;
use serde_json::{Map, Value};
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::collections::HashSet;

async fn insert_outbox_row_in_tx(
    tx: &mut SqliteConnection,
    scope_key: &str,
    owner_type: &str,
    owner_id: &str,
    topic_id: &str,
    target_id: &str,
    payload: &OutboxPayload,
) -> Result<(), String> {
    let op_type = payload.op_type();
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

    global_destructive_gen().bump_for_op(op_type.as_str(), owner_type, owner_id, topic_id);
    Ok(())
}

/// Deduped `attachment.upload` enqueue for committed user-message attachments.
pub async fn enqueue_attachment_upload_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    hash: &str,
    name: &str,
    mime_type: Option<&str>,
) -> Result<bool, String> {
    let normalized = hash.trim().to_ascii_lowercase();
    if !is_valid_cas_hash(&normalized) || !key.is_valid() {
        return Ok(false);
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
        return Ok(false);
    }
    let payload = OutboxPayload::AttachmentUpload {
        hash: normalized.clone(),
        name: name.to_string(),
        mime_type: mime_type.map(str::to_owned),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &normalized,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Coalesced `message.patch` enqueue (ONLY call when target has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_message_patch_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
    content: &str,
    updated_at: i64,
) -> Result<bool, String> {
    if !key.is_valid() || msg_id.is_empty() {
        return Ok(false);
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
    let payload = OutboxPayload::MessagePatch {
        msg_id: msg_id.to_string(),
        content: content.to_string(),
        updated_at,
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        msg_id,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Remove deleted/truncated local message IDs from any pending `turn.append`
/// rows in the same topic scope (deleting the row if its `msgIds` list empties).
pub async fn prune_pending_turn_append_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    removed_msg_ids: &[String],
) -> Result<bool, String> {
    if !key.is_valid() || removed_msg_ids.is_empty() {
        return Ok(false);
    }
    let removed: HashSet<&str> = removed_msg_ids.iter().map(String::as_str).collect();
    let scope = topic_scope_key(key);
    let rows = sqlx::query(
        "SELECT seq, payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'turn.append'
           AND status IN ('pending', 'retry_wait')
         ORDER BY seq ASC",
    )
    .bind(&scope)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let now = now_millis();
    let mut changed = false;
    for row in rows {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
        let Ok(OutboxPayload::TurnAppend {
            msg_ids,
            base_msg_id,
        }) = serde_json::from_str::<OutboxPayload>(&raw)
        else {
            continue;
        };
        let orig_len = msg_ids.len();
        let kept: Vec<String> = msg_ids
            .into_iter()
            .filter(|id| !removed.contains(id.as_str()))
            .collect();
        if kept.len() == orig_len {
            continue;
        }
        changed = true;
        if kept.is_empty() {
            sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
                .bind(seq)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            let next_target = kept[0].clone();
            let updated_payload = OutboxPayload::TurnAppend {
                msg_ids: kept,
                base_msg_id,
            };
            let encoded = serde_json::to_string(&updated_payload).map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE offline_outbox
                 SET target_id = ?, payload_json = ?, updated_at = ?
                 WHERE seq = ?",
            )
            .bind(next_target)
            .bind(encoded)
            .bind(now)
            .bind(seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(changed)
}

/// Enqueue a `turn.append` op referencing finalized local message IDs.
pub async fn enqueue_turn_append_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_ids: &[String],
    base_msg_id: Option<&str>,
) -> Result<bool, String> {
    if !key.is_valid() || msg_ids.is_empty() {
        return Ok(false);
    }
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(msg_ids.len());
    for id in msg_ids {
        let trimmed = id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            deduped.push(trimmed.to_string());
        }
    }
    if deduped.is_empty() {
        return Ok(false);
    }
    let scope = topic_scope_key(key);
    let target = deduped[0].clone();
    let payload = OutboxPayload::TurnAppend {
        msg_ids: deduped,
        base_msg_id: base_msg_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &target,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Enqueue finalized offline turn messages atomically inside `sqlx`, resolving `baseMsgId`
/// strictly from `TopicCacheState::tail_range()` (never an `Around`-only search island).
pub async fn enqueue_offline_turn_in_db(
    db: &DbState,
    key: &TopicKey,
    candidate_msg_ids: &[String],
) -> Result<bool, String> {
    if !key.is_valid() || candidate_msg_ids.is_empty() {
        return Ok(false);
    }
    let mut tx = db.write_transaction("hub.outbox.enqueue_turn").await?;
    let scope = topic_scope_key(key);

    let mut already_queued = HashSet::new();
    let existing_rows: Vec<String> = sqlx::query_scalar(
        "SELECT payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'turn.append'
           AND status IN ('pending', 'inflight', 'retry_wait')",
    )
    .bind(&scope)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for raw in existing_rows {
        if let Ok(OutboxPayload::TurnAppend { msg_ids, .. }) =
            serde_json::from_str::<OutboxPayload>(&raw)
        {
            for id in msg_ids {
                already_queued.insert(id);
            }
        }
    }

    let mut seen = HashSet::new();
    let mut to_enqueue = Vec::with_capacity(candidate_msg_ids.len());
    for raw_id in candidate_msg_ids {
        let id = raw_id.trim();
        if id.is_empty() || already_queued.contains(id) || !seen.insert(id.to_string()) {
            continue;
        }
        let is_live_unsynced: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                   AND deleted_at IS NULL AND remote_ordinal IS NULL
             )",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if is_live_unsynced {
            to_enqueue.push(id.to_string());
        }
    }

    if to_enqueue.is_empty() {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(false);
    }

    let topic_row = sqlx::query(
        "SELECT remote_msg_count, remote_epoch, remote_reset_seq, last_synced_seq,
                tail_lo, tail_seq, around_lo, around_hi
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let tail_seg = topic_row.and_then(|row| {
        let remote_msg_count: Option<i64> = row.try_get("remote_msg_count").ok().flatten();
        let remote_count = remote_msg_count?;
        let state = TopicCacheState::from_db(TopicDbColumns {
            remote_msg_count: remote_count,
            remote_epoch: row.try_get("remote_epoch").unwrap_or_default(),
            remote_reset_seq: row.try_get("remote_reset_seq").unwrap_or(0),
            last_synced_seq: row.try_get("last_synced_seq").unwrap_or(0),
            tail_lo: row.try_get("tail_lo").ok().flatten(),
            tail_seq: row.try_get("tail_seq").unwrap_or(0),
            around_lo: row.try_get("around_lo").ok().flatten(),
            around_hi: row.try_get("around_hi").ok().flatten(),
        });
        state.tail_range()
    });

    let base_msg_id: Option<String> = match tail_seg {
        Some(tail) => sqlx::query_scalar(
            "SELECT msg_id FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND deleted_at IS NULL
               AND remote_ordinal BETWEEN ? AND ?
             ORDER BY remote_ordinal DESC
             LIMIT 1",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(tail.lo)
        .bind(tail.hi)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?,
        None => None,
    };

    let enqueued =
        enqueue_turn_append_in_tx(&mut tx, key, &to_enqueue, base_msg_id.as_deref()).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(enqueued)
}

/// Coalesced `message.delete` enqueue for messages with `remote_ordinal IS NOT NULL`.
pub async fn enqueue_message_delete_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    remote_msg_ids: &[String],
) -> Result<bool, String> {
    if !key.is_valid() || remote_msg_ids.is_empty() {
        return Ok(false);
    }
    prune_pending_turn_append_in_tx(tx, key, remote_msg_ids).await?;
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
    let payload = OutboxPayload::MessageDelete {
        msg_ids: remote_msg_ids.to_vec(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        target,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Coalesced `messages.truncate_after` enqueue (ONLY call when anchor has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_messages_truncate_after_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    anchor_msg_id: &str,
    deleted_msg_ids: &[String],
) -> Result<bool, String> {
    if !key.is_valid() || anchor_msg_id.is_empty() {
        return Ok(false);
    }
    prune_pending_turn_append_in_tx(tx, key, deleted_msg_ids).await?;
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
    let payload = OutboxPayload::MessagesTruncateAfter {
        anchor_msg_id: anchor_msg_id.to_string(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        anchor_msg_id,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Coalesced `attachment.set_hidden` enqueue (ONLY call when message has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_attachment_set_hidden_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
    hash: &str,
    attachment_order: i32,
    hidden: bool,
) -> Result<bool, String> {
    let normalized_hash = hash.trim().to_ascii_lowercase();
    if !key.is_valid() || msg_id.is_empty() || !is_valid_cas_hash(&normalized_hash) {
        return Ok(false);
    }
    let scope = topic_scope_key(key);
    delete_matching_set_hidden_in_tx(tx, &scope, msg_id, &normalized_hash, attachment_order)
        .await?;
    let payload = OutboxPayload::AttachmentSetHidden {
        msg_id: msg_id.to_string(),
        hash: normalized_hash,
        attachment_order,
        hidden,
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        msg_id,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Coalesced `attachment.delete` enqueue (ONLY call when message has `remote_ordinal IS NOT NULL`).
pub async fn enqueue_attachment_delete_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
    hash: &str,
    attachment_order: i32,
) -> Result<bool, String> {
    let normalized_hash = hash.trim().to_ascii_lowercase();
    if !key.is_valid() || msg_id.is_empty() || !is_valid_cas_hash(&normalized_hash) {
        return Ok(false);
    }
    let scope = topic_scope_key(key);
    delete_matching_set_hidden_in_tx(tx, &scope, msg_id, &normalized_hash, attachment_order)
        .await?;
    let payload = OutboxPayload::AttachmentDelete {
        msg_id: msg_id.to_string(),
        hash: normalized_hash,
        attachment_order,
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        msg_id,
        &payload,
    )
    .await?;
    Ok(true)
}

async fn delete_matching_set_hidden_in_tx(
    tx: &mut SqliteConnection,
    scope: &str,
    msg_id: &str,
    normalized_hash: &str,
    attachment_order: i32,
) -> Result<(), String> {
    let existing = sqlx::query(
        "SELECT seq, payload_json FROM offline_outbox
         WHERE scope_key = ? AND op_type = 'attachment.set_hidden' AND target_id = ?
           AND status IN ('pending', 'retry_wait')",
    )
    .bind(scope)
    .bind(msg_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for row in existing {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
        if let Ok(OutboxPayload::AttachmentSetHidden {
            hash,
            attachment_order: ord,
            ..
        }) = serde_json::from_str::<OutboxPayload>(&raw)
        {
            if hash.eq_ignore_ascii_case(normalized_hash) && ord == attachment_order {
                sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
                    .bind(seq)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

pub async fn enqueue_owner_create_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    name: &str,
    config: Value,
) -> Result<bool, String> {
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() {
        return Ok(false);
    }
    let scope = owner_scope_key(owner_type, owner_id);
    let payload = OutboxPayload::OwnerCreate {
        owner_id: owner_id.to_string(),
        name: name.to_string(),
        config,
    };
    insert_outbox_row_in_tx(tx, &scope, owner_type, owner_id, "", owner_id, &payload).await?;
    Ok(true)
}

/// Safe tail coalescing for `owner.patch`: if the current tail pending/retry_wait row in
/// this owner scope is an `owner.patch`, merge patches, DELETE the old row, and INSERT a
/// fresh pending row at the tail (preserving causal order and resetting any dirty retry state).
pub async fn enqueue_owner_patch_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    patch: Map<String, Value>,
) -> Result<bool, String> {
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() || patch.is_empty() {
        return Ok(false);
    }
    let scope = owner_scope_key(owner_type, owner_id);
    let tail = sqlx::query(
        "SELECT seq, op_type, target_id, payload_json FROM offline_outbox
         WHERE scope_key = ? AND status IN ('pending', 'retry_wait')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(&scope)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let mut merged = Map::new();
    if let Some(row) = tail {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let op_type: String = row.try_get("op_type").map_err(|e| e.to_string())?;
        let target_id: String = row.try_get("target_id").map_err(|e| e.to_string())?;
        if op_type == OutboxOpType::OwnerPatch.as_str() && target_id == owner_id {
            let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
            if let Ok(OutboxPayload::OwnerPatch { patch: prev }) =
                serde_json::from_str::<OutboxPayload>(&raw)
            {
                merged = prev;
            }
            sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
                .bind(seq)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    for (k, v) in patch {
        merged.insert(k, v);
    }

    let payload = OutboxPayload::OwnerPatch { patch: merged };
    insert_outbox_row_in_tx(tx, &scope, owner_type, owner_id, "", owner_id, &payload).await?;
    Ok(true)
}

pub async fn enqueue_owner_delete_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
) -> Result<bool, String> {
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() {
        return Ok(false);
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
        global_destructive_gen().bump_for_op(
            OutboxOpType::OwnerDelete.as_str(),
            owner_type,
            owner_id,
            "",
        );
        return Ok(false);
    }

    let payload = OutboxPayload::OwnerDelete {
        owner_id: owner_id.to_string(),
    };
    insert_outbox_row_in_tx(tx, &scope, owner_type, owner_id, "", owner_id, &payload).await?;
    Ok(true)
}

pub async fn enqueue_avatar_upload_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    avatar_hash: &str,
    mime_type: &str,
) -> Result<bool, String> {
    if !matches!(owner_type, "agent" | "group" | "user") || owner_id.is_empty() {
        return Ok(false);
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
    let payload = OutboxPayload::AvatarUpload {
        owner_type: owner_type.to_string(),
        owner_id: owner_id.to_string(),
        avatar_hash: avatar_hash.to_string(),
        mime_type: mime_type.to_string(),
    };
    insert_outbox_row_in_tx(tx, &scope, owner_type, owner_id, "", owner_id, &payload).await?;
    Ok(true)
}

pub async fn enqueue_topic_create_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    title: &str,
) -> Result<bool, String> {
    if !key.is_valid() {
        return Ok(false);
    }
    let scope = topic_scope_key(key);
    let payload = OutboxPayload::TopicCreate {
        topic_id: key.topic_id.clone(),
        title: title.to_string(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &payload,
    )
    .await?;
    Ok(true)
}

/// Safe tail coalescing for `topic.patch`: merges ONLY into an immediately preceding tail
/// `topic.patch` via DELETE + tail INSERT so causal order relative to `topic.archive` /
/// `topic.unarchive` / `turn.append` is never inverted and retry state is reset cleanly.
pub async fn enqueue_topic_patch_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    patch: Map<String, Value>,
) -> Result<bool, String> {
    if !key.is_valid() || patch.is_empty() {
        return Ok(false);
    }
    let scope = topic_scope_key(key);
    let tail = sqlx::query(
        "SELECT seq, op_type, target_id, payload_json FROM offline_outbox
         WHERE scope_key = ? AND status IN ('pending', 'retry_wait')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(&scope)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let mut merged = Map::new();
    if let Some(row) = tail {
        let seq: i64 = row.try_get("seq").map_err(|e| e.to_string())?;
        let op_type: String = row.try_get("op_type").map_err(|e| e.to_string())?;
        let target_id: String = row.try_get("target_id").map_err(|e| e.to_string())?;
        if op_type == OutboxOpType::TopicPatch.as_str() && target_id == key.topic_id {
            let raw: String = row.try_get("payload_json").map_err(|e| e.to_string())?;
            if let Ok(OutboxPayload::TopicPatch { patch: prev }) =
                serde_json::from_str::<OutboxPayload>(&raw)
            {
                merged = prev;
            }
            sqlx::query("DELETE FROM offline_outbox WHERE seq = ?")
                .bind(seq)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    for (k, v) in patch {
        merged.insert(k, v);
    }

    let payload = OutboxPayload::TopicPatch { patch: merged };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &payload,
    )
    .await?;
    Ok(true)
}

pub async fn enqueue_topic_delete_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<bool, String> {
    if !key.is_valid() {
        return Ok(false);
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
        global_destructive_gen().bump_for_op(
            OutboxOpType::TopicDelete.as_str(),
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
        );
        return Ok(false);
    }

    let payload = OutboxPayload::TopicDelete {
        topic_id: key.topic_id.clone(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &payload,
    )
    .await?;
    Ok(true)
}

pub async fn enqueue_topic_branch_in_tx(
    tx: &mut SqliteConnection,
    new_key: &TopicKey,
    source_topic_id: &str,
    up_to_msg_id: &str,
    title: &str,
) -> Result<bool, String> {
    if !new_key.is_valid() || source_topic_id.is_empty() || up_to_msg_id.is_empty() {
        return Ok(false);
    }
    let scope = topic_scope_key(new_key);
    let payload = OutboxPayload::TopicBranch {
        source_topic_id: source_topic_id.to_string(),
        up_to_msg_id: up_to_msg_id.to_string(),
        new_topic_id: new_key.topic_id.clone(),
        title: title.to_string(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &new_key.owner_type,
        &new_key.owner_id,
        &new_key.topic_id,
        &new_key.topic_id,
        &payload,
    )
    .await?;
    Ok(true)
}

pub async fn enqueue_topic_archive_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<bool, String> {
    if !key.is_valid() {
        return Ok(false);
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
    let payload = OutboxPayload::TopicArchive {
        topic_id: key.topic_id.clone(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &payload,
    )
    .await?;
    Ok(true)
}

pub async fn enqueue_topic_unarchive_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<bool, String> {
    if !key.is_valid() {
        return Ok(false);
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
    let payload = OutboxPayload::TopicUnarchive {
        topic_id: key.topic_id.clone(),
    };
    insert_outbox_row_in_tx(
        tx,
        &scope,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &key.topic_id,
        &payload,
    )
    .await?;
    Ok(true)
}

// ============================================================================
// Read-Only Outbox Queries (used by runtime / ports)
// ============================================================================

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

/// Returns `true` when the topic & owner scopes contain ONLY `attachment.upload` rows
/// (or nothing at all), allowing safe fallback to `LocalDirectBackend` if network drops
/// BEFORE `POST /hub/chat/submit`.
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

/// Snapshot of active (`pending` / `inflight` / `retry_wait`) Outbox scopes serialized as
/// collision-free JSON string arrays for `json_each` filtering during soft-delete physical GC.
#[derive(Debug, Clone)]
pub struct ActiveOutboxProtection {
    /// `"{owner_type}:{owner_id}"` entries for owners with ANY active outbox row.
    pub any_owner_keys_json: String,
    /// `"{owner_type}:{owner_id}"` entries for owners with an owner-level (`topic_id = ''`) active outbox row.
    pub owner_level_keys_json: String,
    /// `"{owner_type}:{len(owner_id)}:{owner_id}:{topic_id}"` entries for topic-level (`topic_id <> ''`) active outbox rows.
    pub topic_level_keys_json: String,
    pub is_empty: bool,
}

pub async fn active_outbox_protection_in_tx(
    tx: &mut SqliteConnection,
) -> Result<ActiveOutboxProtection, String> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT DISTINCT owner_type, owner_id, topic_id
         FROM offline_outbox
         WHERE status IN ('pending', 'inflight', 'retry_wait')",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    if rows.is_empty() {
        return Ok(ActiveOutboxProtection {
            any_owner_keys_json: "[]".to_string(),
            owner_level_keys_json: "[]".to_string(),
            topic_level_keys_json: "[]".to_string(),
            is_empty: true,
        });
    }

    let mut any_owners = HashSet::new();
    let mut owner_level = HashSet::new();
    let mut topic_level = HashSet::new();

    for (owner_type, owner_id, topic_id) in rows {
        let owner_key = format!("{owner_type}:{owner_id}");
        any_owners.insert(owner_key.clone());
        if topic_id.is_empty() {
            owner_level.insert(owner_key);
        } else {
            topic_level.insert(format!(
                "{owner_type}:{}:{owner_id}:{topic_id}",
                owner_id.chars().count()
            ));
        }
    }

    Ok(ActiveOutboxProtection {
        any_owner_keys_json: serde_json::to_string(&any_owners).map_err(|e| e.to_string())?,
        owner_level_keys_json: serde_json::to_string(&owner_level).map_err(|e| e.to_string())?,
        topic_level_keys_json: serde_json::to_string(&topic_level).map_err(|e| e.to_string())?,
        is_empty: false,
    })
}
