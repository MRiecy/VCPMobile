//! VChat Hub wire DTOs, loaded-range math, and status/progress snapshots.
//!
//! External `/hub/*` and `/ws-hub` field names are aligned with
//! `rust_mobile_hub` (`Step 1` protocolVersion = 1).

use crate::vcp_modules::topic_types::TopicKey;
use serde::{Deserialize, Serialize};

pub const HUB_PROTOCOL_VERSION: u32 = 1;

/// Continuous inclusive remote ordinal interval `[lo, hi]`.
/// Serialized in `topics.loaded_ranges_json` as `[[lo, hi], ...]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LoadedRange(pub i64, pub i64);

impl LoadedRange {
    #[inline]
    pub const fn lo(self) -> i64 {
        self.0
    }

    #[inline]
    pub const fn hi(self) -> i64 {
        self.1
    }

    #[inline]
    pub const fn contains(self, ordinal: i64) -> bool {
        ordinal >= self.0 && ordinal <= self.1
    }
}

/// Parse `topics.loaded_ranges_json`, discarding malformed intervals and normalizing
/// adjacent/overlapping segments (`next.lo <= cur.hi + 1`).
pub fn parse_loaded_ranges(raw: &str) -> Vec<LoadedRange> {
    let parsed: Vec<LoadedRange> = serde_json::from_str(raw).unwrap_or_default();
    merge_loaded_ranges(parsed, None)
}

pub fn serialize_loaded_ranges(ranges: &[LoadedRange]) -> String {
    serde_json::to_string(ranges).unwrap_or_else(|_| "[]".to_string())
}

