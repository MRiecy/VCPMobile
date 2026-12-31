//! Out-of-transaction read-only CAS attachment path resolver.
//!
//! Runs SQLite metadata lookup via `json_each` and filesystem verification inside
//! `spawn_blocking` BEFORE entering any Hub write transaction, so disk I/O never
//! runs while holding the SQLite write lock.

use crate::vcp_modules::hub::types::HubMessageDto;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::utils::is_valid_cas_hash;
use sqlx::{Row, SqlitePool};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct ResolvedCasAttachment {
    pub status: &'static str,
    pub src: String,
    pub internal_path: String,
}

/// Resolve local CAS attachment readiness for a batch of incoming Hub messages
/// outside any write transaction.
pub async fn resolve_cas_attachments_for_batch<M: Borrow<HubMessageDto>>(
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

    let hashes: Vec<&str> = hash_sizes.keys().map(String::as_str).collect();
    let hashes_json =
        serde_json::to_string(&hashes).map_err(|e| format!("序列化附件哈希列表失败: {e}"))?;

    let rows = sqlx::query(
        "SELECT hash, internal_path, size
         FROM attachments
         WHERE hash IN (SELECT value FROM json_each(?))",
    )
    .bind(&hashes_json)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("查询本地附件 CAS 索引失败: {e}"))?;

    let mut existing_cas: HashMap<String, (String, u64)> = HashMap::with_capacity(rows.len());
    for row in rows {
        let h: String = row.try_get("hash").map_err(|e| e.to_string())?;
        let path: String = row.try_get("internal_path").map_err(|e| e.to_string())?;
        let local_size: i64 = row.try_get("size").unwrap_or(0);
        if !path.is_empty() {
            existing_cas.insert(h, (path, u64::try_from(local_size).unwrap_or(0)));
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
            // Prefer locally verified CAS size when present so remote DTOs with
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
