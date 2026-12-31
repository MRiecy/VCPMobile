//! Transactional SQLite applicator for VChat Hub directory snapshots,
//! incremental changes, paginated message windows, and avatars.
//!
//! All writes flow through `DbState::write_transaction("hub.apply")`.
//! Database locks are NEVER held across network/filesystem awaits.
//! Every upsert uses `ON CONFLICT(...) DO UPDATE` (never `INSERT OR REPLACE`)
//! so `PRAGMA foreign_keys = 1` cascades (`render_cache`, `message_attachments`,
//! `message_live_references`) stay safe.

use super::outbox::{
    current_destructive_outbox_epoch, has_pending_avatar_outbox, has_pending_owner_outbox,
    has_pending_topic_destructive_outbox, has_pending_topic_meta_outbox,
    pending_outbox_message_ids, pending_outbox_non_delete_message_ids,
};
use super::types::{
    clamp_loaded_ranges, is_fully_loaded, merge_loaded_ranges, parse_loaded_ranges, ranges_contain,
    serialize_loaded_ranges, AvatarFetchTarget, HubAttachmentDto, HubAvatarMetaDto,
    HubBootstrapResponse, HubChangesResponse, HubLiveReferenceDto, HubMessageDto, HubOwnerDto,
    HubTopicDto, HubTopicMessagesResponse, LoadedRange, HUB_PROTOCOL_VERSION,
};
use crate::vcp_modules::avatar_service::is_valid_avatar_owner;
use crate::vcp_modules::content_parser::ContentBlock;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_types::{
    parse_group_mode_settings, serialize_member_tags, MemberTags,
};
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::utils::{calculate_sha256, is_valid_cas_hash, now_millis};
use crate::vcp_modules::message_repository::{
    compile_and_serialize_render_async, compute_message_fingerprint, RENDERER_SCHEMA_VERSION,
};
pub(crate) use crate::vcp_modules::topic_types::recompute_topic_activity;
use crate::vcp_modules::topic_types::{OwnerKey, TopicKey};
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::path::Path;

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
    pub unbound_topics: Vec<TopicKey>,
    pub soft_deleted_topics: Vec<TopicKey>,
    pub soft_deleted_owners: Vec<OwnerKey>,
}

#[derive(Debug, Clone, Default)]
pub struct ChangesApplyOutcome {
    pub last_applied_seq: i64,
    pub owners_changed: bool,
    pub avatars_to_fetch: Vec<AvatarFetchTarget>,
    pub avatars_restored: bool,
    pub dirty_topics: Vec<TopicKey>,
    pub history_reset_topics: Vec<TopicKey>,
    pub recovered_topics: Vec<TopicKey>,
    pub archived_topics: Vec<TopicKey>,
    pub unbound_topics: Vec<TopicKey>,
    pub soft_deleted_topics: Vec<TopicKey>,
    pub soft_deleted_owners: Vec<OwnerKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubPageApplyMode {
    Latest,
    Older,
    Newer,
    Around,
    SinceSeq { cur_tail_hi: Option<i64> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageApplyOutcome {
    Applied {
        written_messages: usize,
        deleted_messages: usize,
        loaded_ranges: Vec<LoadedRange>,
        last_synced_seq: i64,
    },
    HistoryResetNeeded {
        history_revision: String,
        history_reset_seq: i64,
    },
    FallbackToLatestNeeded,
    StaleOutboxEpoch,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedCasAttachment {
    pub status: &'static str,
    pub src: String,
    pub internal_path: String,
}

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

async fn set_hub_sync_state_kv(
    tx: &mut SqliteConnection,
    key: &str,
    value: &str,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO hub_sync_state (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("更新 hub_sync_state({key}) 失败: {e}"))?;
    Ok(())
}

/// Parse `"<hub_epoch>:<history_reset_seq>"` into its components.
pub(crate) fn parse_history_revision(rev: &str) -> Option<(&str, i64)> {
    let trimmed = rev.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (epoch, seq_str) = trimmed.rsplit_once(':')?;
    if epoch.is_empty() {
        return None;
    }
    let seq = seq_str.parse::<i64>().ok()?;
    Some((epoch, seq.max(0)))
}

/// Returns `true` when `incoming_rev` is strictly OLDER than `local_rev` within the
/// same `hub_epoch` (e.g. a stale pre-delete in-flight HTTP response).
pub(crate) fn is_stale_revision(local_rev: Option<&str>, incoming_rev: &str) -> bool {
    let Some((local_epoch, local_seq)) = local_rev.and_then(parse_history_revision) else {
        return false;
    };
    let Some((in_epoch, in_seq)) = parse_history_revision(incoming_rev) else {
        return false;
    };
    local_epoch == in_epoch && in_seq < local_seq
}

/// Returns `true` when `incoming_rev` represents a strictly newer `history_reset_seq`
/// (or a different `hub_epoch`) relative to a non-empty `local_rev`.
pub(crate) fn is_forward_revision_reset(local_rev: Option<&str>, incoming_rev: &str) -> bool {
    let Some(local) = local_rev.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let incoming = incoming_rev.trim();
    if incoming.is_empty() || local == incoming {
        return false;
    }
    match (parse_history_revision(local), parse_history_revision(incoming)) {
        (Some((local_epoch, local_seq)), Some((in_epoch, in_seq))) => {
            local_epoch != in_epoch || in_seq > local_seq
        }
        _ => true,
    }
}

/// Physically prune stale remote (`hub`) rows that are mathematically impossible or absent
/// from an authoritative remote page (`Latest` / `Older` / `Newer` / `Around`), while strictly
/// preserving unsynced local messages, `active_generations`, and non-delete pending Outbox rows.
async fn prune_stale_hub_messages_in_range_in_tx(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    remote_count: i64,
    auth_range: Option<(i64, Option<i64>)>,
    keep_ids: &HashSet<&str>,
) -> Result<usize, String> {
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT msg_id, remote_ordinal FROM messages
         WHERE owner_type = ",
    );
    query
        .push_bind(&key.owner_type)
        .push(" AND owner_id = ")
        .push_bind(&key.owner_id)
        .push(" AND topic_id = ")
        .push_bind(&key.topic_id)
        .push(" AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)")
        .push(" AND (remote_ordinal >= ")
        .push_bind(remote_count.max(0));

    if let Some((lo, hi_opt)) = auth_range {
        match hi_opt {
            Some(hi) => {
                query
                    .push(" OR (remote_ordinal >= ")
                    .push_bind(lo)
                    .push(" AND remote_ordinal <= ")
                    .push_bind(hi)
                    .push(")");
            }
            None => {
                query.push(" OR remote_ordinal >= ").push_bind(lo);
            }
        }
    }
    query.push(")");

    let rows = query
        .build()
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(0);
    }

    let non_delete_shield = pending_outbox_non_delete_message_ids(tx, key).await?;
    let mut stale_ids: Vec<String> = Vec::new();
    for row in rows {
        let id: String = row.try_get("msg_id").map_err(|e| e.to_string())?;
        let ord: Option<i64> = row.try_get("remote_ordinal").map_err(|e| e.to_string())?;
        if non_delete_shield.contains(id.as_str()) {
            continue;
        }
        let past_end = ord.is_some_and(|o| o >= remote_count.max(0));
        if past_end || !keep_ids.contains(id.as_str()) {
            stale_ids.push(id);
        }
    }
    if stale_ids.is_empty() {
        return Ok(0);
    }

    let mut deleted = 0usize;
    for chunk in stale_ids.chunks(400) {
        for table in ["render_cache", "message_attachments", "message_live_references"] {
            let mut q = QueryBuilder::<Sqlite>::new(format!(
                "DELETE FROM {table} WHERE owner_type = "
            ));
            q.push_bind(&key.owner_type)
                .push(" AND owner_id = ")
                .push_bind(&key.owner_id)
                .push(" AND topic_id = ")
                .push_bind(&key.topic_id)
                .push(" AND msg_id IN (SELECT msg_id FROM messages WHERE owner_type = ")
                .push_bind(&key.owner_type)
                .push(" AND owner_id = ")
                .push_bind(&key.owner_id)
                .push(" AND topic_id = ")
                .push_bind(&key.topic_id)
                .push(" AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)")
                .push(" AND NOT EXISTS (SELECT 1 FROM active_generations ag WHERE ag.owner_type = messages.owner_type AND ag.owner_id = messages.owner_id AND ag.topic_id = messages.topic_id AND ag.msg_id = messages.msg_id)")
                .push(" AND msg_id IN (");
            let mut sep = q.separated(",");
            for id in chunk {
                sep.push_bind(id);
            }
            sep.push_unseparated("))");
            q.build()
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }

        let mut dq = QueryBuilder::<Sqlite>::new("DELETE FROM messages WHERE owner_type = ");
        dq.push_bind(&key.owner_type)
            .push(" AND owner_id = ")
            .push_bind(&key.owner_id)
            .push(" AND topic_id = ")
            .push_bind(&key.topic_id)
            .push(" AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)")
            .push(" AND NOT EXISTS (SELECT 1 FROM active_generations ag WHERE ag.owner_type = messages.owner_type AND ag.owner_id = messages.owner_id AND ag.topic_id = messages.topic_id AND ag.msg_id = messages.msg_id)")
            .push(" AND msg_id IN (");
        let mut dsep = dq.separated(",");
        for id in chunk {
            dsep.push_bind(id);
        }
        dsep.push_unseparated(")");
        let res = dq
            .build()
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        deleted += res.rows_affected() as usize;
    }
    Ok(deleted)
}

/// Physically delete `'hub'` cached messages in a topic while strictly
/// preserving unsynced local messages (`sync_origin = 'local' AND remote_ordinal IS NULL`)
/// and any message currently tracked in `active_generations`.
pub(crate) async fn purge_remote_messages_in_topic(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    only_soft_deleted: bool,
) -> Result<u64, String> {
    let deleted_clause = if only_soft_deleted {
        " AND deleted_at IS NOT NULL"
    } else {
        ""
    };
    let where_clause = format!(
        "owner_type = ? AND owner_id = ? AND topic_id = ?
         AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL){deleted_clause}
         AND NOT EXISTS (
             SELECT 1 FROM active_generations ag
             WHERE ag.owner_type = messages.owner_type
               AND ag.owner_id = messages.owner_id
               AND ag.topic_id = messages.topic_id
               AND ag.msg_id = messages.msg_id
         )"
    );

    // Explicitly clean dependent tables first so tests without PRAGMA foreign_keys=1
    // still observe clean invalidation, then delete from messages (trigger cleans FTS).
    for table in ["render_cache", "message_attachments", "message_live_references"] {
        let sql = format!(
            "DELETE FROM {table}
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND msg_id IN (SELECT msg_id FROM messages WHERE {where_clause})"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("清理 {table} 失败 ({}): {e}", key.topic_id))?;
    }

    let delete_sql = format!("DELETE FROM messages WHERE {where_clause}");
    let res = sqlx::query(sqlx::AssertSqlSafe(delete_sql))
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("清理话题远端消息缓存失败 ({}): {e}", key.topic_id))?;
    Ok(res.rows_affected())
}

async fn topic_has_unsynced_local_messages(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<bool, String> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND sync_origin = 'local' AND remote_ordinal IS NULL
               AND deleted_at IS NULL
         )",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopicRemovalResult {
    IgnoredMissing,
    Unbound,
    SoftDeleted,
}

async fn remove_or_unbind_topic(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    deleted_at: i64,
) -> Result<TopicRemovalResult, String> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM topics
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
         )",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if !exists {
        return Ok(TopicRemovalResult::IgnoredMissing);
    }

    purge_remote_messages_in_topic(tx, key, false).await?;

    if topic_has_unsynced_local_messages(tx, key).await? {
        // Unbind instead of deleting so local unsynced messages stay accessible.
        sqlx::query(
            "UPDATE topics
             SET remote_msg_count = NULL,
                 remote_last_message_at = 0,
                 remote_revision = NULL,
                 loaded_ranges_json = '[]',
                 remote_change_seq = 0,
                 last_synced_seq = 0
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        recompute_topic_activity(tx, key).await?;
        Ok(TopicRemovalResult::Unbound)
    } else {
        sqlx::query(
            "UPDATE topics
             SET deleted_at = COALESCE(deleted_at, ?),
                 remote_msg_count = NULL,
                 remote_last_message_at = 0,
                 remote_revision = NULL,
                 loaded_ranges_json = '[]',
                 remote_change_seq = 0,
                 last_synced_seq = 0,
                 msg_count = 0
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(deleted_at)
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        Ok(TopicRemovalResult::SoftDeleted)
    }
}

// ============================================================================
// Owner & Topic Normalization Helpers (§3.4 Matrix)
// ============================================================================

fn json_str<'a>(val: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    val.get(key).and_then(|v| v.as_str())
}

fn json_non_empty_str<'a>(val: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    json_str(val, key).map(str::trim).filter(|s| !s.is_empty())
}

fn json_i64(val: &serde_json::Value, key: &str) -> Option<i64> {
    val.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
    })
}

fn parse_embedded_topic_timestamp(topic_id: &str) -> Option<i64> {
    let suffix = topic_id
        .strip_prefix("group_topic_")
        .or_else(|| topic_id.strip_prefix("topic_"))?;
    let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 10 {
        digits.parse::<i64>().ok()
    } else {
        None
    }
}

fn normalize_group_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sequential" => "sequential",
        "naturerandom" => "naturerandom",
        "invite_only" | "" => "invite_only",
        "jev" => "jev",
        _ => "invite_only",
    }
}

fn parse_string_map(value: &serde_json::Value) -> MemberTags {
    let mut tags = MemberTags::new();
    if let Some(obj) = value.as_object() {
        for (k, v) in obj {
            if k.is_empty() {
                continue;
            }
            if let Some(s) = v.as_str() {
                tags.insert(k.clone(), s.to_string());
            }
        }
    }
    tags
}

fn normalize_group_member_tags(meta: &serde_json::Value) -> MemberTags {
    let mut tags = meta
        .get("memberTags")
        .map(parse_string_map)
        .unwrap_or_default();
    if let Some(nr_tags) = meta
        .get("modeSettings")
        .and_then(|m| m.get("naturerandom"))
        .and_then(|n| n.get("memberTags"))
    {
        if nr_tags.is_null() {
            tags.clear();
        } else if let Some(obj) = nr_tags.as_object() {
            if !obj.is_empty() {
                for (k, v) in obj {
                    if k.is_empty() {
                        continue;
                    }
                    if let Some(s) = v.as_str() {
                        tags.insert(k.clone(), s.to_string());
                    }
                }
            }
        }
    }
    tags
}

fn normalize_group_tag_match_mode(meta: &serde_json::Value) -> String {
    let nr_mode = meta
        .get("modeSettings")
        .and_then(|m| m.get("naturerandom"))
        .and_then(|n| n.get("tagMatchMode"))
        .and_then(|v| v.as_str());
    let top_mode = meta.get("tagMatchMode").and_then(|v| v.as_str());
    if matches!(nr_mode, Some(s) if s.eq_ignore_ascii_case("natural"))
        || matches!(top_mode, Some(s) if s.eq_ignore_ascii_case("natural"))
    {
        "natural".to_string()
    } else {
        "strict".to_string()
    }
}

struct BootstrapPrefetch {
    pending_owner_outbox: HashSet<(String, String)>,
    pending_topic_meta_outbox: HashSet<TopicKey>,
    pending_topic_destructive_outbox: HashSet<TopicKey>,
    tombstoned_agents: HashSet<String>,
    topics_with_remote_messages: HashSet<TopicKey>,
    topics_with_local_or_deleted_msgs: HashSet<TopicKey>,
}