/// Merge ranges strictly when `next.lo <= cur.hi + 1` (never bridges holes).
pub fn merge_loaded_ranges(
    mut ranges: Vec<LoadedRange>,
    added: Option<LoadedRange>,
) -> Vec<LoadedRange> {
    if let Some(range) = added {
        ranges.push(range);
    }
    ranges.retain(|r| r.0 >= 0 && r.1 >= r.0);
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable_by_key(|r| (r.0, r.1));
    let mut merged: Vec<LoadedRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range.0 <= last.1.saturating_add(1) {
                last.1 = last.1.max(range.1);
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// Clamp loaded ranges against a new `remote_msg_count` without integer underflow.
/// When `remote_msg_count <= 0`, returns an empty vec (`"[]"`).
pub fn clamp_loaded_ranges(ranges: Vec<LoadedRange>, remote_msg_count: i64) -> Vec<LoadedRange> {
    if remote_msg_count <= 0 {
        return Vec::new();
    }
    let max_ordinal = remote_msg_count - 1;
    let clamped = ranges
        .into_iter()
        .filter_map(|r| {
            if r.0 < 0 || r.0 >= remote_msg_count {
                return None;
            }
            let hi = r.1.min(max_ordinal);
            (r.0 <= hi).then_some(LoadedRange(r.0, hi))
        })
        .collect();
    merge_loaded_ranges(clamped, None)
}

pub fn is_fully_loaded(ranges: &[LoadedRange], remote_msg_count: i64) -> bool {
    if remote_msg_count <= 0 {
        return true;
    }
    ranges.len() == 1 && ranges[0].0 == 0 && ranges[0].1 >= remote_msg_count - 1
}

pub fn ranges_contain(ranges: &[LoadedRange], ordinal: i64) -> bool {
    ranges.iter().any(|r| r.contains(ordinal))
}

pub fn segment_containing(ranges: &[LoadedRange], ordinal: i64) -> Option<LoadedRange> {
    ranges.iter().copied().find(|r| r.contains(ordinal))
}

pub fn tail_range(ranges: &[LoadedRange]) -> Option<LoadedRange> {
    ranges.last().copied()
}

/// Returns the last cached range ONLY if it represents an actual synced tail
/// (either reaches `remote_msg_count - 1` or `last_synced_seq > 0`). An `Around`-only
/// mid-history island (`last_synced_seq == 0 && hi + 1 < remote_count`) returns `None`.
pub fn synced_tail_range(
    loaded_ranges: &[LoadedRange],
    remote_msg_count: Option<i64>,
    last_synced_seq: i64,
) -> Option<LoadedRange> {
    let tail = loaded_ranges.last().copied()?;
    let remote_count = remote_msg_count.unwrap_or(0).max(0);
    (remote_count <= 0 || tail.hi() + 1 >= remote_count || last_synced_seq > 0).then_some(tail)
}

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
    pub history_reset_seq: i64,
    #[serde(default)]
    pub history_revision: String,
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
    pub history_reset_seq: i64,
    #[serde(default)]
    pub history_revision: String,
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
    #[serde(default)]
    pub tail_contiguous: Option<bool>,
    #[serde(default)]
    pub tail_end_ordinal: Option<i64>,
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
        range_start: Option<i64>,
        #[serde(default)]
        range_end: Option<i64>,
        #[serde(default)]
        history_revision: String,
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
    fn loaded_ranges_merge_only_adjacent_and_clamp_without_underflow() {
        // Adjacent merges; gaps remain distinct
        let merged = merge_loaded_ranges(
            vec![LoadedRange(10, 19), LoadedRange(0, 9), LoadedRange(21, 30)],
            None,
        );
        assert_eq!(merged, vec![LoadedRange(0, 19), LoadedRange(21, 30)]);

        // Adding [20, 20] bridges the single-ordinal gap cleanly
        let bridged = merge_loaded_ranges(merged, Some(LoadedRange(20, 20)));
        assert_eq!(bridged, vec![LoadedRange(0, 30)]);
        assert!(is_fully_loaded(&bridged, 31));
        assert!(!is_fully_loaded(&bridged, 32));

        // Zero count never underflows
        assert_eq!(clamp_loaded_ranges(bridged.clone(), 0), Vec::new());
        assert_eq!(clamp_loaded_ranges(bridged.clone(), -5), Vec::new());
        assert!(is_fully_loaded(&[], 0));

        // Shrink trims tail and drops out-of-range segments
        let shrunk = clamp_loaded_ranges(vec![LoadedRange(0, 10), LoadedRange(15, 25)], 12);
        assert_eq!(shrunk, vec![LoadedRange(0, 10)]);
        let shrunk_mid = clamp_loaded_ranges(vec![LoadedRange(0, 10), LoadedRange(12, 25)], 15);
        assert_eq!(shrunk_mid, vec![LoadedRange(0, 10), LoadedRange(12, 14)]);
    }

    #[test]
    fn bulk_frame_and_ws_frame_match_locked_wire_contract() {
        let start_json = r#"{"type":"topic_start","ownerType":"agent","ownerId":"a1","topicId":"t1","historyResetSeq":2,"historyRevision":"ep1:2","remoteMsgCount":5,"topicSeq":42}"#;
        let msg_json = r#"{"type":"message","id":"m1","role":"assistant","name":"Bot","speakerAgentId":null,"isGroupMessage":false,"groupId":null,"content":"hello","timestamp":1000,"updatedAt":1001,"finishReason":"stop","remoteOrdinal":0,"contentHash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","attachments":[{"hash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","name":"a.png","type":"image/png","size":123,"createdAt":1000,"hiddenInContext":true}],"liveReferences":[{"name":"spec.md","sourcePath":"proj:spec.md","liveSource":"workspace","hiddenInContext":false}]}"#;
        let end_json = r#"{"type":"topic_end","ownerType":"agent","ownerId":"a1","topicId":"t1","count":1,"rangeStart":0,"rangeEnd":4,"historyResetSeq":2,"historyRevision":"ep1:2","remoteMsgCount":5,"topicSeq":42}"#;

        match serde_json::from_str::<HubBulkFrame>(start_json).expect("topic_start") {
            HubBulkFrame::TopicStart { topic_id, .. } => {
                assert_eq!(topic_id, "t1");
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
                range_start,
                range_end,
                topic_seq,
                ..
            } => {
                assert_eq!(range_start, Some(0));
                assert_eq!(range_end, Some(4));
                assert_eq!(topic_seq, 42);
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
