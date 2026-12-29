use crate::vcp_modules::agent_service;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_service;
use crate::vcp_modules::sync::sync_transfer::SyncHttpClient;
use crate::vcp_modules::sync_dto::{AgentSyncDTO, AttachmentSyncDTO, GroupSyncDTO, MessageSyncDTO};
use crate::vcp_modules::sync_error::{
    decode_wire_sync_error, encode_http_sync_error_body, encode_local_sync_error,
    encode_wire_sync_error, SyncErrorStage,
};
use crate::vcp_modules::sync_hash::HashAggregator;
use crate::vcp_modules::sync_types::{
    AvatarOwnerType, AvatarPushResponse, EntityPushData, EntityPushItem, EntityPushRequest,
    EntityPushResponse, EntitySelector, MessageDeleteDecision, MessagePushResponseFrame, OwnerType,
};
use crate::vcp_modules::topic_types::TopicKey;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use sqlx::{Row, Sqlite, Transaction};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use tauri::{AppHandle, Manager, Runtime};

const MAX_MESSAGE_ACK_BYTES: usize = 32 * 1024 * 1024;
const MESSAGE_REQUEST_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const MESSAGE_PAGE_SIZE: usize = 100;
const MAX_CONTROL_RESPONSE_BYTES: usize = 1024 * 1024;
const OWNER_PUSH_IDEMPOTENCY_DOMAIN: &[u8] = b"VCPMobileSync.OwnerPush.Idempotency.v1";

