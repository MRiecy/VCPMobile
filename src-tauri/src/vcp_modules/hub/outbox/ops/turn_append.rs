//! Offline turn replay (`turn.append`) materialization, 422 attachment self-heal
//! (reusing `HubAttachmentCoordinator::run_with_heal`), and atomic promotion via
//! `TopicCacheState` + `decide_topic_transition`.

use super::fork::execute_continuation_fork;
use super::{classify_client_error, OpExecError, OutboxRow, PostSuccessAction};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::outbox::coalesce::{
    enqueue_message_delete_in_tx, enqueue_message_patch_in_tx,
};
use crate::vcp_modules::hub::state::{
    decide_topic_transition, OrdinalRange, TopicCacheState, TopicDbColumns,
    TopicTransitionDecision, TopicTransitionEvent, WatermarkVersion,
};
use crate::vcp_modules::hub::transport::{
    AttachmentHealHint, HubAttachmentCoordinator, HubClient, HubClientError,
};
use crate::vcp_modules::hub::types::{
    HubTurnAppendAttachment, HubTurnAppendMessage, HubTurnAppendRequest, HubTurnAppendResponse,
};
use crate::vcp_modules::infra::utils::is_valid_cas_hash;
use crate::vcp_modules::topic_types::{recompute_topic_activity, TopicKey};
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::collections::HashMap;
use tauri::AppHandle;

