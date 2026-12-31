//! Unified Hub Mutation Port for all local-first business writes across
//! `message_service`, `topic_service`, `chat_manager`, `agent_service`,
//! `agent_repository`, `avatar_service`, `group_service`, and `share_inbox`.
//!
//! Strictly stays inside the caller's `sqlx` `DbWriteTransaction` (zero `rusqlite`).

use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::outbox;
pub use crate::vcp_modules::hub::outbox::ActiveOutboxProtection;
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::topic_types::TopicKey;
use serde_json::{Map, Value};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::HashSet;
use tauri::{AppHandle, Manager, Runtime};

pub enum HubMutation<'a> {
    AttachmentUpload {
        key: &'a TopicKey,
        hash: &'a str,
        name: &'a str,
        mime_type: Option<&'a str>,
    },
    MessagePatch {
        key: &'a TopicKey,
        msg_id: &'a str,
        content: &'a str,
        updated_at: i64,
    },
    MessageDelete {
        key: &'a TopicKey,
        all_deleted_ids: &'a [String],
        remote_deleted_ids: &'a [String],
    },
    MessagesTruncateAfter {
        key: &'a TopicKey,
        anchor_msg_id: &'a str,
        anchor_is_remote: bool,
        deleted_ids: &'a [String],
    },
    AttachmentSetHidden {
        key: &'a TopicKey,
        msg_id: &'a str,
        hash: &'a str,
        attachment_order: i32,
        hidden: bool,
    },
    AttachmentDelete {
        key: &'a TopicKey,
        msg_id: &'a str,
        hash: &'a str,
        attachment_order: i32,
    },
    OwnerCreate {
        owner_type: &'a str,
        owner_id: &'a str,
        name: &'a str,
        config: Value,
    },
    OwnerPatch {
        owner_type: &'a str,
        owner_id: &'a str,
        patch: Map<String, Value>,
    },
    OwnerDelete {
        owner_type: &'a str,
        owner_id: &'a str,
    },
    AvatarUpload {
        owner_type: &'a str,
        owner_id: &'a str,
        avatar_hash: &'a str,
        mime_type: &'a str,
    },
    TopicCreate {
        key: &'a TopicKey,
        title: &'a str,
    },
    TopicPatch {
        key: &'a TopicKey,
        patch: Map<String, Value>,
    },
    TopicDelete {
        key: &'a TopicKey,
    },
    TopicBranch {
        new_key: &'a TopicKey,
        source_topic_id: &'a str,
        up_to_msg_id: &'a str,
        title: &'a str,
    },
    TopicArchive {
        key: &'a TopicKey,
    },
    TopicUnarchive {
        key: &'a TopicKey,
    },
    TurnAppend {
        key: &'a TopicKey,
        msg_ids: &'a [String],
        base_msg_id: Option<&'a str>,
    },
}

pub struct HubMutationPort;

