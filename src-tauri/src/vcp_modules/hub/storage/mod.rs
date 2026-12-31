//! Layer 2 unified `rusqlite` Hub storage layer (strictly serialized with `sqlx`
//! business/Outbox writes via `DbState::write_coordinator()`).

pub mod cas_resolver;
pub mod directory_repo;
pub mod message_repo;
pub mod writer;

pub use cas_resolver::resolve_cas_attachments_for_batch;
pub use directory_repo::{
    apply_avatar_downloads_batch, apply_bootstrap, apply_changes,
    prune_stale_local_archived_topics, read_hub_sync_state,
};
pub use message_repo::{
    apply_bulk_finish_topic, apply_bulk_messages_batch, apply_bulk_whole_topics,
    apply_topic_messages_page, apply_turn_end, read_hub_topic_cache_record, BulkBatchApplyOutcome,
    BulkTopicApplyOutcome, BulkTopicCommitInput, PageApplyMode, PageApplyOutcome, TopicCacheRecord,
    TurnEndApplyOutcome,
};
pub use writer::HubWriteExecutor;
