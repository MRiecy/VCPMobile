//! Unified `rusqlite` directory repository for `bootstrap`, `changes`, archived
//! topic catalog pruning, avatar persistence, and `hub_sync_state`.
//!
//! Key guarantees over the retired `sqlx` implementation:
//! - Runs through the single [`HubWriteExecutor`] (eliminates dual-track SQL drift);
//! - Re-checks outbox shields fresh INSIDE each bootstrap chunk tx (eliminates cross-chunk TOCTOU);
//! - Checks destructive outbox AND `VersionOrder::Stale` in `apply_changes` (never purges shielded topics);
//! - Unifies `updated_at = MAX(topics.updated_at, excluded.updated_at)` across active & archived topics;
//! - Eliminates N+1 orphan owner checks with single `WHERE NOT EXISTS` queries;
//! - Returns exact updated/restored `OwnerKey`s for granular `AvatarsUpdated` events.

use super::message_repo::{
    persist_topic_state_in_tx, prune_out_of_bounds_hub_messages_in_tx, purge_remote_messages_in_tx,
    recompute_topic_activity_in_tx,
};
use super::writer::{HubWriteExecutor, TxControl};
use crate::vcp_modules::avatar_service::is_valid_avatar_owner;
use crate::vcp_modules::hub::shield::{
    has_pending_avatar_outbox_in_tx, has_pending_owner_outbox_in_tx,
    has_pending_topic_destructive_outbox_in_tx, has_pending_topic_meta_outbox_in_tx,
    pending_outbox_message_ids_in_tx,
};
use crate::vcp_modules::hub::state::{
    decide_topic_transition, normalize_agent_dto, normalize_group_dto, normalize_topic_dto,
    TopicCacheState, TopicTransitionDecision, TopicTransitionEvent, WatermarkVersion,
};
use crate::vcp_modules::hub::types::{
    AvatarFetchTarget, HubAvatarMetaDto, HubBootstrapResponse, HubChangesResponse, HubOwnerDto,
    HubTopicDto, HUB_PROTOCOL_VERSION,
};
use crate::vcp_modules::infra::utils::{calculate_sha256, now_millis};
use crate::vcp_modules::topic_types::{OwnerKey, TopicKey};
use rusqlite::Transaction;
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};

pub const KEY_HUB_EPOCH: &str = "hub_epoch";
pub const KEY_LAST_APPLIED_SEQ: &str = "last_applied_seq";
pub const KEY_LAST_BOOTSTRAP_AT: &str = "last_bootstrap_at";
pub const KEY_HUB_URL_FINGERPRINT: &str = "hub_url_fingerprint";
pub const KEY_PROTOCOL_VERSION: &str = "protocol_version";

const BOOTSTRAP_BATCH_SIZE: usize = 250;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubSyncStateRecord {
    pub hub_epoch: Option<String>,
    pub last_applied_seq: i64,
    pub last_bootstrap_at: i64,
    pub url_fingerprint: Option<String>,
    pub protocol_version: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct BootstrapApplyOutcome {
    pub hub_epoch: String,
    pub last_applied_seq: i64,
    pub avatars_to_fetch: Vec<AvatarFetchTarget>,
    pub avatars_restored_owners: Vec<OwnerKey>,
    pub unbound_topics: Vec<TopicKey>,
    pub soft_deleted_topics: Vec<TopicKey>,
    pub soft_deleted_owners: Vec<OwnerKey>,
}

#[derive(Debug, Clone, Default)]
pub struct ChangesApplyOutcome {
    pub last_applied_seq: i64,
    pub owners_changed: bool,
    pub avatars_to_fetch: Vec<AvatarFetchTarget>,
    pub avatars_restored_owners: Vec<OwnerKey>,
    pub dirty_topics: Vec<TopicKey>,
    pub history_reset_topics: Vec<TopicKey>,
    pub recovered_topics: Vec<TopicKey>,
    pub archived_topics: Vec<TopicKey>,
    pub unbound_topics: Vec<TopicKey>,
    pub soft_deleted_topics: Vec<TopicKey>,
    pub soft_deleted_owners: Vec<OwnerKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopicRemovalResult {
    IgnoredMissing,
    Unbound,
    SoftDeleted,
}

/// Fast read-only `sqlx` helper for `hub_sync_state`.
pub async fn read_hub_sync_state(pool: &SqlitePool) -> Result<HubSyncStateRecord, String> {
    let rows = sqlx::query("SELECT key, value FROM hub_sync_state")
        .fetch_all(pool)
        .await
        .map_err(|e| format!("读取 hub_sync_state 失败: {e}"))?;
    let mut state = HubSyncStateRecord::default();
    for row in rows {
        let key: String = row.try_get("key").map_err(|e| e.to_string())?;
        let val: String = row.try_get("value").map_err(|e| e.to_string())?;
        match key.as_str() {
            KEY_HUB_EPOCH if !val.is_empty() => state.hub_epoch = Some(val),
            KEY_LAST_APPLIED_SEQ => state.last_applied_seq = val.parse().unwrap_or(0),
            KEY_LAST_BOOTSTRAP_AT => state.last_bootstrap_at = val.parse().unwrap_or(0),
            KEY_HUB_URL_FINGERPRINT if !val.is_empty() => state.url_fingerprint = Some(val),
            KEY_PROTOCOL_VERSION => state.protocol_version = val.parse().ok(),
            _ => {}
        }
    }
    Ok(state)
}

fn set_hub_sync_state_kv_in_tx(tx: &Transaction<'_>, key: &str, value: &str) -> Result<(), String> {
    tx.prepare_cached(
        "INSERT INTO hub_sync_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .map_err(|e| e.to_string())?
    .execute(rusqlite::params![key, value])
    .map_err(|e| format!("更新 hub_sync_state({key}) 失败: {e}"))?;
    Ok(())
}

fn topic_has_unsynced_local_messages_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<bool, String> {
    let exists: i64 = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                   AND sync_origin = 'local' AND remote_ordinal IS NULL
                   AND deleted_at IS NULL
             )",
        )
        .map_err(|e| e.to_string())?
        .query_row(
            rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(exists != 0)
}

fn remove_or_unbind_topic_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
    deleted_at: i64,
) -> Result<TopicRemovalResult, String> {
    let exists: i64 = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM topics
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
             )",
        )
        .map_err(|e| e.to_string())?
        .query_row(
            rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if exists == 0 {
        return Ok(TopicRemovalResult::IgnoredMissing);
    }

    purge_remote_messages_in_tx(tx, key, false)?;

    if topic_has_unsynced_local_messages_in_tx(tx, key)? {
        tx.prepare_cached(
            "UPDATE topics
             SET remote_msg_count = NULL,
                 remote_last_message_at = 0,
                 remote_epoch = '',
                 remote_reset_seq = 0,
                 remote_change_seq = 0,
                 last_synced_seq = 0,
                 tail_lo = NULL,
                 tail_seq = 0,
                 around_lo = NULL,
                 around_hi = NULL
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3",
        )
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id
        ])
        .map_err(|e| e.to_string())?;
        recompute_topic_activity_in_tx(tx, key)?;
        Ok(TopicRemovalResult::Unbound)
    } else {
        tx.prepare_cached(
            "UPDATE topics
             SET deleted_at = COALESCE(deleted_at, ?1),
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
             WHERE owner_type = ?2 AND owner_id = ?3 AND topic_id = ?4",
        )
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![
            deleted_at,
            &key.owner_type,
            &key.owner_id,
            &key.topic_id
        ])
        .map_err(|e| e.to_string())?;
        Ok(TopicRemovalResult::SoftDeleted)
    }
}

