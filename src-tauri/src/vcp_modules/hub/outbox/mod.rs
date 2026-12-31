//! Layer 3b unified local-first Outbox subsystem (`engine`, `coalesce`, `ops`).

pub mod coalesce;
pub mod engine;
pub mod ops;

pub use coalesce::{
    active_outbox_protection_in_tx, enqueue_attachment_delete_in_tx,
    enqueue_attachment_set_hidden_in_tx, enqueue_attachment_upload_in_tx,
    enqueue_avatar_upload_in_tx, enqueue_message_delete_in_tx, enqueue_message_patch_in_tx,
    enqueue_messages_truncate_after_in_tx, enqueue_offline_turn_in_db, enqueue_owner_create_in_tx,
    enqueue_owner_delete_in_tx, enqueue_owner_patch_in_tx, enqueue_topic_archive_in_tx,
    enqueue_topic_branch_in_tx, enqueue_topic_create_in_tx, enqueue_topic_delete_in_tx,
    enqueue_topic_patch_in_tx, enqueue_topic_unarchive_in_tx, enqueue_turn_append_in_tx,
    has_pending_topic_create_or_branch, pending_unarchived_or_deleted_topic_ids,
    prune_pending_turn_append_in_tx, scope_allows_pre_submit_local_fallback,
    ActiveOutboxProtection,
};
pub use engine::{OutboxEngine, OutboxFlushError};
