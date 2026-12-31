//! VChat Private Cloud Hub client subsystem (layered watermark architecture:
//! Layer 1: `state` / `shield` / `events`;
//! Layer 2: `storage` / `transport`;
//! Layer 3a: `sync` (`TopicSyncScheduler`, `HubPaginator`, `BulkStream`);
//! Layer 3b: `runtime` / `live` / `outbox`;
//! Layer 4: `ports` / `commands`).

pub mod cloud_profile;
pub mod commands;
pub mod events;
pub mod live;
pub mod outbox;
pub mod ports;
pub mod runtime;
pub mod shield;
pub mod state;
pub mod storage;
pub mod sync;
pub mod transport;
pub mod types;

#[allow(unused_imports)] // Exposed for IPC commands.rs
pub use cloud_profile::{
    hub_account_login, hub_skip_login_onboarding, hub_switch_to_standalone, CloudProfileEngine,
};
#[allow(unused_imports)] // Exposed for IPC commands.rs
pub use commands::{
    hub_cancel_bulk_cache, hub_clear_rejected_outbox, hub_download_attachment,
    hub_get_cache_summary, hub_get_outbox_status, hub_retry_rejected_outbox, hub_start_bulk_cache,
    hub_sync_now, hub_test_connection,
};
#[allow(unused_imports)] // Public facade ports for external VCP modules
pub use ports::{
    ActiveTopicView, EnsureOutcome, HubChatAction, HubChatPort, HubChatSubmitOutcome,
    HubControlPort, HubMutation, HubMutationPort, HubReadPort, OrdinalRange, TopicCacheState,
    TopicDbColumns, WindowReadIntent,
};
pub use runtime::HubRuntime;
#[allow(unused_imports)] // Exposed for UI / lifecycle / search / attachment / outbox DTOs
pub use types::{
    HubActivityItem, HubAttachmentDownloadProgress, HubAttachmentDownloadResult,
    HubAttachmentUploadResponse, HubAttachmentUploadTarget, HubBulkProgress, HubBulkStatus,
    HubCacheSummary, HubConnectionState, HubConnectionTestResult, HubMessageDto, HubOutboxItemDto,
    HubOutboxRejectedEvent, HubOutboxStatusDto, HubSearchCursor, HubSearchItem, HubSearchRequest,
    HubSearchResponse, HubStatusSnapshot, HubTurnForkedEvent,
};