async fn read_response_limited(
    response: crate::vcp_modules::sync::sync_transfer::SyncResponse,
    max_bytes: usize,
    operation: &str,
    stage: SyncErrorStage,
) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(encode_local_sync_error(
            "RESPONSE_TOO_LARGE",
            stage,
            &format!("{operation} response exceeds {max_bytes} bytes"),
            Vec::new(),
        ));
    }
    let status = response.status();
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            encode_local_sync_error(
                "HTTP_TRANSPORT_FAILED",
                stage,
                &format!("{operation} response read failed: {error}"),
                Vec::new(),
            )
        })?;
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(encode_local_sync_error(
                "RESPONSE_TOO_LARGE",
                stage,
                &format!("{operation} response exceeds {max_bytes} bytes"),
                Vec::new(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

fn canonical_sha256(value: &str) -> Option<String> {
    let normalized = value.to_ascii_lowercase();
    crate::vcp_modules::infra::utils::is_valid_cas_hash(&normalized).then_some(normalized)
}

async fn parse_json_response<T: DeserializeOwned>(
    response: crate::vcp_modules::sync::sync_transfer::SyncResponse,
    operation: &str,
    stage: SyncErrorStage,
) -> Result<T, String> {
    let (status, bytes) =
        read_response_limited(response, MAX_CONTROL_RESPONSE_BYTES, operation, stage).await?;
    let response_body = String::from_utf8_lossy(&bytes);
    if !status.is_success() {
        return match encode_http_sync_error_body(&bytes) {
            Ok(Some(encoded)) => Err(encoded),
            Ok(None) => Err(protocol_error(
                stage,
                format!(
                    "{operation} failed with HTTP {status} without a Wire 1.5 error object; body={response_body}"
                ),
            )),
            Err(error) => Err(protocol_error(
                stage,
                format!(
                    "{operation} returned an invalid Wire 1.5 error: {error}; body={response_body}"
                ),
            )),
        };
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        protocol_error(
            stage,
            format!("{operation} returned invalid JSON: {error}; body={response_body}"),
        )
    })
}

fn http_transport_error(operation: &str, stage: SyncErrorStage, error: &reqwest::Error) -> String {
    encode_local_sync_error(
        "HTTP_TRANSPORT_FAILED",
        stage,
        &format!("{operation} failed: {error}"),
        Vec::new(),
    )
}

fn protocol_error(stage: SyncErrorStage, message: impl AsRef<str>) -> String {
    encode_local_sync_error("SYNC_PROTOCOL_INVALID", stage, message.as_ref(), Vec::new())
}

fn ensure_protocol_error(error: String, stage: SyncErrorStage) -> String {
    if decode_wire_sync_error(&error).is_some() {
        error
    } else {
        protocol_error(stage, error)
    }
}

/// 批量 Push 单 topic 处理结果
pub struct PushBatchResult {
    pub topic: TopicKey,
    pub success: bool,
    pub error: Option<String>,
}

pub struct MessagePushSelection {
    pub topic: TopicKey,
    pub message_ids: Vec<String>,
    pub deleted_messages: Vec<MessageDeleteDecision>,
}

struct SerializedTopicMessages {
    line: Vec<u8>,
}

fn parse_message_push_results(
    bytes: &[u8],
    expected_topics: &[TopicKey],
) -> Result<Vec<PushBatchResult>, String> {
    let response_text = std::str::from_utf8(bytes)
        .map_err(|error| format!("Batch push response is not UTF-8: {error}"))?;
    let expected = expected_topics.iter().cloned().collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    let mut results = Vec::with_capacity(expected.len());
    for raw_line in response_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let frame: MessagePushResponseFrame = serde_json::from_str(line)
            .map_err(|error| format!("Batch push response contains malformed NDJSON: {error}"))?;
        let (owner_type, owner_id, topic_id, success, wire_error) = match frame {
            MessagePushResponseFrame::StreamError { error } => {
                return Err(encode_wire_sync_error(&error)?);
            }
            MessagePushResponseFrame::Topic {
                owner_type,
                owner_id,
                topic_id,
                ok,
                error,
            } => (owner_type, owner_id, topic_id, ok, error),
        };
        if owner_id.is_empty() || topic_id.is_empty() {
            return Err("Batch push response requires complete topic identity".to_string());
        }
        let topic = TopicKey::new(owner_type.as_str(), &owner_id, &topic_id);
        if !expected.contains(&topic) {
            return Err(format!(
                "Batch push response contains unexpected topic {topic_id}"
            ));
        }
        if !seen.insert(topic.clone()) {
            return Err(format!(
                "Batch push response contains duplicate topic {topic_id}"
            ));
        }
        let error = wire_error
            .as_ref()
            .map(encode_wire_sync_error)
            .transpose()
            .map_err(|parse_error| {
                format!("Batch push result for {topic_id} has invalid error: {parse_error}")
            })?;
        if !success && error.is_none() {
            return Err(format!(
                "Failed batch push result for {topic_id} requires an error message"
            ));
        }
        if success && error.is_some() {
            return Err(format!(
                "Successful batch push result for {topic_id} must not contain an error"
            ));
        }
        results.push(PushBatchResult {
            topic,
            success,
            error,
        });
    }

    if seen != expected {
        let mut missing = expected.difference(&seen).cloned().collect::<Vec<_>>();
        missing.sort();
        return Err(format!("Batch push response is missing topics {missing:?}"));
    }
    Ok(results)
}

async fn send_message_chunk(
    client: &SyncHttpClient,
    http_url: &str,
    sync_token: &str,
    body: Vec<u8>,
    expected_topics: &[TopicKey],
) -> Result<Vec<PushBatchResult>, String> {
    let url = format!("{}/api/mobile-sync/messages/push", http_url);
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", sync_token))
        .header("Content-Type", "application/x-ndjson")
        .body(body)
        .send()
        .await
        .map_err(|error| {
            http_transport_error("Batch push request", SyncErrorStage::Messages, &error)
        })?;
    let (status, bytes) = read_response_limited(
        response,
        MAX_MESSAGE_ACK_BYTES,
        "Batch push",
        SyncErrorStage::Messages,
    )
    .await?;
    if !status.is_success() {
        let response_body = String::from_utf8_lossy(&bytes);
        return match encode_http_sync_error_body(&bytes) {
            Ok(Some(encoded)) => Err(encoded),
            Ok(None) => Err(protocol_error(
                SyncErrorStage::Messages,
                format!(
                    "Batch push messages failed with HTTP {status} without a Wire 1.5 error object; body={response_body}"
                ),
            )),
            Err(error) => Err(protocol_error(
                SyncErrorStage::Messages,
                format!(
                    "Batch push messages returned an invalid Wire 1.5 error: {error}; body={response_body}"
                ),
            )),
        };
    }

    parse_message_push_results(&bytes, expected_topics)
        .map_err(|error| ensure_protocol_error(error, SyncErrorStage::Messages))
}

async fn send_entity_items(
    client: &SyncHttpClient,
    http_url: &str,
    sync_token: &str,
    items: Vec<EntityPushItem>,
    idempotency_key: Option<String>,
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    let mut expected = HashSet::new();
    for item in &items {
        if !item.is_consistent() {
            return Err("Entity push item has mismatched identity and DTO type".to_string());
        }
        let identity = item.selector();
        if !expected.insert(identity.clone()) {
            return Err(format!(
                "Entity push contains duplicate {}",
                identity.label()
            ));
        }
    }
    let response_stage = if expected
        .iter()
        .any(|item| matches!(item, EntitySelector::Topic { .. }))
    {
        SyncErrorStage::TopicMetadata
    } else {
        SyncErrorStage::OwnerMetadata
    };

    let body = serde_json::to_vec(&EntityPushRequest { items })
        .map_err(|error| format!("Entity push serialization failed: {error}"))?;
    if body.len() > 10 * 1024 * 1024 {
        return Err("Entity push request exceeds 10 MiB".to_string());
    }
    let mut request = client
        .post(format!("{http_url}/api/mobile-sync/entities/push"))
        .header("Authorization", format!("Bearer {sync_token}"))
        .header("Content-Type", "application/json");
    if let Some(key) = idempotency_key {
        request = request.header("x-idempotency-key", key);
    }
    let response = request
        .body(body)
        .send()
        .await
        .map_err(|error| http_transport_error("Entity push request", response_stage, &error))?;
    let (status, bytes) =
        read_response_limited(response, 10 * 1024 * 1024, "Entity push", response_stage).await?;
    if !status.is_success() {
        let response_body = String::from_utf8_lossy(&bytes);
        return match encode_http_sync_error_body(&bytes) {
            Ok(Some(encoded)) => Err(encoded),
            Ok(None) => Err(protocol_error(
                response_stage,
                format!(
                    "Entity push failed with HTTP {status} without a Wire 1.5 error object; body={response_body}"
                ),
            )),
            Err(error) => Err(protocol_error(
                response_stage,
                format!(
                    "Entity push returned an invalid Wire 1.5 error: {error}; body={response_body}"
                ),
            )),
        };
    }
    let response_body = String::from_utf8_lossy(&bytes);
    let response: EntityPushResponse = serde_json::from_slice(&bytes).map_err(|error| {
        protocol_error(
            response_stage,
            format!("Entity push returned invalid JSON: {error}; body={response_body}"),
        )
    })?;
    let mut seen = HashSet::new();
    for result in response.results {
        let (identity, ok, error) = result.into_parts();
        if !expected.contains(&identity) {
            return Err(format!(
                "Entity push returned unexpected {}",
                identity.label()
            ));
        }
        if !seen.insert(identity.clone()) {
            return Err(format!(
                "Entity push returned duplicate {}",
                identity.label()
            ));
        }
        match ok {
            true if error.is_none() => {}
            false => {
                let error = error
                    .as_ref()
                    .ok_or_else(|| {
                        format!("Entity push {} failure requires error", identity.label())
                    })
                    .and_then(encode_wire_sync_error)?;
                return Err(format!("Entity push {} failed: {error}", identity.label()));
            }
            true => {
                return Err(format!(
                    "Successful entity push {} must not contain error",
                    identity.label()
                ));
            }
        }
    }
    if seen != expected {
        let mut missing = expected.difference(&seen).cloned().collect::<Vec<_>>();
        missing.sort();
        return Err(format!("Entity push response is missing {missing:?}"));
    }
    Ok(())
}

async fn load_outbound_message_order(
    tx: &mut Transaction<'_, Sqlite>,
    key: &TopicKey,
    message_ids: &[String],
) -> Result<Vec<String>, String> {
    let mut ordered = Vec::<(i64, String)>::with_capacity(message_ids.len());
    for ids in message_ids.chunks(MESSAGE_PAGE_SIZE) {
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT timestamp, msg_id FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND deleted_at IS NULL AND msg_id IN ({placeholders})"
        );
        let mut query = sqlx::query_as::<_, (i64, String)>(sqlx::AssertSqlSafe(sql))
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id);
        for id in ids {
            query = query.bind(id);
        }
        let rows = query
            .fetch_all(&mut **tx)
            .await
            .map_err(|error| error.to_string())?;
        if rows.len() != ids.len() {
            return Err(encode_local_sync_error(
                "SYNC_SNAPSHOT_STALE",
                SyncErrorStage::Messages,
                "Selected upload messages changed after message diff",
                vec![key.topic_id.clone()],
            ));
        }
        ordered.extend(rows);
    }
    ordered.sort_unstable();
    Ok(ordered.into_iter().map(|(_, id)| id).collect())
}

