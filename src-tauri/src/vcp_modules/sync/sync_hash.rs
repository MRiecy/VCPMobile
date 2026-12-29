use crate::vcp_modules::group_types::parse_member_tags;
use crate::vcp_modules::sync_dto::{
    AgentSyncDTO, AgentTopicSyncDTO, GroupSyncDTO, GroupTopicSyncDTO,
};
use crate::vcp_modules::sync_types::{compute_deterministic_hash, compute_merkle_root};
use crate::vcp_modules::topic_types::{
    resolve_topic_activity_updated_at, TopicActivityDto, TopicKey,
};

use sqlx::{Row, SqliteConnection};

pub struct HashAggregator;

impl HashAggregator {
    pub async fn load_topic_activity(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<TopicActivityDto, String> {
        let row = sqlx::query(
            "SELECT msg_count, updated_at, last_message_updated_at, created_at
             FROM topics
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let topic_updated_at: i64 = row
            .try_get("updated_at")
            .map_err(|error| format!("Topic {} updated_at decode failed: {error}", key.topic_id))?;
        let last_message_updated_at: i64 =
            row.try_get("last_message_updated_at").map_err(|error| {
                format!(
                    "Topic {} last_message_updated_at decode failed: {error}",
                    key.topic_id
                )
            })?;
        let created_at: i64 = row
            .try_get("created_at")
            .map_err(|error| format!("Topic {} created_at decode failed: {error}", key.topic_id))?;
        Ok(TopicActivityDto {
            msg_count: row.try_get("msg_count").map_err(|error| {
                format!("Topic {} msg_count decode failed: {error}", key.topic_id)
            })?,
            updated_at: resolve_topic_activity_updated_at(
                topic_updated_at,
                last_message_updated_at,
                created_at,
            ),
        })
    }

    async fn compute_topic_content_aggregate(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<(String, i32, i64), String> {
        let rows = sqlx::query(
            "SELECT msg_id, content_hash, updated_at, sync_origin, remote_ordinal, deleted_at
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let topic_remote: Option<(Option<i64>, i64)> = sqlx::query_as(
            "SELECT remote_msg_count, remote_last_message_at
             FROM topics
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let mut hashes = Vec::with_capacity(rows.len());
        let mut local_live_count: i64 = 0;
        let mut unsynced_local_live: i64 = 0;
        let mut deleted_remote_rows: i64 = 0;
        let mut last_message_updated_at = 0_i64;
        for row in rows {
            let deleted_at: Option<i64> = row.try_get("deleted_at").map_err(|error| {
                format!(
                    "Topic {} message deleted_at decode failed: {error}",
                    key.topic_id
                )
            })?;
            let sync_origin: String = row.try_get("sync_origin").map_err(|error| {
                format!(
                    "Topic {} message sync_origin decode failed: {error}",
                    key.topic_id
                )
            })?;
            let remote_ordinal: Option<i64> = row.try_get("remote_ordinal").map_err(|error| {
                format!(
                    "Topic {} message remote_ordinal decode failed: {error}",
                    key.topic_id
                )
            })?;

            if deleted_at.is_none() {
                local_live_count += 1;
                if sync_origin == "local" && remote_ordinal.is_none() {
                    unsynced_local_live += 1;
                }
                let message_id: String = row.try_get("msg_id").map_err(|error| {
                    format!("Topic {} message id decode failed: {error}", key.topic_id)
                })?;
                let message_hash: String = row.try_get("content_hash").map_err(|error| {
                    format!("Topic {} message hash decode failed: {error}", key.topic_id)
                })?;
                let message_updated_at: i64 = row.try_get("updated_at").map_err(|error| {
                    format!(
                        "Topic {} message updated_at decode failed: {error}",
                        key.topic_id
                    )
                })?;
                last_message_updated_at = last_message_updated_at.max(message_updated_at);
                hashes.push(Self::compute_message_leaf_hash(&message_id, &message_hash));
            } else if remote_ordinal.is_some() {
                deleted_remote_rows += 1;
            }
        }

        let (msg_count_i64, effective_last_message_updated_at) = match topic_remote {
            Some((Some(remote_msg_count), remote_last_message_at)) => {
                let count = (remote_msg_count + unsynced_local_live - deleted_remote_rows).max(0);
                (count, last_message_updated_at.max(remote_last_message_at))
            }
            _ => (local_live_count, last_message_updated_at),
        };
        let msg_count = i32::try_from(msg_count_i64)
            .map_err(|_| format!("Topic {} message count exceeds i32", key.topic_id))?;
        Ok((
            compute_merkle_root(hashes),
            msg_count,
            effective_last_message_updated_at,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compute_message_fingerprint(
        message_id: &str,
        role: &str,
        name: Option<&str>,
        content: &str,
        timestamp: u64,
        agent_id: Option<&str>,
        attachment_hashes: &[String],
    ) -> String {
        let mut sorted_hashes = attachment_hashes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        sorted_hashes.sort_unstable();

        let mut fingerprint_map = serde_json::Map::new();
        fingerprint_map.insert(
            "id".to_string(),
            serde_json::Value::String(message_id.to_string()),
        );
        fingerprint_map.insert(
            "role".to_string(),
            serde_json::Value::String(role.to_string()),
        );
        if let Some(name) = name {
            fingerprint_map.insert(
                "name".to_string(),
                serde_json::Value::String(name.to_string()),
            );
        }
        fingerprint_map.insert(
            "content".to_string(),
            serde_json::Value::String(content.to_string()),
        );
        fingerprint_map.insert(
            "timestamp".to_string(),
            serde_json::Value::Number(timestamp.into()),
        );
        if let Some(agent_id) = agent_id {
            fingerprint_map.insert(
                "agentId".to_string(),
                serde_json::Value::String(agent_id.to_string()),
            );
        }
        if !sorted_hashes.is_empty() {
            fingerprint_map.insert(
                "attachmentHashes".to_string(),
                serde_json::Value::Array(
                    sorted_hashes
                        .into_iter()
                        .map(|hash| serde_json::Value::String(hash.to_string()))
                        .collect(),
                ),
            );
        }

        compute_deterministic_hash(&serde_json::Value::Object(fingerprint_map))
    }

    pub fn compute_message_leaf_hash(message_id: &str, message_hash: &str) -> String {
        compute_deterministic_hash(&serde_json::json!({
            "id": message_id,
            "hash": message_hash,
        }))
    }

    pub fn compute_topic_leaf_hash(
        topic_id: &str,
        config_hash: &str,
        content_hash: &str,
    ) -> String {
        compute_deterministic_hash(&serde_json::json!({
            "topicId": topic_id,
            "configHash": config_hash,
            "contentHash": content_hash,
        }))
    }

    pub fn compute_agent_topic_metadata_hash(dto: &AgentTopicSyncDTO) -> String {
        // 排除 owner_id，仅使用 topic 自身属性计算 hash
        // 确保与桌面端 AGENT_TOPIC_SYNC_FIELDS ["id","name","createdAt","locked","unread"] 一致
        let meta = serde_json::json!({
            "id": &dto.id,
            "name": &dto.name,
            "createdAt": dto.created_at,
            "locked": dto.locked,
            "unread": dto.unread,
        });
        compute_deterministic_hash(&meta)
    }

    pub fn compute_group_topic_metadata_hash(dto: &GroupTopicSyncDTO) -> String {
        // 排除 owner_id，仅使用 topic 自身属性计算 hash
        // 确保与桌面端 GROUP_TOPIC_SYNC_FIELDS ["id","name","createdAt"] 一致
        let meta = serde_json::json!({
            "id": &dto.id,
            "name": &dto.name,
            "createdAt": dto.created_at,
        });
        compute_deterministic_hash(&meta)
    }

    pub fn compute_agent_config_hash(dto: &AgentSyncDTO) -> String {
        // 对 temperature 统一格式化到2位小数，消除 f32/f64 精度差异导致的 hash 不一致
        let meta = serde_json::json!({
            "name": &dto.name,
            "systemPrompt": &dto.system_prompt,
            "model": &dto.model,
            "temperature": (dto.temperature * 100.0).round() / 100.0,
            "contextTokenLimit": dto.context_token_limit,
            "maxOutputTokens": dto.max_output_tokens,
            "streamOutput": dto.stream_output,
        });
        compute_deterministic_hash(&meta)
    }

    pub fn compute_group_config_hash(dto: &GroupSyncDTO) -> String {
        let meta = serde_json::json!({
            "name": &dto.name,
            "members": &dto.members,
            "mode": &dto.mode,
            "memberTags": dto.member_tags.clone().unwrap_or_default(),
            "groupPrompt": dto.group_prompt.as_deref().unwrap_or(""),
            "invitePrompt": dto.invite_prompt.as_deref().unwrap_or(
                "现在轮到你{{VCPChatAgentName}}发言了。系统已经为大家添加[xxx的发言：]这样的标记头，以用于区分不同发言来自谁。大家不用自己再输出自己的发言标记头，也不需要讨论发言标记系统，正常聊天即可。",
            ),
            "useUnifiedModel": dto.use_unified_model,
            "unifiedModel": dto.unified_model.as_deref().unwrap_or(""),
            "tagMatchMode": dto.tag_match_mode.as_deref().unwrap_or("strict"),
            "createdAt": dto.created_at,
        });
        compute_deterministic_hash(&meta)
    }

    pub fn compute_avatar_hash(bytes: &[u8]) -> String {
        crate::vcp_modules::infra::utils::calculate_sha256(bytes)
    }

    pub fn compute_content_hash(content: &str) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        format!("{:x}", hasher.finish())
    }

    pub async fn compute_agent_root_hash(
        tx: &mut SqliteConnection,
        agent_id: &str,
    ) -> Result<String, String> {
        let topic_rows = sqlx::query(
            "SELECT topic_id, config_hash, content_hash FROM topics WHERE owner_id = ? AND owner_type = 'agent' AND deleted_at IS NULL",
        )
        .bind(agent_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let mut hashes = Vec::with_capacity(topic_rows.len());
        for r in topic_rows {
            let topic_id: String = r
                .try_get("topic_id")
                .map_err(|error| format!("Agent {agent_id} topic id decode failed: {error}"))?;
            let config_hash: String = r.try_get("config_hash").map_err(|error| {
                format!("Agent {agent_id} topic config hash decode failed: {error}")
            })?;
            let content_hash: String = r.try_get("content_hash").map_err(|error| {
                format!("Agent {agent_id} topic content hash decode failed: {error}")
            })?;
            hashes.push(Self::compute_topic_leaf_hash(
                &topic_id,
                &config_hash,
                &content_hash,
            ));
        }

        Ok(compute_merkle_root(hashes))
    }

    pub async fn compute_group_root_hash(
        tx: &mut SqliteConnection,
        group_id: &str,
    ) -> Result<String, String> {
        let topic_rows = sqlx::query(
            "SELECT topic_id, config_hash, content_hash FROM topics WHERE owner_id = ? AND owner_type = 'group' AND deleted_at IS NULL",
        )
        .bind(group_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let mut hashes = Vec::with_capacity(topic_rows.len());
        for r in topic_rows {
            let topic_id: String = r
                .try_get("topic_id")
                .map_err(|error| format!("Group {group_id} topic id decode failed: {error}"))?;
            let config_hash: String = r.try_get("config_hash").map_err(|error| {
                format!("Group {group_id} topic config hash decode failed: {error}")
            })?;
            let content_hash: String = r.try_get("content_hash").map_err(|error| {
                format!("Group {group_id} topic content hash decode failed: {error}")
            })?;
            hashes.push(Self::compute_topic_leaf_hash(
                &topic_id,
                &config_hash,
                &content_hash,
            ));
        }

        Ok(compute_merkle_root(hashes))
    }

    pub async fn bubble_topic_hash(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<TopicActivityDto, String> {
        let (root_hash, msg_count, last_message_updated_at) =
            Self::compute_topic_content_aggregate(tx, key).await?;
        let config_hash = if key.owner_type == "agent" {
            let dto = SyncDtoLoader::load_agent_topic_dto(tx, key).await?;
            Self::compute_agent_topic_metadata_hash(&dto)
        } else if key.owner_type == "group" {
            let dto = SyncDtoLoader::load_group_topic_dto(tx, key).await?;
            Self::compute_group_topic_metadata_hash(&dto)
        } else {
            return Err(format!(
                "Topic {} has unsupported owner type {}",
                key.topic_id, key.owner_type
            ));
        };

        let updated = sqlx::query(
            "UPDATE topics SET content_hash = ?, config_hash = ?, msg_count = ?,
                 last_message_updated_at = ?
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
        )
        .bind(root_hash)
        .bind(config_hash)
        .bind(msg_count)
        .bind(last_message_updated_at)
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if updated.rows_affected() != 1 {
            return Err(format!(
                "Topic {} disappeared during hash update",
                key.topic_id
            ));
        }
        Self::load_topic_activity(tx, key).await
    }

    pub async fn refresh_topic_content_hash(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<TopicActivityDto, String> {
        let (root_hash, msg_count, last_message_updated_at) =
            Self::compute_topic_content_aggregate(tx, key).await?;

        let updated = sqlx::query(
            "UPDATE topics SET content_hash = ?, msg_count = ?,
                 last_message_updated_at = ?
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
        )
        .bind(root_hash)
        .bind(msg_count)
        .bind(last_message_updated_at)
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if updated.rows_affected() != 1 {
            return Err(format!(
                "Topic {} disappeared during hash update",
                key.topic_id
            ));
        }
        Self::load_topic_activity(tx, key).await
    }

    pub async fn bubble_agent_hash(
        tx: &mut SqliteConnection,
        agent_id: &str,
    ) -> Result<(), String> {
        let root_hash = Self::compute_agent_root_hash(tx, agent_id).await?;
        let updated = sqlx::query(
            "UPDATE agents SET content_hash = ?
             WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL",
        )
        .bind(root_hash)
        .bind(agent_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if updated.rows_affected() != 1 {
            return Err(format!("Agent {agent_id} disappeared during hash update"));
        }
        Ok(())
    }

    pub async fn bubble_group_hash(
        tx: &mut SqliteConnection,
        group_id: &str,
    ) -> Result<(), String> {
        let root_hash = Self::compute_group_root_hash(tx, group_id).await?;
        let updated = sqlx::query(
            "UPDATE groups SET content_hash = ?
             WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL",
        )
        .bind(root_hash)
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if updated.rows_affected() != 1 {
            return Err(format!("Group {group_id} disappeared during hash update"));
        }
        Ok(())
    }

    /// Group 成员等 DTO 字段在业务事务中变化后，按统一 DTO 合同重算配置哈希与时钟。
    pub async fn recompute_group_config_hash(
        tx: &mut SqliteConnection,
        group_id: &str,
        updated_at: i64,
    ) -> Result<(), String> {
        let dto = SyncDtoLoader::load_group_dto(tx, group_id).await?;
        let config_hash = Self::compute_group_config_hash(&dto);
        let updated = sqlx::query(
            "UPDATE groups SET
                updated_at = CASE
                    WHEN config_hash IS NOT ? THEN ?
                    ELSE updated_at
                END,
                config_hash = ?
             WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL",
        )
        .bind(&config_hash)
        .bind(updated_at)
        .bind(&config_hash)
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if updated.rows_affected() != 1 {
            return Err(format!(
                "Group {group_id} disappeared during config hash update"
            ));
        }
        Ok(())
    }

    pub async fn bubble_from_topic(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<TopicActivityDto, String> {
        let activity = Self::bubble_topic_hash(tx, key).await?;

        if key.owner_type == "agent" {
            Self::bubble_agent_hash(tx, &key.owner_id).await?;
        } else if key.owner_type == "group" {
            Self::bubble_group_hash(tx, &key.owner_id).await?;
        } else {
            return Err(format!(
                "Topic {} has unsupported owner type {}",
                key.topic_id, key.owner_type
            ));
        }

        Ok(activity)
    }
}

struct SyncDtoLoader;

impl SyncDtoLoader {
    async fn load_agent_topic_dto(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<AgentTopicSyncDTO, String> {
        let row = sqlx::query(
            "SELECT topic_id, title, created_at, locked, unread, owner_id,
                    config_hash, updated_at FROM topics
             WHERE owner_type = 'agent' AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
        )
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        Ok(AgentTopicSyncDTO {
            id: row.try_get("topic_id").map_err(|error| {
                format!("Agent topic {} id decode failed: {error}", key.topic_id)
            })?,
            name: row.try_get("title").map_err(|error| {
                format!("Agent topic {} title decode failed: {error}", key.topic_id)
            })?,
            created_at: row.try_get("created_at").map_err(|error| {
                format!(
                    "Agent topic {} created_at decode failed: {error}",
                    key.topic_id
                )
            })?,
            locked: row.try_get::<i64, _>("locked").map_err(|error| {
                format!("Agent topic {} locked decode failed: {error}", key.topic_id)
            })? != 0,
            unread: row.try_get::<i64, _>("unread").map_err(|error| {
                format!("Agent topic {} unread decode failed: {error}", key.topic_id)
            })? != 0,
            owner_id: row.try_get("owner_id").map_err(|error| {
                format!("Agent topic {} owner decode failed: {error}", key.topic_id)
            })?,
            config_hash: row.try_get("config_hash").map_err(|error| {
                format!(
                    "Agent topic {} config hash decode failed: {error}",
                    key.topic_id
                )
            })?,
            updated_at: row.try_get("updated_at").map_err(|error| {
                format!(
                    "Agent topic {} updated_at decode failed: {error}",
                    key.topic_id
                )
            })?,
        })
    }

    async fn load_group_topic_dto(
        tx: &mut SqliteConnection,
        key: &TopicKey,
    ) -> Result<GroupTopicSyncDTO, String> {
        let row = sqlx::query(
            "SELECT topic_id, title, created_at, owner_id, config_hash, updated_at FROM topics
             WHERE owner_type = 'group' AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
        )
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        Ok(GroupTopicSyncDTO {
            id: row.try_get("topic_id").map_err(|error| {
                format!("Group topic {} id decode failed: {error}", key.topic_id)
            })?,
            name: row.try_get("title").map_err(|error| {
                format!("Group topic {} title decode failed: {error}", key.topic_id)
            })?,
            created_at: row.try_get("created_at").map_err(|error| {
                format!(
                    "Group topic {} created_at decode failed: {error}",
                    key.topic_id
                )
            })?,
            owner_id: row.try_get("owner_id").map_err(|error| {
                format!("Group topic {} owner decode failed: {error}", key.topic_id)
            })?,
            config_hash: row.try_get("config_hash").map_err(|error| {
                format!(
                    "Group topic {} config hash decode failed: {error}",
                    key.topic_id
                )
            })?,
            updated_at: row.try_get("updated_at").map_err(|error| {
                format!(
                    "Group topic {} updated_at decode failed: {error}",
                    key.topic_id
                )
            })?,
        })
    }

    async fn load_group_dto(
        tx: &mut SqliteConnection,
        group_id: &str,
    ) -> Result<GroupSyncDTO, String> {
        let row = sqlx::query(
            "SELECT name, mode, group_prompt, invite_prompt, use_unified_model, unified_model, tag_match_mode, member_tags, created_at
             FROM groups WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL",
        )
        .bind(group_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let members = Self::load_group_members(tx, group_id).await?;
        let member_tags_raw: String = row
            .try_get("member_tags")
            .map_err(|error| format!("Group {group_id} memberTags decode failed: {error}"))?;
        let member_tags = parse_member_tags(&member_tags_raw)
            .map_err(|error| format!("Group {group_id} memberTags JSON is invalid: {error}"))?;

        Ok(GroupSyncDTO {
            name: row
                .try_get("name")
                .map_err(|error| format!("Group {group_id} name decode failed: {error}"))?,
            members,
            mode: row
                .try_get("mode")
                .map_err(|error| format!("Group {group_id} mode decode failed: {error}"))?,
            member_tags: Some(member_tags),
            group_prompt: row
                .try_get("group_prompt")
                .map_err(|error| format!("Group {group_id} prompt decode failed: {error}"))?,
            invite_prompt: row.try_get("invite_prompt").map_err(|error| {
                format!("Group {group_id} invite prompt decode failed: {error}")
            })?,
            use_unified_model: row
                .try_get::<i64, _>("use_unified_model")
                .map_err(|error| {
                    format!("Group {group_id} unified model flag decode failed: {error}")
                })?
                != 0,
            unified_model: row.try_get("unified_model").map_err(|error| {
                format!("Group {group_id} unified model decode failed: {error}")
            })?,
            tag_match_mode: row.try_get("tag_match_mode").map_err(|error| {
                format!("Group {group_id} tag match mode decode failed: {error}")
            })?,
            created_at: row
                .try_get("created_at")
                .map_err(|error| format!("Group {group_id} created_at decode failed: {error}"))?,
        })
    }

    async fn load_group_members(
        tx: &mut SqliteConnection,
        group_id: &str,
    ) -> Result<Vec<String>, String> {
        let rows = sqlx::query(
            "SELECT agent_id FROM group_members WHERE group_id = ? ORDER BY sort_order",
        )
        .bind(group_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        rows.into_iter()
            .map(|row| {
                row.try_get("agent_id").map_err(|error| {
                    format!("Group {group_id} member agent id decode failed: {error}")
                })
            })
            .collect()
    }
}
