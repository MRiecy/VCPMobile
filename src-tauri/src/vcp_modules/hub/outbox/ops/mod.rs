//! Strongly-typed Outbox operation payloads, declarative [`OpSpec`] metadata,
//! and per-domain execution dispatchers.

pub mod fork;
pub mod message;
pub mod owner;
pub mod topic;
pub mod turn_append;

use crate::vcp_modules::hub::transport::HubClientError;
use crate::vcp_modules::hub::types::HubTurnAppendResponse;
use crate::vcp_modules::topic_types::TopicKey;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Strongly-typed Outbox operation taxonomy (aligned with `hub::shield`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutboxOpType {
    #[serde(rename = "attachment.upload")]
    AttachmentUpload,
    #[serde(rename = "message.patch")]
    MessagePatch,
    #[serde(rename = "message.delete")]
    MessageDelete,
    #[serde(rename = "messages.truncate_after")]
    MessagesTruncateAfter,
    #[serde(rename = "attachment.set_hidden")]
    AttachmentSetHidden,
    #[serde(rename = "attachment.delete")]
    AttachmentDelete,
    #[serde(rename = "owner.create")]
    OwnerCreate,
    #[serde(rename = "owner.patch")]
    OwnerPatch,
    #[serde(rename = "owner.delete")]
    OwnerDelete,
    #[serde(rename = "avatar.upload")]
    AvatarUpload,
    #[serde(rename = "topic.create")]
    TopicCreate,
    #[serde(rename = "topic.patch")]
    TopicPatch,
    #[serde(rename = "topic.delete")]
    TopicDelete,
    #[serde(rename = "topic.branch")]
    TopicBranch,
    #[serde(rename = "topic.archive")]
    TopicArchive,
    #[serde(rename = "topic.unarchive")]
    TopicUnarchive,
    #[serde(rename = "turn.append")]
    TurnAppend,
}

/// Declarative execution & barrier specification per [`OutboxOpType`].
#[derive(Debug, Clone, Copy)]
pub struct OpSpec {
    pub idempotent_404_ok: bool,
    pub waits_for_inflight_child_topics: bool,
}

impl OutboxOpType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AttachmentUpload => "attachment.upload",
            Self::MessagePatch => "message.patch",
            Self::MessageDelete => "message.delete",
            Self::MessagesTruncateAfter => "messages.truncate_after",
            Self::AttachmentSetHidden => "attachment.set_hidden",
            Self::AttachmentDelete => "attachment.delete",
            Self::OwnerCreate => "owner.create",
            Self::OwnerPatch => "owner.patch",
            Self::OwnerDelete => "owner.delete",
            Self::AvatarUpload => "avatar.upload",
            Self::TopicCreate => "topic.create",
            Self::TopicPatch => "topic.patch",
            Self::TopicDelete => "topic.delete",
            Self::TopicBranch => "topic.branch",
            Self::TopicArchive => "topic.archive",
            Self::TopicUnarchive => "topic.unarchive",
            Self::TurnAppend => "turn.append",
        }
    }

    pub const fn spec(self) -> OpSpec {
        OpSpec {
            idempotent_404_ok: matches!(
                self,
                Self::MessageDelete
                    | Self::AttachmentDelete
                    | Self::OwnerDelete
                    | Self::TopicDelete
            ),
            waits_for_inflight_child_topics: matches!(self, Self::OwnerDelete),
        }
    }
}

