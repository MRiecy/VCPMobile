use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::db_write_queue::DbWriteQueue;
use crate::vcp_modules::sync_hash::HashAggregator;
use crate::vcp_modules::sync_service::emit_sync_log;
use crate::vcp_modules::topic_types::TopicKey;
use sqlx::Row;
use std::collections::HashSet;
use tauri::{AppHandle, Manager};

pub struct SyncFinalizer;

#[derive(Debug)]
struct FinalizationStats {
    bubbled_topics: usize,
    affected_agents: usize,
    affected_groups: usize,
}

const SQLITE_TOPIC_CHUNK: usize = 300;

async fn finalize_modified_topics(
    db: &DbState,
    modified_topics: &HashSet<TopicKey>,
) -> Result<FinalizationStats, String> {
    let mut tx = db
        .write_transaction("sync.finalizer")
        .await
        .map_err(|error| format!("开启同步收尾事务失败: {error}"))?;
    let mut actual_topics = HashSet::new();
    let topic_keys = modified_topics.iter().collect::<Vec<_>>();
    for topic_chunk in topic_keys.chunks(SQLITE_TOPIC_CHUNK) {
        let placeholders = topic_chunk
            .iter()
            .map(|_| "(?, ?, ?)")
            .collect::<Vec<_>>()
            .join(",");
        let query_sql = format!(
            "SELECT topic_id, owner_id, owner_type
             FROM topics WHERE deleted_at IS NULL
               AND (owner_type, owner_id, topic_id) IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(query_sql));
        for key in topic_chunk {
            query = query
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id);
        }
        let rows = query
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| format!("读取同步收尾话题元数据失败: {error}"))?;
        for row in rows {
            let topic_id: String = row
                .try_get("topic_id")
                .map_err(|error| format!("解码同步收尾 topic_id 失败: {error}"))?;
            let owner_id: String = row
                .try_get("owner_id")
                .map_err(|error| format!("解码同步收尾 owner_id 失败: {error}"))?;
            let owner_type: String = row
                .try_get("owner_type")
                .map_err(|error| format!("解码同步收尾 owner_type 失败: {error}"))?;
            let key = TopicKey::new(owner_type, owner_id, &topic_id);
            if !actual_topics.insert(key) {
                return Err(format!("同步收尾话题元数据重复: {topic_id}"));
            }
        }
    }

    if actual_topics != *modified_topics {
        let mut missing = modified_topics
            .difference(&actual_topics)
            .cloned()
            .collect::<Vec<_>>();
        missing.sort();
        return Err(format!("同步收尾缺少 live 话题元数据: {missing:?}"));
    }

    let mut affected_agents = HashSet::new();
    let mut affected_groups = HashSet::new();
    let mut bubbled_topics = 0usize;
    let mut ordered_topics = modified_topics.iter().collect::<Vec<_>>();
    ordered_topics.sort();
    for key in ordered_topics {
        HashAggregator::refresh_topic_content_hash(&mut tx, key)
            .await
            .map_err(|error| format!("冒泡同步话题哈希失败 ({}): {error}", key.topic_id))?;
        bubbled_topics += 1;
        match key.owner_type.as_str() {
            "agent" => {
                affected_agents.insert(key.owner_id.clone());
            }
            "group" => {
                affected_groups.insert(key.owner_id.clone());
            }
            other => {
                return Err(format!(
                    "同步话题 {} 的 owner_type 非法: {other}",
                    key.topic_id
                ))
            }
        }
    }

    for agent_id in &affected_agents {
        HashAggregator::bubble_agent_hash(&mut tx, agent_id)
            .await
            .map_err(|error| format!("冒泡同步 Agent 哈希失败 ({agent_id}): {error}"))?;
    }
    for group_id in &affected_groups {
        HashAggregator::bubble_group_hash(&mut tx, group_id)
            .await
            .map_err(|error| format!("冒泡同步 Group 哈希失败 ({group_id}): {error}"))?;
    }

    tx.commit()
        .await
        .map_err(|error| format!("提交同步收尾事务失败: {error}"))?;
    Ok(FinalizationStats {
        bubbled_topics,
        affected_agents: affected_agents.len(),
        affected_groups: affected_groups.len(),
    })
}

pub fn invalidate_sync_entity_caches(app_handle: &AppHandle) {
    if let Some(state) =
        app_handle.try_state::<crate::vcp_modules::agent_service::AgentConfigState>()
    {
        state.invalidate_cache();
    }
    if let Some(state) =
        app_handle.try_state::<crate::vcp_modules::group_service::GroupManagerState>()
    {
        state.invalidate_cache();
    }
    if let Some(turns) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
    {
        // 同步写绕过群业务入口；已在途的裁决不能继续使用失效的成员/历史快照。
        turns.notify_all_groups_changed();
    }
}

impl SyncFinalizer {
    pub(crate) async fn reconcile_after_interruption(
        db: &DbState,
        modified_topics: &HashSet<TopicKey>,
    ) -> Result<(), String> {
        if modified_topics.is_empty() {
            return Ok(());
        }

        let stats = finalize_modified_topics(db, modified_topics).await?;
        log::info!(
            "[SyncFinalizer] Reconciled interrupted attempt: topics={}, agents={}, groups={}",
            stats.bubbled_topics,
            stats.affected_agents,
            stats.affected_groups
        );
        Ok(())
    }

    pub async fn execute(
        app_handle: &AppHandle,
        db: &DbState,
        write_queue: &DbWriteQueue,
        modified_topics: HashSet<TopicKey>,
    ) -> Result<(), String> {
        // 1. 强制落盘数据库写队列
        write_queue
            .flush()
            .await
            .map_err(|error| format!("同步写队列落盘失败: {error}"))?;

        // 2. 全局 Hash 冒泡
        if !modified_topics.is_empty() {
            let start_instant = std::time::Instant::now();
            log::info!(
                "[SyncFinalizer] Finalizing {} modified topics (recalculating hashes)...",
                modified_topics.len()
            );
            emit_sync_log(
                app_handle,
                "info",
                &format!("正在校验 {} 个话题的一致性...", modified_topics.len()),
            );

            let stats = match finalize_modified_topics(db, &modified_topics).await {
                Ok(stats) => stats,
                Err(error) => {
                    emit_sync_log(app_handle, "error", &error);
                    return Err(error);
                }
            };
            let elapsed = start_instant.elapsed();
            let success_msg = format!(
                "[SyncFinalizer] 一致性校验成功！耗时: {:?}. 冒泡话题: {}, 级联智能体: {}, 级联群组: {}.",
                elapsed,
                stats.bubbled_topics,
                stats.affected_agents,
                stats.affected_groups
            );
            emit_sync_log(app_handle, "success", &success_msg);
        }

        // 同步写队列绕过业务 Facade；完成后统一失效配置缓存，避免继续命中同步前快照。
        invalidate_sync_entity_caches(app_handle);

        Ok(())
    }
}