fn upsert_owner_in_tx(
    tx: &Transaction<'_>,
    owner: &HubOwnerDto,
    now_ms: i64,
) -> Result<(), String> {
    if owner.owner_id.is_empty() {
        return Ok(());
    }
    if has_pending_owner_outbox_in_tx(tx, &owner.owner_type, &owner.owner_id)? {
        return Ok(());
    }

    match owner.owner_type.as_str() {
        "agent" => {
            let meta = normalize_agent_dto(owner, now_ms);
            // Strictly preserve mobile_system_prompt, use_temperature, voice_config.
            tx.prepare_cached(
                "INSERT INTO agents (
                    owner_type, agent_id, name, system_prompt, model, temperature,
                    context_token_limit, max_output_tokens, stream_output,
                    updated_at, deleted_at
                 ) VALUES ('agent', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)
                 ON CONFLICT(owner_type, agent_id) DO UPDATE SET
                    name = excluded.name,
                    system_prompt = excluded.system_prompt,
                    model = excluded.model,
                    temperature = excluded.temperature,
                    context_token_limit = excluded.context_token_limit,
                    max_output_tokens = excluded.max_output_tokens,
                    stream_output = excluded.stream_output,
                    updated_at = MAX(agents.updated_at, excluded.updated_at),
                    deleted_at = NULL",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                &meta.agent_id,
                &meta.name,
                &meta.system_prompt,
                &meta.model,
                meta.temperature,
                meta.context_token_limit,
                meta.max_output_tokens,
                if meta.stream_output { 1_i32 } else { 0_i32 },
                meta.updated_at
            ])
            .map_err(|e| format!("写入 Agent({}) 失败: {e}", owner.owner_id))?;
        }
        "group" => {
            let meta = normalize_group_dto(owner, now_ms)?;
            // Filter out locally tombstoned agents cleanly inside this tx.
            let mut canonical_members = Vec::with_capacity(meta.members.len());
            if !meta.members.is_empty() {
                let mut tomb_stmt = tx
                    .prepare_cached(
                        "SELECT deleted_at FROM agents WHERE owner_type = 'agent' AND agent_id = ?1",
                    )
                    .map_err(|e| e.to_string())?;
                for member in &meta.members {
                    let tombstoned: Option<Option<i64>> = {
                        let mut rows = tomb_stmt.query([member]).map_err(|e| e.to_string())?;
                        match rows.next().map_err(|e| e.to_string())? {
                            Some(row) => Some(row.get(0).map_err(|e| e.to_string())?),
                            None => None,
                        }
                    };
                    if !matches!(tombstoned, Some(Some(_))) {
                        canonical_members.push(member.as_str());
                    }
                }
            }

            tx.prepare_cached(
                "INSERT INTO groups (
                    owner_type, group_id, name, mode, mode_settings_json,
                    enable_context_message_window, context_message_window_size,
                    group_prompt, invite_prompt,
                    use_unified_model, unified_model, tag_match_mode, member_tags,
                    created_at, updated_at, deleted_at
                 ) VALUES ('group', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL)
                 ON CONFLICT(owner_type, group_id) DO UPDATE SET
                    name = excluded.name,
                    mode = excluded.mode,
                    mode_settings_json = CASE WHEN ?15 THEN excluded.mode_settings_json ELSE groups.mode_settings_json END,
                    enable_context_message_window = COALESCE(?16, groups.enable_context_message_window),
                    context_message_window_size = COALESCE(?17, groups.context_message_window_size),
                    group_prompt = excluded.group_prompt,
                    invite_prompt = excluded.invite_prompt,
                    use_unified_model = excluded.use_unified_model,
                    unified_model = excluded.unified_model,
                    tag_match_mode = excluded.tag_match_mode,
                    member_tags = excluded.member_tags,
                    created_at = excluded.created_at,
                    updated_at = MAX(groups.updated_at, excluded.updated_at),
                    deleted_at = NULL",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                &meta.group_id,
                &meta.name,
                &meta.mode,
                &meta.mode_settings_json,
                meta.enable_context_message_window.unwrap_or(0),
                meta.context_message_window_size.unwrap_or(100),
                &meta.group_prompt,
                &meta.invite_prompt,
                if meta.use_unified_model { 1_i32 } else { 0_i32 },
                &meta.unified_model,
                &meta.tag_match_mode,
                &meta.member_tags_json,
                meta.created_at,
                meta.updated_at,
                if meta.has_mode_settings { 1_i32 } else { 0_i32 },
                meta.enable_context_message_window,
                meta.context_message_window_size
            ])
            .map_err(|e| format!("写入 Group({}) 失败: {e}", owner.owner_id))?;

            tx.prepare_cached("DELETE FROM group_members WHERE group_id = ?1")
                .map_err(|e| e.to_string())?
                .execute([&meta.group_id])
                .map_err(|e| e.to_string())?;
            let mut ins = tx
                .prepare_cached(
                    "INSERT INTO group_members (group_id, agent_id, sort_order, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| e.to_string())?;
            for (idx, member) in canonical_members.iter().enumerate() {
                ins.execute(rusqlite::params![
                    &meta.group_id,
                    *member,
                    idx as i64,
                    meta.updated_at
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        _ => {}
    }

    Ok(())
}

fn remove_owner_in_tx(
    tx: &Transaction<'_>,
    owner_type: &str,
    owner_id: &str,
    deleted_at: i64,
    unbound_out: &mut Vec<TopicKey>,
    soft_deleted_out: &mut Vec<TopicKey>,
    soft_deleted_owners_out: &mut Vec<OwnerKey>,
) -> Result<(), String> {
    if has_pending_owner_outbox_in_tx(tx, owner_type, owner_id)? {
        return Ok(());
    }
    let exists: i64 = match owner_type {
        "agent" => tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE owner_type = 'agent' AND agent_id = ?1)",
            )
            .map_err(|e| e.to_string())?
            .query_row([owner_id], |r| r.get(0))
            .map_err(|e| e.to_string())?,
        "group" => tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM groups WHERE owner_type = 'group' AND group_id = ?1)",
            )
            .map_err(|e| e.to_string())?
            .query_row([owner_id], |r| r.get(0))
            .map_err(|e| e.to_string())?,
        _ => return Ok(()),
    };
    if exists == 0 {
        return Ok(());
    }

    let topic_ids: Vec<String> = {
        let mut stmt = tx
            .prepare_cached(
                "SELECT topic_id FROM topics
                 WHERE owner_type = ?1 AND owner_id = ?2 AND deleted_at IS NULL",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![owner_type, owner_id])
            .map_err(|e| e.to_string())?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            ids.push(row.get::<_, String>(0).map_err(|e| e.to_string())?);
        }
        ids
    };

    let mut has_kept_local_topic = false;
    for topic_id in topic_ids {
        let key = TopicKey::new(owner_type, owner_id, &topic_id);
        match remove_or_unbind_topic_in_tx(tx, &key, deleted_at)? {
            TopicRemovalResult::Unbound => {
                has_kept_local_topic = true;
                unbound_out.push(key);
            }
            TopicRemovalResult::SoftDeleted => {
                soft_deleted_out.push(key);
            }
            TopicRemovalResult::IgnoredMissing => {}
        }
    }

    if !has_kept_local_topic {
        match owner_type {
            "agent" => {
                tx.prepare_cached(
                    "UPDATE agents
                     SET deleted_at = COALESCE(deleted_at, ?1), updated_at = MAX(updated_at, ?2)
                     WHERE owner_type = 'agent' AND agent_id = ?3",
                )
                .map_err(|e| e.to_string())?
                .execute(rusqlite::params![deleted_at, deleted_at, owner_id])
                .map_err(|e| e.to_string())?;
            }
            "group" => {
                tx.prepare_cached(
                    "UPDATE groups
                     SET deleted_at = COALESCE(deleted_at, ?1), updated_at = MAX(updated_at, ?2)
                     WHERE owner_type = 'group' AND group_id = ?3",
                )
                .map_err(|e| e.to_string())?
                .execute(rusqlite::params![deleted_at, deleted_at, owner_id])
                .map_err(|e| e.to_string())?;
            }
            _ => {}
        }
        tx.prepare_cached("DELETE FROM avatars WHERE owner_type = ?1 AND owner_id = ?2")
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![owner_type, owner_id])
            .map_err(|e| e.to_string())?;
        soft_deleted_owners_out.push(OwnerKey::new(owner_type, owner_id));
    }

    Ok(())
}