/// Internally-tagged strongly-typed Outbox payload persisted in `offline_outbox.payload_json`.
///
/// Internal tagging keeps top-level `"msgIds"` on `MessageDelete` / `TurnAppend`,
/// remaining 100% compatible with `hub::shield::pending_outbox_message_ids_in_tx`.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum OutboxPayload {
    #[serde(rename = "attachment.upload", rename_all = "camelCase")]
    AttachmentUpload {
        hash: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    #[serde(rename = "message.patch", rename_all = "camelCase")]
    MessagePatch {
        msg_id: String,
        content: String,
        updated_at: i64,
    },
    #[serde(rename = "message.delete", rename_all = "camelCase")]
    MessageDelete { msg_ids: Vec<String> },
    #[serde(rename = "messages.truncate_after", rename_all = "camelCase")]
    MessagesTruncateAfter { anchor_msg_id: String },
    #[serde(rename = "attachment.set_hidden", rename_all = "camelCase")]
    AttachmentSetHidden {
        msg_id: String,
        hash: String,
        attachment_order: i32,
        hidden: bool,
    },
    #[serde(rename = "attachment.delete", rename_all = "camelCase")]
    AttachmentDelete {
        msg_id: String,
        hash: String,
        attachment_order: i32,
    },
    #[serde(rename = "owner.create", rename_all = "camelCase")]
    OwnerCreate {
        owner_id: String,
        name: String,
        config: Value,
    },
    #[serde(rename = "owner.patch", rename_all = "camelCase")]
    OwnerPatch { patch: Map<String, Value> },
    #[serde(rename = "owner.delete", rename_all = "camelCase")]
    OwnerDelete { owner_id: String },
    #[serde(rename = "avatar.upload", rename_all = "camelCase")]
    AvatarUpload {
        owner_type: String,
        owner_id: String,
        avatar_hash: String,
        mime_type: String,
    },
    #[serde(rename = "topic.create", rename_all = "camelCase")]
    TopicCreate { topic_id: String, title: String },
    #[serde(rename = "topic.patch", rename_all = "camelCase")]
    TopicPatch { patch: Map<String, Value> },
    #[serde(rename = "topic.delete", rename_all = "camelCase")]
    TopicDelete { topic_id: String },
    #[serde(rename = "topic.branch", rename_all = "camelCase")]
    TopicBranch {
        source_topic_id: String,
        up_to_msg_id: String,
        new_topic_id: String,
        title: String,
    },
    #[serde(rename = "topic.archive", rename_all = "camelCase")]
    TopicArchive { topic_id: String },
    #[serde(rename = "topic.unarchive", rename_all = "camelCase")]
    TopicUnarchive { topic_id: String },
    #[serde(rename = "turn.append", rename_all = "camelCase")]
    TurnAppend {
        msg_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_msg_id: Option<String>,
    },
}

impl OutboxPayload {
    pub const fn op_type(&self) -> OutboxOpType {
        match self {
            Self::AttachmentUpload { .. } => OutboxOpType::AttachmentUpload,
            Self::MessagePatch { .. } => OutboxOpType::MessagePatch,
            Self::MessageDelete { .. } => OutboxOpType::MessageDelete,
            Self::MessagesTruncateAfter { .. } => OutboxOpType::MessagesTruncateAfter,
            Self::AttachmentSetHidden { .. } => OutboxOpType::AttachmentSetHidden,
            Self::AttachmentDelete { .. } => OutboxOpType::AttachmentDelete,
            Self::OwnerCreate { .. } => OutboxOpType::OwnerCreate,
            Self::OwnerPatch { .. } => OutboxOpType::OwnerPatch,
            Self::OwnerDelete { .. } => OutboxOpType::OwnerDelete,
            Self::AvatarUpload { .. } => OutboxOpType::AvatarUpload,
            Self::TopicCreate { .. } => OutboxOpType::TopicCreate,
            Self::TopicPatch { .. } => OutboxOpType::TopicPatch,
            Self::TopicDelete { .. } => OutboxOpType::TopicDelete,
            Self::TopicBranch { .. } => OutboxOpType::TopicBranch,
            Self::TopicArchive { .. } => OutboxOpType::TopicArchive,
            Self::TopicUnarchive { .. } => OutboxOpType::TopicUnarchive,
            Self::TurnAppend { .. } => OutboxOpType::TurnAppend,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OutboxRow {
    pub seq: i64,
    pub op_id: String,
    pub scope_key: String,
    pub op_type: String,
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    pub target_id: String,
    pub payload_json: String,
    pub retry_count: i32,
    pub created_at: i64,
}

pub(crate) enum PostSuccessAction {
    None,
    MarkTopicRemoteCreated(TopicKey),
    MarkTopicBranched {
        key: TopicKey,
        msg_count: i64,
    },
    MarkTopicArchived {
        key: TopicKey,
        archived_at: i64,
    },
    PromoteTurnAppend {
        key: TopicKey,
        resp: HubTurnAppendResponse,
        sent_snapshots: std::collections::HashMap<String, i64>,
    },
    CommitContinuationFork {
        source_key: TopicKey,
        fork_key: TopicKey,
        fork_title: String,
        reason: String,
        migrated_msg_ids: Vec<String>,
        resp: HubTurnAppendResponse,
        sent_snapshots: std::collections::HashMap<String, i64>,
    },
}

pub(crate) enum OpExecError {
    /// Permanent 4xx rejection (except 401/403).
    Reject(String),
    /// Auth failure (401/403): pause retry without moving to `dead_letter` and trigger `on_auth_rejected`.
    Unauthorized(String),
    /// Transient network/5xx/busy error eligible for jittered backoff retry.
    Retryable(String),
}

pub(crate) fn classify_client_error(err: HubClientError) -> OpExecError {
    if err.is_unauthorized() {
        OpExecError::Unauthorized(err.to_string())
    } else if err.is_retryable() {
        OpExecError::Retryable(err.to_string())
    } else {
        OpExecError::Reject(err.to_string())
    }
}
