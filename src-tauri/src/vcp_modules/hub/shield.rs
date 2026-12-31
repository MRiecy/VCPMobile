//! Single declarative Outbox shield taxonomy, per-topic destructive generation
//! tracker ([`TopicDestructiveGen`]), and transactional [`TopicWriteGuard`].
//!
//! Replaces the process-global `DESTRUCTIVE_OUTBOX_EPOCH` scalar (which caused
//! cross-topic false aborts) and 5 drifting `WHERE op_type IN (...)` copies across
//! `apply.rs`, `bulk.rs`, and `outbox.rs`.

use crate::vcp_modules::hub::state::{TopicCacheState, VersionOrder, WatermarkVersion};
use crate::vcp_modules::topic_types::{OwnerKey, TopicKey};
use dashmap::DashMap;
use rusqlite::Transaction;
use std::collections::HashSet;
use std::sync::OnceLock;

// ============================================================================
// Declarative Outbox Shield Taxonomy (single source of truth)
// ============================================================================

pub const DESTRUCTIVE_GEN_BUMP_OPS: &[&str] = &[
    "message.delete",
    "messages.truncate_after",
    "topic.delete",
    "topic.branch",
    "owner.delete",
];

#[inline]
pub fn is_destructive_gen_bump_op(op_type: &str) -> bool {
    DESTRUCTIVE_GEN_BUMP_OPS.contains(&op_type)
}

pub fn owner_scope_key(owner_type: &str, owner_id: &str) -> String {
    format!("owner:{owner_type}:{owner_id}")
}

pub fn topic_scope_key(key: &TopicKey) -> String {
    format!("topic:{}:{}:{}", key.owner_type, key.owner_id, key.topic_id)
}

// ============================================================================
// Per-Topic / Per-Owner Sharded Destructive Generation Tracker
// ============================================================================

/// Snapshot token captured BEFORE an async HTTP fetch and verified BEFORE/INSIDE
/// the SQLite write transaction so pre-delete responses can never resurrect rows
/// without cross-contaminating unrelated topics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DestructiveGenToken {
    pub topic_gen: u64,
    pub owner_gen: u64,
}

#[derive(Default)]
pub struct TopicDestructiveGen {
    by_topic: DashMap<TopicKey, u64>,
    by_owner: DashMap<OwnerKey, u64>,
}

static GLOBAL_DESTRUCTIVE_GEN: OnceLock<TopicDestructiveGen> = OnceLock::new();

pub fn global_destructive_gen() -> &'static TopicDestructiveGen {
    GLOBAL_DESTRUCTIVE_GEN.get_or_init(TopicDestructiveGen::new)
}