fn upsert_archived_topic_in_tx(
    tx: &Transaction<'_>,
    topic: &HubTopicDto,
    fallback_epoch: &str,
    now_ms: i64,
) -> Result<(), String> {
    let key = topic.key();
    if !key.is_valid() {
        return Ok(());
    }
    if has_pending_topic_destructive_outbox_in_tx(tx, &key)?
        || has_pending_topic_meta_outbox_in_tx(tx, &key)?
    {
        return Ok(());
    }
    let meta = normalize_topic_dto(topic, fallback_epoch, now_ms);
    let archived_at = meta.archived_at.unwrap_or(now_ms);
    let prev_remote_count =
        read_topic_row_any_in_tx(tx, &key)?.and_then(|(_, _, count, _, _)| count);

    tx.prepare_cached(
        "INSERT INTO topics (
            owner_type, owner_id, topic_id, title, created_at, updated_at,
            last_message_updated_at, unread, unread_count, msg_count,
            deleted_at,
            remote_msg_count, remote_last_message_at, remote_epoch, remote_reset_seq,
            remote_change_seq, last_synced_seq, tail_lo, tail_seq, around_lo, around_hi,
            is_archived, archived_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, NULL, ?10, ?11, ?12, ?13, ?14, 0, NULL, 0, NULL, NULL, 1, ?15)
         ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
            title = excluded.title,
            updated_at = MAX(topics.updated_at, excluded.updated_at),
            last_message_updated_at = MAX(topics.last_message_updated_at, excluded.last_message_updated_at),
            deleted_at = NULL,
            remote_msg_count = excluded.remote_msg_count,
            remote_last_message_at = excluded.remote_last_message_at,
            remote_epoch = CASE WHEN excluded.remote_epoch <> '' THEN excluded.remote_epoch ELSE topics.remote_epoch END,
            remote_reset_seq = excluded.remote_reset_seq,
            remote_change_seq = MAX(topics.remote_change_seq, excluded.remote_change_seq),
            is_archived = 1,
            archived_at = COALESCE(excluded.archived_at, topics.archived_at)",
    )
    .map_err(|e| e.to_string())?
    .execute(rusqlite::params![
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &meta.title,
        meta.created_at,
        meta.updated_at,
        meta.remote_last_message_at,
        if meta.unread { 1_i32 } else { 0_i32 },
        meta.remote_msg_count,
        meta.remote_msg_count,
        meta.remote_last_message_at,
        &meta.version.epoch,
        meta.version.reset_seq,
        meta.remote_change_seq,
        archived_at
    ])
    .map_err(|e| format!("写入归档话题({}) 失败: {e}", key.topic_id))?;

    if prev_remote_count.is_some_and(|old| meta.remote_msg_count < old) {
        let (_, non_delete_shield) = pending_outbox_message_ids_in_tx(tx, &key)?;
        prune_out_of_bounds_hub_messages_in_tx(
            tx,
            &key,
            meta.remote_msg_count,
            Some(&non_delete_shield),
        )?;
    }

    recompute_topic_activity_in_tx(tx, &key)?;
    Ok(())
}

