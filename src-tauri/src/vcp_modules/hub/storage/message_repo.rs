//! Single authoritative `rusqlite` message repository for ALL Hub downlink write paths
//! (`page`, `bulk` intermediate batches + topic finish + whole topics, and `turn_end`).
//!
//! Hard invariants enforced across every entry point:
//! - Lock-free `TopicDestructiveGen` pre-check before acquiring `WriteCoordinator` lease;
//! - Single `TopicWriteGuard::evaluate_in_tx` inside `BEGIN IMMEDIATE`, rolling back cleanly
//!   (no empty commit) on `StaleGen`, `ShieldedDestructive`, or `StaleVersionOrSeq`;
//! - Fixed `IN (SELECT value FROM json_each(?))` queries + fixed full-chunk multi-row `INSERT`
//!   + single-row fallback (zero `prepare_cached` statement thrashing);
//! - In-batch `msg_id` deduplication (last-win) before upsert & FTS5 sync;
//! - Zero manual 3-table cascade delete queries (relies on `0001_initial_schema.sql` `ON DELETE CASCADE`);
//! - Atomic single-transaction `historyReset` (`purge + upsert` in ONE tx for `Latest`/`Around`).

use super::cas_resolver::{resolve_cas_attachments_for_batch, ResolvedCasAttachment};
use super::writer::{
    HubWriteExecutor, SubmittedQuestionOutcome, SubmittedQuestionPromotion, TxControl,
};
use crate::vcp_modules::content_parser::ContentBlock;
use crate::vcp_modules::hub::shield::{
    active_generation_ids_in_tx, check_gen_unlocked, has_pending_topic_destructive_outbox_in_tx,
    pending_outbox_message_ids_in_tx, read_live_topic_state_and_seq_in_tx, DestructiveGenToken,
    TopicDestructiveGen, TopicWriteGuard, TopicWriteGuardOutcome,
};
use crate::vcp_modules::hub::state::{
    decide_topic_transition, OrdinalRange, SliceDirection, TopicCacheState,
    TopicTransitionDecision, TopicTransitionEvent, VersionOrder, WatermarkVersion,
};
use crate::vcp_modules::hub::types::{
    HubAttachmentDto, HubLiveReferenceDto, HubMessageDto, HubTopicMessagesResponse,
};
use crate::vcp_modules::infra::utils::{is_valid_cas_hash, now_millis};
use crate::vcp_modules::message_repository::{
    compile_and_serialize_render_async, compute_message_fingerprint, RENDERER_SCHEMA_VERSION,
};
use crate::vcp_modules::topic_types::TopicKey;
use rusqlite::{ToSql, Transaction};
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

// Fixed chunk sizes so `prepare_cached` caches at most 2 SQL variants per table
// (full chunk + 1-row tail), preventing rusqlite's 16-slot statement cache thrashing.
const MSG_FULL_CHUNK: usize = 60; // 60 * 16 = 960 <= 999
const FTS_FULL_CHUNK: usize = 120; // 120 * 6 = 720 <= 999
const ATT_CAT_FULL_CHUNK: usize = 120; // 120 * 6 = 720 <= 999
const MA_FULL_CHUNK: usize = 80; // 80 * 11 = 880 <= 999
const LR_FULL_CHUNK: usize = 100; // 100 * 9 = 900 <= 999

// ============================================================================
// Public DTOs & Read Helpers
// ============================================================================