impl TopicDestructiveGen {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self, key: &TopicKey) -> DestructiveGenToken {
        let owner = OwnerKey::new(&key.owner_type, &key.owner_id);
        let topic_gen = self.by_topic.get(key).map(|v| *v).unwrap_or(0);
        let owner_gen = self.by_owner.get(&owner).map(|v| *v).unwrap_or(0);
        DestructiveGenToken {
            topic_gen,
            owner_gen,
        }
    }

    pub fn matches(&self, key: &TopicKey, expected: DestructiveGenToken) -> bool {
        self.snapshot(key) == expected
    }

    pub fn bump_topic(&self, key: &TopicKey) -> u64 {
        let mut entry = self.by_topic.entry(key.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub fn bump_owner(&self, owner: &OwnerKey) -> u64 {
        let mut entry = self.by_owner.entry(owner.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    /// Bump the appropriate shard(s) when a destructive Outbox op is enqueued or completed.
    pub fn bump_for_op(
        &self,
        op_type: &str,
        owner_type: &str,
        owner_id: &str,
        topic_id: &str,
    ) -> bool {
        if !is_destructive_gen_bump_op(op_type) {
            return false;
        }
        if op_type == "owner.delete" {
            if !owner_type.is_empty() && !owner_id.is_empty() {
                self.bump_owner(&OwnerKey::new(owner_type, owner_id));
                return true;
            }
            return false;
        }
        let key = TopicKey::new(owner_type, owner_id, topic_id);
        if key.is_valid() {
            self.bump_topic(&key);
            return true;
        }
        false
    }
}

/// Lock-free pre-check before acquiring `WriteCoordinator` / `BEGIN IMMEDIATE`.
#[inline]
pub fn check_gen_unlocked(
    registry: &TopicDestructiveGen,
    key: &TopicKey,
    expected: Option<DestructiveGenToken>,
) -> bool {
    expected.is_none_or(|tok| registry.matches(key, tok))
}

// ============================================================================
// Transactional TopicWriteGuard (single entry gate for all Hub downlink writes)
// ============================================================================

#[derive(Debug, Clone)]
pub struct TopicGuardSnapshot {
    pub state: TopicCacheState,
    pub remote_change_seq: i64,
    pub protected_msg_ids: HashSet<String>,
    pub non_delete_protected_msg_ids: HashSet<String>,
    pub active_generation_ids: HashSet<String>,
}

#[derive(Debug, Clone)]
pub enum TopicWriteGuardOutcome {
    MissingOrDeleted,
    StaleGen,
    ShieldedDestructive,
    StaleVersionOrSeq,
    Allowed(Box<TopicGuardSnapshot>),
}

pub struct TopicWriteGuard;

impl TopicWriteGuard {
    /// Single authoritative transactional guard for `page`, `bulk` (both intermediate
    /// batches and `topic_end`), and `turn_end` downlink writes.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_in_tx(
        tx: &Transaction<'_>,
        key: &TopicKey,
        incoming_version: Option<&WatermarkVersion>,
        incoming_seq: Option<i64>,
        allow_reset_bypass_seq: bool,
        expected_gen: Option<DestructiveGenToken>,
        gen_registry: &TopicDestructiveGen,
        load_message_shields: bool,
    ) -> Result<TopicWriteGuardOutcome, String> {
        // 1. Re-verify per-topic/per-owner destructive generation inside the write lock.
        if let Some(expected) = expected_gen {
            if !gen_registry.matches(key, expected) {
                return Ok(TopicWriteGuardOutcome::StaleGen);
            }
        }

        // 2. Load live topic row & reconstruct canonical `TopicCacheState`.
        let Some((state, remote_change_seq)) = read_live_topic_state_and_seq_in_tx(tx, key)? else {
            return Ok(TopicWriteGuardOutcome::MissingOrDeleted);
        };

        // 3. Destructive Outbox shield (topic-level truncate/delete/branch + owner.delete).
        if has_pending_topic_destructive_outbox_in_tx(tx, key)? {
            return Ok(TopicWriteGuardOutcome::ShieldedDestructive);
        }

        // 4. Version & monotonic seq guard.
        let mut forward_reset = false;
        if let Some(ver) = incoming_version {
            match state.version().compare_incoming(ver) {
                VersionOrder::Stale => return Ok(TopicWriteGuardOutcome::StaleVersionOrSeq),
                VersionOrder::ForwardReset => forward_reset = true,
                VersionOrder::Same => {}
            }
        }
        if let Some(seq) = incoming_seq {
            let floor = state.monotonic_seq_floor();
            if !forward_reset && !allow_reset_bypass_seq && floor > 0 && seq > 0 && seq < floor {
                return Ok(TopicWriteGuardOutcome::StaleVersionOrSeq);
            }
        }

        // 5. Load per-message shields (only when caller will write/delete message rows).
        let (protected_msg_ids, non_delete_protected_msg_ids, active_generation_ids) =
            if load_message_shields {
                let (all_shield, non_del_shield) = pending_outbox_message_ids_in_tx(tx, key)?;
                let active_gens = active_generation_ids_in_tx(tx, key)?;
                (all_shield, non_del_shield, active_gens)
            } else {
                (HashSet::new(), HashSet::new(), HashSet::new())
            };

        Ok(TopicWriteGuardOutcome::Allowed(Box::new(
            TopicGuardSnapshot {
                state,
                remote_change_seq,
                protected_msg_ids,
                non_delete_protected_msg_ids,
                active_generation_ids,
            },
        )))
    }
}

// ============================================================================
// Rusqlite Shield Query Helpers (shared by message_repo & directory_repo)
// ============================================================================

pub fn read_live_topic_state_and_seq_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<Option<(TopicCacheState, i64)>, String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT remote_msg_count, remote_epoch, remote_reset_seq,
                    last_synced_seq, tail_lo, tail_seq, around_lo, around_hi,
                    remote_change_seq
             FROM topics
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND deleted_at IS NULL",
        )
        .map_err(|e| format!("查询话题水位失败: {e}"))?;
    let mut rows = stmt
        .query(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id
        ])
        .map_err(|e| format!("读取话题水位失败: {e}"))?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let remote_msg_count: Option<i64> = row.get(0).map_err(|e| e.to_string())?;
    let state = TopicCacheState::from_db_columns(
        remote_msg_count.unwrap_or(0),
        row.get::<_, String>(1).map_err(|e| e.to_string())?,
        row.get(2).map_err(|e| e.to_string())?,
        row.get(3).map_err(|e| e.to_string())?,
        row.get(4).map_err(|e| e.to_string())?,
        row.get(5).map_err(|e| e.to_string())?,
        row.get(6).map_err(|e| e.to_string())?,
        row.get(7).map_err(|e| e.to_string())?,
    );
    let remote_change_seq: i64 = row.get(8).map_err(|e| e.to_string())?;
    Ok(Some((state, remote_change_seq)))
}

pub fn has_pending_owner_outbox_in_tx(
    tx: &Transaction<'_>,
    owner_type: &str,
    owner_id: &str,
) -> Result<bool, String> {
    let scope = owner_scope_key(owner_type, owner_id);
    let mut stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM offline_outbox
                 WHERE scope_key = ?1
                   AND op_type IN ('owner.create', 'owner.patch', 'owner.delete')
                   AND status IN ('pending', 'inflight', 'retry_wait')
             )",
        )
        .map_err(|e| e.to_string())?;
    let exists: i64 = stmt
        .query_row([&scope], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(exists != 0)
}