fn upsert_topic_bootstrap_in_tx(
    tx: &Transaction<'_>,
    topic: &HubTopicDto,
    bootstrap_epoch: &str,
    now_ms: i64,
) -> Result<(), String> {
    let key = topic.key();
    if !key.is_valid() {
        return Ok(());
    }
    // Check outbox shields fresh INSIDE this chunk transaction (zero cross-chunk TOCTOU!).
    if has_pending_topic_destructive_outbox_in_tx(tx, &key)? {
        return Ok(());
    }
    let meta_shielded = has_pending_topic_meta_outbox_in_tx(tx, &key)?;
    let meta = normalize_topic_dto(topic, bootstrap_epoch, now_ms);

    // Purge stale remote messages ONLY if this topic actually holds any remote rows.
    let has_remote: i64 = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
                   AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
             )",
        )
        .map_err(|e| e.to_string())?
        .query_row(
            rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if has_remote != 0 {
        purge_remote_messages_in_tx(tx, &key, false)?;
    }

    if meta_shielded {
        let updated = tx
            .prepare_cached(
                "UPDATE topics
                 SET remote_msg_count = ?1,
                     remote_last_message_at = ?2,
                     remote_epoch = ?3,
                     remote_reset_seq = ?4,
                     remote_change_seq = ?5,
                     last_synced_seq = 0,
                     tail_lo = NULL,
                     tail_seq = 0,
                     around_lo = NULL,
                     around_hi = NULL
                 WHERE owner_type = ?6 AND owner_id = ?7 AND topic_id = ?8",
            )
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![
                meta.remote_msg_count,
                meta.remote_last_message_at,
                &meta.version.epoch,
                meta.version.reset_seq,
                meta.remote_change_seq,
                &key.owner_type,
                &key.owner_id,
                &key.topic_id
            ])
            .map_err(|e| {
                format!(
                    "Bootstrap 更新受保护话题远端水位({}) 失败: {e}",
                    key.topic_id
                )
            })?;
        if updated > 0 {
            recompute_topic_activity_in_tx(tx, &key)?;
            return Ok(());
        }
    }

    tx.prepare_cached(
        "INSERT INTO topics (
            owner_type, owner_id, topic_id, title, created_at, updated_at,
            last_message_updated_at, unread, unread_count, msg_count,
            deleted_at,
            remote_msg_count, remote_last_message_at, remote_epoch, remote_reset_seq,
            remote_change_seq, last_synced_seq, tail_lo, tail_seq, around_lo, around_hi,
            is_archived, archived_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, NULL, ?10, ?11, ?12, ?13, ?14, 0, NULL, 0, NULL, NULL, 0, NULL)
         ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
            title = excluded.title,
            created_at = excluded.created_at,
            updated_at = MAX(topics.updated_at, excluded.updated_at),
            unread = excluded.unread,
            unread_count = CASE WHEN excluded.unread = 0 THEN 0 ELSE topics.unread_count END,
            deleted_at = NULL,
            remote_msg_count = excluded.remote_msg_count,
            remote_last_message_at = excluded.remote_last_message_at,
            remote_epoch = excluded.remote_epoch,
            remote_reset_seq = excluded.remote_reset_seq,
            remote_change_seq = excluded.remote_change_seq,
            last_synced_seq = 0,
            tail_lo = NULL,
            tail_seq = 0,
            around_lo = NULL,
            around_hi = NULL,
            is_archived = 0,
            archived_at = NULL",
    )
    .map_err(|e| e.to_string())?
    .execute(rusqlite::params![
        &key.owner_type,
        &key.owner_id,
        &key.topic_id,
        &meta.title,
        meta.created_at,
        meta.updated_at,
        meta.remote_last_message_at,
        if meta.unread { 1_i32 } else { 0_i32 },
        meta.remote_msg_count,
        meta.remote_msg_count,
        meta.remote_last_message_at,
        &meta.version.epoch,
        meta.version.reset_seq,
        meta.remote_change_seq
    ])
    .map_err(|e| format!("Bootstrap 写入话题({}) 失败: {e}", key.topic_id))?;

    recompute_topic_activity_in_tx(tx, &key)?;
    Ok(())
}

type AvatarMetaCacheMap = HashMap<(String, String), (String, Option<i64>)>;

fn reconcile_avatar_meta_in_tx(
    tx: &Transaction<'_>,
    avatar: &HubAvatarMetaDto,
    to_fetch: &mut Vec<AvatarFetchTarget>,
    restored_owners: &mut Vec<OwnerKey>,
    existing_map: Option<&AvatarMetaCacheMap>,
    pending_outbox: Option<&HashSet<(String, String)>>,
    now_ms: i64,
) -> Result<(), String> {
    if !is_valid_avatar_owner(&avatar.owner_type, &avatar.owner_id) {
        return Ok(());
    }
    let has_pending = match pending_outbox {
        Some(set) => set.contains(&(avatar.owner_type.clone(), avatar.owner_id.clone())),
        None => has_pending_avatar_outbox_in_tx(tx, &avatar.owner_type, &avatar.owner_id)?,
    };
    if has_pending {
        return Ok(());
    }
    if avatar.deleted_at.is_some() {
        tx.prepare_cached("DELETE FROM avatars WHERE owner_type = ?1 AND owner_id = ?2")
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![&avatar.owner_type, &avatar.owner_id])
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if avatar.hash.is_empty() {
        return Ok(());
    }

    let existing: Option<(String, Option<i64>)> = match existing_map {
        Some(map) => map
            .get(&(avatar.owner_type.clone(), avatar.owner_id.clone()))
            .cloned(),
        None => {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT avatar_hash, deleted_at FROM avatars
                     WHERE owner_type = ?1 AND owner_id = ?2",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt
                .query(rusqlite::params![&avatar.owner_type, &avatar.owner_id])
                .map_err(|e| e.to_string())?;
            match rows.next().map_err(|e| e.to_string())? {
                Some(row) => Some((
                    row.get::<_, String>(0).map_err(|e| e.to_string())?,
                    row.get::<_, Option<i64>>(1).map_err(|e| e.to_string())?,
                )),
                None => None,
            }
        }
    };

    let mut existing_etag: Option<String> = None;
    if let Some((local_hash, deleted_at)) = existing {
        if local_hash == avatar.hash {
            if deleted_at.is_some() {
                tx.prepare_cached(
                    "UPDATE avatars SET deleted_at = NULL, updated_at = MAX(updated_at, ?1)
                     WHERE owner_type = ?2 AND owner_id = ?3",
                )
                .map_err(|e| e.to_string())?
                .execute(rusqlite::params![
                    avatar.updated_at.max(now_ms),
                    &avatar.owner_type,
                    &avatar.owner_id
                ])
                .map_err(|e| e.to_string())?;
                restored_owners.push(OwnerKey::new(&avatar.owner_type, &avatar.owner_id));
            }
            return Ok(());
        }
        if deleted_at.is_none() && !local_hash.is_empty() {
            existing_etag = Some(local_hash);
        }
    }

    to_fetch.push(AvatarFetchTarget {
        owner_type: avatar.owner_type.clone(),
        owner_id: avatar.owner_id.clone(),
        expected_hash: avatar.hash.clone(),
        existing_etag,
    });
    Ok(())
}

// ============================================================================
// Public Async Directory Operations
// ============================================================================