#[derive(Debug, Clone)]
pub struct TopicCacheRecord {
    pub state: TopicCacheState,
    pub remote_change_seq: i64,
    pub is_archived: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageApplyMode {
    Latest,
    Older,
    Newer,
    Around,
    SinceSeq,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageApplyOutcome {
    Applied {
        written_messages: usize,
        deleted_messages: usize,
        state: TopicCacheState,
        history_reset: bool,
    },
    /// Incremental or Older/Newer hit historyReset / tooManyChanges; local remote cache
    /// was already purged and reset to `Empty` in this transaction. Caller should fall back.
    ResetAndFallback { history_reset: bool },
    /// Skipped cleanly (rolled back without commit) due to stale version/seq or destructive shield.
    SkippedStaleOrShielded,
    /// Per-topic destructive gen changed while HTTP was in flight (rolled back; caller retries).
    StaleGen,
}

#[derive(Debug, Clone)]
pub struct TurnEndPersistResult {
    pub blocks: Vec<ContentBlock>,
    pub timestamp: u64,
    pub updated_at: i64,
    pub content_hash: String,
    pub remote_ordinal: i64,
    pub sync_origin: &'static str,
    pub topic_updated_at: i64,
    pub needs_refresh: bool,
}

#[derive(Debug, Clone)]
pub enum TurnEndApplyOutcome {
    Applied(TurnEndPersistResult),
    SkippedStaleOrShielded,
    StaleGen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkBatchApplyOutcome {
    Written(usize),
    SkippedStaleOrShielded,
    StaleGen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkTopicApplyOutcome {
    Committed {
        written_messages: usize,
        history_reset: bool,
    },
    /// Incremental bulk encountered a version reset or non-Full cache; remote cache reset to Empty
    /// so caller can re-fetch this topic as a full snapshot.
    FallbackFullNeeded {
        history_reset: bool,
    },
    SkippedStaleOrShielded,
    StaleGen,
}

#[derive(Debug, Clone)]
pub struct BulkTopicCommitInput {
    pub key: TopicKey,
    pub messages: Vec<HubMessageDto>,
    pub incremental: bool,
    pub deleted_ids: Vec<String>,
    pub snapshot_msg_ids: Option<HashSet<String>>,
    pub version: WatermarkVersion,
    pub remote_msg_count: i64,
    pub topic_seq: i64,
    pub range_start: Option<i64>,
    pub range_end: Option<i64>,
    pub expected_gen: Option<DestructiveGenToken>,
}

/// Fast read-only `sqlx` query returning the current normalized [`TopicCacheRecord`]
/// (or `None` when the topic does not exist, is soft-deleted, or is local-only).
pub async fn read_hub_topic_cache_record(
    pool: &SqlitePool,
    key: &TopicKey,
) -> Result<Option<TopicCacheRecord>, String> {
    let row = sqlx::query(
        "SELECT remote_msg_count, remote_epoch, remote_reset_seq, remote_change_seq,
                last_synced_seq, tail_lo, tail_seq, around_lo, around_hi, is_archived
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("读取话题缓存状态失败: {e}"))?;

    let Some(row) = row else {
        return Ok(None);
    };
    let remote_msg_count: Option<i64> =
        row.try_get("remote_msg_count").map_err(|e| e.to_string())?;
    let Some(remote_count) = remote_msg_count else {
        return Ok(None);
    };
    let state = TopicCacheState::from_db_columns(
        remote_count,
        row.try_get::<String, _>("remote_epoch")
            .map_err(|e| e.to_string())?,
        row.try_get("remote_reset_seq").map_err(|e| e.to_string())?,
        row.try_get("last_synced_seq").map_err(|e| e.to_string())?,
        row.try_get("tail_lo").map_err(|e| e.to_string())?,
        row.try_get("tail_seq").map_err(|e| e.to_string())?,
        row.try_get("around_lo").map_err(|e| e.to_string())?,
        row.try_get("around_hi").map_err(|e| e.to_string())?,
    );
    let remote_change_seq: i64 = row
        .try_get("remote_change_seq")
        .map_err(|e| e.to_string())?;
    let is_archived: i64 = row.try_get("is_archived").unwrap_or(0);
    Ok(Some(TopicCacheRecord {
        state,
        remote_change_seq,
        is_archived: is_archived != 0,
    }))
}

pub fn normalized_message_hash(msg: &HubMessageDto) -> String {
    let lower = msg.content_hash.to_ascii_lowercase();
    if is_valid_cas_hash(&lower) {
        return lower;
    }
    let att_hashes: Vec<String> = msg
        .attachments
        .iter()
        .map(|a| a.hash.to_ascii_lowercase())
        .filter(|h| is_valid_cas_hash(h))
        .collect();
    compute_message_fingerprint(
        &msg.id,
        &msg.role,
        msg.name.as_deref(),
        &msg.content,
        msg.timestamp.max(0) as u64,
        msg.speaker_agent_id.as_deref(),
        &att_hashes,
    )
}

fn encode_json_str_array(items: &[&str]) -> Result<String, String> {
    serde_json::to_string(items).map_err(|e| format!("序列化 JSON 字符串数组失败: {e}"))
}

fn encode_json_i64_array(items: &[i64]) -> Result<String, String> {
    serde_json::to_string(items).map_err(|e| format!("序列化 JSON 整数数组失败: {e}"))
}

// ============================================================================
// High-Level Async Downlink Entry Points (through HubWriteExecutor)
// ============================================================================

/// Apply one `/hub/topics/:ot/:oid/:tid/messages` page response atomically.
#[allow(clippy::too_many_arguments)]
pub async fn apply_topic_messages_page(
    executor: &HubWriteExecutor,
    pool: &SqlitePool,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    mode: PageApplyMode,
    response: &HubTopicMessagesResponse,
    expected_gen: Option<DestructiveGenToken>,
    gen_registry: &'static TopicDestructiveGen,
) -> Result<PageApplyOutcome, String> {
    // Lock-free fast check BEFORE resolving CAS or acquiring BEGIN IMMEDIATE.
    if !check_gen_unlocked(gen_registry, key, expected_gen) {
        return Ok(PageApplyOutcome::StaleGen);
    }

    let cas_map =
        resolve_cas_attachments_for_batch(pool, attachments_root, &response.messages).await?;
    let key_owned = key.clone();
    let resp_owned = response.clone();

    executor
        .execute_tx("hub.page", move |tx| {
            let incoming_version =
                WatermarkVersion::new(&resp_owned.hub_epoch, resp_owned.history_reset_seq);
            let guard = TopicWriteGuard::evaluate_in_tx(
                tx,
                &key_owned,
                Some(&incoming_version),
                Some(resp_owned.topic_seq),
                resp_owned.history_reset,
                expected_gen,
                gen_registry,
                true,
            )?;

            let snap = match guard {
                TopicWriteGuardOutcome::StaleGen => {
                    return Ok(TxControl::Rollback(PageApplyOutcome::StaleGen));
                }
                TopicWriteGuardOutcome::MissingOrDeleted => {
                    return Err(format!("话题 {} 不存在或已删除", key_owned.topic_id));
                }
                TopicWriteGuardOutcome::ShieldedDestructive
                | TopicWriteGuardOutcome::StaleVersionOrSeq => {
                    return Ok(TxControl::Rollback(
                        PageApplyOutcome::SkippedStaleOrShielded,
                    ));
                }
                TopicWriteGuardOutcome::Allowed(snap) => *snap,
            };

            let transition_event = match mode {
                PageApplyMode::Latest => TopicTransitionEvent::SlicePage {
                    direction: SliceDirection::Latest,
                    version: incoming_version,
                    remote_count: resp_owned.remote_msg_count,
                    topic_seq: resp_owned.topic_seq,
                    range_start: resp_owned.range_start,
                    range_end: resp_owned.range_end,
                    server_history_reset: resp_owned.history_reset,
                },
                PageApplyMode::Older => TopicTransitionEvent::SlicePage {
                    direction: SliceDirection::Older,
                    version: incoming_version,
                    remote_count: resp_owned.remote_msg_count,
                    topic_seq: resp_owned.topic_seq,
                    range_start: resp_owned.range_start,
                    range_end: resp_owned.range_end,
                    server_history_reset: resp_owned.history_reset,
                },
                PageApplyMode::Newer => TopicTransitionEvent::SlicePage {
                    direction: SliceDirection::Newer,
                    version: incoming_version,
                    remote_count: resp_owned.remote_msg_count,
                    topic_seq: resp_owned.topic_seq,
                    range_start: resp_owned.range_start,
                    range_end: resp_owned.range_end,
                    server_history_reset: resp_owned.history_reset,
                },
                PageApplyMode::Around => TopicTransitionEvent::SlicePage {
                    direction: SliceDirection::Around,
                    version: incoming_version,
                    remote_count: resp_owned.remote_msg_count,
                    topic_seq: resp_owned.topic_seq,
                    range_start: resp_owned.range_start,
                    range_end: resp_owned.range_end,
                    server_history_reset: resp_owned.history_reset,
                },
                PageApplyMode::SinceSeq => TopicTransitionEvent::IncrementalDelta {
                    version: incoming_version,
                    remote_count: resp_owned.remote_msg_count,
                    topic_seq: resp_owned.topic_seq,
                    incoming_ordinals: resp_owned
                        .messages
                        .iter()
                        .filter(|m| m.remote_ordinal >= 0)
                        .map(|m| m.remote_ordinal)
                        .collect(),
                    has_deletions: !resp_owned.deleted_ids.is_empty(),
                    server_history_reset: resp_owned.history_reset,
                    too_many_changes: resp_owned.too_many_changes,
                },
            };

            match decide_topic_transition(&snap.state, transition_event) {
                TopicTransitionDecision::IgnoreStale => Ok(TxControl::Rollback(
                    PageApplyOutcome::SkippedStaleOrShielded,
                )),
                TopicTransitionDecision::ResetAndFallback {
                    next_state,
                    history_reset,
                    purge_remote,
                } => {
                    if purge_remote {
                        purge_remote_messages_in_tx(tx, &key_owned, false)?;
                    }
                    persist_topic_state_in_tx(
                        tx,
                        &key_owned,
                        &next_state,
                        resp_owned.topic_seq.max(0),
                        None,
                    )?;
                    recompute_topic_activity_in_tx(tx, &key_owned)?;
                    Ok(TxControl::Commit(PageApplyOutcome::ResetAndFallback {
                        history_reset,
                    }))
                }
                TopicTransitionDecision::Apply {
                    next_state,
                    purge_before_upsert,
                    history_reset,
                    accept_only_ranges,
                    ..
                } => {
                    let mut deleted_messages = 0usize;
                    if purge_before_upsert {
                        deleted_messages += purge_remote_messages_in_tx(tx, &key_owned, false)?;
                    }

                    // Delete explicit `deleted_ids` BEFORE upsert so newly appended/shifted rows
                    // claiming freed ordinals never collide with `idx_messages_topic_remote_ordinal_unique`.
                    if !resp_owned.deleted_ids.is_empty() {
                        deleted_messages += delete_hub_messages_by_ids_in_tx(
                            tx,
                            &key_owned,
                            &resp_owned.deleted_ids,
                            &snap.non_delete_protected_msg_ids,
                        )?;
                    }

                    let filtered_msgs: Vec<&HubMessageDto> = match accept_only_ranges.as_deref() {
                        Some(ranges) => resp_owned
                            .messages
                            .iter()
                            .filter(|m| ranges.iter().any(|r| r.contains(m.remote_ordinal)))
                            .collect(),
                        None => resp_owned.messages.iter().collect(),
                    };

                    let written_messages = upsert_hub_messages_in_tx(
                        tx,
                        &key_owned,
                        &filtered_msgs,
                        &cas_map,
                        &snap.protected_msg_ids,
                        &snap.non_delete_protected_msg_ids,
                        &snap.active_generation_ids,
                    )?;

                    let remote_count = resp_owned.remote_msg_count.max(0);
                    if remote_count == 0 {
                        if !purge_before_upsert {
                            deleted_messages += purge_remote_messages_in_tx(tx, &key_owned, false)?;
                        }
                    } else {
                        let auth_range = match mode {
                            PageApplyMode::Latest => resp_owned.range_start.map(|lo| (lo, None)),
                            PageApplyMode::Older | PageApplyMode::Newer | PageApplyMode::Around => {
                                match (resp_owned.range_start, resp_owned.range_end) {
                                    (Some(lo), Some(hi)) => Some((lo, Some(hi))),
                                    _ => None,
                                }
                            }
                            PageApplyMode::SinceSeq => None,
                        };
                        let keep_ids: HashSet<&str> = resp_owned
                            .messages
                            .iter()
                            .filter(|m| !m.id.is_empty())
                            .map(|m| m.id.as_str())
                            .collect();
                        deleted_messages += prune_stale_hub_messages_in_range_in_tx(
                            tx,
                            &key_owned,
                            remote_count,
                            auth_range,
                            &keep_ids,
                            &snap.non_delete_protected_msg_ids,
                        )?;
                    }

                    persist_topic_state_in_tx(
                        tx,
                        &key_owned,
                        &next_state,
                        resp_owned.topic_seq.max(0),
                        None,
                    )?;
                    recompute_topic_activity_in_tx(tx, &key_owned)?;
                    Ok(TxControl::Commit(PageApplyOutcome::Applied {
                        written_messages,
                        deleted_messages,
                        state: next_state,
                        history_reset,
                    }))
                }
            }
        })
        .await
}

/// Atomically persist one terminal `HubMessageDto` from `/hub/live/stream` `turn_end`,
/// pre-compiling its `render_cache` blocks outside SQLite and guarding against stale versions
/// and per-topic destructive generations.
#[allow(clippy::too_many_arguments)]
pub async fn apply_turn_end(
    executor: &HubWriteExecutor,
    pool: &SqlitePool,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    msg: &HubMessageDto,
    version: Option<WatermarkVersion>,
    topic_seq: Option<i64>,
    expected_gen: Option<DestructiveGenToken>,
    gen_registry: &'static TopicDestructiveGen,
) -> Result<TurnEndApplyOutcome, String> {
    if msg.remote_ordinal < 0 {
        return Err(format!(
            "turn_end 消息 {} 缺少有效远端序号 ({})",
            msg.id, msg.remote_ordinal
        ));
    }
    if !check_gen_unlocked(gen_registry, key, expected_gen) {
        return Ok(TurnEndApplyOutcome::StaleGen);
    }

    let (blocks, render_bytes) = compile_and_serialize_render_async(msg.content.clone()).await?;
    let cas_map =
        resolve_cas_attachments_for_batch(pool, attachments_root, std::slice::from_ref(msg))
            .await?;

    let key_owned = key.clone();
    let msg_owned = msg.clone();
    let content_hash = normalized_message_hash(&msg_owned);

    executor
        .execute_tx("hub.turn_end", move |tx| {
            let guard = TopicWriteGuard::evaluate_in_tx(
                tx,
                &key_owned,
                version.as_ref(),
                topic_seq,
                false,
                expected_gen,
                gen_registry,
                true,
            )?;

            let snap = match guard {
                TopicWriteGuardOutcome::StaleGen => {
                    return Ok(TxControl::Rollback(TurnEndApplyOutcome::StaleGen));
                }
                TopicWriteGuardOutcome::MissingOrDeleted
                | TopicWriteGuardOutcome::ShieldedDestructive
                | TopicWriteGuardOutcome::StaleVersionOrSeq => {
                    return Ok(TxControl::Rollback(
                        TurnEndApplyOutcome::SkippedStaleOrShielded,
                    ));
                }
                TopicWriteGuardOutcome::Allowed(snap) => *snap,
            };

            let decision = decide_topic_transition(
                &snap.state,
                TopicTransitionEvent::TurnEnd {
                    version,
                    remote_ordinal: msg_owned.remote_ordinal,
                    topic_seq,
                    remote_change_seq: snap.remote_change_seq,
                },
            );

            let (next_state, needs_refresh) = match decision {
                TopicTransitionDecision::Apply {
                    next_state,
                    needs_refresh,
                    ..
                } => (next_state, needs_refresh),
                TopicTransitionDecision::IgnoreStale
                | TopicTransitionDecision::ResetAndFallback { .. } => {
                    return Ok(TxControl::Rollback(
                        TurnEndApplyOutcome::SkippedStaleOrShielded,
                    ));
                }
            };

            let slice = [&msg_owned];
            upsert_hub_messages_in_tx(
                tx,
                &key_owned,
                &slice,
                &cas_map,
                &snap.protected_msg_ids,
                &snap.non_delete_protected_msg_ids,
                &snap.active_generation_ids,
            )?;

            // Verify message is live (not shielded by pending local delete/patch or active_generation)
            // before writing render_cache or advancing topic state.
            let live_updated_at: Option<i64> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT updated_at FROM messages
                         WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND msg_id = ?4
                           AND deleted_at IS NULL",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rows = stmt
                    .query(rusqlite::params![
                        &key_owned.owner_type,
                        &key_owned.owner_id,
                        &key_owned.topic_id,
                        &msg_owned.id
                    ])
                    .map_err(|e| e.to_string())?;
                match rows.next().map_err(|e| e.to_string())? {
                    Some(row) => Some(row.get(0).map_err(|e| e.to_string())?),
                    None => None,
                }
            };
            let Some(effective_updated_at) = live_updated_at else {
                return Ok(TxControl::Rollback(
                    TurnEndApplyOutcome::SkippedStaleOrShielded,
                ));
            };

            let now = now_millis();
            tx.prepare_cached(
                "INSERT INTO render_cache (
                    owner_type, owner_id, topic_id, msg_id, render_content, content_hash,
                    renderer_schema_version, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
                    render_content = excluded.render_content,
                    content_hash = excluded.content_hash,
                    renderer_schema_version = excluded.renderer_schema_version,
                    updated_at = excluded.updated_at",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                &key_owned.owner_type,
                &key_owned.owner_id,
                &key_owned.topic_id,
                &msg_owned.id,
                &render_bytes,
                &content_hash,
                RENDERER_SCHEMA_VERSION,
                now
            ])
            .map_err(|e| format!("写入 turn_end render_cache 失败: {e}"))?;

            persist_topic_state_in_tx(
                tx,
                &key_owned,
                &next_state,
                topic_seq.unwrap_or(0).max(0),
                Some(msg_owned.updated_at.max(msg_owned.timestamp)),
            )?;
            recompute_topic_activity_in_tx(tx, &key_owned)?;

            let topic_updated_at: i64 = tx
                .prepare_cached(
                    "SELECT MAX(updated_at, last_message_updated_at) FROM topics
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3",
                )
                .map_err(|e| e.to_string())?
                .query_row(
                    rusqlite::params![
                        &key_owned.owner_type,
                        &key_owned.owner_id,
                        &key_owned.topic_id
                    ],
                    |r| r.get(0),
                )
                .unwrap_or(now);

            Ok(TxControl::Commit(TurnEndApplyOutcome::Applied(
                TurnEndPersistResult {
                    blocks,
                    timestamp: msg_owned.timestamp.max(0) as u64,
                    updated_at: effective_updated_at,
                    content_hash,
                    remote_ordinal: msg_owned.remote_ordinal,
                    sync_origin: "hub",
                    topic_updated_at,
                    needs_refresh,
                },
            )))
        })
        .await
}

/// Transactional implementation of [`HubWriteExecutor::promote_submitted_question`].
pub(crate) fn promote_submitted_question_in_tx(
    tx: &Transaction<'_>,
    req: &SubmittedQuestionPromotion,
) -> Result<TxControl<SubmittedQuestionOutcome>, String> {
    if !req.topic.is_valid() || req.message_id.trim().is_empty() || req.question_ordinal < 0 {
        return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
            promoted: false,
            needs_refresh: false,
        }));
    }

    let Some((mut current_state, remote_change_seq)) =
        read_live_topic_state_and_seq_in_tx(tx, &req.topic)?
    else {
        return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
            promoted: false,
            needs_refresh: false,
        }));
    };
    let old_remote_count = current_state.remote_count();

    if has_pending_topic_destructive_outbox_in_tx(tx, &req.topic)? {
        return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
            promoted: false,
            needs_refresh: true,
        }));
    }

    let incoming_version = (!req.hub_epoch.trim().is_empty() || req.history_reset_seq > 0)
        .then(|| WatermarkVersion::new(&req.hub_epoch, req.history_reset_seq));

    let mut purged_on_reset = false;
    if let Some(ref v) = incoming_version {
        match current_state.version().compare_incoming(v) {
            VersionOrder::Stale => {
                return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
                    promoted: false,
                    needs_refresh: false,
                }));
            }
            VersionOrder::ForwardReset => {
                purge_remote_messages_in_tx(tx, &req.topic, false)?;
                current_state = TopicCacheState::Empty {
                    version: current_state.version().adopt(v),
                    remote_count: if req.question_ordinal == 0 {
                        0
                    } else {
                        req.question_ordinal
                    },
                };
                purged_on_reset = true;
            }
            VersionOrder::Same => {}
        }
    }

    let (_, non_delete_shield) = pending_outbox_message_ids_in_tx(tx, &req.topic)?;
    let active_gens = active_generation_ids_in_tx(tx, &req.topic)?;

    // Pre-evict any stale `'hub'` occupant colliding on `req.question_ordinal`.
    let occupant: Option<(String, String)> = {
        let mut stmt = tx
            .prepare_cached(
                "SELECT msg_id, sync_origin FROM messages
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                   AND deleted_at IS NULL AND remote_ordinal = ?4",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![
                &req.topic.owner_type,
                &req.topic.owner_id,
                &req.topic.topic_id,
                req.question_ordinal
            ])
            .map_err(|e| e.to_string())?;
        match rows.next().map_err(|e| e.to_string())? {
            Some(row) => Some((
                row.get(0).map_err(|e| e.to_string())?,
                row.get(1).map_err(|e| e.to_string())?,
            )),
            None => None,
        }
    };
    if let Some((occ_id, occ_origin)) = occupant {
        if occ_id != req.message_id {
            if occ_origin == "hub"
                && !active_gens.contains(&occ_id)
                && !non_delete_shield.contains(&occ_id)
            {
                delete_hub_messages_by_ids_in_tx(
                    tx,
                    &req.topic,
                    std::slice::from_ref(&occ_id),
                    &non_delete_shield,
                )?;
            } else {
                return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
                    promoted: false,
                    needs_refresh: true,
                }));
            }
        }
    }

    // In-place promotion of `req.message_id` to `sync_origin = 'hub', remote_ordinal = question_ordinal`.
    let promoted_ts: Option<i64> = {
        let mut stmt = tx
            .prepare_cached(
                "UPDATE messages
                 SET sync_origin = 'hub',
                     remote_ordinal = ?1
                 WHERE owner_type = ?2 AND owner_id = ?3 AND topic_id = ?4 AND msg_id = ?5
                   AND deleted_at IS NULL
                 RETURNING MAX(updated_at, timestamp)",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![
                req.question_ordinal,
                &req.topic.owner_type,
                &req.topic.owner_id,
                &req.topic.topic_id,
                &req.message_id
            ])
            .map_err(|e| e.to_string())?;
        match rows.next().map_err(|e| e.to_string())? {
            Some(row) => Some(row.get(0).map_err(|e| e.to_string())?),
            None => None,
        }
    };
    let Some(msg_activity_ts) = promoted_ts else {
        return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
            promoted: false,
            needs_refresh: true,
        }));
    };

    let next_count = req
        .remote_msg_count
        .max(req.question_ordinal.saturating_add(1));
    if !purged_on_reset && next_count < old_remote_count {
        prune_out_of_bounds_hub_messages_in_tx(
            tx,
            &req.topic,
            next_count,
            Some(&non_delete_shield),
        )?;
    }

    let effective_prev_change_seq = if purged_on_reset && req.question_ordinal == 0 {
        0
    } else {
        remote_change_seq
    };

    let (next_state, needs_refresh) = match decide_topic_transition(
        &current_state,
        TopicTransitionEvent::LocalContinuationFork {
            version: incoming_version,
            remote_count: next_count,
            topic_seq: req.topic_seq.max(0),
            remote_change_seq: effective_prev_change_seq,
            assigned_range: OrdinalRange::new(req.question_ordinal, req.question_ordinal),
            is_new_fork_topic: false,
        },
    ) {
        TopicTransitionDecision::Apply {
            next_state,
            needs_refresh,
            ..
        } => (next_state, needs_refresh),
        _ => {
            return Ok(TxControl::Rollback(SubmittedQuestionOutcome {
                promoted: false,
                needs_refresh: true,
            }));
        }
    };

    persist_topic_state_in_tx(
        tx,
        &req.topic,
        &next_state,
        req.topic_seq.max(0),
        Some(msg_activity_ts),
    )?;
    recompute_topic_activity_in_tx(tx, &req.topic)?;

    Ok(TxControl::Commit(SubmittedQuestionOutcome {
        promoted: true,
        needs_refresh,
    }))
}