async fn load_outbound_message_page(
    tx: &mut Transaction<'_, Sqlite>,
    key: &TopicKey,
    message_ids: &[String],
) -> Result<Vec<MessageSyncDTO>, String> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }
    let topic_id = &key.topic_id;
    let placeholders = vec!["?"; message_ids.len()].join(",");
    let sql = format!(
        "SELECT msg_id, role, name, agent_id, content, timestamp, is_group_message,
                group_id, finish_reason, content_hash, updated_at
         FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
           AND msg_id IN ({placeholders})"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(topic_id);
    for id in message_ids {
        query = query.bind(id);
    }
    let rows = query
        .fetch_all(&mut **tx)
        .await
        .map_err(|error| format!("Message page query failed for {topic_id}: {error}"))?;

    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let message_id: String = row
            .try_get("msg_id")
            .map_err(|error| format!("Message id decode failed for {topic_id}: {error}"))?;
        let role: String = row.try_get("role").map_err(|error| {
            format!("Message role decode failed for {topic_id}/{message_id}: {error}")
        })?;
        if message_id.is_empty() || role.is_empty() {
            return Err(format!(
                "Outbound message {topic_id}/{message_id} requires non-empty id and role"
            ));
        }
        let timestamp: i64 = row.try_get("timestamp").map_err(|error| {
            format!("Message timestamp decode failed for {topic_id}/{message_id}: {error}")
        })?;
        let timestamp = u64::try_from(timestamp)
            .map_err(|_| format!("Message {topic_id}/{message_id} has a negative timestamp"))?;
        let updated_at: i64 = row.try_get("updated_at").map_err(|error| {
            format!("Message update time decode failed for {topic_id}/{message_id}: {error}")
        })?;
        let updated_at = u64::try_from(updated_at)
            .map_err(|_| format!("Message {topic_id}/{message_id} has a negative update time"))?;
        // 桌面到手机允许缺失兼容标记，历史镜像列可能为空或为默认 false。
        // 上传必须按实际会话身份重建，不能因缺省把桌面需要的字段一起省略。
        let is_group_message = key.owner_type == "group";
        let content_hash: String = row.try_get("content_hash").map_err(|error| {
            format!("Message content hash decode failed for {topic_id}/{message_id}: {error}")
        })?;
        if canonical_sha256(&content_hash).as_deref() != Some(content_hash.as_str()) {
            return Err(format!(
                "Outbound message {topic_id}/{message_id} requires a lowercase 64-character contentHash"
            ));
        }
        messages.push(MessageSyncDTO {
            id: message_id,
            role,
            name: row
                .try_get("name")
                .map_err(|error| format!("Message name decode failed for {topic_id}: {error}"))?,
            content: row.try_get("content").map_err(|error| {
                format!("Message content decode failed for {topic_id}: {error}")
            })?,
            timestamp,
            updated_at,
            agent_id: row
                .try_get("agent_id")
                .map_err(|error| format!("Message agent decode failed for {topic_id}: {error}"))?,
            group_id: is_group_message.then(|| key.owner_id.clone()),
            topic_id: Some(topic_id.to_string()),
            is_group_message: Some(is_group_message),
            finish_reason: row.try_get("finish_reason").map_err(|error| {
                format!("Message finish reason decode failed for {topic_id}: {error}")
            })?,
            attachments: None,
            content_hash,
        });
    }

    // Sorting this selected page in memory keeps SQLite on the message-ID lookup.
    // The page boundaries already follow the same timestamp/ID order.
    messages.sort_unstable_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.id.cmp(&right.id))
    });

    if messages.is_empty() {
        return Ok(messages);
    }

    let placeholders = (0..messages.len())
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let attachment_query = format!(
        "SELECT ma.msg_id, ma.hash AS relation_hash, ma.display_name,
                a.hash AS stored_hash, a.mime_type, a.size,
                a.extracted_text, a.image_frames, a.created_at
         FROM message_attachments ma
         LEFT JOIN attachments a ON a.hash = ma.hash
         WHERE ma.owner_type = ? AND ma.owner_id = ? AND ma.topic_id = ?
           AND ma.msg_id IN ({placeholders})
         ORDER BY ma.msg_id, ma.attachment_order ASC"
    );
    let mut attachment_query = sqlx::query(sqlx::AssertSqlSafe(attachment_query))
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(topic_id);
    for message in &messages {
        attachment_query = attachment_query.bind(&message.id);
    }
    let attachment_rows = attachment_query
        .fetch_all(&mut **tx)
        .await
        .map_err(|error| format!("Message attachment page query failed for {topic_id}: {error}"))?;
    let message_ids = messages
        .iter()
        .map(|message| message.id.clone())
        .collect::<HashSet<_>>();
    let mut attachments_by_message = HashMap::new();
    for row in attachment_rows {
        let message_id: String = row
            .try_get("msg_id")
            .map_err(|error| format!("Attachment message id decode failed: {error}"))?;
        if !message_ids.contains(&message_id) {
            return Err(format!(
                "Attachment query returned unexpected message {topic_id}/{message_id}"
            ));
        }
        let relation_hash_raw: String = row.try_get("relation_hash").map_err(|error| {
            format!("Attachment hash decode failed for {topic_id}/{message_id}: {error}")
        })?;
        let relation_hash = canonical_sha256(&relation_hash_raw).ok_or_else(|| {
            format!("Attachment {relation_hash_raw} referenced by {topic_id}/{message_id} has an invalid hash")
        })?;
        let stored_hash: Option<String> = row.try_get("stored_hash").map_err(|error| {
            format!("Stored attachment hash decode failed for {relation_hash}: {error}")
        })?;
        if stored_hash.as_deref() != Some(relation_hash.as_str()) {
            return Err(format!(
                "Attachment {relation_hash} referenced by {topic_id}/{message_id} is missing locally"
            ));
        }
        let size: Option<i64> = row.try_get("size").map_err(|error| {
            format!("Attachment size decode failed for {relation_hash}: {error}")
        })?;
        let size = u64::try_from(
            size.ok_or_else(|| format!("Attachment {relation_hash} has no local size metadata"))?,
        )
        .map_err(|_| format!("Attachment {relation_hash} has a negative size"))?;
        // 兼容输出保留本机已有元数据；接收可缺省不意味着上传删除字段。
        // createdAt 来自本机表，imageFrames 无值时由 DTO 明确序列化为 null。
        let created_at: Option<i64> = row.try_get("created_at").map_err(|error| {
            format!("Attachment timestamp decode failed for {relation_hash}: {error}")
        })?;
        let created_at = created_at
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| format!("Attachment {relation_hash} has a negative timestamp"))
            })
            .transpose()?;
        let image_frames: Option<String> = row.try_get("image_frames").map_err(|error| {
            format!("Attachment frame decode failed for {relation_hash}: {error}")
        })?;
        let image_frames = image_frames
            .map(|value| {
                serde_json::from_str(&value).map_err(|error| {
                    format!("Attachment {relation_hash} has invalid image frames: {error}")
                })
            })
            .transpose()?;
        let extracted_text: Option<String> = row.try_get("extracted_text").map_err(|error| {
            format!("Attachment extracted text decode failed for {relation_hash}: {error}")
        })?;
        attachments_by_message
            .entry(message_id)
            .or_insert_with(Vec::new)
            .push(AttachmentSyncDTO {
                r#type: row
                    .try_get::<Option<String>, _>("mime_type")
                    .map_err(|error| {
                        format!("Attachment MIME decode failed for {relation_hash}: {error}")
                    })?
                    .ok_or_else(|| format!("Attachment {relation_hash} has no MIME metadata"))?,
                name: row.try_get("display_name").map_err(|error| {
                    format!("Attachment name decode failed for {relation_hash}: {error}")
                })?,
                size,
                hash: relation_hash,
                extracted_text,
                image_frames,
                created_at,
            });
    }
    for message in &mut messages {
        if let Some(attachments) = attachments_by_message.remove(&message.id) {
            message.attachments = Some(attachments);
        }
    }
    Ok(messages)
}