/// Apply a full `/hub/bootstrap` directory snapshot in `<= 250`-item chunks through
/// [`HubWriteExecutor`]. Every chunk re-checks outbox shields fresh inside its own
/// transaction (zero cross-chunk TOCTOU), and `hub_sync_state` watermarks commit ONLY
/// in the final transaction for crash-safe re-entrancy.
pub async fn apply_bootstrap(
    executor: &HubWriteExecutor,
    pool: &SqlitePool,
    url_fingerprint: &str,
    payload: &HubBootstrapResponse,
) -> Result<BootstrapApplyOutcome, String> {
    let prev_sync_state = read_hub_sync_state(pool).await?;
    let epoch_or_server_changed = prev_sync_state
        .hub_epoch
        .as_deref()
        .is_some_and(|e| e != payload.hub_epoch)
        || prev_sync_state
            .url_fingerprint
            .as_deref()
            .is_some_and(|fp| fp != url_fingerprint);

    let mut agents: Vec<HubOwnerDto> = Vec::new();
    let mut groups: Vec<HubOwnerDto> = Vec::new();
    let mut live_agents: HashSet<String> = HashSet::new();
    let mut live_groups: HashSet<String> = HashSet::new();
    for owner in &payload.owners {
        if owner.deleted_at.is_some() {
            continue;
        }
        match owner.owner_type.as_str() {
            "agent" => {
                live_agents.insert(owner.owner_id.clone());
                agents.push(owner.clone());
            }
            "group" => {
                live_groups.insert(owner.owner_id.clone());
                groups.push(owner.clone());
            }
            _ => {}
        }
    }

    // 1. Upsert agents first, then groups (in <=250 chunks).
    for chunk in agents.chunks(BOOTSTRAP_BATCH_SIZE) {
        let batch = chunk.to_vec();
        executor
            .execute_tx("hub.bootstrap.agents", move |tx| {
                let now = now_millis();
                for owner in &batch {
                    upsert_owner_in_tx(tx, owner, now)?;
                }
                Ok(TxControl::Commit(()))
            })
            .await?;
    }

    for chunk in groups.chunks(BOOTSTRAP_BATCH_SIZE) {
        let batch = chunk.to_vec();
        executor
            .execute_tx("hub.bootstrap.groups", move |tx| {
                let now = now_millis();
                for owner in &batch {
                    upsert_owner_in_tx(tx, owner, now)?;
                }
                Ok(TxControl::Commit(()))
            })
            .await?;
    }

    // 2. Upsert active and archived topics (in <=250 chunks).
    let mut active_topics: Vec<HubTopicDto> = Vec::new();
    let mut archived_topics: Vec<HubTopicDto> = Vec::new();
    let mut live_topic_keys: HashSet<TopicKey> = HashSet::new();
    let mut archived_topic_keys: HashSet<TopicKey> = HashSet::new();
    for topic in &payload.topics {
        if topic.deleted_at.is_some() {
            continue;
        }
        let key = topic.key();
        if !key.is_valid() {
            continue;
        }
        if topic.is_archived {
            archived_topic_keys.insert(key);
            archived_topics.push(topic.clone());
        } else {
            live_topic_keys.insert(key);
            active_topics.push(topic.clone());
        }
    }

    for chunk in active_topics.chunks(BOOTSTRAP_BATCH_SIZE) {
        let batch = chunk.to_vec();
        let epoch = payload.hub_epoch.clone();
        executor
            .execute_tx("hub.bootstrap.topics", move |tx| {
                let now = now_millis();
                for topic in &batch {
                    upsert_topic_bootstrap_in_tx(tx, topic, &epoch, now)?;
                }
                Ok(TxControl::Commit(()))
            })
            .await?;
    }

    for chunk in archived_topics.chunks(BOOTSTRAP_BATCH_SIZE) {
        let batch = chunk.to_vec();
        let epoch = payload.hub_epoch.clone();
        executor
            .execute_tx("hub.bootstrap.archived", move |tx| {
                let now = now_millis();
                for topic in &batch {
                    upsert_archived_topic_in_tx(tx, topic, &epoch, now)?;
                }
                Ok(TxControl::Commit(()))
            })
            .await?;
    }

    // 3. Final reconciliation tx: orphan cleanup (zero N+1!), avatars, and watermark commit.
    let hub_epoch = payload.hub_epoch.clone();
    let latest_seq = payload.latest_seq;
    let avatars = payload.avatars.clone();
    let url_fp = url_fingerprint.to_string();

    executor
        .execute_tx("hub.bootstrap.finalize", move |tx| {
            let now = now_millis();
            let mut outcome = BootstrapApplyOutcome {
                hub_epoch: hub_epoch.clone(),
                last_applied_seq: latest_seq,
                ..Default::default()
            };

            // 3a. Orphaned Hub topics absent from snapshot.
            let orphan_sql = if epoch_or_server_changed {
                "SELECT owner_type, owner_id, topic_id FROM topics
                 WHERE deleted_at IS NULL AND remote_msg_count IS NOT NULL"
            } else {
                "SELECT owner_type, owner_id, topic_id FROM topics
                 WHERE deleted_at IS NULL AND is_archived = 0 AND remote_msg_count IS NOT NULL"
            };
            let orphan_keys: Vec<TopicKey> = {
                let mut stmt = tx.prepare_cached(orphan_sql).map_err(|e| e.to_string())?;
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let key = TopicKey::new(
                        row.get::<_, String>(0).map_err(|e| e.to_string())?,
                        row.get::<_, String>(1).map_err(|e| e.to_string())?,
                        row.get::<_, String>(2).map_err(|e| e.to_string())?,
                    );
                    if !live_topic_keys.contains(&key) && !archived_topic_keys.contains(&key) {
                        out.push(key);
                    }
                }
                out
            };
            for key in orphan_keys {
                if has_pending_topic_meta_outbox_in_tx(tx, &key)?
                    || has_pending_topic_destructive_outbox_in_tx(tx, &key)?
                {
                    continue;
                }
                match remove_or_unbind_topic_in_tx(tx, &key, now)? {
                    TopicRemovalResult::Unbound => outcome.unbound_topics.push(key),
                    TopicRemovalResult::SoftDeleted => outcome.soft_deleted_topics.push(key),
                    TopicRemovalResult::IgnoredMissing => {}
                }
            }

            // 3b. Orphaned owners without live local topics (single query per entity type, zero N+1).
            let candidate_orphan_agents: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT a.agent_id FROM agents a
                         WHERE a.owner_type = 'agent' AND a.deleted_at IS NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM topics t
                               WHERE t.owner_type = 'agent' AND t.owner_id = a.agent_id AND t.deleted_at IS NULL
                           )",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                let mut ids = Vec::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let aid: String = row.get(0).map_err(|e| e.to_string())?;
                    if !live_agents.contains(&aid) {
                        ids.push(aid);
                    }
                }
                ids
            };
            for aid in candidate_orphan_agents {
                remove_owner_in_tx(
                    tx,
                    "agent",
                    &aid,
                    now,
                    &mut outcome.unbound_topics,
                    &mut outcome.soft_deleted_topics,
                    &mut outcome.soft_deleted_owners,
                )?;
            }

            let candidate_orphan_groups: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT g.group_id FROM groups g
                         WHERE g.owner_type = 'group' AND g.deleted_at IS NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM topics t
                               WHERE t.owner_type = 'group' AND t.owner_id = g.group_id AND t.deleted_at IS NULL
                           )",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                let mut ids = Vec::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let gid: String = row.get(0).map_err(|e| e.to_string())?;
                    if !live_groups.contains(&gid) {
                        ids.push(gid);
                    }
                }
                ids
            };
            for gid in candidate_orphan_groups {
                remove_owner_in_tx(
                    tx,
                    "group",
                    &gid,
                    now,
                    &mut outcome.unbound_topics,
                    &mut outcome.soft_deleted_topics,
                    &mut outcome.soft_deleted_owners,
                )?;
            }

            // 3c. Reconcile avatar metadata inside this final tx.
            let pending_avatar_outbox: HashSet<(String, String)> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT owner_type, owner_id FROM offline_outbox
                         WHERE op_type = 'avatar.upload'
                           AND status IN ('pending', 'inflight', 'retry_wait')",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                let mut set = HashSet::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    set.insert((
                        row.get::<_, String>(0).map_err(|e| e.to_string())?,
                        row.get::<_, String>(1).map_err(|e| e.to_string())?,
                    ));
                }
                set
            };

            let existing_avatars: HashMap<(String, String), (String, Option<i64>)> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT owner_type, owner_id, avatar_hash, deleted_at FROM avatars",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                let mut map = HashMap::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    map.insert(
                        (
                            row.get::<_, String>(0).map_err(|e| e.to_string())?,
                            row.get::<_, String>(1).map_err(|e| e.to_string())?,
                        ),
                        (
                            row.get::<_, String>(2).map_err(|e| e.to_string())?,
                            row.get::<_, Option<i64>>(3).map_err(|e| e.to_string())?,
                        ),
                    );
                }
                map
            };

            let mut remote_avatar_keys: HashSet<(String, String)> = HashSet::new();
            for avatar in &avatars {
                if avatar.deleted_at.is_none()
                    && is_valid_avatar_owner(&avatar.owner_type, &avatar.owner_id)
                {
                    remote_avatar_keys
                        .insert((avatar.owner_type.clone(), avatar.owner_id.clone()));
                }
                reconcile_avatar_meta_in_tx(
                    tx,
                    avatar,
                    &mut outcome.avatars_to_fetch,
                    &mut outcome.avatars_restored_owners,
                    Some(&existing_avatars),
                    Some(&pending_avatar_outbox),
                    now,
                )?;
            }

            let mut del_avatar_stmt = tx
                .prepare_cached("DELETE FROM avatars WHERE owner_type = ?1 AND owner_id = ?2")
                .map_err(|e| e.to_string())?;
            for (ot, oid) in existing_avatars.keys() {
                let owner_in_snapshot = match ot.as_str() {
                    "user" => true,
                    "agent" => live_agents.contains(oid),
                    "group" => live_groups.contains(oid),
                    _ => false,
                };
                if owner_in_snapshot
                    && !remote_avatar_keys.contains(&(ot.clone(), oid.clone()))
                    && !pending_avatar_outbox.contains(&(ot.clone(), oid.clone()))
                {
                    del_avatar_stmt
                        .execute(rusqlite::params![ot, oid])
                        .map_err(|e| e.to_string())?;
                }
            }

            // 3d. Final watermark commit (ONLY here, ensuring crash-safe re-entrancy).
            set_hub_sync_state_kv_in_tx(tx, KEY_HUB_EPOCH, &hub_epoch)?;
            set_hub_sync_state_kv_in_tx(tx, KEY_LAST_APPLIED_SEQ, &latest_seq.to_string())?;
            set_hub_sync_state_kv_in_tx(tx, KEY_LAST_BOOTSTRAP_AT, &now.to_string())?;
            set_hub_sync_state_kv_in_tx(tx, KEY_HUB_URL_FINGERPRINT, &url_fp)?;
            set_hub_sync_state_kv_in_tx(
                tx,
                KEY_PROTOCOL_VERSION,
                &HUB_PROTOCOL_VERSION.to_string(),
            )?;

            Ok(TxControl::Commit(outcome))
        })
        .await
}