/// Apply one intermediate batch of messages for a large streamed bulk topic (`>= 2,500` rows).
/// Enforces `TopicWriteGuard` with `TopicStart`'s `(version, topic_seq)` BEFORE writing a single
/// row, completely preventing half-baked stale pollution (P0-6).
#[allow(clippy::too_many_arguments)]
pub async fn apply_bulk_messages_batch(
    executor: &HubWriteExecutor,
    key: TopicKey,
    messages: Vec<HubMessageDto>,
    cas_map: HashMap<String, ResolvedCasAttachment>,
    start_version: WatermarkVersion,
    start_topic_seq: i64,
    expected_gen: Option<DestructiveGenToken>,
    gen_registry: &'static TopicDestructiveGen,
) -> Result<BulkBatchApplyOutcome, String> {
    if messages.is_empty() {
        return Ok(BulkBatchApplyOutcome::Written(0));
    }
    if !check_gen_unlocked(gen_registry, &key, expected_gen) {
        return Ok(BulkBatchApplyOutcome::StaleGen);
    }

    executor
        .execute_tx("hub.bulk.batch", move |tx| {
            let guard = TopicWriteGuard::evaluate_in_tx(
                tx,
                &key,
                Some(&start_version),
                Some(start_topic_seq),
                false,
                expected_gen,
                gen_registry,
                true,
            )?;
            let snap = match guard {
                TopicWriteGuardOutcome::StaleGen => {
                    return Ok(TxControl::Rollback(BulkBatchApplyOutcome::StaleGen));
                }
                TopicWriteGuardOutcome::MissingOrDeleted
                | TopicWriteGuardOutcome::ShieldedDestructive
                | TopicWriteGuardOutcome::StaleVersionOrSeq => {
                    return Ok(TxControl::Rollback(
                        BulkBatchApplyOutcome::SkippedStaleOrShielded,
                    ));
                }
                TopicWriteGuardOutcome::Allowed(snap) => *snap,
            };

            let refs: Vec<&HubMessageDto> = messages.iter().collect();
            let written = upsert_hub_messages_in_tx(
                tx,
                &key,
                &refs,
                &cas_map,
                &snap.protected_msg_ids,
                &snap.non_delete_protected_msg_ids,
                &snap.active_generation_ids,
            )?;
            Ok(TxControl::Commit(BulkBatchApplyOutcome::Written(written)))
        })
        .await
}