pub(crate) fn build_turn_attachment_hints(
    req: &HubTurnAppendRequest,
) -> HashMap<String, AttachmentHealHint> {
    let mut hints = HashMap::new();
    for msg in &req.messages {
        for att in &msg.attachments {
            hints
                .entry(att.hash.to_ascii_lowercase())
                .or_insert_with(|| AttachmentHealHint {
                    name: att.name.clone(),
                    mime_type: (!att.mime_type.trim().is_empty()).then(|| att.mime_type.clone()),
                });
        }
    }
    hints
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_turn_append(
    app: &AppHandle,
    db: &DbState,
    attachments: &HubAttachmentCoordinator,
    client: &HubClient,
    hub_epoch: &str,
    row: &OutboxRow,
    key: &TopicKey,
    msg_ids: &[String],
    base_msg_id: Option<String>,
) -> Result<PostSuccessAction, OpExecError> {
    let (messages, sent_snapshots) = materialize_turn_append_messages(&db.pool, key, msg_ids)
        .await
        .map_err(OpExecError::Retryable)?;
    if messages.is_empty() {
        return Ok(PostSuccessAction::None);
    }

    let materialized_ids: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
    let req = HubTurnAppendRequest {
        base_msg_id: base_msg_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        messages,
    };
    let hints = build_turn_attachment_hints(&req);

    match attachments
        .run_with_heal(app, db, client, Some(hub_epoch), &hints, || {
            client.append_topic_turn(&row.op_id, key, &req)
        })
        .await
    {
        Ok(resp) => Ok(PostSuccessAction::PromoteTurnAppend {
            key: key.clone(),
            resp,
            sent_snapshots,
        }),
        Err(HubClientError::Conflict { code, message }) => match code.as_deref() {
            Some("message_streaming") | Some("topic_busy") => Err(OpExecError::Retryable(message)),
            Some("topic_archived") => {
                execute_continuation_fork(
                    app,
                    db,
                    attachments,
                    client,
                    hub_epoch,
                    row,
                    key,
                    &req,
                    &materialized_ids,
                    sent_snapshots,
                    "topic_archived",
                )
                .await
            }
            _ => Err(OpExecError::Reject(message)),
        },
        Err(HubClientError::NotFound(_)) => {
            execute_continuation_fork(
                app,
                db,
                attachments,
                client,
                hub_epoch,
                row,
                key,
                &req,
                &materialized_ids,
                sent_snapshots,
                "topic_not_found",
            )
            .await
        }
        Err(err) => Err(classify_client_error(err)),
    }
}

pub(crate) async fn materialize_turn_append_messages(
    pool: &SqlitePool,
    key: &TopicKey,
    msg_ids: &[String],
) -> Result<(Vec<HubTurnAppendMessage>, HashMap<String, i64>), String> {
    if msg_ids.is_empty() {
        return Ok((Vec::new(), HashMap::new()));
    }
    let mut out = Vec::with_capacity(msg_ids.len());
    let mut sent_snapshots = HashMap::with_capacity(msg_ids.len());
    for msg_id in msg_ids {
        let Some(row) = sqlx::query(
            "SELECT msg_id, role, name, agent_id, content, timestamp, updated_at, finish_reason
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
               AND deleted_at IS NULL AND remote_ordinal IS NULL",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(msg_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?
        else {
            continue;
        };

        let att_rows = sqlx::query(
            "SELECT ma.hash, ma.display_name, a.mime_type, a.size, ma.created_at, ma.hidden_in_context
             FROM message_attachments ma
             JOIN attachments a ON a.hash = ma.hash
             WHERE ma.owner_type = ? AND ma.owner_id = ? AND ma.topic_id = ? AND ma.msg_id = ?
             ORDER BY ma.attachment_order ASC",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(msg_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;

        let mut attachments = Vec::with_capacity(att_rows.len());
        for ar in att_rows {
            let hash: String = ar
                .try_get::<String, _>("hash")
                .map_err(|e| e.to_string())?
                .trim()
                .to_ascii_lowercase();
            if !is_valid_cas_hash(&hash) {
                continue;
            }
            let display_name: String = ar.try_get("display_name").map_err(|e| e.to_string())?;
            let mime_type: String = ar.try_get("mime_type").map_err(|e| e.to_string())?;
            let size: i64 = ar.try_get("size").map_err(|e| e.to_string())?;
            let created_at: i64 = ar.try_get("created_at").map_err(|e| e.to_string())?;
            let hidden: i64 = ar.try_get("hidden_in_context").unwrap_or(0);
            attachments.push(HubTurnAppendAttachment {
                hash,
                name: display_name,
                mime_type,
                size: u64::try_from(size).unwrap_or(0),
                created_at: (created_at > 0).then_some(created_at),
                hidden_in_context: hidden != 0,
            });
        }

        let id: String = row.try_get("msg_id").map_err(|e| e.to_string())?;
        let updated_at: i64 = row.try_get("updated_at").map_err(|e| e.to_string())?;
        sent_snapshots.insert(id.clone(), updated_at);
        out.push(HubTurnAppendMessage {
            id,
            role: row.try_get("role").map_err(|e| e.to_string())?,
            name: row.try_get("name").map_err(|e| e.to_string())?,
            agent_id: row.try_get("agent_id").map_err(|e| e.to_string())?,
            content: row.try_get("content").map_err(|e| e.to_string())?,
            timestamp: row.try_get("timestamp").map_err(|e| e.to_string())?,
            attachments,
            finish_reason: row.try_get("finish_reason").map_err(|e| e.to_string())?,
        });
    }
    Ok((out, sent_snapshots))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnAppendPromoteOutcome {
    pub promoted: usize,
    pub needs_refresh: bool,
    pub compensation_enqueued: bool,
}

/// Atomically promote local unsynced messages to `'hub'` with assigned ordinals inside
/// the caller's `sqlx` `DbWriteTransaction`, preserving `TopicCacheState` watermark invariants:
/// 1. Pre-evicts any stale `'hub'` row occupying the same `remote_ordinal` before `UPDATE`
///    (eliminating `idx_messages_topic_remote_ordinal_unique` conflicts);
/// 2. Closes `'inflight'` mid-flight local delete/edit split-brain by recording compensating
///    `message.delete` / `message.patch` Outbox ops in the same transaction;
/// 3. Passes `remote_change_seq` to `decide_topic_transition` and propagates `needs_refresh`.
pub(crate) async fn promote_turn_append_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    resp: &HubTurnAppendResponse,
    sent_snapshots: &HashMap<String, i64>,
) -> Result<TurnAppendPromoteOutcome, String> {
    let topic_row = sqlx::query(
        "SELECT remote_msg_count, remote_epoch, remote_reset_seq, remote_change_seq,
                last_synced_seq, tail_lo, tail_seq, around_lo, around_hi
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let topic_is_live = topic_row.is_some();

    let mut min_ord: Option<i64> = None;
    let mut max_ord: Option<i64> = None;
    let mut promoted = 0usize;
    let mut deleted_in_flight: Vec<String> = Vec::new();
    let mut patched_in_flight: Vec<(String, String, i64)> = Vec::new();

    for assigned in &resp.assigned_ordinals {
        if assigned.ordinal < 0 {
            continue;
        }
        min_ord = Some(min_ord.map_or(assigned.ordinal, |v| v.min(assigned.ordinal)));
        max_ord = Some(max_ord.map_or(assigned.ordinal, |v| v.max(assigned.ordinal)));

        let cur_msg: Option<(Option<i64>, String, i64)> = sqlx::query_as(
            "SELECT deleted_at, content, updated_at
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(&assigned.msg_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        match cur_msg {
            Some((Some(_), _, _)) => {
                // Soft-deleted locally while `turn.append` was in flight: keep tombstone and
                // record a compensating `message.delete` Outbox op in this same transaction.
                if topic_is_live {
                    deleted_in_flight.push(assigned.msg_id.clone());
                }
            }
            Some((None, cur_content, cur_updated_at)) => {
                // Pre-evict any stale remote row occupying `assigned.ordinal` in this topic
                // before setting `remote_ordinal = assigned.ordinal`.
                sqlx::query(
                    "DELETE FROM messages
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
                       AND remote_ordinal = ?
                       AND msg_id <> ?
                       AND (sync_origin = 'hub' OR deleted_at IS NOT NULL)",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .bind(assigned.ordinal)
                .bind(&assigned.msg_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;

                let res = sqlx::query(
                    "UPDATE messages
                     SET sync_origin = 'hub', remote_ordinal = ?
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                       AND deleted_at IS NULL",
                )
                .bind(assigned.ordinal)
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .bind(&assigned.msg_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                promoted += res.rows_affected() as usize;

                if topic_is_live {
                    if let Some(&snap_ts) = sent_snapshots.get(&assigned.msg_id) {
                        if cur_updated_at > snap_ts {
                            patched_in_flight.push((
                                assigned.msg_id.clone(),
                                cur_content,
                                cur_updated_at,
                            ));
                        }
                    }
                }
            }
            None => {}
        }
    }

    let mut compensation_enqueued = false;
    if !deleted_in_flight.is_empty() {
        compensation_enqueued |= enqueue_message_delete_in_tx(tx, key, &deleted_in_flight).await?;
    }
    for (msg_id, content, updated_at) in patched_in_flight {
        compensation_enqueued |=
            enqueue_message_patch_in_tx(tx, key, &msg_id, &content, updated_at).await?;
    }

    let mut needs_refresh = false;
    if let Some(row) = topic_row {
        let cur_remote_count: Option<i64> =
            row.try_get("remote_msg_count").map_err(|e| e.to_string())?;
        let remote_change_seq: i64 = row
            .try_get("remote_change_seq")
            .map_err(|e| e.to_string())?;
        let cols = TopicDbColumns {
            remote_msg_count: cur_remote_count.unwrap_or(0),
            remote_epoch: row.try_get("remote_epoch").map_err(|e| e.to_string())?,
            remote_reset_seq: row.try_get("remote_reset_seq").map_err(|e| e.to_string())?,
            last_synced_seq: row.try_get("last_synced_seq").map_err(|e| e.to_string())?,
            tail_lo: row.try_get("tail_lo").map_err(|e| e.to_string())?,
            tail_seq: row.try_get("tail_seq").map_err(|e| e.to_string())?,
            around_lo: row.try_get("around_lo").map_err(|e| e.to_string())?,
            around_hi: row.try_get("around_hi").map_err(|e| e.to_string())?,
        };
        let current_state = TopicCacheState::from_db(cols);
        let next_count = resp
            .remote_msg_count
            .max(cur_remote_count.unwrap_or(0))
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

        if let TopicTransitionDecision::Apply {
            next_state,
            needs_refresh: refresh_flag,
            ..
        } = decide_topic_transition(
            &current_state,
            TopicTransitionEvent::LocalContinuationFork {
                version: incoming_version,
                remote_count: next_count,
                topic_seq,
                remote_change_seq,
                assigned_range,
                is_new_fork_topic: false,
            },
        ) {
            needs_refresh = refresh_flag;
            let next_cols = next_state.to_db();
            sqlx::query(
                "UPDATE topics
                 SET remote_msg_count = ?,
                     remote_epoch = ?,
                     remote_reset_seq = ?,
                     remote_change_seq = MAX(remote_change_seq, ?),
                     last_synced_seq = ?,
                     tail_lo = ?,
                     tail_seq = ?,
                     around_lo = ?,
                     around_hi = ?
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
            )
            .bind(next_cols.remote_msg_count)
            .bind(&next_cols.remote_epoch)
            .bind(next_cols.remote_reset_seq)
            .bind(topic_seq)
            .bind(next_cols.last_synced_seq)
            .bind(next_cols.tail_lo)
            .bind(next_cols.tail_seq)
            .bind(next_cols.around_lo)
            .bind(next_cols.around_hi)
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
    }

    recompute_topic_activity(tx, key).await?;
    Ok(TurnAppendPromoteOutcome {
        promoted,
        needs_refresh,
        compensation_enqueued,
    })
}