/// Apply directory-only incremental `/hub/changes` feed atomically in ONE `rusqlite` tx.
pub async fn apply_changes(
    executor: &HubWriteExecutor,
    payload: &HubChangesResponse,
) -> Result<ChangesApplyOutcome, String> {
    let payload_owned = payload.clone();
    executor
        .execute_tx("hub.changes", move |tx| {
            let now = now_millis();
            let mut outcome = ChangesApplyOutcome {
                last_applied_seq: payload_owned.latest_seq,
                ..Default::default()
            };

            // 1. Owners: agents first, then groups, then deletions.
            let mut live_agents = Vec::new();
            let mut live_groups = Vec::new();
            let mut deleted_owners = Vec::new();
            for owner in &payload_owned.owners {
                outcome.owners_changed = true;
                if owner.deleted_at.is_some() {
                    deleted_owners.push(owner);
                } else if owner.owner_type == "agent" {
                    live_agents.push(owner);
                } else if owner.owner_type == "group" {
                    live_groups.push(owner);
                }
            }
            for owner in live_agents {
                upsert_owner_in_tx(tx, owner, now)?;
            }
            for owner in live_groups {
                upsert_owner_in_tx(tx, owner, now)?;
            }
            for owner in deleted_owners {
                remove_owner_in_tx(
                    tx,
                    &owner.owner_type,
                    &owner.owner_id,
                    owner.deleted_at.unwrap_or(now),
                    &mut outcome.unbound_topics,
                    &mut outcome.soft_deleted_topics,
                    &mut outcome.soft_deleted_owners,
                )?;
            }

            // 2. Topics: destructive shield FIRST, then meta shield, then pure watermark transition.
            for topic in &payload_owned.topics {
                let key = topic.key();
                if !key.is_valid() {
                    continue;
                }
                // Fix #68 P1-2: destructive outbox (`truncate_after`, `topic.delete`, `topic.branch`,
                // `owner.delete`) MUST shield before any purge or watermark overwrite!
                if has_pending_topic_destructive_outbox_in_tx(tx, &key)? {
                    continue;
                }
                let meta_shielded = has_pending_topic_meta_outbox_in_tx(tx, &key)?;

                if topic.deleted_at.is_some() {
                    if meta_shielded {
                        continue;
                    }
                    let del_ts = topic.deleted_at.unwrap_or(now);
                    match remove_or_unbind_topic_in_tx(tx, &key, del_ts)? {
                        TopicRemovalResult::Unbound => outcome.unbound_topics.push(key),
                        TopicRemovalResult::SoftDeleted => outcome.soft_deleted_topics.push(key),
                        TopicRemovalResult::IgnoredMissing => {}
                    }
                    continue;
                }
                if topic.is_archived {
                    if !meta_shielded {
                        upsert_archived_topic_in_tx(tx, topic, &payload_owned.hub_epoch, now)?;
                        outcome.archived_topics.push(key);
                    }
                    continue;
                }

                let meta = normalize_topic_dto(topic, &payload_owned.hub_epoch, now);
                let existing = read_topic_row_any_in_tx(tx, &key)?;
                let was_archived_local =
                    existing.as_ref().is_some_and(|(_, was_archived, ..)| *was_archived);

                let (current_state, old_remote_count, prev_remote_change_seq, is_recovery) =
                    match existing {
                        Some((
                            deleted_at,
                            was_archived,
                            remote_msg_count,
                            prev_change_seq,
                            state,
                        )) => {
                            let recovery =
                                deleted_at.is_some() || was_archived || remote_msg_count.is_none();
                            (state, remote_msg_count, prev_change_seq, recovery)
                        }
                        None => (
                            TopicCacheState::Empty {
                                version: WatermarkVersion::unanchored(),
                                remote_count: 0,
                            },
                            None,
                            0,
                            false,
                        ),
                    };

                let decision = decide_topic_transition(
                    &current_state,
                    TopicTransitionEvent::DirectoryUpdate {
                        version: meta.version.clone(),
                        remote_count: meta.remote_msg_count,
                        prev_remote_change_seq,
                        remote_change_seq: meta.remote_change_seq,
                        is_recovery,
                    },
                );

                let (next_state, purge_before_upsert, is_history_reset) = match decision {
                    TopicTransitionDecision::IgnoreStale => continue,
                    TopicTransitionDecision::ResetAndFallback {
                        next_state,
                        history_reset,
                        purge_remote,
                    } => (next_state, purge_remote, history_reset),
                    TopicTransitionDecision::Apply {
                        next_state,
                        purge_before_upsert,
                        history_reset,
                        ..
                    } => (next_state, purge_before_upsert, history_reset),
                };

                let shrank = !purge_before_upsert
                    && old_remote_count.is_some_and(|old| next_state.remote_count() < old);

                if meta_shielded {
                    // Preserve protected local metadata columns (`title`, `unread`, `is_archived`)
                    // while keeping remote message cache and watermarks consistent with
                    // `last_applied_seq` (matching `upsert_topic_bootstrap_in_tx`).
                    if purge_before_upsert {
                        purge_remote_messages_in_tx(tx, &key, false)?;
                    } else if shrank {
                        let (_, non_delete_shield) = pending_outbox_message_ids_in_tx(tx, &key)?;
                        prune_out_of_bounds_hub_messages_in_tx(
                            tx,
                            &key,
                            next_state.remote_count(),
                            Some(&non_delete_shield),
                        )?;
                    }
                    persist_topic_state_in_tx(
                        tx,
                        &key,
                        &next_state,
                        meta.remote_change_seq,
                        Some(meta.remote_last_message_at),
                    )?;
                } else {
                    if purge_before_upsert {
                        purge_remote_messages_in_tx(tx, &key, false)?;
                    } else if shrank {
                        let (_, non_delete_shield) = pending_outbox_message_ids_in_tx(tx, &key)?;
                        prune_out_of_bounds_hub_messages_in_tx(
                            tx,
                            &key,
                            next_state.remote_count(),
                            Some(&non_delete_shield),
                        )?;
                    }
                    let cols = next_state.to_db();
                    tx.prepare_cached(
                        "INSERT INTO topics (
                            owner_type, owner_id, topic_id, title, created_at, updated_at,
                            last_message_updated_at, unread, unread_count, msg_count,
                            deleted_at,
                            remote_msg_count, remote_last_message_at, remote_epoch, remote_reset_seq,
                            remote_change_seq, last_synced_seq, tail_lo, tail_seq, around_lo, around_hi,
                            is_archived, archived_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, NULL, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, 0, NULL)
                         ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
                            title = excluded.title,
                            created_at = excluded.created_at,
                            updated_at = MAX(topics.updated_at, excluded.updated_at),
                            unread = excluded.unread,
                            unread_count = CASE WHEN excluded.unread = 0 THEN 0 ELSE topics.unread_count END,
                            deleted_at = NULL,
                            remote_msg_count = excluded.remote_msg_count,
                            remote_last_message_at = excluded.remote_last_message_at,
                            remote_epoch = excluded.remote_epoch,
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
                    .map_err(|e| e.to_string())?
                    .execute(rusqlite::params![
                        &key.owner_type,
                        &key.owner_id,
                        &key.topic_id,
                        &meta.title,
                        meta.created_at,
                        meta.updated_at,
                        meta.remote_last_message_at,
                        if meta.unread { 1_i32 } else { 0_i32 },
                        cols.remote_msg_count,
                        cols.remote_msg_count,
                        meta.remote_last_message_at,
                        &cols.remote_epoch,
                        cols.remote_reset_seq,
                        meta.remote_change_seq,
                        cols.last_synced_seq,
                        cols.tail_lo,
                        cols.tail_seq,
                        cols.around_lo,
                        cols.around_hi
                    ])
                    .map_err(|e| format!("应用话题变更({}) 失败: {e}", key.topic_id))?;
                }

                recompute_topic_activity_in_tx(tx, &key)?;

                if !(meta_shielded && was_archived_local) {
                    if is_history_reset {
                        outcome.history_reset_topics.push(key.clone());
                    }
                    if is_recovery {
                        outcome.recovered_topics.push(key.clone());
                    }
                    if next_state.needs_full_catchup(meta.remote_change_seq)
                        || is_history_reset
                        || is_recovery
                    {
                        outcome.dirty_topics.push(key);
                    }
                }
            }

            // 3. Avatars
            for avatar in &payload_owned.avatars {
                reconcile_avatar_meta_in_tx(
                    tx,
                    avatar,
                    &mut outcome.avatars_to_fetch,
                    &mut outcome.avatars_restored_owners,
                    None,
                    None,
                    now,
                )?;
            }

            // 4. Advance applied sequence watermark
            set_hub_sync_state_kv_in_tx(
                tx,
                KEY_LAST_APPLIED_SEQ,
                &payload_owned.latest_seq.to_string(),
            )?;

            Ok(TxControl::Commit(outcome))
        })
        .await
}

