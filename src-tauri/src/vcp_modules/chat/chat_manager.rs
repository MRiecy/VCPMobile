use crate::vcp_modules::message_service;
use crate::vcp_modules::topic_types::{MessageKey, TopicActivityDto, TopicKey};
use serde::{Deserialize, Serialize};
use tauri::Manager;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Attachment {
    #[serde(default)]
    pub r#type: String,
    /// 物理存储路径：真理之源。用于后续超栈文件追踪，或跨端同步时的原始路径参考
    #[serde(default)]
    pub src: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(
        rename = "attachmentOrder",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub attachment_order: Option<i32>,

    // 平铺数据库中的核心附件字段
    #[serde(rename = "internalPath", default)]
    pub internal_path: String,
    #[serde(rename = "extractedText", skip_serializing_if = "Option::is_none")]
    pub extracted_text: Option<String>,
    #[serde(rename = "imageFrames", skip_serializing_if = "Option::is_none")]
    pub image_frames: Option<Vec<String>>,
    #[serde(rename = "thumbnailPath", skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<String>,
    #[serde(rename = "createdAt", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(
        rename = "hiddenInContext",
        default,
        skip_serializing_if = "is_false"
    )]
    pub hidden_in_context: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LiveReferenceMeta {
    #[serde(default)]
    pub ref_order: i32,
    pub display_name: String,
    #[serde(default)]
    pub source_path: String,
    #[serde(default)]
    pub live_source: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden_in_context: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ChatMessage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    #[serde(alias = "senderName")]
    pub name: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "String::is_empty")]
    pub content: String,
    #[serde(default)]
    pub timestamp: u64,
    #[serde(rename = "updatedAt", skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "isThinking")]
    #[serde(default)]
    pub is_thinking: Option<bool>,

    #[serde(rename = "agentId", skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(rename = "groupId", skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(rename = "topicId", skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(rename = "isGroupMessage", skip_serializing_if = "Option::is_none")]
    pub is_group_message: Option<bool>,
    #[serde(rename = "finishReason", skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,

    #[serde(
        rename = "remoteOrdinal",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub remote_ordinal: Option<i64>,

    #[serde(
        rename = "syncOrigin",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sync_origin: Option<String>,

    #[serde(
        rename = "liveReferences",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub live_references: Option<Vec<LiveReferenceMeta>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocks: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<crate::vcp_modules::pre_renderer::MessageShell>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

// --- 历史记录写操作逻辑 ---

#[tauri::command]
pub async fn append_single_message(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, crate::vcp_modules::db_manager::DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    message: ChatMessage,
) -> Result<message_service::MessageWriteResultDto, String> {
    message_service::append_single_message(
        app_handle,
        &db_state.pool,
        &owner_id,
        &owner_type,
        topic_id,
        message,
    )
    .await
}

#[tauri::command]
pub async fn patch_single_message(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, crate::vcp_modules::db_manager::DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    message: ChatMessage,
) -> Result<message_service::MessageWriteResultDto, String> {
    let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
    let edited_message_id = message.id.clone();
    let result = message_service::patch_single_message(
        app_handle.clone(),
        &db_state.pool,
        &owner_id,
        &owner_type,
        topic_id,
        message,
        false,
    )
    .await?;
    // The committed identity also covers narration admitted during rendering.
    if let Err(error) = crate::vcp_modules::chat::voice_service::stop_bubble_for_messages(
        &app_handle,
        &key,
        std::slice::from_ref(&edited_message_id),
    )
    .await
    {
        log::warn!("[ChatManager] Message edit committed; narration cleanup failed: {error}");
    }
    if let Some(turns) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
    {
        turns.notify_history_changed(&key);
    }
    Ok(result)
}

#[tauri::command]
pub async fn delete_messages(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, crate::vcp_modules::db_manager::DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    msg_ids: Vec<String>,
) -> Result<TopicActivityDto, String> {
    let key = TopicKey::new(owner_type, owner_id, &topic_id);
    let hub_tracking = crate::vcp_modules::hub::ports::HubMutationPort::is_tracking_enabled(&app_handle);
    let result =
        message_service::delete_messages_with_outbox(&db_state, &key, msg_ids, None, hub_tracking)
            .await?;
    crate::vcp_modules::hub::ports::HubMutationPort::notify_if_recorded(&app_handle, hub_tracking);
    if let Err(error) = crate::vcp_modules::chat::voice_service::stop_bubble_for_messages(
        &app_handle,
        &key,
        &result.deleted_ids,
    )
    .await
    {
        log::warn!("[ChatManager] Deleted messages committed; narration cleanup failed: {error}");
    }
    if !result.deleted_ids.is_empty() {
        if let Some(turns) =
            app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
        {
            turns.notify_history_changed(&key);
        }
    }
    for msg_id in &result.active_ids {
        crate::vcp_modules::vcp_client::discard_deleted_generation(
            &app_handle,
            &MessageKey::new(key.clone(), msg_id),
        )
        .await;
    }
    Ok(TopicActivityDto {
        msg_count: result.msg_count,
        updated_at: result.topic_updated_at,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditResendResultDto {
    #[serde(flatten)]
    persisted: message_service::MessageWriteResultDto,
    msg_count: i32,
}

#[tauri::command]
pub async fn edit_resend_message(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, crate::vcp_modules::db_manager::DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    message: ChatMessage,
) -> Result<EditResendResultDto, String> {
    let key = TopicKey::new(owner_type, owner_id, topic_id);
    let (persisted, deletion) =
        message_service::edit_resend_message(&app_handle, &db_state, &key, message).await?;
    finish_history_truncation(&app_handle, &key, &deletion).await;
    Ok(EditResendResultDto {
        persisted,
        msg_count: deletion.msg_count,
    })
}

#[tauri::command]
pub async fn truncate_history_after_message(
    app_handle: tauri::AppHandle,
    db_state: tauri::State<'_, crate::vcp_modules::db_manager::DbState>,
    owner_id: String,
    owner_type: String,
    topic_id: String,
    anchor_message_id: String,
) -> Result<TopicActivityDto, String> {
    let key = TopicKey::new(owner_type, owner_id, &topic_id);
    let hub_tracking = crate::vcp_modules::hub::ports::HubMutationPort::is_tracking_enabled(&app_handle);
    let deletion = message_service::truncate_history_after_message_with_outbox(
        &db_state,
        &key,
        &anchor_message_id,
        hub_tracking,
    )
    .await?;
    crate::vcp_modules::hub::ports::HubMutationPort::notify_if_recorded(&app_handle, hub_tracking);
    finish_history_truncation(&app_handle, &key, &deletion).await;
    Ok(TopicActivityDto {
        msg_count: deletion.msg_count,
        updated_at: deletion.topic_updated_at,
    })
}

async fn finish_history_truncation(
    app_handle: &tauri::AppHandle,
    key: &TopicKey,
    deletion: &message_service::MessageDeletionResult,
) {
    if let Err(error) = crate::vcp_modules::chat::voice_service::stop_bubble_for_messages(
        app_handle,
        key,
        &deletion.deleted_ids,
    )
    .await
    {
        log::warn!("[ChatManager] History truncation committed; narration cleanup failed: {error}");
    }
    if !deletion.deleted_ids.is_empty() {
        if let Some(turns) =
            app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
        {
            turns.cancel(key);
        }
    }
    for msg_id in &deletion.active_ids {
        crate::vcp_modules::vcp_client::discard_deleted_generation(
            app_handle,
            &MessageKey::new(key.clone(), msg_id),
        )
        .await;
    }
}