impl HubMutationPort {
    /// Returns `true` whenever Hub tracking is active (`!standaloneMode`).
    pub fn is_tracking_enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
        app.try_state::<HubRuntime>()
            .is_some_and(|runtime| runtime.is_tracking_enabled())
    }

    /// Atomically enqueue a mutation inside the caller's `sqlx` transaction when `tracking_enabled`.
    /// Returns `Ok(true)` if an outbox row was recorded/mutated (caller passes to `notify_if_recorded`).
    pub async fn record_in_tx(
        tx: &mut SqliteConnection,
        tracking_enabled: bool,
        mutation: HubMutation<'_>,
    ) -> Result<bool, String> {
        if !tracking_enabled {
            return Ok(false);
        }
        match mutation {
            HubMutation::AttachmentUpload {
                key,
                hash,
                name,
                mime_type,
            } => outbox::enqueue_attachment_upload_in_tx(tx, key, hash, name, mime_type).await,
            HubMutation::MessagePatch {
                key,
                msg_id,
                content,
                updated_at,
            } => outbox::enqueue_message_patch_in_tx(tx, key, msg_id, content, updated_at).await,
            HubMutation::MessageDelete {
                key,
                all_deleted_ids,
                remote_deleted_ids,
            } => {
                let mut recorded = false;
                if !all_deleted_ids.is_empty() {
                    recorded |=
                        outbox::prune_pending_turn_append_in_tx(tx, key, all_deleted_ids).await?;
                }
                if !remote_deleted_ids.is_empty() {
                    recorded |=
                        outbox::enqueue_message_delete_in_tx(tx, key, remote_deleted_ids).await?;
                }
                Ok(recorded)
            }
            HubMutation::MessagesTruncateAfter {
                key,
                anchor_msg_id,
                anchor_is_remote,
                deleted_ids,
            } => {
                let mut recorded = false;
                if !deleted_ids.is_empty() {
                    recorded |=
                        outbox::prune_pending_turn_append_in_tx(tx, key, deleted_ids).await?;
                }
                if anchor_is_remote {
                    recorded |= outbox::enqueue_messages_truncate_after_in_tx(
                        tx,
                        key,
                        anchor_msg_id,
                        deleted_ids,
                    )
                    .await?;
                }
                Ok(recorded)
            }
            HubMutation::AttachmentSetHidden {
                key,
                msg_id,
                hash,
                attachment_order,
                hidden,
            } => {
                outbox::enqueue_attachment_set_hidden_in_tx(
                    tx,
                    key,
                    msg_id,
                    hash,
                    attachment_order,
                    hidden,
                )
                .await
            }
            HubMutation::AttachmentDelete {
                key,
                msg_id,
                hash,
                attachment_order,
            } => {
                outbox::enqueue_attachment_delete_in_tx(tx, key, msg_id, hash, attachment_order)
                    .await
            }
            HubMutation::OwnerCreate {
                owner_type,
                owner_id,
                name,
                config,
            } => outbox::enqueue_owner_create_in_tx(tx, owner_type, owner_id, name, config).await,
            HubMutation::OwnerPatch {
                owner_type,
                owner_id,
                patch,
            } => outbox::enqueue_owner_patch_in_tx(tx, owner_type, owner_id, patch).await,
            HubMutation::OwnerDelete {
                owner_type,
                owner_id,
            } => outbox::enqueue_owner_delete_in_tx(tx, owner_type, owner_id).await,
            HubMutation::AvatarUpload {
                owner_type,
                owner_id,
                avatar_hash,
                mime_type,
            } => {
                outbox::enqueue_avatar_upload_in_tx(
                    tx,
                    owner_type,
                    owner_id,
                    avatar_hash,
                    mime_type,
                )
                .await
            }
            HubMutation::TopicCreate { key, title } => {
                outbox::enqueue_topic_create_in_tx(tx, key, title).await
            }
            HubMutation::TopicPatch { key, patch } => {
                outbox::enqueue_topic_patch_in_tx(tx, key, patch).await
            }
            HubMutation::TopicDelete { key } => outbox::enqueue_topic_delete_in_tx(tx, key).await,
            HubMutation::TopicBranch {
                new_key,
                source_topic_id,
                up_to_msg_id,
                title,
            } => {
                outbox::enqueue_topic_branch_in_tx(
                    tx,
                    new_key,
                    source_topic_id,
                    up_to_msg_id,
                    title,
                )
                .await
            }
            HubMutation::TopicArchive { key } => outbox::enqueue_topic_archive_in_tx(tx, key).await,
            HubMutation::TopicUnarchive { key } => {
                outbox::enqueue_topic_unarchive_in_tx(tx, key).await
            }
            HubMutation::TurnAppend {
                key,
                msg_ids,
                base_msg_id,
            } => outbox::enqueue_turn_append_in_tx(tx, key, msg_ids, base_msg_id).await,
        }
    }

    /// Wake the background Outbox drainer if at least one op was recorded during the committed tx.
    pub fn notify_if_recorded<R: Runtime>(app: &AppHandle<R>, recorded: bool) {
        if !recorded {
            return;
        }
        if let Some(runtime) = app.try_state::<HubRuntime>() {
            runtime.notify_outbox();
        }
    }

    /// Enqueue finalized offline turn messages (`user` + `assistant` replies) when Hub tracking is active.
    pub async fn record_offline_turn_if_tracking<R: Runtime>(
        app: &AppHandle<R>,
        db: &DbState,
        key: &TopicKey,
        candidate_msg_ids: &[String],
    ) {
        if !Self::is_tracking_enabled(app) || !key.is_valid() || candidate_msg_ids.is_empty() {
            return;
        }
        match outbox::enqueue_offline_turn_in_db(db, key, candidate_msg_ids).await {
            Ok(recorded) => Self::notify_if_recorded(app, recorded),
            Err(err) => {
                log::warn!(
                    "[HubMutationPort] Failed to enqueue offline turn.append for {}/{}/{}: {err}",
                    key.owner_type,
                    key.owner_id,
                    key.topic_id
                );
            }
        }
    }

    pub async fn pending_unarchived_or_deleted_topic_ids(
        pool: &SqlitePool,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<HashSet<String>, String> {
        outbox::pending_unarchived_or_deleted_topic_ids(pool, owner_type, owner_id).await
    }

    /// Read active (`pending`/`inflight`/`retry_wait`) Outbox protection sets inside the caller's
    /// `sqlx` write transaction so maintenance GC never needs raw `offline_outbox` SQL.
    pub async fn active_outbox_protection_in_tx(
        tx: &mut SqliteConnection,
    ) -> Result<ActiveOutboxProtection, String> {
        outbox::active_outbox_protection_in_tx(tx).await
    }
}