/// Persist freshly downloaded avatar images in ONE `rusqlite` tx, returning the exact
/// list of updated `OwnerKey`s for granular `vcp-hub-avatars-updated` events.
pub async fn apply_avatar_downloads_batch(
    executor: &HubWriteExecutor,
    batch: Vec<(String, String, String, Vec<u8>)>,
) -> Result<Vec<OwnerKey>, String> {
    let prepared: Vec<(String, String, String, Vec<u8>, String)> = batch
        .into_iter()
        .filter(|(owner_type, owner_id, _, _)| is_valid_avatar_owner(owner_type, owner_id))
        .map(|(owner_type, owner_id, mime_type, bytes)| {
            let hash = calculate_sha256(&bytes);
            (owner_type, owner_id, mime_type, bytes, hash)
        })
        .collect();
    if prepared.is_empty() {
        return Ok(Vec::new());
    }

    executor
        .execute_tx("hub.avatars", move |tx| {
            let now = now_millis();
            let mut updated_owners = Vec::with_capacity(prepared.len());
            for (owner_type, owner_id, mime_type, bytes, hash) in &prepared {
                let parent_is_live: i64 = match owner_type.as_str() {
                    "user" => 1,
                    "agent" => tx
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM agents WHERE owner_type = 'agent' AND agent_id = ?1 AND deleted_at IS NULL)",
                        )
                        .map_err(|e| e.to_string())?
                        .query_row([owner_id], |r| r.get(0))
                        .map_err(|e| e.to_string())?,
                    "group" => tx
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM groups WHERE owner_type = 'group' AND group_id = ?1 AND deleted_at IS NULL)",
                        )
                        .map_err(|e| e.to_string())?
                        .query_row([owner_id], |r| r.get(0))
                        .map_err(|e| e.to_string())?,
                    _ => 0,
                };
                if parent_is_live == 0 {
                    continue;
                }
                tx.prepare_cached(
                    "INSERT INTO avatars (
                        owner_type, owner_id, avatar_hash, mime_type, image_data,
                        dominant_color, updated_at, deleted_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, NULL)
                     ON CONFLICT(owner_type, owner_id) DO UPDATE SET
                        avatar_hash = excluded.avatar_hash,
                        mime_type = excluded.mime_type,
                        image_data = excluded.image_data,
                        dominant_color = NULL,
                        updated_at = excluded.updated_at,
                        deleted_at = NULL",
                )
                .map_err(|e| e.to_string())?
                .execute(rusqlite::params![
                    owner_type,
                    owner_id,
                    hash,
                    mime_type,
                    bytes,
                    now
                ])
                .map_err(|e| format!("保存 Hub 头像({owner_type}/{owner_id}) 失败: {e}"))?;
                updated_owners.push(OwnerKey::new(owner_type, owner_id));
            }
            if updated_owners.is_empty() {
                Ok(TxControl::Rollback(updated_owners))
            } else {
                Ok(TxControl::Commit(updated_owners))
            }
        })
        .await
}

