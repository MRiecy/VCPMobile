//! Strongly-typed Hub Tauri event contract & unified foreground-gated [`HubEventEmitter`].
//!
//! All `vcp-hub-*` event names, camelCase JSON payloads, monotonic `statusRevision`
//! numbering, and foreground replay snapshots live here as the single source of truth
//! aligned with `src/core/hub/contracts.ts`.

use crate::vcp_modules::hub::types::{
    HubActivityItem, HubBulkProgress, HubOutboxRejectedEvent, HubOutboxStatusDto,
    HubStatusSnapshot, HubTurnForkedEvent,
};
use crate::vcp_modules::infra::lifecycle_manager::is_app_in_foreground;
use crate::vcp_modules::topic_types::{OwnerKey, TopicKey};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock as StdRwLock;
use tauri::{AppHandle, Emitter, Runtime};

// ============================================================================
// Canonical Tauri Event Names (1:1 with `src/core/hub/contracts.ts`)
// ============================================================================

pub const EVENT_STATUS_CHANGED: &str = "vcp-hub-status-changed";
pub const EVENT_BULK_PROGRESS: &str = "vcp-hub-bulk-progress";
pub const EVENT_DIRECTORY_UPDATED: &str = "vcp-hub-directory-updated";
pub const EVENT_TOPIC_UPDATED: &str = "vcp-hub-topic-updated";
pub const EVENT_AVATARS_UPDATED: &str = "vcp-hub-avatars-updated";
pub const EVENT_OUTBOX_CHANGED: &str = "vcp-hub-outbox-changed";
pub const EVENT_OUTBOX_REJECTED: &str = "vcp-hub-outbox-rejected";
pub const EVENT_TURN_FORKED: &str = "vcp-hub-turn-forked";
pub const EVENT_ACTIVITY: &str = "vcp-hub-activity";
pub const EVENT_ATTACHMENT_READY: &str = "vcp-hub-attachment-ready";
pub const EVENT_ATTACHMENT_DOWNLOAD_PROGRESS: &str = "vcp-hub-attachment-download-progress";
pub const EVENT_ATTACHMENT_UPLOAD_STATUS: &str = "vcp-hub-attachment-upload-status";