/// Finish a streamed bulk topic (`TopicEnd`) in one atomic transaction.
pub async fn apply_bulk_finish_topic(
    executor: &HubWriteExecutor,
    input: BulkTopicCommitInput,
    cas_map: HashMap<String, ResolvedCasAttachment>,
    gen_registry: &'static TopicDestructiveGen,
) -> Result<BulkTopicApplyOutcome, String> {
    if !check_gen_unlocked(gen_registry, &input.key, input.expected_gen) {
        return Ok(BulkTopicApplyOutcome::StaleGen);
    }

    executor
        .execute_tx("hub.bulk.finish", move |tx| {
            let outcome = finish_bulk_topic_in_tx(tx, &input, &cas_map, gen_registry)?;
            match &outcome {
                BulkTopicApplyOutcome::StaleGen | BulkTopicApplyOutcome::SkippedStaleOrShielded => {
                    Ok(TxControl::Rollback(outcome))
                }
                BulkTopicApplyOutcome::Committed { .. }
                | BulkTopicApplyOutcome::FallbackFullNeeded { .. } => {
                    Ok(TxControl::Commit(outcome))
                }
            }
        })
        .await
}

/// Coalesce up to 100 small whole topics into ONE SQLite transaction while still isolating
/// per-topic `StaleGen` / shields so one modified topic never poisons or aborts unrelated topics.
pub async fn apply_bulk_whole_topics(
    executor: &HubWriteExecutor,
    topics: Vec<BulkTopicCommitInput>,
    cas_map: HashMap<String, ResolvedCasAttachment>,
    gen_registry: &'static TopicDestructiveGen,
) -> Result<Vec<(TopicKey, BulkTopicApplyOutcome)>, String> {
    if topics.is_empty() {
        return Ok(Vec::new());
    }

    executor
        .execute_tx("hub.bulk.whole", move |tx| {
            let mut results = Vec::with_capacity(topics.len());
            let mut any_mutated = false;
            for input in &topics {
                let outcome = finish_bulk_topic_in_tx(tx, input, &cas_map, gen_registry)?;
                if matches!(
                    outcome,
                    BulkTopicApplyOutcome::Committed { .. }
                        | BulkTopicApplyOutcome::FallbackFullNeeded { .. }
                ) {
                    any_mutated = true;
                }
                results.push((input.key.clone(), outcome));
            }
            if any_mutated {
                Ok(TxControl::Commit(results))
            } else {
                Ok(TxControl::Rollback(results))
            }
        })
        .await
}

fn finish_bulk_topic_in_tx(
    tx: &Transaction<'_>,
    input: &BulkTopicCommitInput,
    cas_map: &HashMap<String, ResolvedCasAttachment>,
    gen_registry: &TopicDestructiveGen,
) -> Result<BulkTopicApplyOutcome, String> {
    let guard = TopicWriteGuard::evaluate_in_tx(
        tx,
        &input.key,
        Some(&input.version),
        Some(input.topic_seq),
        false,
        input.expected_gen,
        gen_registry,
        true,
    )?;

    let snap = match guard {
        TopicWriteGuardOutcome::StaleGen => return Ok(BulkTopicApplyOutcome::StaleGen),
        TopicWriteGuardOutcome::MissingOrDeleted
        | TopicWriteGuardOutcome::ShieldedDestructive
        | TopicWriteGuardOutcome::StaleVersionOrSeq => {
            return Ok(BulkTopicApplyOutcome::SkippedStaleOrShielded);
        }
        TopicWriteGuardOutcome::Allowed(snap) => *snap,
    };

    let event = if input.incremental {
        TopicTransitionEvent::BulkIncremental {
            version: input.version.clone(),
            remote_count: input.remote_msg_count,
            topic_seq: input.topic_seq,
        }
    } else {
        TopicTransitionEvent::BulkFull {
            version: input.version.clone(),
            remote_count: input.remote_msg_count,
            topic_seq: input.topic_seq,
            range_start: input.range_start,
            range_end: input.range_end,
        }
    };

    match decide_topic_transition(&snap.state, event) {
        TopicTransitionDecision::IgnoreStale => Ok(BulkTopicApplyOutcome::SkippedStaleOrShielded),
        TopicTransitionDecision::ResetAndFallback {
            next_state,
            history_reset,
            purge_remote,
        } => {
            if purge_remote {
                purge_remote_messages_in_tx(tx, &input.key, false)?;
            }
            persist_topic_state_in_tx(tx, &input.key, &next_state, input.topic_seq.max(0), None)?;
            recompute_topic_activity_in_tx(tx, &input.key)?;
            Ok(BulkTopicApplyOutcome::FallbackFullNeeded { history_reset })
        }
        TopicTransitionDecision::Apply {
            next_state,
            history_reset,
            ..
        } => {
            let remote_count = input.remote_msg_count.max(0);
            if remote_count == 0 {
                purge_remote_messages_in_tx(tx, &input.key, false)?;
            } else if input.incremental && !input.deleted_ids.is_empty() {
                // Delete removed IDs BEFORE upsert so reused ordinals never collide with
                // `idx_messages_topic_remote_ordinal_unique`.
                delete_hub_messages_by_ids_in_tx(
                    tx,
                    &input.key,
                    &input.deleted_ids,
                    &snap.non_delete_protected_msg_ids,
                )?;
            }

            let mut written_messages = 0usize;
            if remote_count > 0 && !input.messages.is_empty() {
                let refs: Vec<&HubMessageDto> = input.messages.iter().collect();
                written_messages = upsert_hub_messages_in_tx(
                    tx,
                    &input.key,
                    &refs,
                    cas_map,
                    &snap.protected_msg_ids,
                    &snap.non_delete_protected_msg_ids,
                    &snap.active_generation_ids,
                )?;
            }

            if remote_count > 0 {
                if input.incremental {
                    prune_stale_hub_messages_in_range_in_tx(
                        tx,
                        &input.key,
                        remote_count,
                        None,
                        &HashSet::new(),
                        &snap.non_delete_protected_msg_ids,
                    )?;
                } else if let Some(ref ids) = input.snapshot_msg_ids {
                    let keep: HashSet<&str> = ids.iter().map(String::as_str).collect();
                    prune_remote_messages_not_in_tx(
                        tx,
                        &input.key,
                        &keep,
                        &snap.non_delete_protected_msg_ids,
                    )?;
                } else {
                    let keep: HashSet<&str> = input
                        .messages
                        .iter()
                        .filter(|m| !m.id.is_empty())
                        .map(|m| m.id.as_str())
                        .collect();
                    prune_remote_messages_not_in_tx(
                        tx,
                        &input.key,
                        &keep,
                        &snap.non_delete_protected_msg_ids,
                    )?;
                }
            }

            persist_topic_state_in_tx(tx, &input.key, &next_state, input.topic_seq.max(0), None)?;
            recompute_topic_activity_in_tx(tx, &input.key)?;
            Ok(BulkTopicApplyOutcome::Committed {
                written_messages,
                history_reset,
            })
        }
    }
}

// ============================================================================
// Core Rusqlite Storage Primitives (shared with directory_repo)
// ============================================================================

pub fn persist_topic_state_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    state: &TopicCacheState,
    min_remote_change_seq: i64,
    remote_last_message_at: Option<i64>,
) -> Result<(), String> {
    let cols = state.to_db();
    match remote_last_message_at {
        Some(last_msg_at) => {
            tx.prepare_cached(
                "UPDATE topics
                 SET remote_msg_count = ?1,
                     remote_epoch = ?2,
                     remote_reset_seq = ?3,
                     remote_change_seq = MAX(remote_change_seq, ?4),
                     last_synced_seq = ?5,
                     tail_lo = ?6,
                     tail_seq = ?7,
                     around_lo = ?8,
                     around_hi = ?9,
                     remote_last_message_at = MAX(remote_last_message_at, ?10)
                 WHERE owner_type = ?11 AND owner_id = ?12 AND topic_id = ?13",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                cols.remote_msg_count,
                &cols.remote_epoch,
                cols.remote_reset_seq,
                min_remote_change_seq.max(0),
                cols.last_synced_seq,
                cols.tail_lo,
                cols.tail_seq,
                cols.around_lo,
                cols.around_hi,
                last_msg_at.max(0),
                &key.owner_type,
                &key.owner_id,
                &key.topic_id
            ])
            .map_err(|e| format!("更新话题缓存水位失败 ({}): {e}", key.topic_id))?;
        }
        None => {
            tx.prepare_cached(
                "UPDATE topics
                 SET remote_msg_count = ?1,
                     remote_epoch = ?2,
                     remote_reset_seq = ?3,
                     remote_change_seq = MAX(remote_change_seq, ?4),
                     last_synced_seq = ?5,
                     tail_lo = ?6,
                     tail_seq = ?7,
                     around_lo = ?8,
                     around_hi = ?9
                 WHERE owner_type = ?10 AND owner_id = ?11 AND topic_id = ?12",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                cols.remote_msg_count,
                &cols.remote_epoch,
                cols.remote_reset_seq,
                min_remote_change_seq.max(0),
                cols.last_synced_seq,
                cols.tail_lo,
                cols.tail_seq,
                cols.around_lo,
                cols.around_hi,
                &key.owner_type,
                &key.owner_id,
                &key.topic_id
            ])
            .map_err(|e| format!("更新话题缓存水位失败 ({}): {e}", key.topic_id))?;
        }
    }
    Ok(())
}

