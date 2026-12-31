//! D4-A Offline Continuation Fork: when `turn.append` hits `409 topic_archived`
//! or `404 topic_not_found`, creates a deterministic fork topic, replays the turn
//! with 422 attachment self-heal, migrates all remaining local messages + pending
//! message-level Outbox ops atomically inside `sqlx`, and persists canonical
//! `TopicCacheState` columns via `decide_topic_transition`.

use super::turn_append::build_turn_attachment_hints;
use super::{classify_client_error, OpExecError, OutboxPayload, OutboxRow, PostSuccessAction};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::outbox::coalesce::{
    enqueue_message_delete_in_tx, enqueue_message_patch_in_tx,
};
use crate::vcp_modules::hub::shield::topic_scope_key;
use crate::vcp_modules::hub::state::{
    decide_topic_transition, OrdinalRange, TopicCacheState, TopicTransitionDecision,
    TopicTransitionEvent, WatermarkVersion,
};
use crate::vcp_modules::hub::transport::{HubAttachmentCoordinator, HubClient};
use crate::vcp_modules::hub::types::{
    HubForkAppendRequest, HubTurnAppendRequest, HubTurnAppendResponse,
};
use crate::vcp_modules::infra::utils::now_millis;
use crate::vcp_modules::topic_types::{recompute_topic_activity, TopicKey};
use sqlx::{Row, SqliteConnection};
use std::collections::{HashMap, HashSet};
use tauri::AppHandle;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_continuation_fork(
    app: &AppHandle,
    db: &DbState,
    attachments: &HubAttachmentCoordinator,
    client: &HubClient,
    hub_epoch: &str,
    row: &OutboxRow,
    source_key: &TopicKey,
    req: &HubTurnAppendRequest,
    materialized_ids: &[String],
    sent_snapshots: HashMap<String, i64>,
    reason: &str,
) -> Result<PostSuccessAction, OpExecError> {
    let orig_title: String = sqlx::query_scalar(
        "SELECT title FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .fetch_optional(&db.pool)
    .await
    .ok()
    .flatten()
    .map(|t: String| t.trim().to_string())
    .filter(|t| !t.is_empty())
    .unwrap_or_else(|| "对话".to_string());

    let base_title = orig_title
        .strip_suffix(" · 离线续聊")
        .unwrap_or(&orig_title)
        .trim();
    let fork_title = format!(
        "{} · 离线续聊",
        if base_title.is_empty() {
            "对话"
        } else {
            base_title
        }
    );

    // Single atomic `POST /hub/topics/fork-append` call keyed by `row.op_id`
    // (eliminating two-step orphan `"xxx · 离线续聊"` topics on partial failure).
    let fork_req = HubForkAppendRequest {
        owner_type: source_key.owner_type.clone(),
        owner_id: source_key.owner_id.clone(),
        title: fork_title.clone(),
        messages: req.messages.clone(),
    };
    let hints = build_turn_attachment_hints(req);
    let fork_resp = attachments
        .run_with_heal(app, db, client, Some(hub_epoch), &hints, || {
            client.fork_append_topic(&row.op_id, &fork_req)
        })
        .await
        .map_err(classify_client_error)?;

    let actual_fork_topic_id = fork_resp.topic_id.trim().to_string();
    if actual_fork_topic_id.is_empty() {
        return Err(OpExecError::Retryable(
            "桌面端续聊分叉响应缺少新话题 ID".to_string(),
        ));
    }
    let fork_key = TopicKey::new(
        &source_key.owner_type,
        &source_key.owner_id,
        &actual_fork_topic_id,
    );

    let resp = HubTurnAppendResponse {
        ok: fork_resp.ok,
        mutated: true,
        replayed: !fork_resp.created,
        revision: fork_resp.revision,
        hub_epoch: fork_resp.hub_epoch,
        history_reset_seq: fork_resp.history_reset_seq,
        remote_msg_count: fork_resp.remote_msg_count,
        topic_seq: fork_resp.topic_seq,
        assigned_ordinals: fork_resp.assigned_ordinals,
    };

    Ok(PostSuccessAction::CommitContinuationFork {
        source_key: source_key.clone(),
        fork_key,
        fork_title,
        reason: reason.to_string(),
        migrated_msg_ids: materialized_ids.to_vec(),
        resp,
        sent_snapshots,
    })
}

/// Pure `sqlx` helper (never calls `rusqlite` inside a `sqlx` write tx!) to purge cached
/// remote rows when the source topic no longer exists on Desktop (`reason == "topic_not_found"`).
async fn purge_remote_messages_in_sqlx_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<(), String> {
    // Relies on `ON DELETE CASCADE` for `render_cache`, `message_attachments`,
    // `message_live_references`, and `after_messages_physical_delete` trigger for `messages_fts`.
    sqlx::query(
        "DELETE FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
           AND NOT EXISTS (
               SELECT 1 FROM active_generations ag
               WHERE ag.owner_type = messages.owner_type
                 AND ag.owner_id = messages.owner_id
                 AND ag.topic_id = messages.topic_id
                 AND ag.msg_id = messages.msg_id
           )",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("清理源话题远端缓存消息失败: {e}"))?;
    Ok(())
}

/// Commit a continuation fork atomically inside the `sqlx` Outbox completion transaction:
/// 1. Compute canonical watermark columns through `state::watermark::decide_topic_transition`;
/// 2. Move migrated + any remaining local unsynced messages (plus render_cache, attachments,
///    live refs, FTS) into `fork_key`;
/// 3. Retarget ALL remaining pending/retry_wait message-level Outbox ops on `source_scope`
///    (`turn.append`, `attachment.upload`, `message.patch`, `message.delete`,
///    `messages.truncate_after`, `attachment.set_hidden`, `attachment.delete`) onto `fork_scope`;
/// 4. Archive or soft-delete `source_key` if empty, returning `(migrated_count, source_soft_deleted)`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn commit_continuation_fork_in_tx(
    tx: &mut SqliteConnection,
    source_key: &TopicKey,
    fork_key: &TopicKey,
    fork_title: &str,
    reason: &str,
    migrated_msg_ids: &[String],
    resp: &HubTurnAppendResponse,
    sent_snapshots: &HashMap<String, i64>,
) -> Result<(usize, bool), String> {
    let now = now_millis();
    let ordinal_map: HashMap<&str, i64> = resp
        .assigned_ordinals
        .iter()
        .filter(|a| a.ordinal >= 0)
        .map(|a| (a.msg_id.as_str(), a.ordinal))
        .collect();

    let min_ord = resp
        .assigned_ordinals
        .iter()
        .filter(|a| a.ordinal >= 0)
        .map(|a| a.ordinal)
        .min();
    let max_ord = resp
        .assigned_ordinals
        .iter()
        .filter(|a| a.ordinal >= 0)
        .map(|a| a.ordinal)
        .max();
    let remote_count = resp
        .remote_msg_count
        .max(max_ord.map_or(0, |hi| hi.saturating_add(1)));
    let assigned_range = min_ord
        .zip(max_ord)
        .and_then(|(lo, hi)| OrdinalRange::new(lo, hi));
    let incoming_version = if !resp.hub_epoch.trim().is_empty() || resp.history_reset_seq > 0 {
        Some(WatermarkVersion::new(
            &resp.hub_epoch,
            resp.history_reset_seq,
        ))
    } else {
        None
    };
    let topic_seq = resp.topic_seq.max(0);

    let empty_fork = TopicCacheState::Empty {
        version: WatermarkVersion::unanchored(),
        remote_count: 0,
    };
    let fork_state = match decide_topic_transition(
        &empty_fork,
        TopicTransitionEvent::LocalContinuationFork {
            version: incoming_version,
            remote_count,
            topic_seq,
            remote_change_seq: 0,
            assigned_range,
            is_new_fork_topic: true,
        },
    ) {
        TopicTransitionDecision::Apply { next_state, .. } => next_state,
        _ => empty_fork,
    };
    let fork_cols = fork_state.to_db();

    sqlx::query(
        "INSERT INTO topics (
            owner_type, owner_id, topic_id, title, created_at, updated_at,
            last_message_updated_at, unread, unread_count, msg_count,
            deleted_at,
            remote_msg_count, remote_last_message_at, remote_epoch, remote_reset_seq,
            remote_change_seq, last_synced_seq, tail_lo, tail_seq, around_lo, around_hi,
            is_archived, archived_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, 0, 0, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL)
         ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
            title = excluded.title,
            updated_at = MAX(topics.updated_at, excluded.updated_at),
            deleted_at = NULL,
            remote_msg_count = excluded.remote_msg_count,
            remote_epoch = CASE WHEN excluded.remote_epoch <> '' THEN excluded.remote_epoch ELSE topics.remote_epoch END,
            remote_reset_seq = excluded.remote_reset_seq,
            remote_change_seq = MAX(topics.remote_change_seq, excluded.remote_change_seq),
            last_synced_seq = excluded.last_synced_seq,
            tail_lo = excluded.tail_lo,
            tail_seq = excluded.tail_seq,
            around_lo = excluded.around_lo,
            around_hi = excluded.around_hi,
            is_archived = 0,
            archived_at = NULL",
    )
    .bind(&fork_key.owner_type)
    .bind(&fork_key.owner_id)
    .bind(&fork_key.topic_id)
    .bind(fork_title)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(fork_cols.remote_msg_count)
    .bind(fork_cols.remote_msg_count)
    .bind(now)
    .bind(&fork_cols.remote_epoch)
    .bind(fork_cols.remote_reset_seq)
    .bind(topic_seq)
    .bind(fork_cols.last_synced_seq)
    .bind(fork_cols.tail_lo)
    .bind(fork_cols.tail_seq)
    .bind(fork_cols.around_lo)
    .bind(fork_cols.around_hi)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("创建续聊分支话题失败: {e}"))?;

    // Collect `migrated_msg_ids` plus any other unsynced local messages sitting in `source_key`.
    let mut all_migrate_ids = Vec::new();
    let mut migrated_set = HashSet::new();
    for id in migrated_msg_ids {
        if migrated_set.insert(id.clone()) {
            all_migrate_ids.push(id.clone());
        }
    }
    let extra_local_ids: Vec<String> = sqlx::query_scalar(
        "SELECT msg_id FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
           AND sync_origin = 'local' AND remote_ordinal IS NULL AND deleted_at IS NULL
         ORDER BY timestamp ASC, msg_id ASC",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for id in extra_local_ids {
        if migrated_set.insert(id.clone()) {
            all_migrate_ids.push(id);
        }
    }

    let mut migrated_count = 0usize;
    let mut deleted_in_flight: Vec<String> = Vec::new();
    let mut patched_in_flight: Vec<(String, String, i64)> = Vec::new();

    for msg_id in &all_migrate_ids {
        let assigned_ord = ordinal_map.get(msg_id.as_str()).copied();
        let next_origin = if assigned_ord.is_some() {
            "hub"
        } else {
            "local"
        };

        if let Some(ord) = assigned_ord {
            sqlx::query(
                "DELETE FROM messages
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
                   AND remote_ordinal = ? AND msg_id <> ?",
            )
            .bind(&fork_key.owner_type)
            .bind(&fork_key.owner_id)
            .bind(&fork_key.topic_id)
            .bind(ord)
            .bind(msg_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }

        let inserted: Option<(i64, String, i64)> = sqlx::query_as(
            "INSERT INTO messages (
                owner_type, owner_id, topic_id, msg_id, role, name, agent_id, content, timestamp,
                is_group_message, group_id, finish_reason, content_hash, created_at, updated_at,
                deleted_at, sync_origin, remote_ordinal
             )
             SELECT
                owner_type, owner_id, ?, msg_id, role, name, agent_id, content, timestamp,
                is_group_message, group_id, finish_reason, content_hash, created_at, updated_at,
                NULL, ?, ?
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
               AND deleted_at IS NULL
             ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
                sync_origin = excluded.sync_origin,
                remote_ordinal = COALESCE(excluded.remote_ordinal, messages.remote_ordinal),
                deleted_at = NULL
             RETURNING rowid, content, updated_at",
        )
        .bind(&fork_key.topic_id)
        .bind(next_origin)
        .bind(assigned_ord)
        .bind(&source_key.owner_type)
        .bind(&source_key.owner_id)
        .bind(&source_key.topic_id)
        .bind(msg_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| format!("迁移续聊消息({msg_id})失败: {e}"))?;

        let Some((new_rowid, content, cur_updated_at)) = inserted else {
            if assigned_ord.is_some() {
                let was_soft_deleted: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                         SELECT 1 FROM messages
                         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                           AND deleted_at IS NOT NULL
                     )",
                )
                .bind(&source_key.owner_type)
                .bind(&source_key.owner_id)
                .bind(&source_key.topic_id)
                .bind(msg_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                if was_soft_deleted {
                    deleted_in_flight.push(msg_id.clone());
                }
            }
            continue;
        };
        migrated_count += 1;

        if assigned_ord.is_some() {
            if let Some(&snap_ts) = sent_snapshots.get(msg_id) {
                if cur_updated_at > snap_ts {
                    patched_in_flight.push((msg_id.clone(), content.clone(), cur_updated_at));
                }
            }
        }

        sqlx::query("DELETE FROM messages_fts WHERE rowid = ?")
            .bind(new_rowid)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_rowid)
        .bind(msg_id)
        .bind(&fork_key.topic_id)
        .bind(&content)
        .bind(&fork_key.owner_type)
        .bind(&fork_key.owner_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "INSERT INTO render_cache (
                owner_type, owner_id, topic_id, msg_id, render_content, updated_at, content_hash, renderer_schema_version
             )
             SELECT owner_type, owner_id, ?, msg_id, render_content, updated_at, content_hash, renderer_schema_version
             FROM render_cache
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
             ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
                render_content = excluded.render_content,
                updated_at = excluded.updated_at,
                content_hash = excluded.content_hash,
                renderer_schema_version = excluded.renderer_schema_version",
        )
        .bind(&fork_key.topic_id)
        .bind(&source_key.owner_type)
        .bind(&source_key.owner_id)
        .bind(&source_key.topic_id)
        .bind(msg_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "INSERT INTO message_attachments (
                owner_type, owner_id, topic_id, msg_id, hash, attachment_order, display_name, src, status, created_at, hidden_in_context
             )
             SELECT owner_type, owner_id, ?, msg_id, hash, attachment_order, display_name, src, status, created_at, hidden_in_context
             FROM message_attachments
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
             ON CONFLICT(owner_type, owner_id, topic_id, msg_id, attachment_order) DO UPDATE SET
                hash = excluded.hash,
                display_name = excluded.display_name,
                src = excluded.src,
                status = excluded.status,
                hidden_in_context = excluded.hidden_in_context",
        )
        .bind(&fork_key.topic_id)
        .bind(&source_key.owner_type)
        .bind(&source_key.owner_id)
        .bind(&source_key.topic_id)
        .bind(msg_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "INSERT INTO message_live_references (
                owner_type, owner_id, topic_id, msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
             )
             SELECT owner_type, owner_id, ?, msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
             FROM message_live_references
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
             ON CONFLICT(owner_type, owner_id, topic_id, msg_id, ref_order) DO NOTHING",
        )
        .bind(&fork_key.topic_id)
        .bind(&source_key.owner_type)
        .bind(&source_key.owner_id)
        .bind(&source_key.topic_id)
        .bind(msg_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        // Physical delete on source topic cascades child rows and cleans old FTS rowid via trigger.
        sqlx::query(
            "DELETE FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?",
        )
        .bind(&source_key.owner_type)
        .bind(&source_key.owner_id)
        .bind(&source_key.topic_id)
        .bind(msg_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }

    if !deleted_in_flight.is_empty() {
        enqueue_message_delete_in_tx(tx, fork_key, &deleted_in_flight).await?;
    }
    for (msg_id, content, updated_at) in patched_in_flight {
        enqueue_message_patch_in_tx(tx, fork_key, &msg_id, &content, updated_at).await?;
    }

    // Retarget remaining pending/retry_wait message-level Outbox rows in `source_scope`
    // onto `fork_scope` so follow-up offline turns, patches, and attachment edits follow the fork.
    let source_scope = topic_scope_key(source_key);
    let fork_scope = topic_scope_key(fork_key);
    let remaining_rows = sqlx::query(
        "SELECT seq, op_type, target_id, payload_json FROM offline_outbox
         WHERE scope_key = ?
           AND op_type IN (
               'turn.append', 'attachment.upload',
               'message.patch', 'message.delete', 'messages.truncate_after',
               'attachment.set_hidden', 'attachment.delete'
           )
           AND status IN ('pending', 'retry_wait')
         ORDER BY seq ASC",
    )
    .bind(&source_scope)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    for rem in remaining_rows {
        let rem_seq: i64 = rem.try_get("seq").map_err(|e| e.to_string())?;
        let rem_op: String = rem.try_get("op_type").map_err(|e| e.to_string())?;
        let rem_target: String = rem.try_get("target_id").map_err(|e| e.to_string())?;
        let rem_payload: String = rem.try_get("payload_json").map_err(|e| e.to_string())?;

        let should_migrate = match rem_op.as_str() {
            "turn.append" | "attachment.upload" => true,
            "message.patch"
            | "messages.truncate_after"
            | "attachment.set_hidden"
            | "attachment.delete" => migrated_set.contains(&rem_target),
            "message.delete" => serde_json::from_str::<OutboxPayload>(&rem_payload)
                .ok()
                .is_some_and(|p| match p {
                    OutboxPayload::MessageDelete { msg_ids } => {
                        msg_ids.iter().any(|id| migrated_set.contains(id))
                    }
                    _ => false,
                }),
            _ => false,
        };
        if !should_migrate {
            continue;
        }

        let next_payload = if rem_op == "turn.append" {
            match serde_json::from_str::<OutboxPayload>(&rem_payload) {
                Ok(OutboxPayload::TurnAppend { msg_ids, .. }) => {
                    serde_json::to_string(&OutboxPayload::TurnAppend {
                        msg_ids,
                        base_msg_id: None,
                    })
                    .unwrap_or(rem_payload)
                }
                _ => rem_payload,
            }
        } else {
            rem_payload
        };

        sqlx::query(
            "UPDATE offline_outbox
             SET scope_key = ?, topic_id = ?, payload_json = ?, updated_at = ?
             WHERE seq = ?",
        )
        .bind(&fork_scope)
        .bind(&fork_key.topic_id)
        .bind(next_payload)
        .bind(now)
        .bind(rem_seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }

    if reason == "topic_not_found" {
        purge_remote_messages_in_sqlx_tx(tx, source_key).await?;
    }

    let remaining_source_msgs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&source_key.owner_type)
    .bind(&source_key.owner_id)
    .bind(&source_key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let mut source_soft_deleted = false;
    if remaining_source_msgs == 0 {
        if reason == "topic_archived" {
            sqlx::query(
                "UPDATE topics
                 SET is_archived = 1,
                     archived_at = COALESCE(archived_at, ?),
                     updated_at = MAX(updated_at, ?)
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
            )
            .bind(now)
            .bind(now)
            .bind(&source_key.owner_type)
            .bind(&source_key.owner_id)
            .bind(&source_key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        } else {
            let res = sqlx::query(
                "UPDATE topics
                 SET deleted_at = COALESCE(deleted_at, ?),
                     remote_msg_count = NULL,
                     remote_last_message_at = 0,
                     remote_epoch = '',
                     remote_reset_seq = 0,
                     remote_change_seq = 0,
                     last_synced_seq = 0,
                     tail_lo = NULL,
                     tail_seq = 0,
                     around_lo = NULL,
                     around_hi = NULL,
                     msg_count = 0
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
            )
            .bind(now)
            .bind(&source_key.owner_type)
            .bind(&source_key.owner_id)
            .bind(&source_key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            source_soft_deleted = res.rows_affected() > 0;
        }
    }

    if !source_soft_deleted {
        recompute_topic_activity(tx, source_key).await?;
    }
    recompute_topic_activity(tx, fork_key).await?;
    Ok((migrated_count, source_soft_deleted))
}
