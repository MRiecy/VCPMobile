use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerKey {
    pub owner_type: String,
    pub owner_id: String,
}

impl OwnerKey {
    pub fn new(owner_type: impl Into<String>, owner_id: impl Into<String>) -> Self {
        Self {
            owner_type: owner_type.into(),
            owner_id: owner_id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicKey {
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
}

impl TopicKey {
    pub fn new(
        owner_type: impl Into<String>,
        owner_id: impl Into<String>,
        topic_id: impl Into<String>,
    ) -> Self {
        Self {
            owner_type: owner_type.into(),
            owner_id: owner_id.into(),
            topic_id: topic_id.into(),
        }
    }

    pub fn is_valid(&self) -> bool {
        matches!(self.owner_type.as_str(), "agent" | "group")
            && !self.owner_id.is_empty()
            && !self.topic_id.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageKey {
    pub topic: TopicKey,
    pub msg_id: String,
}

impl MessageKey {
    pub fn new(topic: TopicKey, msg_id: impl Into<String>) -> Self {
        Self {
            topic,
            msg_id: msg_id.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicActivityDto {
    pub msg_count: i32,
    pub updated_at: i64,
}

pub fn resolve_topic_activity_updated_at(
    topic_updated_at: i64,
    last_message_updated_at: i64,
    created_at: i64,
) -> i64 {
    let topic_activity = if topic_updated_at > 0 {
        topic_updated_at
    } else {
        created_at
    };
    if last_message_updated_at > 0 {
        topic_activity.max(last_message_updated_at)
    } else {
        topic_activity
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Topic {
    pub id: String,
    pub name: String,
    #[serde(rename = "createdAt", default)]
    pub created_at: i64,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub unread: bool,
    #[serde(rename = "unreadCount", default)]
    pub unread_count: i32,
    #[serde(rename = "msgCount", default)]
    pub msg_count: i32,
    #[serde(rename = "ownerId")]
    pub owner_id: String,
    #[serde(rename = "ownerType")]
    pub owner_type: String,
}

/// Recompute `topics.msg_count` and `last_message_updated_at` in SQLite.
/// Uses `SUM(CASE ...)` so synced and local-only counts stay exact.
pub(crate) async fn recompute_topic_activity(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE topics
         SET
             msg_count = CASE
                 WHEN remote_msg_count IS NOT NULL THEN MAX(
                     0,
                     remote_msg_count
                     + COALESCE((
                         SELECT SUM(CASE WHEN m.sync_origin = 'local' AND m.remote_ordinal IS NULL AND m.deleted_at IS NULL THEN 1 ELSE 0 END)
                         FROM messages m
                         WHERE m.owner_type = topics.owner_type
                           AND m.owner_id = topics.owner_id
                           AND m.topic_id = topics.topic_id
                     ), 0)
                     - COALESCE((
                         SELECT SUM(CASE WHEN m.remote_ordinal IS NOT NULL AND m.deleted_at IS NOT NULL THEN 1 ELSE 0 END)
                         FROM messages m
                         WHERE m.owner_type = topics.owner_type
                           AND m.owner_id = topics.owner_id
                           AND m.topic_id = topics.topic_id
                     ), 0)
                 )
                 ELSE COALESCE((
                     SELECT COUNT(*)
                     FROM messages m
                     WHERE m.owner_type = topics.owner_type
                       AND m.owner_id = topics.owner_id
                       AND m.topic_id = topics.topic_id
                       AND m.deleted_at IS NULL
                 ), 0)
             END,
             last_message_updated_at = MAX(
                 COALESCE((
                     SELECT MAX(m.updated_at)
                     FROM messages m
                     WHERE m.owner_type = topics.owner_type
                       AND m.owner_id = topics.owner_id
                       AND m.topic_id = topics.topic_id
                       AND m.deleted_at IS NULL
                 ), 0),
                 remote_last_message_at
             )
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("重算话题计数失败 ({}): {e}", key.topic_id))?;
    Ok(())
}

pub(crate) async fn load_topic_activity(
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
    let last_message_updated_at: i64 = row.try_get("last_message_updated_at").map_err(|error| {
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

pub(crate) async fn refresh_topic_activity(
    tx: &mut SqliteConnection,
    key: &TopicKey,
) -> Result<TopicActivityDto, String> {
    recompute_topic_activity(tx, key).await?;
    load_topic_activity(tx, key).await
}