pub fn recompute_topic_activity_in_tx(tx: &Transaction<'_>, key: &TopicKey) -> Result<(), String> {
    tx.prepare_cached(
        "WITH msg_agg AS (
             SELECT
                 COALESCE(SUM(CASE WHEN deleted_at IS NULL THEN 1 ELSE 0 END), 0) AS live_total,
                 COALESCE(SUM(CASE WHEN sync_origin = 'local' AND remote_ordinal IS NULL AND deleted_at IS NULL THEN 1 ELSE 0 END), 0) AS live_local,
                 COALESCE(SUM(CASE WHEN remote_ordinal IS NOT NULL AND deleted_at IS NOT NULL THEN 1 ELSE 0 END), 0) AS deleted_remote,
                 COALESCE(MAX(CASE WHEN deleted_at IS NULL THEN updated_at END), 0) AS max_live_updated_at
             FROM messages
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
         )
         UPDATE topics
         SET
             msg_count = CASE
                 WHEN topics.remote_msg_count IS NOT NULL
                     THEN MAX(0, topics.remote_msg_count + msg_agg.live_local - msg_agg.deleted_remote)
                 ELSE msg_agg.live_total
             END,
             last_message_updated_at = MAX(msg_agg.max_live_updated_at, topics.remote_last_message_at)
         FROM msg_agg
         WHERE topics.owner_type = ?1 AND topics.owner_id = ?2 AND topics.topic_id = ?3",
    )
    .map_err(|e| e.to_string())?
    .execute(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
    .map_err(|e| format!("重算话题计数失败 ({}): {e}", key.topic_id))?;
    Ok(())
}

/// Physically delete out-of-bounds remote (`'hub'`) messages with `remote_ordinal >= new_remote_count`
/// when `remote_msg_count` shrinks (even when `history_reset == false`), cascading `render_cache`,
/// `message_attachments`, `message_live_references`, and `messages_fts`.
pub fn prune_out_of_bounds_hub_messages_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    new_remote_count: i64,
    non_delete_shield: Option<&HashSet<String>>,
) -> Result<usize, String> {
    let bound = new_remote_count.max(0);
    if let Some(shield) = non_delete_shield.filter(|s| !s.is_empty()) {
        let shield_refs: Vec<&str> = shield.iter().map(String::as_str).collect();
        let shield_json = encode_json_str_array(&shield_refs)?;
        let deleted = tx
            .prepare_cached(
                "DELETE FROM messages
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                   AND sync_origin = 'hub'
                   AND remote_ordinal >= ?4
                   AND msg_id NOT IN (SELECT value FROM json_each(?5))
                   AND NOT EXISTS (
                       SELECT 1 FROM active_generations ag
                       WHERE ag.owner_type = messages.owner_type
                         AND ag.owner_id = messages.owner_id
                         AND ag.topic_id = messages.topic_id
                         AND ag.msg_id = messages.msg_id
                   )",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                &key.owner_type,
                &key.owner_id,
                &key.topic_id,
                bound,
                &shield_json
            ])
            .map_err(|e| format!("裁剪越界远端消息失败 ({}): {e}", key.topic_id))?;
        return Ok(deleted);
    }

    let deleted = tx
        .prepare_cached(
            "DELETE FROM messages
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND sync_origin = 'hub'
               AND remote_ordinal >= ?4
               AND NOT EXISTS (
                   SELECT 1 FROM active_generations ag
                   WHERE ag.owner_type = messages.owner_type
                     AND ag.owner_id = messages.owner_id
                     AND ag.topic_id = messages.topic_id
                     AND ag.msg_id = messages.msg_id
               )",
        )
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            bound
        ])
        .map_err(|e| format!("裁剪越界远端消息失败 ({}): {e}", key.topic_id))?;
    Ok(deleted)
}

/// Physically purge remote (`'hub'`) cached messages in a topic while preserving unsynced
/// `'local'` messages and `active_generations`. Relies directly on `ON DELETE CASCADE`
/// (FK constraints enforced via `PRAGMA foreign_keys = 1`) and `after_messages_physical_delete`
/// trigger for `messages_fts`.
pub fn purge_remote_messages_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    only_soft_deleted: bool,
) -> Result<usize, String> {
    let sql = if only_soft_deleted {
        "DELETE FROM messages
         WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
           AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
           AND deleted_at IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM active_generations ag
               WHERE ag.owner_type = messages.owner_type
                 AND ag.owner_id = messages.owner_id
                 AND ag.topic_id = messages.topic_id
                 AND ag.msg_id = messages.msg_id
           )"
    } else {
        "DELETE FROM messages
         WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
           AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
           AND NOT EXISTS (
               SELECT 1 FROM active_generations ag
               WHERE ag.owner_type = messages.owner_type
                 AND ag.owner_id = messages.owner_id
                 AND ag.topic_id = messages.topic_id
                 AND ag.msg_id = messages.msg_id
           )"
    };
    let deleted = tx
        .prepare_cached(sql)
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id
        ])
        .map_err(|e| format!("清理话题远端消息缓存失败 ({}): {e}", key.topic_id))?;
    Ok(deleted)
}

/// Delete specific remote message IDs via a single static `json_each` prepared statement
/// (relying on `ON DELETE CASCADE` and FTS delete trigger).
pub fn delete_hub_messages_by_ids_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    msg_ids: &[String],
    non_delete_shield: &HashSet<String>,
) -> Result<usize, String> {
    if msg_ids.is_empty() {
        return Ok(0);
    }
    let filtered: Vec<&str> = msg_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !id.is_empty() && !non_delete_shield.contains(*id))
        .collect();
    if filtered.is_empty() {
        return Ok(0);
    }
    let json_ids = encode_json_str_array(&filtered)?;
    let deleted = tx
        .prepare_cached(
            "DELETE FROM messages
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND msg_id IN (SELECT value FROM json_each(?4))
               AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
               AND NOT EXISTS (
                   SELECT 1 FROM active_generations ag
                   WHERE ag.owner_type = messages.owner_type
                     AND ag.owner_id = messages.owner_id
                     AND ag.topic_id = messages.topic_id
                     AND ag.msg_id = messages.msg_id
               )",
        )
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            &json_ids
        ])
        .map_err(|e| e.to_string())?;
    Ok(deleted)
}

fn prune_stale_hub_messages_in_range_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    remote_count: i64,
    auth_range: Option<(i64, Option<i64>)>,
    keep_ids: &HashSet<&str>,
    non_delete_shield: &HashSet<String>,
) -> Result<usize, String> {
    let mut stale_ids: Vec<String> = Vec::new();
    let count_bound = remote_count.max(0);
    match auth_range {
        None => {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT msg_id, remote_ordinal FROM messages
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                       AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
                       AND remote_ordinal >= ?4",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    count_bound
                ])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                if !non_delete_shield.contains(&id) {
                    stale_ids.push(id);
                }
            }
        }
        Some((lo, None)) => {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT msg_id, remote_ordinal FROM messages
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                       AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
                       AND (remote_ordinal >= ?4 OR remote_ordinal >= ?5)",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    count_bound,
                    lo
                ])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                let ord: Option<i64> = row.get(1).map_err(|e| e.to_string())?;
                if non_delete_shield.contains(&id) {
                    continue;
                }
                if ord.is_some_and(|o| o >= count_bound) || !keep_ids.contains(id.as_str()) {
                    stale_ids.push(id);
                }
            }
        }
        Some((lo, Some(hi))) => {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT msg_id, remote_ordinal FROM messages
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                       AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
                       AND (remote_ordinal >= ?4 OR (remote_ordinal >= ?5 AND remote_ordinal <= ?6))",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    count_bound,
                    lo,
                    hi
                ])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                let ord: Option<i64> = row.get(1).map_err(|e| e.to_string())?;
                if non_delete_shield.contains(&id) {
                    continue;
                }
                if ord.is_some_and(|o| o >= count_bound) || !keep_ids.contains(id.as_str()) {
                    stale_ids.push(id);
                }
            }
        }
    }

    delete_hub_messages_by_ids_in_tx(tx, key, &stale_ids, non_delete_shield)
}

fn prune_remote_messages_not_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    keep_ids: &HashSet<&str>,
    non_delete_shield: &HashSet<String>,
) -> Result<usize, String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT msg_id FROM messages
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id
        ])
        .map_err(|e| e.to_string())?;
    let mut stale_ids = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        if !keep_ids.contains(id.as_str()) && !non_delete_shield.contains(&id) {
            stale_ids.push(id);
        }
    }
    drop(rows);
    drop(stmt);
    delete_hub_messages_by_ids_in_tx(tx, key, &stale_ids, non_delete_shield)
}

// ============================================================================
// Unified Batched Message Upsert (with in-batch dedup, json_each, FTS5, CAS)
// ============================================================================

struct ExistingMsgRow {
    rowid: i64,
    content: String,
    content_hash: String,
    updated_at: i64,
    finish_reason: Option<String>,
    remote_ordinal: Option<i64>,
    deleted_at: Option<i64>,
}

#[derive(PartialEq, Eq)]
struct AttTuple {
    order: i32,
    hash: String,
    display_name: String,
    src: String,
    status: String,
    hidden_in_context: bool,
}

#[derive(PartialEq, Eq)]
struct RefTuple {
    order: i32,
    display_name: String,
    source_path: String,
    live_source: String,
    hidden_in_context: bool,
}

struct MsgUpsertItem<'a> {
    msg: &'a HubMessageDto,
    content_hash: String,
    effective_updated_at: i64,
    speaker_agent_id: Option<&'a str>,
}

struct AttUpsertItem<'a> {
    msg_id: &'a str,
    order: i32,
    hash: String,
    display_name: &'a str,
    src: &'a str,
    status: &'a str,
    created_at: i64,
    hidden: i64,
}

struct RefUpsertItem<'a> {
    msg_id: &'a str,
    order: i32,
    display_name: &'a str,
    source_path: &'a str,
    live_source: &'a str,
    hidden: i64,
}

