//! Layer 4 public Hub facade ports.
//!
//! External modules (`chat`, `agent`, `group`, `infra`, `persistence`) MUST interact
//! with Hub exclusively through these 4 ports (plus DTOs in `hub::types` and `HubRuntime`
//! managed state registration) and never import `hub::{storage, transport, sync, runtime, live, outbox}`.

pub mod chat_port;
pub mod control_port;
pub mod mutation_port;
pub mod read_port;

pub use chat_port::{HubChatAction, HubChatPort, HubChatSubmitOutcome};
pub use control_port::HubControlPort;
pub use mutation_port::{HubMutation, HubMutationPort};
pub use read_port::{
    ActiveTopicView, EnsureOutcome, HubReadPort, OrdinalRange, TopicCacheState, TopicDbColumns,
    WindowReadIntent,
};
