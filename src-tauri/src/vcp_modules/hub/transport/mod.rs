//! Layer 2 Hub transport modules (shared HTTP client, attachment coordinator, SurfaceSpec).

pub mod attachments;
pub mod client;
pub mod surface;

pub use attachments::{AttachmentHealHint, HubAttachmentCoordinator, HubAttachmentUploadError};
pub use client::{HubAvatarFetch, HubClient, HubClientError, HubMessagesQuery};
pub use surface::{build_agent_surface_spec, build_group_surface_spec, surface_to_submit_options};