/// Core batched upsert shared by `page`, `bulk`, and `turn_end`.
#[allow(clippy::too_many_arguments)]
pub fn upsert_hub_messages_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    messages: &[&HubMessageDto],
    cas_map: &HashMap<String, ResolvedCasAttachment>,
    protected_msg_ids: &HashSet<String>,
    non_delete_protected_msg_ids: &HashSet<String>,
    active_gens: &HashSet<String>,
) -> Result<usize, String> {
    if messages.is_empty() {
        return Ok(0);
    }

    // 1. In-batch `msg_id` deduplication (last-win) AND in-batch `remote_ordinal` deduplication
    //    (last-win) so duplicate DTOs can never trigger FTS5 or partial-unique-ordinal conflicts.
    let mut last_idx_by_id: HashMap<&str, usize> = HashMap::with_capacity(messages.len());
    for (idx, msg) in messages.iter().enumerate() {
        if msg.id.is_empty()
            || msg.remote_ordinal < 0
            || active_gens.contains(&msg.id)
            || protected_msg_ids.contains(&msg.id)
        {
            continue;
        }
        last_idx_by_id.insert(msg.id.as_str(), idx);
    }
    if last_idx_by_id.is_empty() {
        return Ok(0);
    }
    let mut last_idx_by_ord: HashMap<i64, usize> = HashMap::with_capacity(last_idx_by_id.len());
    for (idx, msg) in messages.iter().enumerate() {
        if last_idx_by_id.get(msg.id.as_str()) == Some(&idx) {
            last_idx_by_ord.insert(msg.remote_ordinal, idx);
        }
    }
    let mut deduped: Vec<&HubMessageDto> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, msg)| {
            (last_idx_by_id.get(msg.id.as_str()) == Some(&idx)
                && last_idx_by_ord.get(&msg.remote_ordinal) == Some(&idx))
            .then_some(*msg)
        })
        .collect();

    // 1a. Fast O(1) PK probe: if the topic currently holds ZERO message rows (`existing_count == 0`,
    //     e.g. cold-start Bulk or initial Latest hydration), short-circuit all 4 `json_each`
    //     collision & diff pre-queries completely!
    let topic_has_existing_messages: bool = {
        let exists: i64 = tx
            .prepare_cached(
                "SELECT EXISTS(
                     SELECT 1 FROM messages
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                 )",
            )
            .map_err(|e| e.to_string())?
            .query_row(
                rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        exists != 0
    };

    let mut existing_msgs: HashMap<String, ExistingMsgRow> = HashMap::new();
    let mut existing_atts: HashMap<String, Vec<AttTuple>> = HashMap::new();
    let mut existing_refs: HashMap<String, Vec<RefTuple>> = HashMap::new();

    if topic_has_existing_messages {
        // 1b. Pre-resolve live `remote_ordinal` collisions against `idx_messages_topic_remote_ordinal_unique`:
        //     - If an unrelated stale hub row currently holds an incoming ordinal, delete it first
        //       (or skip the conflicting incoming row if the occupant is shielded/active_gen).
        //     - If another row in THIS SAME batch currently holds an incoming ordinal (ordinal shift),
        //       temporarily park it at `ord + 1_000_000_000_000` (satisfies `CHECK(remote_ordinal >= 0)`)
        //       until step 4 writes its final ordinal.
        let incoming_owner_by_ord: HashMap<i64, &str> = deduped
            .iter()
            .map(|m| (m.remote_ordinal, m.id.as_str()))
            .collect();
        let incoming_ordinals: Vec<i64> = incoming_owner_by_ord.keys().copied().collect();
        let incoming_ords_json = encode_json_i64_array(&incoming_ordinals)?;
        let incoming_id_set: HashSet<&str> = deduped.iter().map(|m| m.id.as_str()).collect();

        let mut park_ids: Vec<(String, i64)> = Vec::new();
        let mut evict_stale_ids: Vec<String> = Vec::new();
        let mut blocked_incoming_ords: HashSet<i64> = HashSet::new();
        {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT msg_id, remote_ordinal FROM messages
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                       AND deleted_at IS NULL
                       AND remote_ordinal IN (SELECT value FROM json_each(?4))",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    &incoming_ords_json
                ])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let existing_id: String = row.get(0).map_err(|e| e.to_string())?;
                let ord: i64 = row.get(1).map_err(|e| e.to_string())?;
                if incoming_owner_by_ord.get(&ord) == Some(&existing_id.as_str()) {
                    continue;
                }
                if incoming_id_set.contains(existing_id.as_str()) {
                    park_ids.push((existing_id, ord));
                } else if active_gens.contains(&existing_id)
                    || non_delete_protected_msg_ids.contains(&existing_id)
                {
                    blocked_incoming_ords.insert(ord);
                } else {
                    evict_stale_ids.push(existing_id);
                }
            }
        }
        if !evict_stale_ids.is_empty() {
            delete_hub_messages_by_ids_in_tx(
                tx,
                key,
                &evict_stale_ids,
                non_delete_protected_msg_ids,
            )?;
        }
        if !park_ids.is_empty() {
            let mut park_stmt = tx
                .prepare_cached(
                    "UPDATE messages SET remote_ordinal = ?1
                     WHERE owner_type = ?2 AND owner_id = ?3 AND topic_id = ?4 AND msg_id = ?5",
                )
                .map_err(|e| e.to_string())?;
            for (idx, (id, ord)) in park_ids.iter().enumerate() {
                let parked_ord = 1_000_000_000_000_i64
                    .saturating_add(*ord)
                    .saturating_add(idx as i64);
                park_stmt
                    .execute(rusqlite::params![
                        parked_ord,
                        &key.owner_type,
                        &key.owner_id,
                        &key.topic_id,
                        id
                    ])
                    .map_err(|e| e.to_string())?;
            }
        }
        if !blocked_incoming_ords.is_empty() {
            deduped.retain(|m| !blocked_incoming_ords.contains(&m.remote_ordinal));
            if deduped.is_empty() {
                return Ok(0);
            }
        }

        // 2. Single-statement `json_each` prefetch of existing rows & child tables.
        let msg_id_refs: Vec<&str> = deduped.iter().map(|m| m.id.as_str()).collect();
        let msg_ids_json = encode_json_str_array(&msg_id_refs)?;

        {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT msg_id, rowid, content, content_hash, updated_at, finish_reason, remote_ordinal, deleted_at
                     FROM messages
                     WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                       AND msg_id IN (SELECT value FROM json_each(?4))",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    &msg_ids_json
                ])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                existing_msgs.insert(
                    id,
                    ExistingMsgRow {
                        rowid: row.get(1).map_err(|e| e.to_string())?,
                        content: row.get(2).map_err(|e| e.to_string())?,
                        content_hash: row.get(3).map_err(|e| e.to_string())?,
                        updated_at: row.get(4).map_err(|e| e.to_string())?,
                        finish_reason: row.get(5).map_err(|e| e.to_string())?,
                        remote_ordinal: row.get(6).map_err(|e| e.to_string())?,
                        deleted_at: row.get(7).map_err(|e| e.to_string())?,
                    },
                );
            }
        }

        if !existing_msgs.is_empty() {
            let existing_id_refs: Vec<&str> = existing_msgs.keys().map(String::as_str).collect();
            let existing_ids_json = encode_json_str_array(&existing_id_refs)?;

            {
                let mut astmt = tx
                    .prepare_cached(
                        "SELECT msg_id, attachment_order, hash, display_name,
                                COALESCE(src, ''), COALESCE(status, ''), hidden_in_context
                         FROM message_attachments
                         WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                           AND msg_id IN (SELECT value FROM json_each(?4))
                         ORDER BY msg_id, attachment_order ASC",
                    )
                    .map_err(|e| e.to_string())?;
                let mut arows = astmt
                    .query(rusqlite::params![
                        &key.owner_type,
                        &key.owner_id,
                        &key.topic_id,
                        &existing_ids_json
                    ])
                    .map_err(|e| e.to_string())?;
                while let Some(row) = arows.next().map_err(|e| e.to_string())? {
                    let id: String = row.get(0).map_err(|e| e.to_string())?;
                    existing_atts.entry(id).or_default().push(AttTuple {
                        order: row.get(1).map_err(|e| e.to_string())?,
                        hash: row.get(2).map_err(|e| e.to_string())?,
                        display_name: row.get(3).map_err(|e| e.to_string())?,
                        src: row.get(4).map_err(|e| e.to_string())?,
                        status: row.get(5).map_err(|e| e.to_string())?,
                        hidden_in_context: row.get::<_, i64>(6).map_err(|e| e.to_string())? != 0,
                    });
                }
            }

            {
                let mut rstmt = tx
                    .prepare_cached(
                        "SELECT msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
                         FROM message_live_references
                         WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                           AND msg_id IN (SELECT value FROM json_each(?4))
                         ORDER BY msg_id, ref_order ASC",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rrows = rstmt
                    .query(rusqlite::params![
                        &key.owner_type,
                        &key.owner_id,
                        &key.topic_id,
                        &existing_ids_json
                    ])
                    .map_err(|e| e.to_string())?;
                while let Some(row) = rrows.next().map_err(|e| e.to_string())? {
                    let id: String = row.get(0).map_err(|e| e.to_string())?;
                    existing_refs.entry(id).or_default().push(RefTuple {
                        order: row.get(1).map_err(|e| e.to_string())?,
                        display_name: row.get(2).map_err(|e| e.to_string())?,
                        source_path: row.get(3).map_err(|e| e.to_string())?,
                        live_source: row.get(4).map_err(|e| e.to_string())?,
                        hidden_in_context: row.get::<_, i64>(5).map_err(|e| e.to_string())? != 0,
                    });
                }
            }
        }
    }

    // 3. Diff incoming messages against existing rows.
    let now = now_millis();
    let is_group = key.owner_type == "group";
    let group_id_val: Option<&str> = is_group.then_some(key.owner_id.as_str());

    let mut msg_upserts: Vec<MsgUpsertItem<'_>> = Vec::with_capacity(deduped.len());
    let mut render_cache_deletes: Vec<&str> = Vec::new();
    let mut fts_delete_rowids: Vec<i64> = Vec::new();
    let mut fts_upserts: Vec<(&str, &str)> = Vec::new();
    let mut att_catalog: HashMap<String, (&HubAttachmentDto, &str, i64)> = HashMap::new();
    let mut att_upserts: Vec<AttUpsertItem<'_>> = Vec::new();
    let mut att_trims: Vec<(&str, i32)> = Vec::new();
    let mut ref_upserts: Vec<RefUpsertItem<'_>> = Vec::new();
    let mut ref_trims: Vec<(&str, i32)> = Vec::new();

    for msg in &deduped {
        let content_hash = normalized_message_hash(msg);
        let existing = existing_msgs.get(&msg.id);
        let is_new = existing.is_none();
        let was_deleted = existing.is_some_and(|e| e.deleted_at.is_some());
        let content_changed = existing.is_none_or(|e| e.content != msg.content || was_deleted);
        let hash_changed = existing.is_none_or(|e| e.content_hash != content_hash || was_deleted);

        let valid_atts: Vec<(&HubAttachmentDto, String, &str, &str, &str)> = msg
            .attachments
            .iter()
            .filter_map(|att| {
                let hash = att.hash.to_ascii_lowercase();
                if !is_valid_cas_hash(&hash) {
                    return None;
                }
                let (status, src, internal_path) = cas_map
                    .get(&hash)
                    .map(|r| (r.status, r.src.as_str(), r.internal_path.as_str()))
                    .unwrap_or(("desktop_only", "", ""));
                Some((att, hash, status, src, internal_path))
            })
            .collect();

        let prev_atts = existing_atts.get(&msg.id).map(Vec::as_slice).unwrap_or(&[]);
        let attachments_changed = if is_new {
            !valid_atts.is_empty()
        } else {
            let desired: Vec<AttTuple> = valid_atts
                .iter()
                .enumerate()
                .map(|(idx, (att, hash, status, src, _))| AttTuple {
                    order: idx as i32,
                    hash: hash.clone(),
                    display_name: att.name.clone(),
                    src: (*src).to_string(),
                    status: (*status).to_string(),
                    hidden_in_context: att.hidden_in_context,
                })
                .collect();
            desired != prev_atts
        };

        let prev_refs = existing_refs.get(&msg.id).map(Vec::as_slice).unwrap_or(&[]);
        let live_refs_changed = if is_new {
            !msg.live_references.is_empty()
        } else {
            let desired: Vec<RefTuple> = msg
                .live_references
                .iter()
                .enumerate()
                .map(|(idx, lr): (usize, &HubLiveReferenceDto)| RefTuple {
                    order: idx as i32,
                    display_name: lr.name.clone(),
                    source_path: lr.source_path.clone(),
                    live_source: if lr.live_source.is_empty() {
                        "note".to_string()
                    } else {
                        lr.live_source.clone()
                    },
                    hidden_in_context: lr.hidden_in_context,
                })
                .collect();
            desired != prev_refs
        };

        let ordinal_or_finish_changed = existing.is_some_and(|e| {
            e.remote_ordinal != Some(msg.remote_ordinal) || e.finish_reason != msg.finish_reason
        });

        let effective_updated_at = match existing {
            None => msg.updated_at.max(msg.timestamp),
            Some(prev) if hash_changed || attachments_changed || live_refs_changed => now
                .max(prev.updated_at.saturating_add(1))
                .max(msg.updated_at),
            Some(prev) => prev.updated_at.max(msg.updated_at),
        };

        let speaker_agent_id = if is_group {
            msg.speaker_agent_id.as_deref()
        } else {
            None
        };

        if is_new
            || content_changed
            || hash_changed
            || attachments_changed
            || live_refs_changed
            || ordinal_or_finish_changed
        {
            msg_upserts.push(MsgUpsertItem {
                msg,
                content_hash,
                effective_updated_at,
                speaker_agent_id,
            });
        }

        if !is_new && (content_changed || hash_changed) {
            render_cache_deletes.push(msg.id.as_str());
        }

        if is_new || content_changed {
            if let Some(prev) = existing {
                fts_delete_rowids.push(prev.rowid);
            }
            fts_upserts.push((msg.id.as_str(), msg.content.as_str()));
        }

        if attachments_changed {
            for (idx, (att, hash, status, src, internal_path)) in valid_atts.iter().enumerate() {
                let att_created = att.created_at.unwrap_or(msg.timestamp);
                att_catalog
                    .entry(hash.clone())
                    .or_insert((att, *internal_path, att_created));
                att_upserts.push(AttUpsertItem {
                    msg_id: msg.id.as_str(),
                    order: idx as i32,
                    hash: hash.clone(),
                    display_name: att.name.as_str(),
                    src,
                    status,
                    created_at: att_created,
                    hidden: if att.hidden_in_context { 1 } else { 0 },
                });
            }
            if !is_new && prev_atts.len() > valid_atts.len() {
                att_trims.push((msg.id.as_str(), valid_atts.len() as i32));
            }
        }

        if live_refs_changed {
            for (idx, lr) in msg.live_references.iter().enumerate() {
                let src = if lr.live_source.is_empty() {
                    "note"
                } else {
                    lr.live_source.as_str()
                };
                ref_upserts.push(RefUpsertItem {
                    msg_id: msg.id.as_str(),
                    order: idx as i32,
                    display_name: lr.name.as_str(),
                    source_path: lr.source_path.as_str(),
                    live_source: src,
                    hidden: if lr.hidden_in_context { 1 } else { 0 },
                });
            }
            if !is_new && prev_refs.len() > msg.live_references.len() {
                ref_trims.push((msg.id.as_str(), msg.live_references.len() as i32));
            }
        }
    }

    // 4. Fixed-chunk multi-row `INSERT INTO messages ... RETURNING msg_id, rowid`
    //    Note: clear any colliding remote_ordinal before inserting if an ordinal shifted
    //    on an already-cached row (unique partial index `idx_messages_topic_remote_ordinal_unique`).
    let mut rowids_by_msg_id: HashMap<String, i64> = HashMap::with_capacity(msg_upserts.len());
    let is_group_i32 = if is_group { 1_i32 } else { 0_i32 };

    let full_msg_sql = full_msg_upsert_sql();
    let single_msg_sql = single_msg_upsert_sql();

    let full_chunks = msg_upserts.chunks_exact(MSG_FULL_CHUNK);
    let remainder = full_chunks.remainder();
    for chunk in full_chunks {
        let mut stmt = tx.prepare_cached(full_msg_sql).map_err(|e| e.to_string())?;
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(MSG_FULL_CHUNK * 16);
        for item in chunk {
            push_msg_params(&mut params, key, item, &is_group_i32, &group_id_val);
        }
        let mut rows = stmt
            .query(params.as_slice())
            .map_err(|e| format!("批量写入 Hub 消息失败: {e}"))?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            rowids_by_msg_id.insert(
                row.get::<_, String>(0).map_err(|e| e.to_string())?,
                row.get::<_, i64>(1).map_err(|e| e.to_string())?,
            );
        }
    }
    if !remainder.is_empty() {
        let mut stmt = tx
            .prepare_cached(single_msg_sql)
            .map_err(|e| e.to_string())?;
        for item in remainder {
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(16);
            push_msg_params(&mut params, key, item, &is_group_i32, &group_id_val);
            let mut rows = stmt
                .query(params.as_slice())
                .map_err(|e| format!("写入 Hub 消息({}) 失败: {e}", item.msg.id))?;
            if let Some(row) = rows.next().map_err(|e| e.to_string())? {
                rowids_by_msg_id.insert(
                    row.get::<_, String>(0).map_err(|e| e.to_string())?,
                    row.get::<_, i64>(1).map_err(|e| e.to_string())?,
                );
            }
        }
    }

    // 5. Invalidate stale render_cache via single `json_each` statement.
    if !render_cache_deletes.is_empty() {
        let del_json = encode_json_str_array(&render_cache_deletes)?;
        tx.prepare_cached(
            "DELETE FROM render_cache
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND msg_id IN (SELECT value FROM json_each(?4))",
        )
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            &del_json
        ])
        .map_err(|e| e.to_string())?;
    }

    // 6. FTS5 sync anchored on `rowid = messages.rowid` (idempotent with restore trigger).
    let fts_with_rowids: Vec<(i64, &str, &str)> = fts_upserts
        .into_iter()
        .filter_map(|(id, content)| {
            rowids_by_msg_id
                .get(id)
                .copied()
                .or_else(|| existing_msgs.get(id).map(|e| e.rowid))
                .map(|rid| (rid, id, content))
        })
        .collect();
    if !fts_delete_rowids.is_empty() {
        let del_rowids_json = encode_json_i64_array(&fts_delete_rowids)?;
        tx.prepare_cached(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT value FROM json_each(?1))",
        )
        .map_err(|e| e.to_string())?
        .execute([&del_rowids_json])
        .map_err(|e| e.to_string())?;
    }
    if !fts_with_rowids.is_empty() {
        let full_fts_sql = full_fts_insert_sql();
        let single_fts_sql =
            "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
        let fts_chunks = fts_with_rowids.chunks_exact(FTS_FULL_CHUNK);
        let fts_rem = fts_chunks.remainder();
        for chunk in fts_chunks {
            let mut stmt = tx.prepare_cached(full_fts_sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(FTS_FULL_CHUNK * 6);
            for (rid, id, content) in chunk {
                params.push(rid);
                params.push(id);
                params.push(&key.topic_id);
                params.push(content);
                params.push(&key.owner_type);
                params.push(&key.owner_id);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入 Hub FTS 失败: {e}"))?;
        }
        if !fts_rem.is_empty() {
            let mut stmt = tx
                .prepare_cached(single_fts_sql)
                .map_err(|e| e.to_string())?;
            for (rid, id, content) in fts_rem {
                stmt.execute(rusqlite::params![
                    rid,
                    id,
                    &key.topic_id,
                    content,
                    &key.owner_type,
                    &key.owner_id
                ])
                .map_err(|e| format!("写入 Hub FTS 失败: {e}"))?;
            }
        }
    }

    // 7. Attachments catalog + message_attachments
    if !att_catalog.is_empty() {
        let catalog_items: Vec<(&String, &HubAttachmentDto, &str, i64, i64)> = att_catalog
            .iter()
            .map(|(hash, (att, path, created))| {
                (
                    hash,
                    *att,
                    *path,
                    *created,
                    i64::try_from(att.size).unwrap_or(i64::MAX),
                )
            })
            .collect();
        let full_cat_sql = full_att_catalog_upsert_sql();
        let single_cat_sql = single_att_catalog_upsert_sql();
        let chunks = catalog_items.chunks_exact(ATT_CAT_FULL_CHUNK);
        let rem = chunks.remainder();
        for chunk in chunks {
            let mut stmt = tx.prepare_cached(full_cat_sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(ATT_CAT_FULL_CHUNK * 6);
            for (hash, att, path, created, size_i64) in chunk {
                params.push(*hash);
                params.push(&att.mime_type);
                params.push(size_i64);
                params.push(path);
                params.push(created);
                params.push(&now);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入附件索引失败: {e}"))?;
        }
        if !rem.is_empty() {
            let mut stmt = tx
                .prepare_cached(single_cat_sql)
                .map_err(|e| e.to_string())?;
            for (hash, att, path, created, size_i64) in rem {
                stmt.execute(rusqlite::params![
                    *hash,
                    &att.mime_type,
                    size_i64,
                    path,
                    created,
                    now
                ])
                .map_err(|e| format!("写入附件索引({}) 失败: {e}", hash))?;
            }
        }
    }

    if !att_upserts.is_empty() {
        let full_ma_sql = full_msg_att_upsert_sql();
        let single_ma_sql = single_msg_att_upsert_sql();
        let chunks = att_upserts.chunks_exact(MA_FULL_CHUNK);
        let rem = chunks.remainder();
        for chunk in chunks {
            let mut stmt = tx.prepare_cached(full_ma_sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(MA_FULL_CHUNK * 11);
            for item in chunk {
                params.push(&key.owner_type);
                params.push(&key.owner_id);
                params.push(&key.topic_id);
                params.push(&item.msg_id);
                params.push(&item.hash);
                params.push(&item.order);
                params.push(&item.display_name);
                params.push(&item.src);
                params.push(&item.status);
                params.push(&item.created_at);
                params.push(&item.hidden);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入消息附件关联失败: {e}"))?;
        }
        if !rem.is_empty() {
            let mut stmt = tx
                .prepare_cached(single_ma_sql)
                .map_err(|e| e.to_string())?;
            for item in rem {
                stmt.execute(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    item.msg_id,
                    &item.hash,
                    item.order,
                    item.display_name,
                    item.src,
                    item.status,
                    item.created_at,
                    item.hidden
                ])
                .map_err(|e| format!("写入消息附件关联({}) 失败: {e}", item.msg_id))?;
            }
        }
    }

    if !att_trims.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "DELETE FROM message_attachments
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND msg_id = ?4
                   AND attachment_order >= ?5",
            )
            .map_err(|e| e.to_string())?;
        for (msg_id, len) in att_trims {
            stmt.execute(rusqlite::params![
                &key.owner_type,
                &key.owner_id,
                &key.topic_id,
                msg_id,
                len
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    // 8. Live references
    if !ref_upserts.is_empty() {
        let full_lr_sql = full_live_ref_upsert_sql();
        let single_lr_sql = single_live_ref_upsert_sql();
        let chunks = ref_upserts.chunks_exact(LR_FULL_CHUNK);
        let rem = chunks.remainder();
        for chunk in chunks {
            let mut stmt = tx.prepare_cached(full_lr_sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(LR_FULL_CHUNK * 9);
            for item in chunk {
                params.push(&key.owner_type);
                params.push(&key.owner_id);
                params.push(&key.topic_id);
                params.push(&item.msg_id);
                params.push(&item.order);
                params.push(&item.display_name);
                params.push(&item.source_path);
                params.push(&item.live_source);
                params.push(&item.hidden);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入实时引用失败: {e}"))?;
        }
        if !rem.is_empty() {
            let mut stmt = tx
                .prepare_cached(single_lr_sql)
                .map_err(|e| e.to_string())?;
            for item in rem {
                stmt.execute(rusqlite::params![
                    &key.owner_type,
                    &key.owner_id,
                    &key.topic_id,
                    item.msg_id,
                    item.order,
                    item.display_name,
                    item.source_path,
                    item.live_source,
                    item.hidden
                ])
                .map_err(|e| format!("写入实时引用({}) 失败: {e}", item.msg_id))?;
            }
        }
    }

    if !ref_trims.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "DELETE FROM message_live_references
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND msg_id = ?4
                   AND ref_order >= ?5",
            )
            .map_err(|e| e.to_string())?;
        for (msg_id, len) in ref_trims {
            stmt.execute(rusqlite::params![
                &key.owner_type,
                &key.owner_id,
                &key.topic_id,
                msg_id,
                len
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    Ok(msg_upserts.len())
}

fn push_msg_params<'a>(
    params: &mut Vec<&'a dyn ToSql>,
    key: &'a TopicKey,
    item: &'a MsgUpsertItem<'a>,
    is_group_i32: &'a i32,
    group_id_val: &'a Option<&'a str>,
) {
    params.push(&key.owner_type);
    params.push(&key.owner_id);
    params.push(&key.topic_id);
    params.push(&item.msg.id);
    params.push(&item.msg.role);
    params.push(&item.msg.name);
    params.push(&item.speaker_agent_id);
    params.push(&item.msg.content);
    params.push(&item.msg.timestamp);
    params.push(is_group_i32);
    params.push(group_id_val);
    params.push(&item.msg.finish_reason);
    params.push(&item.content_hash);
    params.push(&item.msg.timestamp);
    params.push(&item.effective_updated_at);
    params.push(&item.msg.remote_ordinal);
}

fn build_multi_row_sql(prefix: &str, tuple: &str, count: usize, suffix: &str) -> String {
    let mut sql = String::with_capacity(prefix.len() + (tuple.len() + 2) * count + suffix.len());
    sql.push_str(prefix);
    for i in 0..count {
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push_str(tuple);
    }
    sql.push_str(suffix);
    sql
}

const MSG_UPSERT_PREFIX: &str = "INSERT INTO messages (
    owner_type, owner_id, topic_id, msg_id, role, name, agent_id, content,
    timestamp, is_group_message, group_id, finish_reason, content_hash,
    created_at, updated_at, deleted_at, sync_origin, remote_ordinal
 ) VALUES ";
const MSG_UPSERT_TUPLE: &str = "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, 'hub', ?)";
const MSG_UPSERT_SUFFIX: &str = " ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
    role = excluded.role,
    name = excluded.name,
    agent_id = excluded.agent_id,
    content = excluded.content,
    timestamp = excluded.timestamp,
    is_group_message = excluded.is_group_message,
    group_id = excluded.group_id,
    finish_reason = excluded.finish_reason,
    content_hash = excluded.content_hash,
    updated_at = excluded.updated_at,
    deleted_at = NULL,
    sync_origin = 'hub',
    remote_ordinal = excluded.remote_ordinal
 RETURNING msg_id, rowid";

const ATT_CAT_SUFFIX: &str = " ON CONFLICT(hash) DO UPDATE SET
    mime_type = CASE
        WHEN attachments.internal_path <> '' AND attachments.mime_type <> '' THEN attachments.mime_type
        WHEN excluded.mime_type <> '' THEN excluded.mime_type
        ELSE attachments.mime_type
    END,
    size = CASE
        WHEN attachments.internal_path <> '' AND attachments.size > 0 THEN attachments.size
        WHEN excluded.size > 0 THEN excluded.size
        ELSE attachments.size
    END,
    internal_path = CASE WHEN attachments.internal_path <> '' THEN attachments.internal_path ELSE excluded.internal_path END,
    updated_at = MAX(attachments.updated_at, excluded.updated_at)";

const MA_UPSERT_PREFIX: &str = "INSERT INTO message_attachments (
    owner_type, owner_id, topic_id, msg_id, hash, attachment_order,
    display_name, src, status, created_at, hidden_in_context
 ) VALUES ";
const MA_UPSERT_SUFFIX: &str =
    " ON CONFLICT(owner_type, owner_id, topic_id, msg_id, attachment_order) DO UPDATE SET
    hash = excluded.hash,
    display_name = excluded.display_name,
    src = excluded.src,
    status = excluded.status,
    created_at = excluded.created_at,
    hidden_in_context = excluded.hidden_in_context";

const LR_UPSERT_PREFIX: &str = "INSERT INTO message_live_references (
    owner_type, owner_id, topic_id, msg_id, ref_order,
    display_name, source_path, live_source, hidden_in_context
 ) VALUES ";
const LR_UPSERT_SUFFIX: &str =
    " ON CONFLICT(owner_type, owner_id, topic_id, msg_id, ref_order) DO UPDATE SET
    display_name = excluded.display_name,
    source_path = excluded.source_path,
    live_source = excluded.live_source,
    hidden_in_context = excluded.hidden_in_context";

fn full_msg_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            MSG_UPSERT_PREFIX,
            MSG_UPSERT_TUPLE,
            MSG_FULL_CHUNK,
            MSG_UPSERT_SUFFIX,
        )
    })
}

fn single_msg_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(MSG_UPSERT_PREFIX, MSG_UPSERT_TUPLE, 1, MSG_UPSERT_SUFFIX)
    })
}