async fn serialize_topic_messages(
    tx: &mut Transaction<'_, Sqlite>,
    selection: &MessagePushSelection,
) -> Result<SerializedTopicMessages, String> {
    let key = &selection.topic;
    let topic_id = &key.topic_id;
    let owner_type = &key.owner_type;
    let owner_id = &key.owner_id;
    let mut line = Vec::new();
    line.write_all(br#"{"kind":"topic","topicId":"#)
        .map_err(|error| format!("Message push prefix failed for {topic_id}: {error}"))?;
    serde_json::to_writer(&mut line, topic_id)
        .map_err(|error| format!("Message push topic id serialization failed: {error}"))?;
    line.write_all(b",\"ownerType\":")
        .map_err(|error| format!("Message push owner prefix failed for {topic_id}: {error}"))?;
    serde_json::to_writer(&mut line, owner_type)
        .map_err(|error| format!("Message push owner type serialization failed: {error}"))?;
    line.write_all(b",\"ownerId\":")
        .map_err(|error| format!("Message push owner prefix failed for {topic_id}: {error}"))?;
    serde_json::to_writer(&mut line, owner_id)
        .map_err(|error| format!("Message push owner id serialization failed: {error}"))?;
    line.write_all(b",\"messages\":[")
        .map_err(|error| format!("Message push prefix failed for {topic_id}: {error}"))?;

    let ordered_ids = load_outbound_message_order(tx, key, &selection.message_ids).await?;
    let mut serialized_count = 0usize;
    for ids in ordered_ids.chunks(MESSAGE_PAGE_SIZE) {
        let page = load_outbound_message_page(tx, key, ids).await?;
        for message in page {
            if serialized_count > 0 {
                line.write_all(b",").map_err(|error| {
                    format!("Message push separator failed for {topic_id}: {error}")
                })?;
            }
            serde_json::to_writer(&mut line, &message).map_err(|error| {
                format!("Message push serialization failed for {topic_id}: {error}")
            })?;
            serialized_count = serialized_count
                .checked_add(1)
                .ok_or_else(|| "Message push count overflow".to_string())?;
        }
    }
    line.write_all(b"],\"deletedMessages\":[")
        .map_err(|error| format!("Message tombstone prefix failed for {topic_id}: {error}"))?;
    let mut tombstone_count = 0usize;
    for tombstone in &selection.deleted_messages {
        let message_id = &tombstone.msg_id;
        let deleted_at = tombstone.deleted_at;
        if tombstone_count > 0 {
            line.write_all(b",").map_err(|error| {
                format!("Message tombstone separator failed for {topic_id}: {error}")
            })?;
        }
        serde_json::to_writer(
            &mut line,
            &serde_json::json!({
                "msgId": &message_id,
                "deletedAt": deleted_at,
            }),
        )
        .map_err(|error| {
            format!(
                "Message push topic {topic_id} tombstone {} is invalid: {error}",
                message_id
            )
        })?;
        tombstone_count = tombstone_count
            .checked_add(1)
            .ok_or_else(|| "Message tombstone count overflow".to_string())?;
    }
    line.write_all(b"]}\n")
        .map_err(|error| format!("Message push suffix failed for {topic_id}: {error}"))?;
    Ok(SerializedTopicMessages { line })
}

pub struct PushExecutor;

async fn load_owner_push_version(
    pool: &sqlx::SqlitePool,
    owner_type: OwnerType,
    owner_id: &str,
    expected_config_hash: &str,
) -> Result<i64, String> {
    let query = match owner_type {
        OwnerType::Agent => {
            "SELECT config_hash, updated_at FROM agents
             WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL"
        }
        OwnerType::Group => {
            "SELECT config_hash, updated_at FROM groups
             WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL"
        }
    };
    let (stored_config_hash, updated_at): (String, i64) = sqlx::query_as(query)
        .bind(owner_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| {
            format!("Owner push version query failed for {owner_type}/{owner_id}: {error}")
        })?
        .ok_or_else(|| format!("Owner {owner_type}/{owner_id} is unavailable for push"))?;
    if stored_config_hash != expected_config_hash {
        return Err(format!(
            "Owner {owner_type}/{owner_id} changed while preparing its push snapshot"
        ));
    }
    if updated_at < 0 {
        return Err(format!(
            "Owner {owner_type}/{owner_id} has an invalid negative update version"
        ));
    }
    Ok(updated_at)
}

impl PushExecutor {
    pub async fn push_agent<R: Runtime>(
        app: &AppHandle<R>,
        client: &SyncHttpClient,
        http_url: &str,
        sync_token: &str,
        agent_id: &str,
    ) -> Result<(), String> {
        let config =
            agent_service::read_agent_config_internal(app, &app.state(), agent_id, None).await?;
        let dto = AgentSyncDTO::from(&config);
        let config_hash = HashAggregator::compute_agent_config_hash(&dto);
        let db = app.state::<DbState>();
        let config_updated_at =
            load_owner_push_version(&db.pool, OwnerType::Agent, agent_id, &config_hash).await?;

        let idempotency_key = generate_owner_push_idempotency_key(
            OwnerType::Agent,
            agent_id,
            &config_hash,
            config_updated_at,
        );
        send_entity_items(
            client,
            http_url,
            sync_token,
            vec![EntityPushItem::Owner {
                owner_type: OwnerType::Agent,
                owner_id: agent_id.to_string(),
                data: EntityPushData::Agent(dto),
            }],
            Some(idempotency_key),
        )
        .await
    }

    pub async fn push_group<R: Runtime>(
        app: &AppHandle<R>,
        client: &SyncHttpClient,
        http_url: &str,
        sync_token: &str,
        group_id: &str,
    ) -> Result<(), String> {
        let config =
            group_service::read_group_config(app.clone(), app.state(), group_id.to_string())
                .await?;
        let dto = GroupSyncDTO::from(&config);
        let config_hash = HashAggregator::compute_group_config_hash(&dto);
        let db = app.state::<DbState>();
        let config_updated_at =
            load_owner_push_version(&db.pool, OwnerType::Group, group_id, &config_hash).await?;

        let idempotency_key = generate_owner_push_idempotency_key(
            OwnerType::Group,
            group_id,
            &config_hash,
            config_updated_at,
        );
        send_entity_items(
            client,
            http_url,
            sync_token,
            vec![EntityPushItem::Owner {
                owner_type: OwnerType::Group,
                owner_id: group_id.to_string(),
                data: EntityPushData::Group(dto),
            }],
            Some(idempotency_key),
        )
        .await
    }

    /// 批量 Push 实体 (Agent/Group/Topic)
    pub async fn push_entities_batch<R: Runtime>(
        _app: &AppHandle<R>,
        client: &SyncHttpClient,
        http_url: &str,
        sync_token: &str,
        items: Vec<EntityPushItem>,
    ) -> Result<(), String> {
        send_entity_items(client, http_url, sync_token, items, None).await
    }

    pub async fn push_avatar<R: Runtime>(
        app: &AppHandle<R>,
        client: &SyncHttpClient,
        http_url: &str,
        sync_token: &str,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<(), String> {
        if !crate::vcp_modules::sync_types::is_valid_avatar_owner(owner_type, owner_id) {
            return Err(format!("Invalid avatar owner {owner_type}/{owner_id}"));
        }
        let db = app.state::<DbState>();

        let parent_is_live = match owner_type {
            "agent" => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL)",
            )
            .bind(owner_id)
            .fetch_one(&db.pool)
            .await
            .map_err(|error| format!("Push avatar owner lookup failed: {error}"))?,
            "group" => sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM groups WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL)",
            )
            .bind(owner_id)
            .fetch_one(&db.pool)
            .await
            .map_err(|error| format!("Push avatar owner lookup failed: {error}"))?,
            "user" => true,
            _ => false,
        };
        if !parent_is_live {
            return Err(format!(
                "Avatar owner {owner_type}/{owner_id} is missing or deleted"
            ));
        }

        let image_size: Option<i64> = sqlx::query_scalar(
            "SELECT LENGTH(image_data) FROM avatars
             WHERE owner_id = ? AND owner_type = ? AND deleted_at IS NULL",
        )
        .bind(owner_id)
        .bind(owner_type)
        .fetch_optional(&db.pool)
        .await
        .map_err(|error| {
            format!("Push avatar {owner_type}/{owner_id} size lookup failed: {error}")
        })?;
        let image_size = image_size.ok_or_else(|| {
            format!("Avatar {owner_type}/{owner_id} is missing from the local database")
        })?;
        let image_size = usize::try_from(image_size)
            .map_err(|_| format!("Avatar {owner_type}/{owner_id} has an invalid image size"))?;
        if image_size > crate::vcp_modules::avatar_service::MAX_AVATAR_BYTES {
            return Err(format!(
                "Avatar {owner_type}/{owner_id} exceeds the {}-byte upload limit",
                crate::vcp_modules::avatar_service::MAX_AVATAR_BYTES
            ));
        }

        let row = sqlx::query(
            "SELECT image_data, mime_type FROM avatars
             WHERE owner_id = ? AND owner_type = ? AND deleted_at IS NULL",
        )
        .bind(owner_id)
        .bind(owner_type)
        .fetch_optional(&db.pool)
        .await
        .map_err(|e| e.to_string())?;

        let r = row.ok_or_else(|| {
            format!("Avatar {owner_type}/{owner_id} is missing from the local database")
        })?;
        let image_data: Vec<u8> = r.try_get("image_data").map_err(|error| {
            format!("Avatar {owner_type}/{owner_id} image decode failed: {error}")
        })?;
        let mime_type: String = r.try_get("mime_type").map_err(|error| {
            format!("Avatar {owner_type}/{owner_id} MIME decode failed: {error}")
        })?;

        let url = format!(
            "{}/api/mobile-sync/avatars/push?ownerType={}&ownerId={}",
            http_url, owner_type, owner_id
        );
        let response = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", sync_token))
            .header("Content-Type", mime_type)
            .body(image_data)
            .send()
            .await
            .map_err(|error| {
                http_transport_error(
                    &format!("Push avatar {owner_type}/{owner_id}"),
                    SyncErrorStage::OwnerMetadata,
                    &error,
                )
            })?;
        let body: AvatarPushResponse =
            parse_json_response(response, "Push avatar", SyncErrorStage::OwnerMetadata).await?;
        let expected_owner_type = AvatarOwnerType::try_from(owner_type)
            .map_err(|_| format!("Invalid avatar owner type {owner_type}"))?;
        if !body.ok || body.owner_type != expected_owner_type || body.owner_id != owner_id {
            return Err(protocol_error(
                SyncErrorStage::OwnerMetadata,
                format!("Push avatar response identity mismatch for {owner_type}/{owner_id}"),
            ));
        }

        Ok(())
    }

    /// 批量 Push — 一次 HTTP 请求推送多个 topic 的消息
    ///
    /// 手机端批量加载消息 → POST /messages/push (NDJSON)。附件仅随消息
    /// 传输元数据与内容 Hash，二进制 CAS 始终保留在本机。
    ///
    /// 返回每个 topic 的处理结果。
    pub async fn push_messages_batch<R: Runtime>(
        app: &AppHandle<R>,
        client: &SyncHttpClient,
        http_url: &str,
        sync_token: &str,
        selections: &[MessagePushSelection],
    ) -> Result<Vec<PushBatchResult>, String> {
        if selections.is_empty() {
            return Ok(Vec::new());
        }
        let requested_topics = selections
            .iter()
            .map(|item| &item.topic)
            .collect::<HashSet<_>>();
        if requested_topics.len() != selections.len()
            || requested_topics.iter().any(|topic| !topic.is_valid())
        {
            return Err("Message push topics must have unique valid identities".to_string());
        }

        let db = app.state::<DbState>();
        let mut results = Vec::new();
        let mut request_body = Vec::new();
        let mut request_topics = Vec::new();

        // Only the exact diff selection is read, in the original timestamp/message-ID order.
        for selection in selections {
            let key = &selection.topic;
            let topic_id = &key.topic_id;
            let mut read_tx =
                db.pool.begin().await.map_err(|error| {
                    format!("Message push snapshot failed for {topic_id}: {error}")
                })?;
            let topic_exists = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM topics
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL)",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .fetch_one(&mut *read_tx)
            .await
            .map_err(|error| format!("Message push topic query failed: {error}"))?;
            if !topic_exists {
                return Err(format!("Message push topic {topic_id} is missing locally"));
            }
            let serialized = serialize_topic_messages(&mut read_tx, selection).await?;
            read_tx.commit().await.map_err(|error| {
                format!("Message push snapshot close failed for {topic_id}: {error}")
            })?;
            let line = serialized.line;
            if !request_body.is_empty()
                && request_body.len().saturating_add(line.len()) > MESSAGE_REQUEST_CHUNK_BYTES
            {
                let chunk_results = send_message_chunk(
                    client,
                    http_url,
                    sync_token,
                    std::mem::take(&mut request_body),
                    &request_topics,
                )
                .await?;
                results.extend(chunk_results);
                request_topics.clear();
            }
            if request_body.is_empty() {
                request_body = line;
            } else {
                request_body.extend_from_slice(&line);
            }
            request_topics.push(key.clone());
            if request_body.len() >= MESSAGE_REQUEST_CHUNK_BYTES {
                let chunk_results = send_message_chunk(
                    client,
                    http_url,
                    sync_token,
                    std::mem::take(&mut request_body),
                    &request_topics,
                )
                .await?;
                results.extend(chunk_results);
                request_topics.clear();
            }
        }

        if !request_body.is_empty() {
            let chunk_results =
                send_message_chunk(client, http_url, sync_token, request_body, &request_topics)
                    .await?;
            results.extend(chunk_results);
        }

        // Online WebSocket notifications remain a latency optimization. The acknowledged Topic
        // push carries the same tombstones, so deletions made while disconnected still converge.
        let ok_count = results.iter().filter(|r| r.success).count();
        log::info!(
            "[PushExecutor] Batch push completed: {}/{} topics",
            ok_count,
            selections.len()
        );
        Ok(results)
    }
}

fn generate_owner_push_idempotency_key(
    owner_type: OwnerType,
    owner_id: &str,
    config_hash: &str,
    config_updated_at: i64,
) -> String {
    let owner_type = owner_type.as_str();
    let version = config_updated_at.to_be_bytes();
    let mut hasher = Sha256::new();
    hasher.update(OWNER_PUSH_IDEMPOTENCY_DOMAIN);
    for field in [
        owner_type.as_bytes(),
        owner_id.as_bytes(),
        config_hash.as_bytes(),
        version.as_slice(),
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    crate::vcp_modules::infra::utils::finalize_sha256_hex(hasher)
}