// ============================================================================
// Strongly-Typed Event Payload DTOs
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubDirectoryUpdateKind {
    Bootstrap,
    Changes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubDirectoryUpdatedEvent {
    pub kind: HubDirectoryUpdateKind,
    pub latest_seq: i64,
    pub owners_changed: bool,
    pub dirty_topics: Vec<TopicKey>,
    pub archived_topics: Vec<TopicKey>,
    pub history_reset_topics: Vec<TopicKey>,
    pub recovered_topics: Vec<TopicKey>,
    pub unbound_topics: Vec<TopicKey>,
    pub soft_deleted_topics: Vec<TopicKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTopicUpdatedEvent {
    pub owner_type: String,
    pub owner_id: String,
    pub topic_id: String,
    pub written_messages: usize,
    pub history_reset: bool,
}

impl HubTopicUpdatedEvent {
    pub fn from_key(key: &TopicKey, written_messages: usize, history_reset: bool) -> Self {
        Self {
            owner_type: key.owner_type.clone(),
            owner_id: key.owner_id.clone(),
            topic_id: key.topic_id.clone(),
            written_messages,
            history_reset,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HubAvatarsUpdatedEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owners: Option<Vec<OwnerKey>>,
}

impl HubAvatarsUpdatedEvent {
    pub fn for_owners(owners: Vec<OwnerKey>) -> Self {
        Self {
            owners: (!owners.is_empty()).then_some(owners),
        }
    }
}

pub type HubActivityEvent = Vec<HubActivityItem>;

#[derive(Debug, Clone)]
pub enum HubEvent {
    DirectoryUpdated(HubDirectoryUpdatedEvent),
    TopicUpdated(HubTopicUpdatedEvent),
    AvatarsUpdated(HubAvatarsUpdatedEvent),
    OutboxChanged(HubOutboxStatusDto),
    OutboxRejected(HubOutboxRejectedEvent),
    TurnForked(HubTurnForkedEvent),
}

// ============================================================================
// Unified HubEventEmitter (monotonic statusRevision + foreground replay cache)
// ============================================================================

pub struct HubEventEmitter {
    status_revision: AtomicU64,
    latest_status: StdRwLock<HubStatusSnapshot>,
    latest_activities: StdRwLock<HubActivityEvent>,
}

impl Default for HubEventEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl HubEventEmitter {
    pub fn new() -> Self {
        Self {
            status_revision: AtomicU64::new(0),
            latest_status: StdRwLock::new(HubStatusSnapshot::default()),
            latest_activities: StdRwLock::new(Vec::new()),
        }
    }

    pub fn next_status_revision(&self) -> u64 {
        self.status_revision.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn latest_status(&self) -> HubStatusSnapshot {
        self.latest_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn latest_activities(&self) -> HubActivityEvent {
        self.latest_activities
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stamp a fresh monotonic `status_revision`, cache the snapshot for `get_system_snapshot`
    /// and foreground replay, and emit `vcp-hub-status-changed` if in foreground.
    pub fn publish_status<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        mut snapshot: HubStatusSnapshot,
    ) -> HubStatusSnapshot {
        snapshot.status_revision = self.next_status_revision();
        {
            let mut guard = self.latest_status.write().unwrap_or_else(|e| e.into_inner());
            *guard = snapshot.clone();
        }
        if is_app_in_foreground(app) {
            let _ = app.emit(EVENT_STATUS_CHANGED, &snapshot);
        }
        snapshot
    }

    /// Update only the `bulk` sub-snapshot on cached status and emit `vcp-hub-bulk-progress`
    /// when in foreground.
    pub fn publish_bulk_progress<R: Runtime>(&self, app: &AppHandle<R>, progress: HubBulkProgress) {
        {
            let mut guard = self.latest_status.write().unwrap_or_else(|e| e.into_inner());
            guard.bulk = progress.clone();
        }
        if is_app_in_foreground(app) {
            let _ = app.emit(EVENT_BULK_PROGRESS, &progress);
        }
    }

    /// Cache the latest remote generation activities for `SystemSnapshot.hubActivities`
    /// and foreground replay, emitting `vcp-hub-activity` when in foreground.
    pub fn publish_activities<R: Runtime>(&self, app: &AppHandle<R>, items: HubActivityEvent) {
        {
            let mut guard = self
                .latest_activities
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = items.clone();
        }
        if is_app_in_foreground(app) {
            let _ = app.emit(EVENT_ACTIVITY, &items);
        }
    }

    /// Emit any strongly-typed [`HubEvent`] through the unified emitter.
    pub fn emit<R: Runtime>(&self, app: &AppHandle<R>, event: &HubEvent) {
        match event {
            HubEvent::DirectoryUpdated(p) => {
                let _ = app.emit(EVENT_DIRECTORY_UPDATED, p);
            }
            HubEvent::TopicUpdated(p) => {
                let _ = app.emit(EVENT_TOPIC_UPDATED, p);
            }
            HubEvent::AvatarsUpdated(p) => {
                let _ = app.emit(EVENT_AVATARS_UPDATED, p);
            }
            HubEvent::OutboxChanged(p) => {
                let _ = app.emit(EVENT_OUTBOX_CHANGED, p);
            }
            HubEvent::OutboxRejected(p) => {
                let _ = app.emit(EVENT_OUTBOX_REJECTED, p);
            }
            HubEvent::TurnForked(p) => {
                let _ = app.emit(EVENT_TURN_FORKED, p);
            }
        }
    }

    /// Replay the latest cached status snapshot and active remote generation list when
    /// returning to foreground (complements single-shot `get_system_snapshot` reconciliation).
    pub fn replay_on_foreground<R: Runtime>(&self, app: &AppHandle<R>) {
        if !is_app_in_foreground(app) {
            return;
        }
        let status = self.latest_status();
        let activities = self.latest_activities();
        let _ = app.emit(EVENT_STATUS_CHANGED, &status);
        let _ = app.emit(EVENT_ACTIVITY, &activities);
    }
}