fn full_fts_insert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id) VALUES ",
            "(?, ?, ?, ?, ?, ?)",
            FTS_FULL_CHUNK,
            "",
        )
    })
}

fn full_att_catalog_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            "INSERT INTO attachments (hash, mime_type, size, internal_path, created_at, updated_at) VALUES ",
            "(?, ?, ?, ?, ?, ?)",
            ATT_CAT_FULL_CHUNK,
            ATT_CAT_SUFFIX,
        )
    })
}

fn single_att_catalog_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            "INSERT INTO attachments (hash, mime_type, size, internal_path, created_at, updated_at) VALUES ",
            "(?, ?, ?, ?, ?, ?)",
            1,
            ATT_CAT_SUFFIX,
        )
    })
}

fn full_msg_att_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            MA_UPSERT_PREFIX,
            "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            MA_FULL_CHUNK,
            MA_UPSERT_SUFFIX,
        )
    })
}

fn single_msg_att_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            MA_UPSERT_PREFIX,
            "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            1,
            MA_UPSERT_SUFFIX,
        )
    })
}

fn full_live_ref_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            LR_UPSERT_PREFIX,
            "(?, ?, ?, ?, ?, ?, ?, ?, ?)",
            LR_FULL_CHUNK,
            LR_UPSERT_SUFFIX,
        )
    })
}

fn single_live_ref_upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        build_multi_row_sql(
            LR_UPSERT_PREFIX,
            "(?, ?, ?, ?, ?, ?, ?, ?, ?)",
            1,
            LR_UPSERT_SUFFIX,
        )
    })
}