async fn load_bootstrap_prefetch(pool: &SqlitePool) -> Result<BootstrapPrefetch, String> {
    let mut pending_owner_outbox = HashSet::new();
    let mut pending_topic_meta_outbox = HashSet::new();
    let mut pending_topic_destructive_outbox = HashSet::new();

    let outbox_rows = sqlx::query(
        "SELECT op_type, owner_type, owner_id, topic_id FROM offline_outbox
         WHERE status IN ('pending', 'inflight', 'retry_wait')",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for row in outbox_rows {
        let op_type: String = row.try_get("op_type").map_err(|e| e.to_string())?;
        let owner_type: String = row.try_get("owner_type").map_err(|e| e.to_string())?;
        let owner_id: String = row.try_get("owner_id").map_err(|e| e.to_string())?;
        let topic_id: String = row.try_get("topic_id").map_err(|e| e.to_string())?;
        match op_type.as_str() {
            "owner.create" | "owner.patch" | "owner.delete" => {
                pending_owner_outbox.insert((owner_type, owner_id));
            }
            "topic.create" | "topic.patch" | "topic.archive" | "topic.unarchive" => {
                if !topic_id.is_empty() {
                    pending_topic_meta_outbox.insert(TopicKey::new(owner_type, owner_id, topic_id));
                }
            }
            "topic.delete" | "topic.branch" => {
                if !topic_id.is_empty() {
                    let key = TopicKey::new(owner_type, owner_id, topic_id);
                    pending_topic_meta_outbox.insert(key.clone());
                    pending_topic_destructive_outbox.insert(key);
                }
            }
            "messages.truncate_after" => {
                if !topic_id.is_empty() {
                    pending_topic_destructive_outbox
                        .insert(TopicKey::new(owner_type, owner_id, topic_id));
                }
            }
            _ => {}
        }
    }

    let tombstoned_agents: HashSet<String> = sqlx::query_scalar(
        "SELECT agent_id FROM agents WHERE owner_type = 'agent' AND deleted_at IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();

    let remote_rows = sqlx::query(
        "SELECT DISTINCT owner_type, owner_id, topic_id FROM messages
         WHERE NOT (sync_origin = 'local' AND remote_ordinal IS NULL)",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut topics_with_remote_messages = HashSet::with_capacity(remote_rows.len());
    for row in remote_rows {
        topics_with_remote_messages.insert(TopicKey::new(
            row.try_get::<String, _>("owner_type").map_err(|e| e.to_string())?,
            row.try_get::<String, _>("owner_id").map_err(|e| e.to_string())?,
            row.try_get::<String, _>("topic_id").map_err(|e| e.to_string())?,
        ));
    }

    let local_or_del_rows = sqlx::query(
        "SELECT DISTINCT owner_type, owner_id, topic_id FROM messages
         WHERE (sync_origin = 'local' AND remote_ordinal IS NULL AND deleted_at IS NULL)
            OR (remote_ordinal IS NOT NULL AND deleted_at IS NOT NULL)",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let mut topics_with_local_or_deleted_msgs = HashSet::with_capacity(local_or_del_rows.len());
    for row in local_or_del_rows {
        topics_with_local_or_deleted_msgs.insert(TopicKey::new(
            row.try_get::<String, _>("owner_type").map_err(|e| e.to_string())?,
            row.try_get::<String, _>("owner_id").map_err(|e| e.to_string())?,
            row.try_get::<String, _>("topic_id").map_err(|e| e.to_string())?,
        ));
    }

    Ok(BootstrapPrefetch {
        pending_owner_outbox,
        pending_topic_meta_outbox,
        pending_topic_destructive_outbox,
        tombstoned_agents,
        topics_with_remote_messages,
        topics_with_local_or_deleted_msgs,
    })
}

async fn upsert_owner_in_tx(
    tx: &mut SqliteConnection,
    owner: &HubOwnerDto,
    prefetch: Option<&BootstrapPrefetch>,
) -> Result<(), String> {
    if owner.owner_id.is_empty() {
        return Ok(());
    }
    let has_pending = match prefetch {
        Some(pf) => pf
            .pending_owner_outbox
            .contains(&(owner.owner_type.clone(), owner.owner_id.clone())),
        None => has_pending_owner_outbox(tx, &owner.owner_type, &owner.owner_id).await?,
    };
    if has_pending {
        return Ok(());
    }
    let meta = &owner.metadata;
    let updated_at = if owner.updated_at > 0 {
        owner.updated_at
    } else {
        now_millis()
    };

    match owner.owner_type.as_str() {
        "agent" => {
            let name = if !owner.display_name.trim().is_empty() {
                owner.display_name.trim().to_string()
            } else {
                json_non_empty_str(meta, "name")
                    .unwrap_or(&owner.owner_id)
                    .to_string()
            };
            let system_prompt = json_str(meta, "systemPrompt").unwrap_or("").to_string();
            let model = json_non_empty_str(meta, "model")
                .unwrap_or("gemini-2.5-flash")
                .to_string();
            let temperature = meta
                .get("temperature")
                .and_then(|v| v.as_f64())
                .filter(|t| t.is_finite() && (0.0..=2.0).contains(t))
                .unwrap_or(1.0);
            let context_token_limit = json_i64(meta, "contextTokenLimit")
                .filter(|&v| v > 0)
                .unwrap_or(1_000_000) as i32;
            let max_output_tokens = json_i64(meta, "maxOutputTokens")
                .filter(|&v| v > 0)
                .unwrap_or(64_000) as i32;
            let stream_output = meta
                .get("streamOutput")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            // Strictly preserve mobile_system_prompt, use_temperature, voice_config.
            // Explicitly set deleted_at = NULL to support entity recovery.
            sqlx::query(
                "INSERT INTO agents (
                    owner_type, agent_id, name, system_prompt, model, temperature,
                    context_token_limit, max_output_tokens, stream_output,
                    updated_at, deleted_at
                 ) VALUES ('agent', ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
                 ON CONFLICT(owner_type, agent_id) DO UPDATE SET
                    name = excluded.name,
                    system_prompt = excluded.system_prompt,
                    model = excluded.model,
                    temperature = excluded.temperature,
                    context_token_limit = excluded.context_token_limit,
                    max_output_tokens = excluded.max_output_tokens,
                    stream_output = excluded.stream_output,
                    updated_at = excluded.updated_at,
                    deleted_at = NULL",
            )
            .bind(&owner.owner_id)
            .bind(&name)
            .bind(&system_prompt)
            .bind(&model)
            .bind(temperature)
            .bind(context_token_limit)
            .bind(max_output_tokens)
            .bind(if stream_output { 1_i32 } else { 0_i32 })
            .bind(updated_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("写入 Agent({}) 失败: {e}", owner.owner_id))?;
        }
        "group" => {
            let name = if !owner.display_name.trim().is_empty() {
                owner.display_name.trim().to_string()
            } else {
                json_non_empty_str(meta, "name")
                    .unwrap_or(&owner.owner_id)
                    .to_string()
            };
            let raw_mode = if !owner.owner_mode.trim().is_empty() {
                owner.owner_mode.as_str()
            } else {
                json_str(meta, "mode").unwrap_or("")
            };
            let mode = normalize_group_mode(raw_mode).to_string();
            let group_prompt = json_str(meta, "groupPrompt").map(str::to_owned);
            let invite_prompt = json_str(meta, "invitePrompt").map(str::to_owned);
            let use_unified_model = meta
                .get("useUnifiedModel")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let unified_model = json_str(meta, "unifiedModel").map(str::to_owned);
            let member_tags = normalize_group_member_tags(meta);
            let tag_match_mode = normalize_group_tag_match_mode(meta);
            let created_at = json_i64(meta, "createdAt")
                .filter(|&v| v > 0)
                .unwrap_or(updated_at);

            // Deduplicate preserving order, filtering out locally tombstoned agents.
            let raw_members: Vec<String> = meta
                .get("members")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    let mut seen = HashSet::new();
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .filter(|s| seen.insert((*s).to_string()))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();

            let mut canonical_members = Vec::with_capacity(raw_members.len());
            if let Some(pf) = prefetch {
                for member in raw_members {
                    if !pf.tombstoned_agents.contains(&member) {
                        canonical_members.push(member);
                    }
                }
            } else {
                for member in raw_members {
                    let tombstoned: Option<Option<i64>> = sqlx::query_scalar(
                        "SELECT deleted_at FROM agents WHERE owner_type = 'agent' AND agent_id = ?",
                    )
                    .bind(&member)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
                    if !matches!(tombstoned, Some(Some(_))) {
                        canonical_members.push(member);
                    }
                }
            }

            let member_tags_json = serialize_member_tags(Some(&member_tags))?;

            let has_mode_settings = meta.get("modeSettings").is_some_and(|v| v.is_object());
            let mode_settings_json = if has_mode_settings {
                let raw_ms = meta
                    .get("modeSettings")
                    .and_then(|v| serde_json::to_string(v).ok());
                let parsed_ms = parse_group_mode_settings(raw_ms.as_deref());
                serde_json::to_string(&parsed_ms).unwrap_or_else(|_| "{}".to_string())
            } else {
                "{}".to_string()
            };
            let remote_enable_win: Option<i32> = meta
                .get("enableContextMessageWindow")
                .and_then(|v| v.as_bool())
                .map(|b| if b { 1 } else { 0 });
            let remote_win_size: Option<i32> = json_i64(meta, "contextMessageWindowSize")
                .filter(|&v| (1..=10_000).contains(&v))
                .map(|v| v as i32);

            sqlx::query(
                "INSERT INTO groups (
                    owner_type, group_id, name, mode, mode_settings_json,
                    enable_context_message_window, context_message_window_size,
                    group_prompt, invite_prompt,
                    use_unified_model, unified_model, tag_match_mode, member_tags,
                    created_at, updated_at, deleted_at
                 ) VALUES ('group', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
                 ON CONFLICT(owner_type, group_id) DO UPDATE SET
                    name = excluded.name,
                    mode = excluded.mode,
                    mode_settings_json = CASE WHEN ? THEN excluded.mode_settings_json ELSE groups.mode_settings_json END,
                    enable_context_message_window = COALESCE(?, groups.enable_context_message_window),
                    context_message_window_size = COALESCE(?, groups.context_message_window_size),
                    group_prompt = excluded.group_prompt,
                    invite_prompt = excluded.invite_prompt,
                    use_unified_model = excluded.use_unified_model,
                    unified_model = excluded.unified_model,
                    tag_match_mode = excluded.tag_match_mode,
                    member_tags = excluded.member_tags,
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at,
                    deleted_at = NULL",
            )
            .bind(&owner.owner_id)
            .bind(&name)
            .bind(&mode)
            .bind(&mode_settings_json)
            .bind(remote_enable_win.unwrap_or(0))
            .bind(remote_win_size.unwrap_or(100))
            .bind(&group_prompt)
            .bind(&invite_prompt)
            .bind(if use_unified_model { 1_i32 } else { 0_i32 })
            .bind(&unified_model)
            .bind(&tag_match_mode)
            .bind(&member_tags_json)
            .bind(created_at)
            .bind(updated_at)
            .bind(if has_mode_settings { 1_i32 } else { 0_i32 })
            .bind(remote_enable_win)
            .bind(remote_win_size)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("写入 Group({}) 失败: {e}", owner.owner_id))?;

            sqlx::query("DELETE FROM group_members WHERE group_id = ?")
                .bind(&owner.owner_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            for (idx, member) in canonical_members.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO group_members (group_id, agent_id, sort_order, updated_at)
                     VALUES (?, ?, ?, ?)",
                )
                .bind(&owner.owner_id)
                .bind(member)
                .bind(idx as i64)
                .bind(updated_at)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        _ => {}
    }

    Ok(())
}

async fn remove_owner_in_tx(
    tx: &mut SqliteConnection,
    owner_type: &str,
    owner_id: &str,
    deleted_at: i64,
    unbound_out: &mut Vec<TopicKey>,
    soft_deleted_out: &mut Vec<TopicKey>,
    soft_deleted_owners_out: &mut Vec<OwnerKey>,
) -> Result<(), String> {
    if has_pending_owner_outbox(tx, owner_type, owner_id).await? {
        return Ok(());
    }
    let exists: bool = match owner_type {
        "agent" => sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE owner_type = 'agent' AND agent_id = ?)",
        )
        .bind(owner_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?,
        "group" => sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM groups WHERE owner_type = 'group' AND group_id = ?)",
        )
        .bind(owner_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?,
        _ => return Ok(()),
    };
    if !exists {
        // Never create zombie rows for non-existent local tombstones.
        return Ok(());
    }

    let topic_ids: Vec<String> = sqlx::query_scalar(
        "SELECT topic_id FROM topics WHERE owner_type = ? AND owner_id = ? AND deleted_at IS NULL",
    )
    .bind(owner_type)
    .bind(owner_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let mut has_kept_local_topic = false;
    for topic_id in topic_ids {
        let key = TopicKey::new(owner_type, owner_id, &topic_id);
        match remove_or_unbind_topic(tx, &key, deleted_at).await? {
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
                sqlx::query(
                    "UPDATE agents SET deleted_at = COALESCE(deleted_at, ?), updated_at = MAX(updated_at, ?)
                     WHERE owner_type = 'agent' AND agent_id = ?",
                )
                .bind(deleted_at)
                .bind(deleted_at)
                .bind(owner_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            "group" => {
                sqlx::query(
                    "UPDATE groups SET deleted_at = COALESCE(deleted_at, ?), updated_at = MAX(updated_at, ?)
                     WHERE owner_type = 'group' AND group_id = ?",
                )
                .bind(deleted_at)
                .bind(deleted_at)
                .bind(owner_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
            _ => {}
        }
        // Delete avatar in the same transaction when owner is deleted.
        sqlx::query("DELETE FROM avatars WHERE owner_type = ? AND owner_id = ?")
            .bind(owner_type)
            .bind(owner_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        soft_deleted_owners_out.push(OwnerKey::new(owner_type, owner_id));
    }

    Ok(())
}

struct NormalizedTopicMeta {
    title: String,
    created_at: i64,
    updated_at: i64,
    unread: bool,
    archived_at: Option<i64>,
    remote_msg_count: i64,
    remote_last_message_at: i64,
    remote_revision: String,
    remote_change_seq: i64,
}

fn normalize_topic_dto(topic: &HubTopicDto) -> NormalizedTopicMeta {
    let title = topic
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| json_non_empty_str(&topic.metadata, "name"))
        .or_else(|| json_non_empty_str(&topic.metadata, "title"))
        .unwrap_or(&topic.topic_id)
        .to_string();

    let updated_at = if topic.updated_at > 0 {
        topic.updated_at
    } else {
        now_millis()
    };

    let created_at = topic
        .created_at
        .filter(|&v| v > 0)
        .or_else(|| json_i64(&topic.metadata, "createdAt").filter(|&v| v > 0))
        .or_else(|| parse_embedded_topic_timestamp(&topic.topic_id))
        .unwrap_or(updated_at);

    let unread = topic
        .unread
        .or_else(|| topic.metadata.get("unread").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    let archived_at = if topic.is_archived {
        Some(
            json_i64(&topic.metadata, "archivedAt")
                .filter(|&v| v > 0)
                .unwrap_or(updated_at),
        )
    } else {
        None
    };

    NormalizedTopicMeta {
        title,
        created_at,
        updated_at,
        unread,
        archived_at,
        remote_msg_count: topic.msg_count.max(0),
        remote_last_message_at: topic.last_message_at.max(0),
        remote_revision: topic.history_revision.clone(),
        remote_change_seq: topic.message_change_seq.max(0),
    }
}

async fn upsert_archived_topic_in_tx(
    tx: &mut SqliteConnection,
    topic: &HubTopicDto,
    prefetch: Option<&BootstrapPrefetch>,
) -> Result<(), String> {
    let key = topic.key();
    if !key.is_valid() {
        return Ok(());
    }
    let has_pending = match prefetch {
        Some(pf) => pf.pending_topic_meta_outbox.contains(&key),
        None => has_pending_topic_meta_outbox(tx, &key).await?,
    };
    if has_pending {
        return Ok(());
    }
    let meta = normalize_topic_dto(topic);
    let archived_at = meta.archived_at.unwrap_or_else(now_millis);
    let needs_recompute = match prefetch {
        Some(pf) => pf.topics_with_local_or_deleted_msgs.contains(&key),
        None => true,
    };

    sqlx::query(
        "INSERT INTO topics (
            owner_type, owner_id, topic_id, title, created_at, updated_at,
            last_message_updated_at, unread, unread_count, msg_count,
            deleted_at,
            remote_msg_count, remote_last_message_at, remote_revision,
            loaded_ranges_json, remote_change_seq, last_synced_seq,
            is_archived, archived_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, NULL, ?, ?, ?, '[]', ?, 0, 1, ?)
         ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
            title = excluded.title,
            updated_at = MAX(topics.updated_at, excluded.updated_at),
            last_message_updated_at = MAX(topics.last_message_updated_at, excluded.last_message_updated_at),
            msg_count = CASE WHEN ? THEN topics.msg_count ELSE excluded.msg_count END,
            deleted_at = NULL,
            remote_msg_count = excluded.remote_msg_count,
            remote_last_message_at = excluded.remote_last_message_at,
            remote_revision = excluded.remote_revision,
            remote_change_seq = MAX(topics.remote_change_seq, excluded.remote_change_seq),
            is_archived = 1,
            archived_at = COALESCE(excluded.archived_at, topics.archived_at)",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(&meta.title)
    .bind(meta.created_at)
    .bind(meta.updated_at)
    .bind(meta.remote_last_message_at)
    .bind(if meta.unread { 1_i32 } else { 0_i32 })
    .bind(meta.remote_msg_count)
    .bind(meta.remote_msg_count)
    .bind(meta.remote_last_message_at)
    .bind(&meta.remote_revision)
    .bind(meta.remote_change_seq)
    .bind(archived_at)
    .bind(if needs_recompute { 1_i32 } else { 0_i32 })
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("写入归档话题({}) 失败: {e}", key.topic_id))?;

    if needs_recompute {
        recompute_topic_activity(tx, &key).await?;
    }
    Ok(())
}

async fn upsert_topic_bootstrap_in_tx(
    tx: &mut SqliteConnection,
    topic: &HubTopicDto,
    prefetch: &BootstrapPrefetch,
) -> Result<(), String> {
    let key = topic.key();
    if !key.is_valid() {
        return Ok(());
    }
    if prefetch.pending_topic_destructive_outbox.contains(&key) {
        return Ok(());
    }
    let meta_shielded = prefetch.pending_topic_meta_outbox.contains(&key);
    let meta = normalize_topic_dto(topic);

    // Bootstrap resets loaded_ranges_json and last_synced_seq and clears stale remote cache rows
    // ONLY for topics that actually hold remote messages locally.
    if prefetch.topics_with_remote_messages.contains(&key) {
        purge_remote_messages_in_topic(tx, &key, false).await?;
    }
    let needs_recompute = meta_shielded || prefetch.topics_with_local_or_deleted_msgs.contains(&key);

    if meta_shielded {
        // MOB-G3: preserve locally pending metadata (title/unread/is_archived) while still
        // applying remote watermarks & hub_epoch cache resets.
        let updated = sqlx::query(
            "UPDATE topics
             SET remote_msg_count = ?,
                 remote_last_message_at = ?,
                 remote_revision = ?,
                 loaded_ranges_json = '[]',
                 remote_change_seq = ?,
                 last_synced_seq = 0
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(meta.remote_msg_count)
        .bind(meta.remote_last_message_at)
        .bind(&meta.remote_revision)
        .bind(meta.remote_change_seq)
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Bootstrap 更新受保护话题远端水位({}) 失败: {e}", key.topic_id))?;
        if updated.rows_affected() > 0 {
            recompute_topic_activity(tx, &key).await?;
            return Ok(());
        }
    }

    sqlx::query(
        "INSERT INTO topics (
            owner_type, owner_id, topic_id, title, created_at, updated_at,
            last_message_updated_at, unread, unread_count, msg_count,
            deleted_at,
            remote_msg_count, remote_last_message_at, remote_revision,
            loaded_ranges_json, remote_change_seq, last_synced_seq,
            is_archived, archived_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, NULL, ?, ?, ?, '[]', ?, 0, 0, NULL)
         ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
            title = excluded.title,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at,
            last_message_updated_at = CASE WHEN ? THEN topics.last_message_updated_at ELSE excluded.last_message_updated_at END,
            unread = excluded.unread,
            unread_count = CASE WHEN excluded.unread = 0 THEN 0 ELSE topics.unread_count END,
            msg_count = CASE WHEN ? THEN topics.msg_count ELSE excluded.msg_count END,
            deleted_at = NULL,
            remote_msg_count = excluded.remote_msg_count,
            remote_last_message_at = excluded.remote_last_message_at,
            remote_revision = excluded.remote_revision,
            loaded_ranges_json = '[]',
            remote_change_seq = excluded.remote_change_seq,
            last_synced_seq = 0,
            is_archived = 0,
            archived_at = NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(&meta.title)
    .bind(meta.created_at)
    .bind(meta.updated_at)
    .bind(meta.remote_last_message_at)
    .bind(if meta.unread { 1_i32 } else { 0_i32 })
    .bind(meta.remote_msg_count)
    .bind(meta.remote_msg_count)
    .bind(meta.remote_last_message_at)
    .bind(&meta.remote_revision)
    .bind(meta.remote_change_seq)
    .bind(if needs_recompute { 1_i32 } else { 0_i32 })
    .bind(if needs_recompute { 1_i32 } else { 0_i32 })
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Bootstrap 写入话题({}) 失败: {e}", key.topic_id))?;

    if needs_recompute {
        recompute_topic_activity(tx, &key).await?;
    }
    Ok(())
}

async fn reconcile_avatar_meta_in_tx(
    tx: &mut SqliteConnection,
    avatar: &HubAvatarMetaDto,
    to_fetch: &mut Vec<AvatarFetchTarget>,
    restored_flag: &mut bool,
    existing_map: Option<&HashMap<(String, String), (String, Option<i64>)>>,
    pending_outbox: Option<&HashSet<(String, String)>>,
) -> Result<(), String> {
    if !is_valid_avatar_owner(&avatar.owner_type, &avatar.owner_id) {
        return Ok(());
    }
    let has_pending = match pending_outbox {
        Some(set) => set.contains(&(avatar.owner_type.clone(), avatar.owner_id.clone())),
        None => has_pending_avatar_outbox(tx, &avatar.owner_type, &avatar.owner_id).await?,
    };
    if has_pending {
        return Ok(());
    }
    if avatar.deleted_at.is_some() {
        sqlx::query("DELETE FROM avatars WHERE owner_type = ? AND owner_id = ?")
            .bind(&avatar.owner_type)
            .bind(&avatar.owner_id)
            .execute(&mut *tx)
            .await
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
        None => sqlx::query(
            "SELECT avatar_hash, deleted_at FROM avatars WHERE owner_type = ? AND owner_id = ?",
        )
        .bind(&avatar.owner_type)
        .bind(&avatar.owner_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?
        .map(|row| {
            Ok::<_, sqlx::Error>((row.try_get("avatar_hash")?, row.try_get("deleted_at")?))
        })
        .transpose()
        .map_err(|e| e.to_string())?,
    };

    let mut existing_etag: Option<String> = None;
    if let Some((local_hash, deleted_at)) = existing {
        if local_hash == avatar.hash {
            if deleted_at.is_some() {
                // Restore tombstoned avatar unconditionally even when hash matches (zero download!).
                sqlx::query(
                    "UPDATE avatars SET deleted_at = NULL, updated_at = MAX(updated_at, ?)
                     WHERE owner_type = ? AND owner_id = ?",
                )
                .bind(avatar.updated_at.max(now_millis()))
                .bind(&avatar.owner_type)
                .bind(&avatar.owner_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                *restored_flag = true;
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
// Public Apply Operations
// ============================================================================

/// Apply a full `/hub/bootstrap` directory snapshot in chunked transactions
/// (`<= 250` items/tx) so UI & local writes can interleave.
/// `hub_epoch` and `last_applied_seq` are committed ONLY in the final transaction,
/// guaranteeing crash-safe re-entrancy.
pub async fn apply_bootstrap(
    db: &DbState,
    url_fingerprint: &str,
    payload: &HubBootstrapResponse,
) -> Result<BootstrapApplyOutcome, String> {
    let mut outcome = BootstrapApplyOutcome {
        hub_epoch: payload.hub_epoch.clone(),
        last_applied_seq: payload.latest_seq,
        ..Default::default()
    };

    // Pre-fetch previous hub_sync_state to detect hub_epoch / server switch, plus
    // outbox shields, tombstoned agents, and topic message residency ONCE before chunk loops.
    let prev_sync_state = read_hub_sync_state(&db.pool).await?;
    let epoch_or_server_changed = prev_sync_state
        .hub_epoch
        .as_deref()
        .is_some_and(|e| e != payload.hub_epoch)
        || prev_sync_state
            .url_fingerprint
            .as_deref()
            .is_some_and(|fp| fp != url_fingerprint);
    let mut prefetch = load_bootstrap_prefetch(&db.pool).await?;

    // 1. Upsert agents first, then groups (so group_members references see live agents).
    let mut agents: Vec<&HubOwnerDto> = Vec::new();
    let mut groups: Vec<&HubOwnerDto> = Vec::new();
    let mut live_agents: HashSet<String> = HashSet::new();
    let mut live_groups: HashSet<String> = HashSet::new();
    for owner in &payload.owners {
        if owner.deleted_at.is_some() {
            continue;
        }
        match owner.owner_type.as_str() {
            "agent" => {
                live_agents.insert(owner.owner_id.clone());
                agents.push(owner);
            }
            "group" => {
                live_groups.insert(owner.owner_id.clone());
                groups.push(owner);
            }
            _ => {}
        }
    }

    for chunk in agents.chunks(BOOTSTRAP_BATCH_SIZE) {
        let mut tx = db.write_transaction("hub.apply").await?;
        for owner in chunk {
            upsert_owner_in_tx(&mut tx, owner, Some(&prefetch)).await?;
            // A live agent upserted without pending owner outbox is no longer tombstoned.
            if !prefetch
                .pending_owner_outbox
                .contains(&("agent".to_string(), owner.owner_id.clone()))
            {
                prefetch.tombstoned_agents.remove(&owner.owner_id);
            }
        }
        tx.commit().await?;
    }

    for chunk in groups.chunks(BOOTSTRAP_BATCH_SIZE) {
        let mut tx = db.write_transaction("hub.apply").await?;
        for owner in chunk {
            upsert_owner_in_tx(&mut tx, owner, Some(&prefetch)).await?;
        }
        tx.commit().await?;
    }

    // 2. Upsert active and archived topics in <=250 chunks.
    let mut active_topics: Vec<&HubTopicDto> = Vec::new();
    let mut archived_topics: Vec<&HubTopicDto> = Vec::new();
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
            archived_topics.push(topic);
        } else {
            live_topic_keys.insert(key);
            active_topics.push(topic);
        }
    }

    for chunk in active_topics.chunks(BOOTSTRAP_BATCH_SIZE) {
        let mut tx = db.write_transaction("hub.apply").await?;
        for topic in chunk {
            upsert_topic_bootstrap_in_tx(&mut tx, topic, &prefetch).await?;
        }
        tx.commit().await?;
    }

    for chunk in archived_topics.chunks(BOOTSTRAP_BATCH_SIZE) {
        let mut tx = db.write_transaction("hub.apply").await?;
        for topic in chunk {
            upsert_archived_topic_in_tx(&mut tx, topic, Some(&prefetch)).await?;
        }
        tx.commit().await?;
    }

    // 3. Reconcile orphaned local Hub topics/owners + avatars + commit watermark atomically in final tx.
    let mut tx = db.write_transaction("hub.apply").await?;
    let now = now_millis();

    // 3a. Orphaned Hub topics (synced previously via Hub, absent from current bootstrap).
    // Preserve valid archived topics during same-epoch active-only bootstrap, but purge
    // stale old-epoch archived Hub topics when `hub_epoch` / server changes (MOB-G3).
    let orphan_topic_rows = if epoch_or_server_changed {
        sqlx::query(
            "SELECT owner_type, owner_id, topic_id FROM topics
             WHERE deleted_at IS NULL AND remote_msg_count IS NOT NULL",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?
    } else {
        sqlx::query(
            "SELECT owner_type, owner_id, topic_id FROM topics
             WHERE deleted_at IS NULL AND is_archived = 0 AND remote_msg_count IS NOT NULL",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?
    };
    for row in orphan_topic_rows {
        let key = TopicKey::new(
            row.try_get::<String, _>("owner_type").map_err(|e| e.to_string())?,
            row.try_get::<String, _>("owner_id").map_err(|e| e.to_string())?,
            row.try_get::<String, _>("topic_id").map_err(|e| e.to_string())?,
        );
        if !live_topic_keys.contains(&key)
            && !archived_topic_keys.contains(&key)
            && !has_pending_topic_meta_outbox(&mut tx, &key).await?
        {
            match remove_or_unbind_topic(&mut tx, &key, now).await? {
                TopicRemovalResult::Unbound => outcome.unbound_topics.push(key),
                TopicRemovalResult::SoftDeleted => outcome.soft_deleted_topics.push(key),
                TopicRemovalResult::IgnoredMissing => {}
            }
        }
    }

    // 3b. Orphaned owners absent from bootstrap (only soft-delete if no live local-only topics remain)
    let local_agent_ids: Vec<String> = sqlx::query_scalar(
        "SELECT agent_id FROM agents WHERE owner_type = 'agent' AND deleted_at IS NULL",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for aid in local_agent_ids {
        if !live_agents.contains(&aid) {
            let has_local_topic: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM topics
                     WHERE owner_type = 'agent' AND owner_id = ? AND deleted_at IS NULL
                 )",
            )
            .bind(&aid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            if !has_local_topic {
                remove_owner_in_tx(
                    &mut tx,
                    "agent",
                    &aid,
                    now,
                    &mut outcome.unbound_topics,
                    &mut outcome.soft_deleted_topics,
                    &mut outcome.soft_deleted_owners,
                )
                .await?;
            }
        }
    }

    let local_group_ids: Vec<String> = sqlx::query_scalar(
        "SELECT group_id FROM groups WHERE owner_type = 'group' AND deleted_at IS NULL",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    for gid in local_group_ids {
        if !live_groups.contains(&gid) {
            let has_local_topic: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM topics
                     WHERE owner_type = 'group' AND owner_id = ? AND deleted_at IS NULL
                 )",
            )
            .bind(&gid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            if !has_local_topic {
                remove_owner_in_tx(
                    &mut tx,
                    "group",
                    &gid,
                    now,
                    &mut outcome.unbound_topics,
                    &mut outcome.soft_deleted_topics,
                    &mut outcome.soft_deleted_owners,
                )
                .await?;
            }
        }
    }

    // 3c. Reconcile avatar metadata (single prefetch of existing avatars + pending outbox)
    let pending_avatar_outbox: HashSet<(String, String)> = sqlx::query(
        "SELECT owner_type, owner_id FROM offline_outbox
         WHERE op_type = 'avatar.upload' AND status IN ('pending', 'inflight', 'retry_wait')",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .map(|row| {
        Ok::<_, sqlx::Error>((row.try_get("owner_type")?, row.try_get("owner_id")?))
    })
    .collect::<Result<_, _>>()
    .map_err(|e| e.to_string())?;

    let existing_avatar_rows =
        sqlx::query("SELECT owner_type, owner_id, avatar_hash, deleted_at FROM avatars")
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let mut existing_avatars_map: HashMap<(String, String), (String, Option<i64>)> =
        HashMap::with_capacity(existing_avatar_rows.len());
    for row in existing_avatar_rows {
        let ot: String = row.try_get("owner_type").map_err(|e| e.to_string())?;
        let oid: String = row.try_get("owner_id").map_err(|e| e.to_string())?;
        let h: String = row.try_get("avatar_hash").map_err(|e| e.to_string())?;
        let del: Option<i64> = row.try_get("deleted_at").map_err(|e| e.to_string())?;
        existing_avatars_map.insert((ot, oid), (h, del));
    }

    let mut remote_avatar_keys: HashSet<(String, String)> = HashSet::new();
    let mut restored_dummy = false;
    for avatar in &payload.avatars {
        if avatar.deleted_at.is_none() && is_valid_avatar_owner(&avatar.owner_type, &avatar.owner_id) {
            remote_avatar_keys.insert((avatar.owner_type.clone(), avatar.owner_id.clone()));
        }
        reconcile_avatar_meta_in_tx(
            &mut tx,
            avatar,
            &mut outcome.avatars_to_fetch,
            &mut restored_dummy,
            Some(&existing_avatars_map),
            Some(&pending_avatar_outbox),
        )
        .await?;
    }
    // Remove avatars whose owner is in bootstrap but avatar was removed on desktop
    for (ot, oid) in existing_avatars_map.keys() {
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
            sqlx::query("DELETE FROM avatars WHERE owner_type = ? AND owner_id = ?")
                .bind(ot)
                .bind(oid)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    // 3d. Final watermark commit (ONLY here, guaranteeing re-entrancy on mid-bootstrap crash).
    set_hub_sync_state_kv(&mut tx, KEY_HUB_EPOCH, &payload.hub_epoch).await?;
    set_hub_sync_state_kv(&mut tx, KEY_LAST_APPLIED_SEQ, &payload.latest_seq.to_string()).await?;
    set_hub_sync_state_kv(&mut tx, KEY_LAST_BOOTSTRAP_AT, &now.to_string()).await?;
    set_hub_sync_state_kv(&mut tx, KEY_HUB_URL_FINGERPRINT, url_fingerprint).await?;
    set_hub_sync_state_kv(
        &mut tx,
        KEY_PROTOCOL_VERSION,
        &HUB_PROTOCOL_VERSION.to_string(),
    )
    .await?;

    tx.commit().await?;
    Ok(outcome)
}

/// Apply directory-only incremental `/hub/changes` feed atomically.
pub async fn apply_changes(
    db: &DbState,
    payload: &HubChangesResponse,
) -> Result<ChangesApplyOutcome, String> {
    let mut outcome = ChangesApplyOutcome {
        last_applied_seq: payload.latest_seq,
        ..Default::default()
    };

    let mut tx = db.write_transaction("hub.apply").await?;
    let now = now_millis();

    // 1. Owners: apply agents first, then groups, then deletions.
    let mut live_agents = Vec::new();
    let mut live_groups = Vec::new();
    let mut deleted_owners = Vec::new();
    for owner in &payload.owners {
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
        upsert_owner_in_tx(&mut tx, owner, None).await?;
    }
    for owner in live_groups {
        upsert_owner_in_tx(&mut tx, owner, None).await?;
    }
    for owner in deleted_owners {
        remove_owner_in_tx(
            &mut tx,
            &owner.owner_type,
            &owner.owner_id,
            owner.deleted_at.unwrap_or(now),
            &mut outcome.unbound_topics,
            &mut outcome.soft_deleted_topics,
            &mut outcome.soft_deleted_owners,
        )
        .await?;
    }

    // 2. Topics: delete / archive / recovery / historyResetSeq guard / metadata update.
    for topic in &payload.topics {
        let key = topic.key();
        if !key.is_valid() {
            continue;
        }
        let meta_shielded = has_pending_topic_meta_outbox(&mut tx, &key).await?;
        if topic.deleted_at.is_some() {
            if meta_shielded {
                continue;
            }
            let del_ts = topic.deleted_at.unwrap_or(now);
            match remove_or_unbind_topic(&mut tx, &key, del_ts).await? {
                TopicRemovalResult::Unbound => {
                    outcome.unbound_topics.push(key);
                }
                TopicRemovalResult::SoftDeleted => {
                    outcome.soft_deleted_topics.push(key);
                }
                TopicRemovalResult::IgnoredMissing => {}
            }
            continue;
        }
        if topic.is_archived {
            if !meta_shielded {
                upsert_archived_topic_in_tx(&mut tx, topic, None).await?;
                outcome.archived_topics.push(key);
            }
            continue;
        }

        let meta = normalize_topic_dto(topic);
        let existing = sqlx::query(
            "SELECT deleted_at, is_archived, remote_msg_count, remote_revision, last_synced_seq, loaded_ranges_json
             FROM topics WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let mut reset_ranges = false;
        let mut is_recovery = false;
        let mut is_history_reset = false;
        let mut next_last_synced_seq = 0_i64;
        let mut next_loaded_ranges_json = "[]".to_string();

        if let Some(row) = existing {
            let deleted_at: Option<i64> = row.try_get("deleted_at").map_err(|e| e.to_string())?;
            let was_archived: i64 = row.try_get("is_archived").unwrap_or(0);
            let prev_remote_msg_count: Option<i64> =
                row.try_get("remote_msg_count").map_err(|e| e.to_string())?;
            let prev_revision: Option<String> =
                row.try_get("remote_revision").map_err(|e| e.to_string())?;
            let prev_synced_seq: i64 =
                row.try_get("last_synced_seq").map_err(|e| e.to_string())?;
            let prev_ranges_json: String =
                row.try_get("loaded_ranges_json").map_err(|e| e.to_string())?;

            let prev_ranges = parse_loaded_ranges(&prev_ranges_json);
            let has_loaded_ranges = !prev_ranges.is_empty();
            let revision_changed =
                is_forward_revision_reset(prev_revision.as_deref(), &meta.remote_revision);
            let unanchored_reset = prev_revision
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
                && has_loaded_ranges
                && topic.history_reset_seq > 0;
            let reset_by_seq = prev_synced_seq > 0 && topic.history_reset_seq > prev_synced_seq;
            let reset_by_rev =
                ((prev_synced_seq > 0 || has_loaded_ranges) && revision_changed) || unanchored_reset;

            // Recovery rule: previously soft-deleted, archived, or unbound (remote_msg_count IS NULL).
            if deleted_at.is_some() || was_archived != 0 || prev_remote_msg_count.is_none() {
                is_recovery = true;
                reset_ranges = true;
                // Clear stale soft-deleted remote tombstones (preserve 'local' & active_generations).
                purge_remote_messages_in_topic(&mut tx, &key, true).await?;
            } else if reset_by_seq || reset_by_rev {
                // historyResetSeq / historyRevision guard: covers both synced tail and Around-loaded mid-history ranges.
                is_history_reset = true;
                reset_ranges = true;
                purge_remote_messages_in_topic(&mut tx, &key, false).await?;
            } else {
                next_last_synced_seq = prev_synced_seq;
                next_loaded_ranges_json =
                    serialize_loaded_ranges(&clamp_loaded_ranges(prev_ranges, meta.remote_msg_count));
            }
        } else {
            reset_ranges = true;
        }

        if reset_ranges {
            next_last_synced_seq = 0;
            next_loaded_ranges_json = "[]".to_string();
        }

        if meta_shielded {
            // Preserve locally pending title/unread/is_archived while advancing remote watermarks.
            sqlx::query(
                "UPDATE topics
                 SET remote_msg_count = ?,
                     remote_last_message_at = ?,
                     remote_revision = ?,
                     loaded_ranges_json = ?,
                     remote_change_seq = MAX(remote_change_seq, ?),
                     last_synced_seq = ?
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
            )
            .bind(meta.remote_msg_count)
            .bind(meta.remote_last_message_at)
            .bind(&meta.remote_revision)
            .bind(&next_loaded_ranges_json)
            .bind(meta.remote_change_seq)
            .bind(next_last_synced_seq)
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("更新话题远端水位({}) 失败: {e}", key.topic_id))?;
        } else {
            sqlx::query(
                "INSERT INTO topics (
                    owner_type, owner_id, topic_id, title, created_at, updated_at,
                    last_message_updated_at, unread, unread_count, msg_count,
                    deleted_at,
                    remote_msg_count, remote_last_message_at, remote_revision,
                    loaded_ranges_json, remote_change_seq, last_synced_seq,
                    is_archived, archived_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, NULL, ?, ?, ?, ?, ?, ?, 0, NULL)
                 ON CONFLICT(owner_type, owner_id, topic_id) DO UPDATE SET
                    title = excluded.title,
                    created_at = excluded.created_at,
                    updated_at = excluded.updated_at,
                    unread = excluded.unread,
                    unread_count = CASE WHEN excluded.unread = 0 THEN 0 ELSE topics.unread_count END,
                    deleted_at = NULL,
                    remote_msg_count = excluded.remote_msg_count,
                    remote_last_message_at = excluded.remote_last_message_at,
                    remote_revision = excluded.remote_revision,
                    loaded_ranges_json = excluded.loaded_ranges_json,
                    remote_change_seq = MAX(topics.remote_change_seq, excluded.remote_change_seq),
                    last_synced_seq = excluded.last_synced_seq,
                    is_archived = 0,
                    archived_at = NULL",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .bind(&meta.title)
            .bind(meta.created_at)
            .bind(meta.updated_at)
            .bind(meta.remote_last_message_at)
            .bind(if meta.unread { 1_i32 } else { 0_i32 })
            .bind(meta.remote_msg_count)
            .bind(meta.remote_msg_count)
            .bind(meta.remote_last_message_at)
            .bind(&meta.remote_revision)
            .bind(&next_loaded_ranges_json)
            .bind(meta.remote_change_seq)
            .bind(next_last_synced_seq)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("应用话题变更({}) 失败: {e}", key.topic_id))?;
        }

        recompute_topic_activity(&mut tx, &key).await?;

        if is_history_reset {
            outcome.history_reset_topics.push(key.clone());
        }
        if is_recovery {
            outcome.recovered_topics.push(key.clone());
        }
        if next_last_synced_seq < meta.remote_change_seq || is_history_reset || is_recovery {
            outcome.dirty_topics.push(key);
        }
    }

    // 3. Avatars
    for avatar in &payload.avatars {
        reconcile_avatar_meta_in_tx(
            &mut tx,
            avatar,
            &mut outcome.avatars_to_fetch,
            &mut outcome.avatars_restored,
            None,
            None,
        )
        .await?;
    }

    // 4. Advance applied sequence watermark
    set_hub_sync_state_kv(&mut tx, KEY_LAST_APPLIED_SEQ, &payload.latest_seq.to_string()).await?;
    tx.commit().await?;
    Ok(outcome)
}

/// Resolve CAS attachment readiness OUTSIDE the SQLite write transaction so no
/// disk I/O runs while holding the writer lock.
pub(crate) async fn resolve_cas_attachments_for_batch<M: std::borrow::Borrow<HubMessageDto>>(
    pool: &SqlitePool,
    attachments_root: Option<&Path>,
    messages: &[M],
) -> Result<HashMap<String, ResolvedCasAttachment>, String> {
    let Some(root) = attachments_root else {
        return Ok(HashMap::new());
    };
    let mut hash_sizes: HashMap<String, u64> = HashMap::new();
    for msg in messages {
        for att in &msg.borrow().attachments {
            let h = att.hash.to_ascii_lowercase();
            if is_valid_cas_hash(&h) {
                hash_sizes.entry(h).or_insert(att.size);
            }
        }
    }
    if hash_sizes.is_empty() {
        return Ok(HashMap::new());
    }

    let hashes: Vec<String> = hash_sizes.keys().cloned().collect();
    let mut existing_cas: HashMap<String, (String, u64)> = HashMap::new();
    for chunk in hashes.chunks(400) {
        let mut q = QueryBuilder::<Sqlite>::new(
            "SELECT hash, internal_path, size FROM attachments WHERE hash IN (",
        );
        let mut sep = q.separated(",");
        for h in chunk {
            sep.push_bind(h);
        }
        sep.push_unseparated(")");
        let rows = q
            .build()
            .fetch_all(pool)
            .await
            .map_err(|e| format!("查询本地附件 CAS 索引失败: {e}"))?;
        for row in rows {
            let h: String = row.try_get("hash").map_err(|e| e.to_string())?;
            let path: String = row.try_get("internal_path").map_err(|e| e.to_string())?;
            let local_size: i64 = row.try_get("size").unwrap_or(0);
            if !path.is_empty() {
                existing_cas.insert(h, (path, u64::try_from(local_size).unwrap_or(0)));
            }
        }
    }
    if existing_cas.is_empty() {
        return Ok(HashMap::new());
    }

    let root_owned = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let canonical_root = match std::fs::canonicalize(&root_owned) {
            Ok(p) => p,
            Err(_) => return HashMap::new(),
        };
        let mut resolved = HashMap::with_capacity(existing_cas.len());
        for (hash, (stored_path, local_size)) in existing_cas {
            let remote_size = hash_sizes.get(&hash).copied().unwrap_or(0);
            // Prefer the locally verified CAS size when present so remote DTOs with
            // missing/zero or stale size never demote an already-downloaded attachment.
            let expected_size = if local_size > 0 {
                local_size
            } else {
                remote_size
            };
            let existing = file_manager::resolve_existing_attachment_path_with_canonical_root(
                &root_owned,
                &canonical_root,
                &hash,
                &stored_path,
                expected_size,
            )
            .ok()
            .flatten();
            let (status, src) = match existing {
                Some(path) => ("ready", format!("file://{}", path.to_string_lossy())),
                None => ("desktop_only", String::new()),
            };
            resolved.insert(
                hash,
                ResolvedCasAttachment {
                    status,
                    src,
                    internal_path: stored_path,
                },
            );
        }
        resolved
    })
    .await
    .map_err(|e| format!("解析本地附件 CAS 状态失败: {e}"))
}

#[derive(Debug, Clone)]
struct ExistingMsgRow {
    content: String,
    content_hash: String,
    updated_at: i64,
    finish_reason: Option<String>,
    remote_ordinal: Option<i64>,
    deleted_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachmentTuple {
    order: i32,
    hash: String,
    display_name: String,
    src: String,
    status: String,
    hidden_in_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveRefTuple {
    order: i32,
    display_name: String,
    source_path: String,
    live_source: String,
    hidden_in_context: bool,
}

pub(crate) fn normalized_message_hash(msg: &HubMessageDto) -> String {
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

/// Core batched message upsert implementing the full §4.3 cache invalidation matrix.
/// Shared by `apply_topic_messages_page` and `bulk.rs`.
pub(crate) async fn upsert_hub_messages_in_tx<M: std::borrow::Borrow<HubMessageDto>>(
    tx: &mut SqliteConnection,
    key: &TopicKey,
    messages: &[M],
    cas_map: &HashMap<String, ResolvedCasAttachment>,
) -> Result<usize, String> {
    if messages.is_empty() {
        return Ok(0);
    }
    if has_pending_topic_destructive_outbox(tx, key).await? {
        return Ok(0);
    }
    let pending_msg_ids = pending_outbox_message_ids(tx, key).await?;

    // 1. Pre-fetch active_generations for this topic.
    let active_gens: HashSet<String> = sqlx::query_scalar(
        "SELECT msg_id FROM active_generations
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();

    // 2. Pre-fetch existing message rows, and ONLY query child tables when existing rows exist.
    let mut existing_msgs: HashMap<String, ExistingMsgRow> = HashMap::new();
    let mut existing_atts: HashMap<String, Vec<AttachmentTuple>> = HashMap::new();
    let mut existing_refs: HashMap<String, Vec<LiveRefTuple>> = HashMap::new();

    let msg_ids: Vec<&str> = messages.iter().map(|m| m.borrow().id.as_str()).collect();
    for chunk in msg_ids.chunks(400) {
        let mut q = QueryBuilder::<Sqlite>::new(
            "SELECT msg_id, content, content_hash, updated_at, finish_reason, remote_ordinal, deleted_at
             FROM messages WHERE owner_type = ",
        );
        q.push_bind(&key.owner_type)
            .push(" AND owner_id = ")
            .push_bind(&key.owner_id)
            .push(" AND topic_id = ")
            .push_bind(&key.topic_id)
            .push(" AND msg_id IN (");
        let mut sep = q.separated(",");
        for id in chunk {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let rows = q
            .build()
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        for row in rows {
            let id: String = row.try_get("msg_id").map_err(|e| e.to_string())?;
            existing_msgs.insert(
                id,
                ExistingMsgRow {
                    content: row.try_get("content").map_err(|e| e.to_string())?,
                    content_hash: row.try_get("content_hash").map_err(|e| e.to_string())?,
                    updated_at: row.try_get("updated_at").map_err(|e| e.to_string())?,
                    finish_reason: row.try_get("finish_reason").map_err(|e| e.to_string())?,
                    remote_ordinal: row.try_get("remote_ordinal").map_err(|e| e.to_string())?,
                    deleted_at: row.try_get("deleted_at").map_err(|e| e.to_string())?,
                },
            );
        }
    }

    if !existing_msgs.is_empty() {
        let existing_ids: Vec<&str> = existing_msgs.keys().map(String::as_str).collect();
        for chunk in existing_ids.chunks(400) {
            let mut aq = QueryBuilder::<Sqlite>::new(
                "SELECT msg_id, attachment_order, hash, display_name, COALESCE(src, '') AS src,
                        COALESCE(status, '') AS status, hidden_in_context
                 FROM message_attachments WHERE owner_type = ",
            );
            aq.push_bind(&key.owner_type)
                .push(" AND owner_id = ")
                .push_bind(&key.owner_id)
                .push(" AND topic_id = ")
                .push_bind(&key.topic_id)
                .push(" AND msg_id IN (");
            let mut asep = aq.separated(",");
            for id in chunk {
                asep.push_bind(*id);
            }
            asep.push_unseparated(") ORDER BY msg_id, attachment_order ASC");
            let arows = aq
                .build()
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            for row in arows {
                let id: String = row.try_get("msg_id").map_err(|e| e.to_string())?;
                existing_atts.entry(id).or_default().push(AttachmentTuple {
                    order: row.try_get("attachment_order").map_err(|e| e.to_string())?,
                    hash: row.try_get("hash").map_err(|e| e.to_string())?,
                    display_name: row.try_get("display_name").map_err(|e| e.to_string())?,
                    src: row.try_get("src").map_err(|e| e.to_string())?,
                    status: row.try_get("status").map_err(|e| e.to_string())?,
                    hidden_in_context: row.try_get::<i64, _>("hidden_in_context").map_err(|e| e.to_string())? != 0,
                });
            }

            let mut rq = QueryBuilder::<Sqlite>::new(
                "SELECT msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
                 FROM message_live_references WHERE owner_type = ",
            );
            rq.push_bind(&key.owner_type)
                .push(" AND owner_id = ")
                .push_bind(&key.owner_id)
                .push(" AND topic_id = ")
                .push_bind(&key.topic_id)
                .push(" AND msg_id IN (");
            let mut rsep = rq.separated(",");
            for id in chunk {
                rsep.push_bind(*id);
            }
            rsep.push_unseparated(") ORDER BY msg_id, ref_order ASC");
            let rrows = rq
                .build()
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            for row in rrows {
                let id: String = row.try_get("msg_id").map_err(|e| e.to_string())?;
                existing_refs.entry(id).or_default().push(LiveRefTuple {
                    order: row.try_get("ref_order").map_err(|e| e.to_string())?,
                    display_name: row.try_get("display_name").map_err(|e| e.to_string())?,
                    source_path: row.try_get("source_path").map_err(|e| e.to_string())?,
                    live_source: row.try_get("live_source").map_err(|e| e.to_string())?,
                    hidden_in_context: row.try_get::<i64, _>("hidden_in_context").map_err(|e| e.to_string())? != 0,
                });
            }
        }
    }

    let now = now_millis();
    let is_group = key.owner_type == "group";
    let group_id_val: Option<&str> = if is_group {
        Some(key.owner_id.as_str())
    } else {
        None
    };

    let mut written = 0usize;
    for msg_item in messages {
        let msg = msg_item.borrow();
        if msg.id.is_empty()
            || msg.remote_ordinal < 0
            || active_gens.contains(&msg.id)
            || pending_msg_ids.contains(&msg.id)
        {
            continue;
        }
        let content_hash = normalized_message_hash(msg);
        let existing = existing_msgs.get(&msg.id);
        let is_new = existing.is_none();
        let was_deleted = existing.is_some_and(|e| e.deleted_at.is_some());
        let content_changed = existing.map_or(true, |e| e.content != msg.content || was_deleted);
        let hash_changed =
            existing.map_or(true, |e| e.content_hash != content_hash || was_deleted);

        // Build desired attachment tuples (unconditionally compared, never short-circuited by content_hash).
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

        let desired_att_tuples: Vec<AttachmentTuple> = valid_atts
            .iter()
            .enumerate()
            .map(|(idx, (att, hash, status, src, _))| AttachmentTuple {
                order: idx as i32,
                hash: hash.clone(),
                display_name: att.name.clone(),
                src: (*src).to_string(),
                status: (*status).to_string(),
                hidden_in_context: att.hidden_in_context,
            })
            .collect();
        let prev_att_tuples = existing_atts
            .get(&msg.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let attachments_changed = desired_att_tuples != prev_att_tuples;

        let desired_ref_tuples: Vec<LiveRefTuple> = msg
            .live_references
            .iter()
            .enumerate()
            .map(|(idx, lr): (usize, &HubLiveReferenceDto)| LiveRefTuple {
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
        let prev_ref_tuples = existing_refs
            .get(&msg.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let live_refs_changed = desired_ref_tuples != prev_ref_tuples;

        let ordinal_or_finish_changed = existing.is_some_and(|e| {
            e.remote_ordinal != Some(msg.remote_ordinal) || e.finish_reason != msg.finish_reason
        });

        // Monotonically bump messages.updated_at on hash change OR metadata-only
        // (hiddenInContext / attachment display_name / liveReferences) change so
        // chat_window / Vue re-emits the row while preserving warm render_cache!
        let effective_updated_at = match existing {
            None => msg.updated_at.max(msg.timestamp),
            Some(prev) if hash_changed || attachments_changed || live_refs_changed => {
                now.max(prev.updated_at.saturating_add(1)).max(msg.updated_at)
            }
            Some(prev) => prev.updated_at.max(msg.updated_at),
        };

        let speaker_agent_id = if is_group {
            msg.speaker_agent_id.as_deref()
        } else {
            None
        };

        let mut msg_rowid: Option<i64> = None;
        if is_new
            || content_changed
            || hash_changed
            || attachments_changed
            || live_refs_changed
            || ordinal_or_finish_changed
        {
            // ON CONFLICT DO UPDATE (never INSERT OR REPLACE) preserves render_cache & FK children!
            let rowid: i64 = sqlx::query_scalar(
                "INSERT INTO messages (
                    owner_type, owner_id, topic_id, msg_id, role, name, agent_id, content,
                    timestamp, is_group_message, group_id, finish_reason, content_hash,
                    created_at, updated_at, deleted_at, sync_origin, remote_ordinal
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, 'hub', ?)
                 ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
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
                 RETURNING rowid",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .bind(&msg.id)
            .bind(&msg.role)
            .bind(&msg.name)
            .bind(speaker_agent_id)
            .bind(&msg.content)
            .bind(msg.timestamp)
            .bind(if is_group { 1_i32 } else { 0_i32 })
            .bind(group_id_val)
            .bind(&msg.finish_reason)
            .bind(&content_hash)
            .bind(msg.timestamp)
            .bind(effective_updated_at)
            .bind(msg.remote_ordinal)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| format!("写入 Hub 消息({}) 失败: {e}", msg.id))?;
            msg_rowid = Some(rowid);
            written += 1;
        }

        // Cache invalidation: delete render_cache ONLY when existing message's content or
        // render content_hash actually changed. Keep render_cache warm on metadata-only edits!
        if !is_new && (content_changed || hash_changed) {
            sqlx::query(
                "DELETE FROM render_cache
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .bind(&msg.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }

        // FTS: update ONLY on new row or content text change, anchored on `rowid = messages.rowid`.
        if is_new || content_changed {
            let rowid = match msg_rowid {
                Some(id) => id,
                None => sqlx::query_scalar::<_, i64>(
                    "SELECT rowid FROM messages
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .bind(&msg.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| e.to_string())?,
            };
            if !is_new {
                sqlx::query("DELETE FROM messages_fts WHERE rowid = ?")
                    .bind(rowid)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
            }

            sqlx::query(
                "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(rowid)
            .bind(&msg.id)
            .bind(&key.topic_id)
            .bind(&msg.content)
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }

        // Attachments: unconditionally diffed & updated (preserves CAS internal_path/thumbnail/extracted_text/image_frames/extraction_version).
        if is_new || attachments_changed {
            if !valid_atts.is_empty() {
                for (idx, (att, hash, status, src, internal_path)) in valid_atts.iter().enumerate() {
                    let att_created = att.created_at.unwrap_or(msg.timestamp);
                    let size_i64 = i64::try_from(att.size).unwrap_or(i64::MAX);
                    sqlx::query(
                        "INSERT INTO attachments (
                            hash, mime_type, size, internal_path, created_at, updated_at
                         ) VALUES (?, ?, ?, ?, ?, ?)
                         ON CONFLICT(hash) DO UPDATE SET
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
                            updated_at = MAX(attachments.updated_at, excluded.updated_at)",
                    )
                    .bind(hash)
                    .bind(&att.mime_type)
                    .bind(size_i64)
                    .bind(*internal_path)
                    .bind(att_created)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("写入附件索引({}) 失败: {e}", hash))?;

                    sqlx::query(
                        "INSERT INTO message_attachments (
                            owner_type, owner_id, topic_id, msg_id, hash, attachment_order,
                            display_name, src, status, created_at, hidden_in_context
                         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                         ON CONFLICT(owner_type, owner_id, topic_id, msg_id, attachment_order)
                         DO UPDATE SET
                            hash = excluded.hash,
                            display_name = excluded.display_name,
                            src = excluded.src,
                            status = excluded.status,
                            created_at = excluded.created_at,
                            hidden_in_context = excluded.hidden_in_context",
                    )
                    .bind(&key.owner_type)
                    .bind(&key.owner_id)
                    .bind(&key.topic_id)
                    .bind(&msg.id)
                    .bind(hash)
                    .bind(idx as i32)
                    .bind(&att.name)
                    .bind(*src)
                    .bind(*status)
                    .bind(att_created)
                    .bind(if att.hidden_in_context { 1_i64 } else { 0_i64 })
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("写入消息附件关联({}) 失败: {e}", msg.id))?;
                }
            }

            if !is_new && prev_att_tuples.len() > valid_atts.len() {
                sqlx::query(
                    "DELETE FROM message_attachments
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                       AND attachment_order >= ?",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .bind(&msg.id)
                .bind(valid_atts.len() as i32)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }

        // Live references (Q4-B): unconditionally diffed & updated into message_live_references.
        if is_new || live_refs_changed {
            if !desired_ref_tuples.is_empty() {
                for lr in &desired_ref_tuples {
                    sqlx::query(
                        "INSERT INTO message_live_references (
                            owner_type, owner_id, topic_id, msg_id, ref_order,
                            display_name, source_path, live_source, hidden_in_context
                         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                         ON CONFLICT(owner_type, owner_id, topic_id, msg_id, ref_order)
                         DO UPDATE SET
                            display_name = excluded.display_name,
                            source_path = excluded.source_path,
                            live_source = excluded.live_source,
                            hidden_in_context = excluded.hidden_in_context",
                    )
                    .bind(&key.owner_type)
                    .bind(&key.owner_id)
                    .bind(&key.topic_id)
                    .bind(&msg.id)
                    .bind(lr.order)
                    .bind(&lr.display_name)
                    .bind(&lr.source_path)
                    .bind(&lr.live_source)
                    .bind(if lr.hidden_in_context { 1_i64 } else { 0_i64 })
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("写入实时引用({}) 失败: {e}", msg.id))?;
                }
            }

            if !is_new && prev_ref_tuples.len() > desired_ref_tuples.len() {
                sqlx::query(
                    "DELETE FROM message_live_references
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                       AND ref_order >= ?",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .bind(&msg.id)
                .bind(desired_ref_tuples.len() as i32)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            }
        }
    }

    Ok(written)
}

/// Prune local Hub-bound archived topics (`is_archived = 1 AND remote_msg_count IS NOT NULL`)
/// for `(owner_type, owner_id)` that are absent from Desktop's complete archived catalog
/// (MOB-G3). Topics with pending outbox mutations or unsynced local messages stay protected.
pub(crate) async fn prune_stale_local_archived_topics(
    db: &DbState,
    owner_type: &str,
    owner_id: &str,
    remote_archived_ids: &HashSet<String>,
) -> Result<HashSet<String>, String> {
    let mut tx = db.write_transaction("hub.apply.prune_archived").await?;
    let local_archived_ids: Vec<String> = sqlx::query_scalar(
        "SELECT topic_id FROM topics
         WHERE owner_type = ? AND owner_id = ?
           AND deleted_at IS NULL AND is_archived = 1 AND remote_msg_count IS NOT NULL",
    )
    .bind(owner_type)
    .bind(owner_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let now = now_millis();
    let mut pruned = HashSet::new();
    for topic_id in local_archived_ids {
        if remote_archived_ids.contains(&topic_id) {
            continue;
        }
        let key = TopicKey::new(owner_type, owner_id, &topic_id);
        if has_pending_topic_meta_outbox(&mut tx, &key).await? {
            continue;
        }
        if matches!(
            remove_or_unbind_topic(&mut tx, &key, now).await?,
            TopicRemovalResult::SoftDeleted
        ) {
            pruned.insert(topic_id);
        }
    }
    tx.commit().await?;
    Ok(pruned)
}

/// Apply one `/hub/topics/:ownerType/:ownerId/:topicId/messages` response with full
/// range guards, `historyRevision` / `historyResetSeq` checks, destructive-outbox epoch
/// check, and cache invalidation.
pub async fn apply_topic_messages_page(
    db: &DbState,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    mode: HubPageApplyMode,
    response: &HubTopicMessagesResponse,
    expected_destructive_epoch: Option<u64>,
) -> Result<PageApplyOutcome, String> {
    // Resolve CAS paths BEFORE entering SQLite write transaction.
    let cas_map = resolve_cas_attachments_for_batch(&db.pool, attachments_root, &response.messages)
        .await?;

    let mut tx = db.write_transaction("hub.apply").await?;

    // MOB-G4: reject stale pre-delete responses if a destructive Outbox op was enqueued
    // or completed while the HTTP fetch was in flight.
    if let Some(expected) = expected_destructive_epoch {
        if current_destructive_outbox_epoch() != expected {
            tx.commit().await?;
            return Ok(PageApplyOutcome::StaleOutboxEpoch);
        }
    }

    let topic_row = sqlx::query(
        "SELECT remote_revision, loaded_ranges_json, last_synced_seq, remote_change_seq
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let Some(topic_row) = topic_row else {
        tx.commit().await?;
        return Err(format!("话题 {} 不存在或已删除", key.topic_id));
    };

    let local_revision: Option<String> = topic_row
        .try_get("remote_revision")
        .map_err(|e| e.to_string())?;
    let local_ranges_json: String = topic_row
        .try_get("loaded_ranges_json")
        .map_err(|e| e.to_string())?;
    let local_synced_seq: i64 = topic_row
        .try_get("last_synced_seq")
        .map_err(|e| e.to_string())?;
    let local_ranges = parse_loaded_ranges(&local_ranges_json);

    // 0. Destructive Outbox shield: never advance watermarks or ranges while a local
    // truncate/delete/branch is still pending (prevents losing remote deltas in that seq window).
    if has_pending_topic_destructive_outbox(&mut tx, key).await? {
        tx.commit().await?;
        return Ok(PageApplyOutcome::Applied {
            written_messages: 0,
            deleted_messages: 0,
            loaded_ranges: local_ranges,
            last_synced_seq: local_synced_seq,
        });
    }

    // 0b. Monotonic freshness guard: reject strictly stale in-flight responses (older
    // history_reset_seq or older topic_seq under the same revision) so pre-delete HTTP
    // responses can never trigger backwards resets or resurrect deleted rows.
    let forward_rev_reset =
        is_forward_revision_reset(local_revision.as_deref(), &response.history_revision);
    let stale_rev = is_stale_revision(local_revision.as_deref(), &response.history_revision);
    let stale_seq = !forward_rev_reset
        && !response.history_reset
        && local_synced_seq > 0
        && response.topic_seq > 0
        && response.topic_seq < local_synced_seq;
    if stale_rev || stale_seq {
        tx.commit().await?;
        return Ok(PageApplyOutcome::Applied {
            written_messages: 0,
            deleted_messages: 0,
            loaded_ranges: local_ranges,
            last_synced_seq: local_synced_seq,
        });
    }

    // 1. Check historyReset / historyResetSeq / historyRevision guard before writing.
    let unanchored_reset = local_revision
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
        && !local_ranges.is_empty()
        && response.history_reset_seq > 0;
    let revision_mismatch = (!local_ranges.is_empty() && forward_rev_reset) || unanchored_reset;
    let reset_seq_advanced =
        local_synced_seq > 0 && response.history_reset_seq > local_synced_seq;

    if response.history_reset || revision_mismatch || reset_seq_advanced {
        purge_remote_messages_in_topic(&mut tx, key, false).await?;
        sqlx::query(
            "UPDATE topics
             SET loaded_ranges_json = '[]',
                 last_synced_seq = 0,
                 remote_msg_count = ?,
                 remote_revision = ?,
                 remote_change_seq = MAX(remote_change_seq, ?)
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(response.remote_msg_count.max(0))
        .bind(&response.history_revision)
        .bind(response.topic_seq.max(0))
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        recompute_topic_activity(&mut tx, key).await?;
        tx.commit().await?;
        return Ok(PageApplyOutcome::HistoryResetNeeded {
            history_revision: response.history_revision.clone(),
            history_reset_seq: response.history_reset_seq,
        });
    }

    // 2. Check SinceSeq fallback triggers (tooManyChanges or tailContiguous == false).
    if let HubPageApplyMode::SinceSeq { .. } = mode {
        if response.too_many_changes || response.tail_contiguous == Some(false) {
            purge_remote_messages_in_topic(&mut tx, key, false).await?;
            sqlx::query(
                "UPDATE topics
                 SET loaded_ranges_json = '[]',
                     last_synced_seq = 0,
                     remote_msg_count = ?,
                     remote_revision = ?,
                     remote_change_seq = MAX(remote_change_seq, ?)
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
            )
            .bind(response.remote_msg_count.max(0))
            .bind(&response.history_revision)
            .bind(response.topic_seq.max(0))
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            recompute_topic_activity(&mut tx, key).await?;
            tx.commit().await?;
            return Ok(PageApplyOutcome::FallbackToLatestNeeded);
        }
    }

    // 3. Filter incoming messages for SinceSeq (borrowing without cloning HubMessageDto).
    let written_messages = match mode {
        HubPageApplyMode::SinceSeq { cur_tail_hi } => {
            let allow_tail_extension = response.tail_contiguous == Some(true);
            let filtered: Vec<&HubMessageDto> = response
                .messages
                .iter()
                .filter(|m| {
                    if ranges_contain(&local_ranges, m.remote_ordinal) {
                        return true;
                    }
                    if allow_tail_extension {
                        if let Some(hi) = cur_tail_hi {
                            if m.remote_ordinal > hi {
                                return true;
                            }
                        }
                    }
                    false
                })
                .collect();
            upsert_hub_messages_in_tx(&mut tx, key, &filtered, &cas_map).await?
        }
        _ => upsert_hub_messages_in_tx(&mut tx, key, &response.messages, &cas_map).await?,
    };

    // 6. Apply explicit deletedIds (strictly keeping 'local' unsynced, active_generations &
    // non-delete pending outbox; intentionally allows remote deletion confirmation to purge
    // locally soft-deleted `message.delete` tombstones).
    let mut deleted_messages = 0usize;
    if !response.deleted_ids.is_empty() {
        let non_delete_shield = pending_outbox_non_delete_message_ids(&mut tx, key).await?;
        let filtered_deleted_ids: Vec<&String> = response
            .deleted_ids
            .iter()
            .filter(|id| !non_delete_shield.contains(id.as_str()))
            .collect();
        for chunk in filtered_deleted_ids.chunks(400) {
            for table in ["render_cache", "message_attachments", "message_live_references"] {
                let mut q = QueryBuilder::<Sqlite>::new(format!("DELETE FROM {table} WHERE owner_type = "));
                q.push_bind(&key.owner_type)
                    .push(" AND owner_id = ")
                    .push_bind(&key.owner_id)
                    .push(" AND topic_id = ")
                    .push_bind(&key.topic_id)
                    .push(" AND msg_id IN (SELECT msg_id FROM messages WHERE owner_type = ")
                    .push_bind(&key.owner_type)
                    .push(" AND owner_id = ")
                    .push_bind(&key.owner_id)
                    .push(" AND topic_id = ")
                    .push_bind(&key.topic_id)
                    .push(" AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)")
                    .push(" AND NOT EXISTS (SELECT 1 FROM active_generations ag WHERE ag.owner_type = messages.owner_type AND ag.owner_id = messages.owner_id AND ag.topic_id = messages.topic_id AND ag.msg_id = messages.msg_id)")
                    .push(" AND msg_id IN (");
                let mut sep = q.separated(",");
                for id in chunk {
                    sep.push_bind(id);
                }
                sep.push_unseparated("))");
                q.build()
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
            }

            let mut dq = QueryBuilder::<Sqlite>::new("DELETE FROM messages WHERE owner_type = ");
            dq.push_bind(&key.owner_type)
                .push(" AND owner_id = ")
                .push_bind(&key.owner_id)
                .push(" AND topic_id = ")
                .push_bind(&key.topic_id)
                .push(" AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)")
                .push(" AND NOT EXISTS (SELECT 1 FROM active_generations ag WHERE ag.owner_type = messages.owner_type AND ag.owner_id = messages.owner_id AND ag.topic_id = messages.topic_id AND ag.msg_id = messages.msg_id)")
                .push(" AND msg_id IN (");
            let mut dsep = dq.separated(",");
            for id in chunk {
                dsep.push_bind(id);
            }
            dsep.push_unseparated(")");
            let res = dq
                .build()
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            deleted_messages += res.rows_affected() as usize;
        }
    }

    // 6b. Hard invariant: physically prune any remote row with `remote_ordinal >= remote_count`,
    // and for authoritative range modes (`Latest` / `Older` / `Newer` / `Around`), prune any stale
    // remote row within the authoritative range absent from `response.messages`.
    let remote_count = response.remote_msg_count.max(0);
    if remote_count > 0 {
        let auth_range = match mode {
            HubPageApplyMode::Latest => response.range_start.map(|lo| (lo, None)),
            HubPageApplyMode::Older | HubPageApplyMode::Newer | HubPageApplyMode::Around => {
                match (response.range_start, response.range_end) {
                    (Some(lo), Some(hi)) => Some((lo, Some(hi))),
                    _ => None,
                }
            }
            HubPageApplyMode::SinceSeq { .. } => None,
        };
        let keep_ids: HashSet<&str> = response
            .messages
            .iter()
            .filter(|m| !m.id.is_empty())
            .map(|m| m.id.as_str())
            .collect();
        deleted_messages += prune_stale_hub_messages_in_range_in_tx(
            &mut tx,
            key,
            remote_count,
            auth_range,
            &keep_ids,
        )
        .await?;
    }

    // 7. Compute next loaded_ranges & last_synced_seq.
    let next_ranges = if remote_count == 0 {
        // Guard against 0 - 1 underflow; purge any stale remote cache rows.
        purge_remote_messages_in_topic(&mut tx, key, false).await?;
        Vec::new()
    } else {
        let mut updated = local_ranges;
        match mode {
            HubPageApplyMode::SinceSeq { cur_tail_hi } => {
                if response.tail_contiguous == Some(true) {
                    if let (Some(hi), Some(end_ord)) = (cur_tail_hi, response.tail_end_ordinal) {
                        if end_ord > hi {
                            updated = merge_loaded_ranges(
                                updated,
                                Some(LoadedRange(hi.saturating_add(1), end_ord)),
                            );
                        }
                    }
                }
            }
            _ => {
                if let (Some(lo), Some(hi)) = (response.range_start, response.range_end) {
                    updated = merge_loaded_ranges(updated, Some(LoadedRange(lo, hi)));
                }
            }
        }
        clamp_loaded_ranges(updated, remote_count)
    };

    // Pure watermark invariant: `last_synced_seq > 0` iff Mobile holds the COMPLETE
    // contiguous topic `[0..remote_count - 1]` (or `remote_count == 0`). Partial hot-path
    // slices (`Latest` / `Around` / `Older` with `lo > 0`) MUST keep `last_synced_seq`
    // unchanged (0 until hydrated) so unified watermark sync (`last_synced_seq < remote_change_seq`)
    // seamlessly streams the exact delta from 0 or S without any redundant full-vs-partial branch.
    let full_coverage = is_fully_loaded(&next_ranges, remote_count);
    let next_synced_seq = match mode {
        HubPageApplyMode::Latest | HubPageApplyMode::SinceSeq { .. } if full_coverage => {
            local_synced_seq.max(response.topic_seq.max(0))
        }
        _ => local_synced_seq,
    };

    let next_ranges_json = serialize_loaded_ranges(&next_ranges);
    sqlx::query(
        "UPDATE topics
         SET loaded_ranges_json = ?,
             remote_msg_count = ?,
             remote_revision = CASE WHEN ? <> '' THEN ? ELSE remote_revision END,
             remote_change_seq = MAX(remote_change_seq, ?),
             last_synced_seq = ?
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&next_ranges_json)
    .bind(remote_count)
    .bind(&response.history_revision)
    .bind(&response.history_revision)
    .bind(response.topic_seq.max(0))
    .bind(next_synced_seq)
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    recompute_topic_activity(&mut tx, key).await?;
    tx.commit().await?;

    Ok(PageApplyOutcome::Applied {
        written_messages,
        deleted_messages,
        loaded_ranges: next_ranges,
        last_synced_seq: next_synced_seq,
    })
}

/// Outcome of persisting a terminal `HubMessageDto` from `/hub/live/stream` `turn_end`.
pub(crate) struct TurnEndPersistResult {
    pub blocks: Vec<ContentBlock>,
    pub timestamp: u64,
    pub topic_updated_at: i64,
    /// `true` when `msg.remote_ordinal` was not contiguous with `loaded_ranges_json`
    /// (e.g. fast HTTP 400 arrived before the preceding user message received its ordinal),
    /// signalling caller to trigger an on-demand topic refresh to close the gap cleanly.
    pub needs_refresh: bool,
}

/// Atomically persist the terminal `HubMessageDto` attached to a `/hub/live/stream` `turn_end` frame,
/// pre-compiling its `render_cache` blocks outside SQLite so the UI settles with zero extra fetch.
/// Plan B (`GW-G4`): strictly enforces `msg.remote_ordinal >= 0` so negative ordinals can never
/// poison `messages.remote_ordinal`. Returns `Ok(None)` when skipped by a destructive Outbox epoch
/// change or active shield (preventing stale turn_end resurrection).
pub(crate) async fn apply_single_hub_message_from_turn_end(
    db: &DbState,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    msg: &HubMessageDto,
    expected_destructive_epoch: Option<u64>,
) -> Result<Option<TurnEndPersistResult>, String> {
    if msg.remote_ordinal < 0 {
        return Err(format!(
            "turn_end 消息 {} 缺少有效远端序号 ({})",
            msg.id, msg.remote_ordinal
        ));
    }
    let (blocks, render_bytes) = compile_and_serialize_render_async(msg.content.clone()).await?;
    let cas_map =
        resolve_cas_attachments_for_batch(&db.pool, attachments_root, std::slice::from_ref(msg))
            .await?;

    let mut tx = db.write_transaction("hub.apply.turn_end").await?;
    if let Some(expected) = expected_destructive_epoch {
        if current_destructive_outbox_epoch() != expected {
            tx.commit().await?;
            return Ok(None);
        }
    }
    if has_pending_topic_destructive_outbox(&mut tx, key).await? {
        tx.commit().await?;
        return Ok(None);
    }

    upsert_hub_messages_in_tx(&mut tx, key, std::slice::from_ref(msg), &cas_map).await?;

    // Guard: if the message was shielded (e.g. pending local delete/patch or active_generation),
    // verify the row is actually live before writing render_cache or advancing topic ranges.
    let is_live: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
               AND deleted_at IS NULL
         )",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(&msg.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if !is_live {
        tx.commit().await?;
        return Ok(None);
    }

    let content_hash = normalized_message_hash(msg);
    let now = now_millis();
    sqlx::query(
        "INSERT INTO render_cache (
            owner_type, owner_id, topic_id, msg_id, render_content, content_hash,
            renderer_schema_version, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
            render_content = excluded.render_content,
            content_hash = excluded.content_hash,
            renderer_schema_version = excluded.renderer_schema_version,
            updated_at = excluded.updated_at",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(&msg.id)
    .bind(render_bytes)
    .bind(&content_hash)
    .bind(RENDERER_SCHEMA_VERSION)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("写入 turn_end render_cache 失败: {e}"))?;

    // Only extend loaded_ranges_json when `remote_ordinal` is contiguous with existing ranges
    // (prevents creating a disjoint `[ord, ord]` hole when fast HTTP 400 arrives before the
    // preceding user turn receives its remote ordinal).
    let mut needs_refresh = false;
    if let Some((ranges_json, cur_remote_count)) = sqlx::query_as::<_, (String, Option<i64>)>(
        "SELECT loaded_ranges_json, remote_msg_count FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    {
        let prev_ranges = parse_loaded_ranges(&ranges_json);
        let is_contiguous = msg.remote_ordinal == 0
            || ranges_contain(&prev_ranges, msg.remote_ordinal)
            || ranges_contain(&prev_ranges, msg.remote_ordinal.saturating_sub(1));
        if is_contiguous {
            let next_count = cur_remote_count
                .unwrap_or(0)
                .max(msg.remote_ordinal.saturating_add(1));
            let merged = merge_loaded_ranges(
                prev_ranges,
                Some(LoadedRange(msg.remote_ordinal, msg.remote_ordinal)),
            );
            let clamped = clamp_loaded_ranges(merged, next_count);
            let next_ranges_json = serialize_loaded_ranges(&clamped);
            sqlx::query(
                "UPDATE topics
                 SET remote_msg_count = ?,
                     remote_last_message_at = MAX(remote_last_message_at, ?),
                     loaded_ranges_json = ?
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
            )
            .bind(next_count)
            .bind(msg.updated_at.max(msg.timestamp))
            .bind(&next_ranges_json)
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        } else {
            needs_refresh = true;
            sqlx::query(
                "UPDATE topics
                 SET remote_last_message_at = MAX(remote_last_message_at, ?)
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
            )
            .bind(msg.updated_at.max(msg.timestamp))
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
    }

    recompute_topic_activity(&mut tx, key).await?;
    let topic_updated_at: i64 = sqlx::query_scalar(
        "SELECT MAX(updated_at, last_message_updated_at) FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .unwrap_or(now);

    tx.commit().await?;
    Ok(Some(TurnEndPersistResult {
        blocks,
        timestamp: msg.timestamp.max(0) as u64,
        topic_updated_at,
        needs_refresh,
    }))
}

/// Persist a batch of freshly downloaded avatar images in a single SQLite write transaction
/// (`dominant_color = NULL`, `deleted_at = NULL`).
pub async fn apply_avatar_downloads_batch(
    db: &DbState,
    batch: &[(String, String, String, Vec<u8>)],
) -> Result<usize, String> {
    if batch.is_empty() {
        return Ok(0);
    }
    let prepared: Vec<(&str, &str, &str, &[u8], String)> = batch
        .iter()
        .filter(|(owner_type, owner_id, _, _)| is_valid_avatar_owner(owner_type, owner_id))
        .map(|(owner_type, owner_id, mime_type, bytes)| {
            let hash = calculate_sha256(bytes);
            (
                owner_type.as_str(),
                owner_id.as_str(),
                mime_type.as_str(),
                bytes.as_slice(),
                hash,
            )
        })
        .collect();
    if prepared.is_empty() {
        return Ok(0);
    }
    let now = now_millis();

    let mut tx = db.write_transaction("hub.apply").await?;
    let mut written = 0usize;
    for (owner_type, owner_id, mime_type, bytes, hash) in prepared {
        let parent_is_live = match owner_type {
            "user" => true,
            "agent" => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL)",
            )
            .bind(owner_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?,
            "group" => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM groups WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL)",
            )
            .bind(owner_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?,
            _ => false,
        };
        if !parent_is_live {
            continue;
        }

        sqlx::query(
            "INSERT INTO avatars (
                owner_type, owner_id, avatar_hash, mime_type, image_data,
                dominant_color, updated_at, deleted_at
             ) VALUES (?, ?, ?, ?, ?, NULL, ?, NULL)
             ON CONFLICT(owner_type, owner_id) DO UPDATE SET
                avatar_hash = excluded.avatar_hash,
                mime_type = excluded.mime_type,
                image_data = excluded.image_data,
                dominant_color = NULL,
                updated_at = excluded.updated_at,
                deleted_at = NULL",
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(&hash)
        .bind(mime_type)
        .bind(bytes)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("保存 Hub 头像({owner_type}/{owner_id}) 失败: {e}"))?;
        written += 1;
    }
    tx.commit().await?;
    Ok(written)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::vcp_modules::hub::types::{HubAttachmentDto, HubLiveReferenceDto};
    use serde_json::json;
    use std::path::PathBuf;

    pub(crate) async fn create_hub_test_db() -> DbState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(":memory:")
                    .pragma("foreign_keys", "1"),
            )
            .await
            .expect("open memory sqlite");
        sqlx::raw_sql(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .execute(&pool)
            .await
            .expect("apply v2 initial schema");
        DbState::new(pool, PathBuf::new())
    }

    fn sample_agent(id: &str, name: &str) -> HubOwnerDto {
        HubOwnerDto {
            owner_type: "agent".into(),
            owner_id: id.into(),
            display_name: name.into(),
            owner_mode: String::new(),
            metadata: json!({
                "name": name,
                "systemPrompt": "desktop prompt",
                "model": "gpt-4o",
                "temperature": 0.7,
                "contextTokenLimit": 128000,
                "maxOutputTokens": 4096,
                "streamOutput": true
            }),
            updated_at: 1000,
            deleted_at: None,
            change_seq: 1,
        }
    }

    fn sample_group(id: &str, name: &str, members: &[&str]) -> HubOwnerDto {
        HubOwnerDto {
            owner_type: "group".into(),
            owner_id: id.into(),
            display_name: name.into(),
            owner_mode: "sequential".into(),
            metadata: json!({
                "name": name,
                "mode": "sequential",
                "members": members,
                "memberTags": {"a1": "top"},
                "modeSettings": {"naturerandom": {"tagMatchMode": "natural"}},
                "createdAt": 900
            }),
            updated_at: 1000,
            deleted_at: None,
            change_seq: 2,
        }
    }

    fn sample_topic(owner_type: &str, owner_id: &str, topic_id: &str, count: i64, seq: i64) -> HubTopicDto {
        HubTopicDto {
            owner_type: owner_type.into(),
            owner_id: owner_id.into(),
            topic_id: topic_id.into(),
            display_name: Some(format!("Title {topic_id}")),
            created_at: Some(1000),
            metadata: json!({}),
            unread: Some(false),
            msg_count: count,
            last_message_at: 5000,
            change_seq: seq,
            message_change_seq: seq,
            history_reset_seq: 0,
            history_revision: "ep1:0".into(),
            is_archived: false,
            updated_at: 2000,
            deleted_at: None,
        }
    }

    fn sample_msg(id: &str, ordinal: i64, content: &str, hash_char: char) -> HubMessageDto {
        HubMessageDto {
            id: id.into(),
            role: "assistant".into(),
            name: Some("Bot".into()),
            speaker_agent_id: None,
            is_group_message: false,
            group_id: None,
            content: content.into(),
            timestamp: 1000 + ordinal * 10,
            updated_at: 1000 + ordinal * 10,
            finish_reason: Some("stop".into()),
            remote_ordinal: ordinal,
            content_hash: std::iter::repeat_n(hash_char, 64).collect(),
            attachments: Vec::new(),
            live_references: Vec::new(),
        }
    }

    #[tokio::test]
    async fn on_conflict_preserves_agent_protected_cols_and_updates_unified_group() {
        let db = create_hub_test_db().await;
        // Pre-seed mobile-only columns on agent and unified group settings
        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, system_prompt, mobile_system_prompt, model, use_temperature, voice_config, updated_at)
             VALUES ('agent', 'a1', 'Old', 'old', 'MY MOBILE PROMPT', 'old-model', 1, '{\"enabled\":true}', 10)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO groups (owner_type, group_id, name, mode, enable_context_message_window, context_message_window_size, updated_at)
             VALUES ('group', 'g1', 'OldGroup', 'jev', 1, 55, 10);",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let bootstrap = HubBootstrapResponse {
            hub_epoch: "ep-1".into(),
            latest_seq: 10,
            owners: vec![sample_agent("a1", "NewName"), sample_group("g1", "NewGroup", &["a1"])],
            topics: vec![sample_topic("agent", "a1", "t1", 3, 10)],
            avatars: Vec::new(),
        };
        apply_bootstrap(&db, "fp-1", &bootstrap).await.unwrap();

        let (name, mobile_prompt, use_temp, voice_cfg): (String, String, i64, String) =
            sqlx::query_as(
                "SELECT name, mobile_system_prompt, use_temperature, voice_config
                 FROM agents WHERE agent_id = 'a1'",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(name, "NewName");
        assert_eq!(mobile_prompt, "MY MOBILE PROMPT");
        assert_eq!(use_temp, 1);
        assert_eq!(voice_cfg, r#"{"enabled":true}"#);

        // Unified group adopts desktop mode and preserves unspecified window columns
        let (group_mode, win_enabled, win_size): (String, i64, i64) = sqlx::query_as(
            "SELECT mode, enable_context_message_window, context_message_window_size FROM groups WHERE group_id = 'g1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(group_mode, "sequential");
        assert_eq!(win_enabled, 1);
        assert_eq!(win_size, 55);

        let state = read_hub_sync_state(&db.pool).await.unwrap();
        assert_eq!(state.hub_epoch.as_deref(), Some("ep-1"));
        assert_eq!(state.last_applied_seq, 10);
    }

    #[tokio::test]
    async fn cache_invalidation_matrix_keeps_render_cache_warm_on_hidden_and_live_refs() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        let bootstrap = HubBootstrapResponse {
            hub_epoch: "ep1".into(),
            latest_seq: 5,
            owners: vec![sample_agent("a1", "Bot")],
            topics: vec![sample_topic("agent", "a1", "t1", 1, 5)],
            avatars: Vec::new(),
        };
        apply_bootstrap(&db, "fp", &bootstrap).await.unwrap();

        let att_hash: String = std::iter::repeat_n('c', 64).collect();
        let mut msg = sample_msg("m1", 0, "hello world", 'a');
        msg.attachments.push(HubAttachmentDto {
            hash: att_hash.clone(),
            name: "doc.txt".into(),
            mime_type: "text/plain".into(),
            size: 10,
            created_at: Some(1000),
            hidden_in_context: false,
        });
        msg.live_references.push(HubLiveReferenceDto {
            name: "notes.md".into(),
            source_path: "ws:notes.md".into(),
            live_source: "workspace".into(),
            hidden_in_context: false,
        });

        let resp = HubTopicMessagesResponse {
            history_reset_seq: 0,
            history_revision: "ep1:0".into(),
            remote_msg_count: 1,
            topic_seq: 5,
            range_start: Some(0),
            range_end: Some(0),
            messages: vec![msg.clone()],
            deleted_ids: Vec::new(),
            history_reset: false,
            too_many_changes: false,
            tail_contiguous: None,
            tail_end_ordinal: None,
        };
        apply_topic_messages_page(&db, None, &key, HubPageApplyMode::Latest, &resp, None)
            .await
            .unwrap();

        // Seed warm render_cache for m1
        sqlx::query(
            "INSERT INTO render_cache (owner_type, owner_id, topic_id, msg_id, render_content, updated_at, content_hash, renderer_schema_version)
             VALUES ('agent', 'a1', 't1', 'm1', X'DEADBEEF', 1000, ?, 4)",
        )
        .bind(&msg.content_hash)
        .execute(&db.pool)
        .await
        .unwrap();

        let before_updated_at: i64 = sqlx::query_scalar(
            "SELECT updated_at FROM messages WHERE msg_id = 'm1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();

        // Now change ONLY hiddenInContext & liveReferences (same content & same content_hash!)
        let mut meta_edited = msg.clone();
        meta_edited.attachments[0].hidden_in_context = true;
        meta_edited.attachments[0].name = "renamed.txt".into();
        meta_edited.live_references[0].hidden_in_context = true;
        let resp2 = HubTopicMessagesResponse {
            topic_seq: 6,
            messages: vec![meta_edited],
            tail_contiguous: Some(true),
            tail_end_ordinal: Some(0),
            ..resp.clone()
        };
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::SinceSeq { cur_tail_hi: Some(0) },
            &resp2,
            None,
        )
        .await
        .unwrap();

        // 1) render_cache MUST remain intact!
        let cache_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM render_cache WHERE msg_id = 'm1')",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(cache_exists, "metadata-only edit must keep render_cache warm");

        // 2) messages.updated_at MUST monotonically increase!
        let after_updated_at: i64 = sqlx::query_scalar(
            "SELECT updated_at FROM messages WHERE msg_id = 'm1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(after_updated_at > before_updated_at);

        // 3) message_attachments & message_live_references MUST be updated!
        let (att_name, att_hidden): (String, i64) = sqlx::query_as(
            "SELECT display_name, hidden_in_context FROM message_attachments WHERE msg_id = 'm1' AND attachment_order = 0",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(att_name, "renamed.txt");
        assert_eq!(att_hidden, 1);

        let lr_hidden: i64 = sqlx::query_scalar(
            "SELECT hidden_in_context FROM message_live_references WHERE msg_id = 'm1' AND ref_order = 0",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(lr_hidden, 1);

        // 4) Now change content -> MUST delete render_cache AND update messages_fts!
        let mut content_edited = msg;
        content_edited.content = "brand new searchable text".into();
        content_edited.content_hash = std::iter::repeat_n('b', 64).collect();
        let resp3 = HubTopicMessagesResponse {
            topic_seq: 7,
            messages: vec![content_edited],
            tail_contiguous: Some(true),
            tail_end_ordinal: Some(0),
            ..resp
        };
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::SinceSeq { cur_tail_hi: Some(0) },
            &resp3,
            None,
        )
        .await
        .unwrap();

        let cache_after_content: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM render_cache WHERE msg_id = 'm1')",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(!cache_after_content, "content change must invalidate render_cache");

        let fts_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages_fts WHERE content MATCH '\"searchable\"'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(fts_hits, 1);
    }

    #[tokio::test]
    async fn history_reset_and_archive_unbind_preserve_unsynced_local_and_active_generations() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        let bootstrap = HubBootstrapResponse {
            hub_epoch: "ep1".into(),
            latest_seq: 10,
            owners: vec![sample_agent("a1", "Bot")],
            topics: vec![sample_topic("agent", "a1", "t1", 2, 10)],
            avatars: Vec::new(),
        };
        apply_bootstrap(&db, "fp", &bootstrap).await.unwrap();

        let resp = HubTopicMessagesResponse {
            history_reset_seq: 0,
            history_revision: "ep1:0".into(),
            remote_msg_count: 2,
            topic_seq: 10,
            range_start: Some(0),
            range_end: Some(1),
            messages: vec![sample_msg("h0", 0, "hub0", 'a'), sample_msg("h1", 1, "hub1", 'b')],
            deleted_ids: Vec::new(),
            history_reset: false,
            too_many_changes: false,
            tail_contiguous: None,
            tail_end_ordinal: None,
        };
        apply_topic_messages_page(&db, None, &key, HubPageApplyMode::Latest, &resp, None)
            .await
            .unwrap();

        // Add an unsynced local message AND mark h1 as active_generation
        sqlx::query(
            "INSERT INTO messages (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, sync_origin, remote_ordinal)
             VALUES ('agent', 'a1', 't1', 'local-1', 'user', 'my draft', 9999, 9999, 9999, 'local', NULL);
             INSERT INTO active_generations (owner_type, owner_id, topic_id, msg_id, created_at)
             VALUES ('agent', 'a1', 't1', 'h1', 9999);",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        // Trigger historyReset via since_seq
        let reset_resp = HubTopicMessagesResponse {
            history_reset_seq: 15,
            history_revision: "ep1:15".into(),
            remote_msg_count: 1,
            topic_seq: 15,
            range_start: None,
            range_end: None,
            messages: Vec::new(),
            deleted_ids: Vec::new(),
            history_reset: true,
            too_many_changes: false,
            tail_contiguous: None,
            tail_end_ordinal: None,
        };
        let outcome = apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::SinceSeq { cur_tail_hi: Some(1) },
            &reset_resp,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, PageApplyOutcome::HistoryResetNeeded { .. }));

        // h0 deleted; local-1 and active_generation h1 MUST survive!
        let surviving: Vec<String> = sqlx::query_scalar(
            "SELECT msg_id FROM messages WHERE topic_id = 't1' ORDER BY msg_id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(surviving, vec!["h1", "local-1"]);

        // Now archive topic via /hub/changes -> Step 4 marks is_archived = 1 & preserves local-1!
        let mut archived_topic = sample_topic("agent", "a1", "t1", 1, 20);
        archived_topic.is_archived = true;
        archived_topic.metadata = json!({ "archivedAt": 123456 });
        let changes = HubChangesResponse {
            hub_epoch: "ep1".into(),
            latest_seq: 20,
            truncated: false,
            owners: Vec::new(),
            topics: vec![archived_topic],
            avatars: Vec::new(),
        };
        let archive_outcome = apply_changes(&db, &changes).await.unwrap();
        assert_eq!(archive_outcome.archived_topics, vec![key.clone()]);
        assert!(archive_outcome.soft_deleted_topics.is_empty());

        let (deleted_at, is_archived, archived_at): (Option<i64>, i64, Option<i64>) =
            sqlx::query_as(
                "SELECT deleted_at, is_archived, archived_at FROM topics WHERE topic_id = 't1'",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(deleted_at.is_none());
        assert_eq!(is_archived, 1);
        assert_eq!(archived_at, Some(123456));

        // Now delete topic via /hub/changes -> because local-1 exists, topic is UNBOUND (not soft-deleted)!
        let mut deleted_topic = sample_topic("agent", "a1", "t1", 1, 21);
        deleted_topic.deleted_at = Some(21000);
        let del_changes = HubChangesResponse {
            hub_epoch: "ep1".into(),
            latest_seq: 21,
            truncated: false,
            owners: Vec::new(),
            topics: vec![deleted_topic],
            avatars: Vec::new(),
        };
        let del_outcome = apply_changes(&db, &del_changes).await.unwrap();
        assert_eq!(del_outcome.unbound_topics, vec![key.clone()]);
        assert!(del_outcome.soft_deleted_topics.is_empty());

        let (deleted_at, remote_count, msg_count): (Option<i64>, Option<i64>, i64) =
            sqlx::query_as(
                "SELECT deleted_at, remote_msg_count, msg_count FROM topics WHERE topic_id = 't1'",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(deleted_at.is_none(), "topic with unsynced local message must unbind, not soft-delete");
        assert!(remote_count.is_none());
        assert_eq!(msg_count, 2); // local-1 + h1(still in active_generations)
    }

    #[tokio::test]
    async fn since_seq_guards_reject_holes_and_handle_too_many_changes_and_zero_count() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        apply_bootstrap(
            &db,
            "fp",
            &HubBootstrapResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 10,
                owners: vec![sample_agent("a1", "Bot")],
                topics: vec![sample_topic("agent", "a1", "t1", 20, 10)],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        // Load only tail [15, 19]
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 20,
                topic_seq: 10,
                range_start: Some(15),
                range_end: Some(19),
                messages: vec![sample_msg("m15", 15, "c15", 'a'), sample_msg("m19", 19, "c19", 'b')],
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();

        // since_seq delivers an edit at ordinal 5 (outside [15, 19]!) AND a new tail message at ordinal 20
        let out = apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::SinceSeq { cur_tail_hi: Some(19) },
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 21,
                topic_seq: 12,
                range_start: Some(5),
                range_end: Some(20),
                messages: vec![sample_msg("m5", 5, "hole!", 'c'), sample_msg("m20", 20, "tail!", 'd')],
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: Some(true),
                tail_end_ordinal: Some(20),
            },
            None,
        )
        .await
        .unwrap();

        match out {
            PageApplyOutcome::Applied {
                written_messages,
                loaded_ranges,
                last_synced_seq,
                ..
            } => {
                assert_eq!(written_messages, 1, "out-of-range ordinal 5 must be discarded");
                assert_eq!(loaded_ranges, vec![LoadedRange(15, 20)]);
                // Pure watermark invariant: partial tail [15, 20] does not cover 0, so last_synced_seq stays 0.
                assert_eq!(last_synced_seq, 0);
            }
            other => panic!("expected Applied, got {other:?}"),
        }

        let has_m5: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = 'm5')")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(!has_m5);

        // tooManyChanges triggers clean FallbackToLatestNeeded
        let fallback = apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::SinceSeq { cur_tail_hi: Some(20) },
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 150,
                topic_seq: 99,
                range_start: None,
                range_end: None,
                messages: Vec::new(),
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: true,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(fallback, PageApplyOutcome::FallbackToLatestNeeded);

        // Zero-count response clears ranges without underflow
        let zero = apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 0,
                topic_seq: 100,
                range_start: None,
                range_end: None,
                messages: Vec::new(),
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            zero,
            PageApplyOutcome::Applied { ref loaded_ranges, .. } if loaded_ranges.is_empty()
        ));
    }

    #[tokio::test]
    async fn around_loaded_mid_history_ranges_are_purged_on_history_revision_change() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        apply_bootstrap(
            &db,
            "fp",
            &HubBootstrapResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 10,
                owners: vec![sample_agent("a1", "Bot")],
                topics: vec![sample_topic("agent", "a1", "t1", 100, 10)],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        // Load mid-history via Around (leaves last_synced_seq == 0, loaded_ranges == [[40, 60]])
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Around,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 100,
                topic_seq: 10,
                range_start: Some(40),
                range_end: Some(60),
                messages: vec![sample_msg("m50", 50, "mid history", 'a')],
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();

        // Now desktop performs a mid-history shift -> /hub/changes sends historyRevision = "ep1:50"
        let mut shifted_topic = sample_topic("agent", "a1", "t1", 99, 50);
        shifted_topic.history_reset_seq = 50;
        shifted_topic.history_revision = "ep1:50".into();
        let outcome = apply_changes(
            &db,
            &HubChangesResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 50,
                truncated: false,
                owners: Vec::new(),
                topics: vec![shifted_topic],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.history_reset_topics, vec![key.clone()]);

        let (ranges_json, rev): (String, String) = sqlx::query_as(
            "SELECT loaded_ranges_json, remote_revision FROM topics WHERE topic_id = 't1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(ranges_json, "[]");
        assert_eq!(rev, "ep1:50");

        let stale_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = 'm50')",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(!stale_exists, "stale mid-history row must be purged on historyRevision shift");
    }

    #[tokio::test]
    async fn topic_rename_updates_metadata_without_marking_messages_dirty() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        apply_bootstrap(
            &db,
            "fp-1",
            &HubBootstrapResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 10,
                owners: vec![sample_agent("a1", "Bot")],
                topics: vec![sample_topic("agent", "a1", "t1", 1, 10)],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 1,
                topic_seq: 10,
                range_start: Some(0),
                range_end: Some(0),
                messages: vec![sample_msg("m0", 0, "hello", 'a')],
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();

        // Topic renamed on desktop: directory change_seq advances to 25,
        // while message_change_seq stays 10.
        let mut renamed = sample_topic("agent", "a1", "t1", 1, 10);
        renamed.display_name = Some("Renamed Topic".into());
        renamed.change_seq = 25;
        renamed.message_change_seq = 10;
        let outcome = apply_changes(
            &db,
            &HubChangesResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 25,
                truncated: false,
                owners: Vec::new(),
                topics: vec![renamed],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        assert!(
            outcome.dirty_topics.is_empty(),
            "metadata-only topic change must not mark topic messages dirty"
        );
        let (title, remote_change_seq, last_synced_seq): (String, i64, i64) = sqlx::query_as(
            "SELECT title, remote_change_seq, last_synced_seq FROM topics WHERE topic_id = 't1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(title, "Renamed Topic");
        assert_eq!(remote_change_seq, 10);
        assert_eq!(last_synced_seq, 10);
    }

    #[tokio::test]
    async fn guarded_turn_end_rejects_negative_ordinal_and_latest_preserves_island_seq() {
        let db = create_hub_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        let group_topic_key = TopicKey::new("group", "g1", "gt1");
        let mut group_topic = sample_topic("group", "g1", "gt1", 1, 5);
        group_topic.unread = Some(true);

        apply_bootstrap(
            &db,
            "fp-1",
            &HubBootstrapResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 10,
                owners: vec![
                    sample_agent("a1", "Bot"),
                    sample_group("g1", "Grp", &["a1"]),
                ],
                topics: vec![sample_topic("agent", "a1", "t1", 100, 10), group_topic],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        // GW-G3: group topic unread must be preserved from Hub DTO
        let group_unread: i64 = sqlx::query_scalar(
            "SELECT unread FROM topics WHERE owner_type = 'group' AND topic_id = ?",
        )
        .bind(&group_topic_key.topic_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(group_unread, 1);

        // Plan B (GW-G4): turn_end.message with negative remote_ordinal must be rejected without writing
        let neg_msg = sample_msg("m-neg", -1, "bad ordinal", 'z');
        assert!(
            apply_single_hub_message_from_turn_end(&db, None, &key, &neg_msg, None)
                .await
                .is_err()
        );
        let neg_written: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = 'm-neg')")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert!(!neg_written);

        // MOB-G6: Around island [20, 30] + Latest [80, 99] must NOT jump last_synced_seq to 50
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Around,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 100,
                topic_seq: 10,
                range_start: Some(20),
                range_end: Some(30),
                messages: vec![sample_msg("m25", 25, "mid", 'a')],
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();

        let out = apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 100,
                topic_seq: 50,
                range_start: Some(80),
                range_end: Some(99),
                messages: vec![sample_msg("m99", 99, "tail", 'b')],
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            out,
            PageApplyOutcome::Applied {
                last_synced_seq: 0,
                ..
            }
        ));

        // MOB-G3: pending topic.patch during bootstrap keeps local title while updating remote watermarks
        // AND epoch change purges stale archived topics from the previous epoch.
        sqlx::query(
            "UPDATE topics SET title = 'Local Pending Title' WHERE topic_id = 't1';
             INSERT INTO topics (owner_type, owner_id, topic_id, title, created_at, updated_at, remote_msg_count, is_archived, archived_at)
             VALUES ('agent', 'a1', 't-old-arch', 'Old Archived', 100, 100, 5, 1, 100);",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let mut tx = db.write_transaction("test.mob_g3").await.unwrap();
        let mut patch = serde_json::Map::new();
        patch.insert("title".into(), json!("Local Pending Title"));
        crate::vcp_modules::hub::outbox::enqueue_topic_patch_in_tx(&mut tx, &key, patch)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let mut next_epoch_topic = sample_topic("agent", "a1", "t1", 12, 99);
        next_epoch_topic.display_name = Some("Remote Stale Title".into());
        next_epoch_topic.history_revision = "ep2:0".into();
        apply_bootstrap(
            &db,
            "fp-1",
            &HubBootstrapResponse {
                hub_epoch: "ep2".into(),
                latest_seq: 99,
                owners: vec![sample_agent("a1", "Bot")],
                topics: vec![next_epoch_topic],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        let (t1_title, t1_rev, t1_ranges, t1_remote_cnt): (String, String, String, i64) =
            sqlx::query_as(
                "SELECT title, remote_revision, loaded_ranges_json, remote_msg_count FROM topics WHERE topic_id = 't1'",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(t1_title, "Local Pending Title");
        assert_eq!(t1_rev, "ep2:0");
        assert_eq!(t1_ranges, "[]");
        assert_eq!(t1_remote_cnt, 12);

        let old_arch_deleted: Option<i64> = sqlx::query_scalar(
            "SELECT deleted_at FROM topics WHERE topic_id = 't-old-arch'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(
            old_arch_deleted.is_some(),
            "epoch change must purge stale old-epoch archived Hub topic"
        );

        // Bug #1 regression: tail delete + Latest must physically prune ghost rows beyond
        // remote_msg_count, stale responses must not resurrect deleted rows, and disjoint
        // fast-error turn_end must not punch a hole in loaded_ranges_json.
        sqlx::query("DELETE FROM offline_outbox")
            .execute(&db.pool)
            .await
            .unwrap();
        let initial_msgs = vec![
            sample_msg("b0", 0, "u0", '1'),
            sample_msg("b1", 1, "a1", '2'),
            sample_msg("b2", 2, "u2", '3'),
            sample_msg("b3", 3, "a3", '4'),
            sample_msg("b4-ghost", 4, "deleted agent reply", '5'),
        ];
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep2:0".into(),
                remote_msg_count: 5,
                topic_seq: 110,
                range_start: Some(0),
                range_end: Some(4),
                messages: initial_msgs.clone(),
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();

        // Tail delete of b4-ghost synced via mode=latest (empty deleted_ids) MUST prune b4-ghost.
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep2:0".into(),
                remote_msg_count: 4,
                topic_seq: 111,
                range_start: Some(0),
                range_end: Some(3),
                messages: initial_msgs[..4].to_vec(),
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();
        let ghost_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = 'b4-ghost')")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert!(!ghost_exists, "Latest must prune stale tail-deleted ghost rows");

        // Stale in-flight Latest (topic_seq=110 < last_synced_seq=111) MUST NOT resurrect b4-ghost.
        apply_topic_messages_page(
            &db,
            None,
            &key,
            HubPageApplyMode::Latest,
            &HubTopicMessagesResponse {
                history_reset_seq: 0,
                history_revision: "ep2:0".into(),
                remote_msg_count: 5,
                topic_seq: 110,
                range_start: Some(0),
                range_end: Some(4),
                messages: initial_msgs,
                deleted_ids: Vec::new(),
                history_reset: false,
                too_many_changes: false,
                tail_contiguous: None,
                tail_end_ordinal: None,
            },
            None,
        )
        .await
        .unwrap();
        let ghost_resurrected: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id = 'b4-ghost')")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert!(
            !ghost_resurrected,
            "stale pre-delete response must not resurrect deleted rows"
        );

        // Fast HTTP 400 turn_end at ord=5 while loaded_ranges=[[0,3]] must persist message
        // without punching a disjoint [5,5] hole and signal needs_refresh=true.
        let fast_err_msg = sample_msg("b5-err", 5, "[系统错误] HTTP 400", 'e');
        let turn_res = apply_single_hub_message_from_turn_end(&db, None, &key, &fast_err_msg, None)
            .await
            .unwrap()
            .expect("live turn_end should persist");
        assert!(turn_res.needs_refresh);
        let ranges_after_turn: String = sqlx::query_scalar(
            "SELECT loaded_ranges_json FROM topics WHERE topic_id = 't1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(ranges_after_turn, "[[0,3]]");
    }
}