pub fn has_pending_avatar_outbox_in_tx(
    tx: &Transaction<'_>,
    owner_type: &str,
    owner_id: &str,
) -> Result<bool, String> {
    let scope = owner_scope_key(owner_type, owner_id);
    let mut stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM offline_outbox
                 WHERE scope_key = ?1
                   AND op_type = 'avatar.upload'
                   AND status IN ('pending', 'inflight', 'retry_wait')
             )",
        )
        .map_err(|e| e.to_string())?;
    let exists: i64 = stmt
        .query_row([&scope], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(exists != 0)
}

pub fn has_pending_topic_meta_outbox_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<bool, String> {
    let scope = topic_scope_key(key);
    let mut stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM offline_outbox
                 WHERE scope_key = ?1
                   AND op_type IN (
                       'topic.create', 'topic.patch', 'topic.delete',
                       'topic.branch', 'topic.archive', 'topic.unarchive'
                   )
                   AND status IN ('pending', 'inflight', 'retry_wait')
             )",
        )
        .map_err(|e| e.to_string())?;
    let exists: i64 = stmt
        .query_row([&scope], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(exists != 0)
}

/// Checks topic-level destructive ops (`messages.truncate_after`, `topic.delete`, `topic.branch`)
/// AND parent `owner.delete` under one unified rule.
pub fn has_pending_topic_destructive_outbox_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<bool, String> {
    let t_scope = topic_scope_key(key);
    let o_scope = owner_scope_key(&key.owner_type, &key.owner_id);
    let mut stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM offline_outbox
                 WHERE status IN ('pending', 'inflight', 'retry_wait')
                   AND (
                       (scope_key = ?1 AND op_type IN ('messages.truncate_after', 'topic.delete', 'topic.branch'))
                       OR (scope_key = ?2 AND op_type = 'owner.delete')
                   )
             )",
        )
        .map_err(|e| e.to_string())?;
    let exists: i64 = stmt
        .query_row(rusqlite::params![&t_scope, &o_scope], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(exists != 0)
}

/// Single scan returning BOTH `(all_shield_msg_ids, non_delete_shield_msg_ids)`.
pub fn pending_outbox_message_ids_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<(HashSet<String>, HashSet<String>), String> {
    let scope = topic_scope_key(key);
    let mut stmt = tx
        .prepare_cached(
            "SELECT op_type, target_id, payload_json
             FROM offline_outbox
             WHERE scope_key = ?1
               AND op_type IN ('message.patch', 'message.delete', 'attachment.set_hidden', 'attachment.delete', 'turn.append')
               AND status IN ('pending', 'inflight', 'retry_wait')",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([&scope]).map_err(|e| e.to_string())?;
    let mut all_ids = HashSet::new();
    let mut non_delete_ids = HashSet::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let op_type: String = row.get(0).map_err(|e| e.to_string())?;
        let target_id: String = row.get(1).map_err(|e| e.to_string())?;
        let is_non_delete = op_type != "message.delete";
        if !target_id.is_empty() {
            all_ids.insert(target_id.clone());
            if is_non_delete {
                non_delete_ids.insert(target_id);
            }
        }
        if op_type == "message.delete" || op_type == "turn.append" {
            let raw: String = row.get(2).map_err(|e| e.to_string())?;
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(arr) = val.get("msgIds").and_then(serde_json::Value::as_array) {
                    for id in arr.iter().filter_map(serde_json::Value::as_str) {
                        if !id.is_empty() {
                            all_ids.insert(id.to_string());
                            if is_non_delete {
                                non_delete_ids.insert(id.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    Ok((all_ids, non_delete_ids))
}

pub fn active_generation_ids_in_tx(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<HashSet<String>, String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT msg_id FROM active_generations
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
    let mut ids = HashSet::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        ids.insert(row.get::<_, String>(0).map_err(|e| e.to_string())?);
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_gen_is_sharded_per_topic_and_propagates_owner_delete() {
        let gen = TopicDestructiveGen::new();
        let t1 = TopicKey::new("agent", "a1", "t1");
        let t2 = TopicKey::new("agent", "a1", "t2");
        let t3 = TopicKey::new("agent", "a2", "t1");

        let s1 = gen.snapshot(&t1);
        let s2 = gen.snapshot(&t2);
        let s3 = gen.snapshot(&t3);

        // Deleting a message in t1 ONLY invalidates t1, never t2 or t3.
        assert!(gen.bump_for_op("message.delete", "agent", "a1", "t1"));
        assert!(!gen.matches(&t1, s1));
        assert!(gen.matches(&t2, s2));
        assert!(gen.matches(&t3, s3));

        // Deleting owner a1 invalidates both t1 and t2, never a2/t1.
        let s1_next = gen.snapshot(&t1);
        assert!(gen.bump_for_op("owner.delete", "agent", "a1", ""));
        assert!(!gen.matches(&t1, s1_next));
        assert!(!gen.matches(&t2, s2));
        assert!(gen.matches(&t3, s3));

        // Non-destructive ops do not bump any shard.
        let s3_now = gen.snapshot(&t3);
        assert!(!gen.bump_for_op("message.patch", "agent", "a2", "t1"));
        assert!(gen.matches(&t3, s3_now));
    }
}