/// Prune local Hub-bound archived topics absent from Desktop's complete archived catalog.
pub async fn prune_stale_local_archived_topics(
    executor: &HubWriteExecutor,
    owner_type: &str,
    owner_id: &str,
    remote_archived_ids: HashSet<String>,
) -> Result<HashSet<String>, String> {
    let ot = owner_type.to_string();
    let oid = owner_id.to_string();
    executor
        .execute_tx("hub.prune_archived", move |tx| {
            let local_archived_ids: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT topic_id FROM topics
                         WHERE owner_type = ?1 AND owner_id = ?2
                           AND deleted_at IS NULL AND is_archived = 1 AND remote_msg_count IS NOT NULL",
                    )
                    .map_err(|e| e.to_string())?;
                let mut rows = stmt
                    .query(rusqlite::params![&ot, &oid])
                    .map_err(|e| e.to_string())?;
                let mut ids = Vec::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    ids.push(row.get::<_, String>(0).map_err(|e| e.to_string())?);
                }
                ids
            };
            let now = now_millis();
            let mut pruned = HashSet::new();
            for topic_id in local_archived_ids {
                if remote_archived_ids.contains(&topic_id) {
                    continue;
                }
                let key = TopicKey::new(&ot, &oid, &topic_id);
                if has_pending_topic_meta_outbox_in_tx(tx, &key)?
                    || has_pending_topic_destructive_outbox_in_tx(tx, &key)?
                {
                    continue;
                }
                if matches!(
                    remove_or_unbind_topic_in_tx(tx, &key, now)?,
                    TopicRemovalResult::SoftDeleted
                ) {
                    pruned.insert(topic_id);
                }
            }
            if pruned.is_empty() {
                Ok(TxControl::Rollback(pruned))
            } else {
                Ok(TxControl::Commit(pruned))
            }
        })
        .await
}

type RawTopicRow = (Option<i64>, bool, Option<i64>, i64, TopicCacheState);

fn read_topic_row_any_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<Option<RawTopicRow>, String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT deleted_at, is_archived, remote_msg_count, remote_epoch, remote_reset_seq,
                    last_synced_seq, tail_lo, tail_seq, around_lo, around_hi,
                    remote_change_seq
             FROM topics
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id
        ])
        .map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let deleted_at: Option<i64> = row.get(0).map_err(|e| e.to_string())?;
    let is_archived: i64 = row.get(1).map_err(|e| e.to_string())?;
    let remote_msg_count: Option<i64> = row.get(2).map_err(|e| e.to_string())?;
    let state = TopicCacheState::from_db_columns(
        remote_msg_count.unwrap_or(0),
        row.get::<_, String>(3).map_err(|e| e.to_string())?,
        row.get(4).map_err(|e| e.to_string())?,
        row.get(5).map_err(|e| e.to_string())?,
        row.get(6).map_err(|e| e.to_string())?,
        row.get(7).map_err(|e| e.to_string())?,
        row.get(8).map_err(|e| e.to_string())?,
        row.get(9).map_err(|e| e.to_string())?,
    );
    let remote_change_seq: i64 = row.get(10).map_err(|e| e.to_string())?;
    Ok(Some((
        deleted_at,
        is_archived != 0,
        remote_msg_count,
        remote_change_seq,
        state,
    )))
}
