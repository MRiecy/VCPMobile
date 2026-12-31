//! VChat Hub wire DTOs and status/progress snapshots.
//!
//! External `/hub/*` and `/ws-hub` field names are aligned with
//! `rust_mobile_hub` (`Step 1` protocolVersion = 1).

use crate::vcp_modules::topic_types::TopicKey;
use serde::{Deserialize, Serialize};

pub const HUB_PROTOCOL_VERSION: u32 = 1;

// ============================================================================
// External `/hub/*` & `/ws-hub` Wire DTOs
// ============================================================================

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HubErrorEnvelope {
    pub error: HubErrorBody,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HubErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, rename = "missingHashes")]
    pub missing_hashes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubHealthResponse {
    pub ok: bool,
    #[serde(default)]
    pub protocol_version: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubInfoResponse {
    #[serde(default)]
    pub hub_epoch: String,
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub latest_seq: i64,
    #[serde(default)]
    pub cds_ready: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOwnerDto {
    pub owner_type: String,
    pub owner_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub owner_mode: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub deleted_at: Option<i64>,
    #[serde(default)]
    pub change_seq: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicDto {
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub unread: Option<bool>,
    #[serde(default)]
    pub msg_count: i64,
    #[serde(default)]
    pub last_message_at: i64,
    #[serde(default)]
    pub change_seq: i64,
    #[serde(default)]
    pub message_change_seq: i64,
    #[serde(default)]
    pub hub_epoch: String,
    #[serde(default)]
    pub history_reset_seq: i64,
    #[serde(default)]
    pub is_archived: bool,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub deleted_at: Option<i64>,
}

impl HubTopicDto {
    pub fn key(&self) -> TopicKey {
        TopicKey::new(&self.owner_type, &self.owner_id, &self.topic_id)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAvatarMetaDto {
    pub owner_type: String,
    pub owner_id: String,
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub deleted_at: Option<i64>,
    #[serde(default)]
    pub change_seq: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubBootstrapResponse {
    pub hub_epoch: String,
    pub latest_seq: i64,
    #[serde(default)]
    pub owners: Vec<HubOwnerDto>,
    #[serde(default)]
    pub topics: Vec<HubTopicDto>,
    #[serde(default)]
    pub avatars: Vec<HubAvatarMetaDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubChangesResponse {
    pub hub_epoch: String,
    pub latest_seq: i64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub owners: Vec<HubOwnerDto>,
    #[serde(default)]
    pub topics: Vec<HubTopicDto>,
    #[serde(default)]
    pub avatars: Vec<HubAvatarMetaDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAttachmentDto {
    pub hash: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub mime_type: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub hidden_in_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveReferenceDto {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source_path: String,
    #[serde(default = "default_live_source")]
    pub live_source: String,
    #[serde(default)]
    pub hidden_in_context: bool,
}

fn default_live_source() -> String {
    "note".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubMessageDto {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub speaker_agent_id: Option<String>,
    #[serde(default)]
    pub is_group_message: bool,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub finish_reason: Option<String>,
    pub remote_ordinal: i64,
    #[serde(default)]
    pub content_hash: String,
    #[serde(default)]
    pub attachments: Vec<HubAttachmentDto>,
    #[serde(default)]
    pub live_references: Vec<HubLiveReferenceDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicMessagesResponse {
    #[serde(default)]
    pub hub_epoch: String,
    #[serde(default)]
    pub history_reset_seq: i64,
    #[serde(default)]
    pub remote_msg_count: i64,
    #[serde(default)]
    pub topic_seq: i64,
    #[serde(default)]
    pub range_start: Option<i64>,
    #[serde(default)]
    pub range_end: Option<i64>,
    #[serde(default)]
    pub messages: Vec<HubMessageDto>,
    #[serde(default)]
    pub deleted_ids: Vec<String>,
    #[serde(default)]
    pub history_reset: bool,
    #[serde(default)]
    pub too_many_changes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSearchCursor {
    pub before_timestamp: i64,
    pub before_owner_type: String,
    pub before_owner_id: String,
    pub before_topic_id: String,
    pub before_message_id: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSearchRequest {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<HubSearchCursor>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSearchItem {
    pub msg_id: String,
    pub topic_id: String,
    pub role: String,
    #[serde(default)]
    pub speaker_name: Option<String>,
    pub timestamp: i64,
    pub topic_title: String,
    pub owner_id: String,
    pub owner_type: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSearchResponse {
    #[serde(default)]
    pub items: Vec<HubSearchItem>,
    #[serde(default)]
    pub total: Option<i64>,
    #[serde(default)]
    pub next_cursor: Option<HubSearchCursor>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubBulkTopicTarget {
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubBulkRequest {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<HubBulkTopicTarget>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubBulkFrame {
    #[serde(rename_all = "camelCase")]
    TopicStart {
        owner_type: String,
        owner_id: String,
        topic_id: String,
        #[serde(default)]
        incremental: bool,
        #[serde(default)]
        hub_epoch: String,
        #[serde(default)]
        history_reset_seq: i64,
        #[serde(default)]
        topic_seq: i64,
        #[serde(default)]
        remote_msg_count: i64,
    },
    Message(HubMessageDto),
    #[serde(rename_all = "camelCase")]
    TopicEnd {
        owner_type: String,
        owner_id: String,
        topic_id: String,
        #[serde(default)]
        incremental: bool,
        #[serde(default)]
        hub_epoch: String,
        #[serde(default)]
        history_reset_seq: i64,
        #[serde(default)]
        range_start: Option<i64>,
        #[serde(default)]
        range_end: Option<i64>,
        #[serde(default)]
        remote_msg_count: i64,
        #[serde(default)]
        topic_seq: i64,
        #[serde(default)]
        deleted_ids: Vec<String>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubActivityItem {
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub phase: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicRef {
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
}

impl From<&TopicKey> for HubTopicRef {
    fn from(key: &TopicKey) -> Self {
        Self {
            owner_type: key.owner_type.clone(),
            owner_id: key.owner_id.clone(),
            topic_id: key.topic_id.clone(),
        }
    }
}

impl HubTopicRef {
    pub fn to_topic_key(&self) -> TopicKey {
        TopicKey::new(&self.owner_type, &self.owner_id, &self.topic_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubGroupRoundDto {
    pub id: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub speaking: Option<String>,
    #[serde(default)]
    pub plan: Vec<String>,
    #[serde(default)]
    pub deciding: bool,
    #[serde(default)]
    pub closing: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubWsFrame {
    #[serde(rename_all = "camelCase")]
    Hello {
        hub_epoch: String,
        latest_seq: i64,
        cds_ready: bool,
    },
    #[serde(rename_all = "camelCase")]
    SeqAdvance { hub_epoch: String, latest_seq: i64 },
    #[serde(rename_all = "camelCase")]
    CdsState { cds_ready: bool },
}

// ============================================================================
// Dedicated Live Stream HTTP SSE (`GET /hub/live/stream`) DTOs
// ============================================================================

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveTurnSnapshotDto {
    pub topic: HubTopicRef,
    pub reply_id: String,
    #[serde(default)]
    pub entry_id: Option<String>,
    #[serde(default)]
    pub question_id: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub content: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveRoundEntryDto {
    pub topic: HubTopicRef,
    pub round: HubGroupRoundDto,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveSnapshotEvent {
    #[serde(default)]
    pub cds_ready: bool,
    #[serde(default)]
    pub active_turns: Vec<HubLiveTurnSnapshotDto>,
    #[serde(default)]
    pub active_rounds: Vec<HubLiveRoundEntryDto>,
    #[serde(default)]
    pub activity: Vec<HubActivityItem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveTurnDeltaEvent {
    pub topic: HubTopicRef,
    pub reply_id: String,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub delta: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveTurnEndEvent {
    pub topic: HubTopicRef,
    pub reply_id: String,
    #[serde(default)]
    pub entry_id: Option<String>,
    #[serde(default)]
    pub question_id: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub message: Option<HubMessageDto>,
    #[serde(default)]
    pub hub_epoch: Option<String>,
    #[serde(default)]
    pub history_reset_seq: Option<i64>,
    #[serde(default)]
    pub topic_seq: Option<i64>,
    #[serde(default)]
    pub remote_msg_count: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveGroupRoundEvent {
    pub topic: HubTopicRef,
    #[serde(default)]
    pub round: Option<HubGroupRoundDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLiveActivityEvent {
    #[serde(default)]
    pub items: Vec<HubActivityItem>,
}

// ============================================================================
// Runtime Status & Command DTOs
// ============================================================================

/// Unified online Hub session lease carrying the verified [`HubClient`], `hub_epoch`,
/// `generation`, and cancellation token shared across scheduler, SSE, and Outbox.
#[derive(Clone, Debug)]
pub struct SessionLease {
    pub client: crate::vcp_modules::hub::transport::HubClient,
    pub hub_epoch: String,
    pub generation: u64,
    pub cancel: tokio_util::sync::CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum HubConnectionState {
    #[default]
    Disabled,
    #[serde(rename = "online")]
    HubOnline,
    #[serde(rename = "reconciling")]
    HubReconciling,
    #[serde(rename = "fallback")]
    ToolBoxFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HubBulkStatus {
    #[default]
    Idle,
    Running,
    Completed,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HubBulkProgress {
    pub status: HubBulkStatus,
    pub completed_topics: usize,
    pub total_topics: usize,
    pub synced_messages: u64,
    pub current_topic_id: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HubStatusSnapshot {
    #[serde(default)]
    pub status_revision: u64,
    pub standalone_mode: bool,
    pub configured: bool,
    pub state: HubConnectionState,
    pub cds_ready: bool,
    pub hub_epoch: Option<String>,
    pub last_applied_seq: i64,
    pub last_error: Option<String>,
    pub bulk: HubBulkProgress,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HubCacheSummary {
    pub total_active_topics: usize,
    pub fully_cached_topics: usize,
    pub pending_topics: usize,
    pub cached_messages: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubConnectionTestResult {
    pub ok: bool,
    pub health_ok: bool,
    pub info_ok: bool,
    pub protocol_version: Option<u32>,
    pub cds_ready: Option<bool>,
    pub hub_epoch: Option<String>,
    pub latest_seq: Option<i64>,
    pub capabilities: Vec<String>,
    pub latency_ms: u64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarFetchTarget {
    pub owner_type: String,
    pub owner_id: String,
    pub expected_hash: String,
    pub existing_etag: Option<String>,
}

// ============================================================================
// Step 2: Attachment Upload & On-Demand Download DTOs
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubUploadedAttachmentDto {
    pub hash: String,
    pub internal_file_name: String,
    pub name: String,
    #[serde(rename = "type")]
    pub mime_type: String,
    pub size: u64,
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAttachmentUploadResponse {
    pub ok: bool,
    #[serde(default)]
    pub existing: bool,
    #[serde(default)]
    pub text_extraction: String,
    pub attachment: HubUploadedAttachmentDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAttachmentDownloadResult {
    pub hash: String,
    pub internal_path: String,
    pub src: String,
    pub mime_type: String,
    pub size: u64,
    pub thumbnail_path: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAttachmentDownloadProgress {
    pub hash: String,
    pub phase: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub progress: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubAttachmentUploadTarget {
    pub hash: String,
    pub name: String,
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAttachmentUploadStatusEvent {
    pub hash: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ============================================================================
// Step 3 & Step 4: Online Chat Submit/Control, Outbox Mutate, Entities & Archive
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSubmitAttachmentRef {
    pub hash: String,
    pub name: String,
    #[serde(rename = "type")]
    pub mime_type: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden_in_context: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSubmitMessage {
    pub id: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub content: String,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<HubSubmitAttachmentRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSubmitReceipt {
    pub key: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubChatSubmitRequest {
    pub topic: HubTopicRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<HubSubmitMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub immediate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speakers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    pub receipt: HubSubmitReceipt,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubChatSubmitResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub entry_id: Option<String>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub replayed: bool,
    #[serde(default)]
    pub queued: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_reset_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_msg_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_ordinal: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubChatStopRequest {
    pub topic: HubTopicRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retract_within_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubChatStopResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubChatWithdrawRequest {
    pub topic: HubTopicRef,
    pub entry_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOkResponse {
    #[serde(default)]
    pub ok: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubMutateResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub mutated: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOwnerCreateResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub owner_id: String,
    #[serde(default)]
    pub created: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAvatarUploadResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub hash: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicCreateResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub topic_id: String,
    #[serde(default)]
    pub created: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicDeleteResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub fallback_topic_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicBranchResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub topic_id: String,
    #[serde(default)]
    pub msg_count: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicArchiveResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub archived_at: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubArchivedTopicsResponse {
    #[serde(default)]
    pub items: Vec<HubTopicDto>,
    #[serde(default)]
    pub total: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubArchivedTopicMessagesResponse {
    #[serde(default)]
    pub remote_msg_count: i64,
    #[serde(default)]
    pub range_start: Option<i64>,
    #[serde(default)]
    pub range_end: Option<i64>,
    #[serde(default)]
    pub messages: Vec<HubMessageDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOutboxItemDto {
    pub op_id: String,
    pub scope_key: String,
    pub op_type: String,
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    pub target_id: String,
    pub status: String,
    pub retry_count: i32,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOutboxStatusDto {
    pub pending_count: usize,
    pub inflight_count: usize,
    pub retry_wait_count: usize,
    pub rejected_count: usize,
    pub dead_letter_count: usize,
    pub rejected_items: Vec<HubOutboxItemDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOutboxRejectedEvent {
    pub op_id: String,
    pub op_type: String,
    pub scope_key: String,
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    pub target_id: String,
    pub message: String,
}

// ============================================================================
// Step 5A: Offline Turn Replay (`turns/append`) & D4-A Continuation Fork DTOs
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnAppendAttachment {
    pub hash: String,
    pub name: String,
    #[serde(rename = "type")]
    pub mime_type: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden_in_context: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnAppendMessage {
    pub id: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub content: String,
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<HubTurnAppendAttachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnAppendRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_msg_id: Option<String>,
    pub messages: Vec<HubTurnAppendMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubAssignedOrdinalDto {
    pub msg_id: String,
    pub ordinal: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnAppendResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub mutated: bool,
    #[serde(default)]
    pub replayed: bool,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub hub_epoch: String,
    #[serde(default)]
    pub history_reset_seq: i64,
    #[serde(default)]
    pub remote_msg_count: i64,
    #[serde(default)]
    pub topic_seq: i64,
    #[serde(default)]
    pub assigned_ordinals: Vec<HubAssignedOrdinalDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubForkAppendRequest {
    pub owner_type: String,
    pub owner_id: String,
    pub title: String,
    pub messages: Vec<HubTurnAppendMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubForkAppendResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub topic_id: String,
    #[serde(default)]
    pub created: bool,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub hub_epoch: String,
    #[serde(default)]
    pub history_reset_seq: i64,
    #[serde(default)]
    pub remote_msg_count: i64,
    #[serde(default)]
    pub topic_seq: i64,
    #[serde(default)]
    pub assigned_ordinals: Vec<HubAssignedOrdinalDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTurnForkedEvent {
    pub owner_type: String,
    pub owner_id: String,
    pub source_topic_id: String,
    pub new_topic_id: String,
    pub title: String,
    pub migrated_count: usize,
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_frame_and_ws_frame_match_locked_wire_contract() {
        let start_json = r#"{"type":"topic_start","ownerType":"agent","ownerId":"a1","topicId":"t1","hubEpoch":"ep1","historyResetSeq":2,"remoteMsgCount":5,"topicSeq":42}"#;
        let msg_json = r#"{"type":"message","id":"m1","role":"assistant","name":"Bot","speakerAgentId":null,"isGroupMessage":false,"groupId":null,"content":"hello","timestamp":1000,"updatedAt":1001,"finishReason":"stop","remoteOrdinal":0,"contentHash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","attachments":[{"hash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","name":"a.png","type":"image/png","size":123,"createdAt":1000,"hiddenInContext":true}],"liveReferences":[{"name":"spec.md","sourcePath":"proj:spec.md","liveSource":"workspace","hiddenInContext":false}]}"#;
        let end_json = r#"{"type":"topic_end","ownerType":"agent","ownerId":"a1","topicId":"t1","count":1,"rangeStart":0,"rangeEnd":4,"hubEpoch":"ep1","historyResetSeq":2,"remoteMsgCount":5,"topicSeq":42}"#;

        match serde_json::from_str::<HubBulkFrame>(start_json).expect("topic_start") {
            HubBulkFrame::TopicStart {
                topic_id,
                hub_epoch,
                history_reset_seq,
                topic_seq,
                remote_msg_count,
                ..
            } => {
                assert_eq!(topic_id, "t1");
                assert_eq!(hub_epoch, "ep1");
                assert_eq!(history_reset_seq, 2);
                assert_eq!(topic_seq, 42);
                assert_eq!(remote_msg_count, 5);
            }
            other => panic!("expected TopicStart, got {other:?}"),
        }
        match serde_json::from_str::<HubBulkFrame>(msg_json).expect("message") {
            HubBulkFrame::Message(msg) => {
                assert_eq!(msg.id, "m1");
                assert_eq!(msg.remote_ordinal, 0);
                assert_eq!(msg.attachments.len(), 1);
                assert!(msg.attachments[0].hidden_in_context);
                assert_eq!(msg.live_references.len(), 1);
                assert_eq!(msg.live_references[0].live_source, "workspace");
            }
            other => panic!("expected Message, got {other:?}"),
        }
        match serde_json::from_str::<HubBulkFrame>(end_json).expect("topic_end") {
            HubBulkFrame::TopicEnd {
                hub_epoch,
                history_reset_seq,
                range_start,
                range_end,
                topic_seq,
                remote_msg_count,
                ..
            } => {
                assert_eq!(hub_epoch, "ep1");
                assert_eq!(history_reset_seq, 2);
                assert_eq!(range_start, Some(0));
                assert_eq!(range_end, Some(4));
                assert_eq!(topic_seq, 42);
                assert_eq!(remote_msg_count, 5);
            }
            other => panic!("expected TopicEnd, got {other:?}"),
        }

        let hello = serde_json::from_str::<HubWsFrame>(
            r#"{"type":"hello","hubEpoch":"ep-1","latestSeq":99,"cdsReady":true}"#,
        )
        .expect("ws hello");
        assert!(matches!(
            hello,
            HubWsFrame::Hello {
                latest_seq: 99,
                cds_ready: true,
                ..
            }
        ));
    }
}
