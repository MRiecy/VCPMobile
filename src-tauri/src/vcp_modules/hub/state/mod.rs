//! Layer 1 pure watermark state machine & concurrency primitives (zero IO, strict unidirectional dependency).

pub mod normalize;
pub mod revision;
pub mod single_flight;
pub mod watermark;

pub use normalize::{normalize_agent_dto, normalize_group_dto, normalize_topic_dto};
pub use revision::{VersionOrder, WatermarkVersion};
pub use single_flight::SingleFlight;
pub use watermark::{
    decide_topic_transition, OrdinalRange, SliceDirection, TopicCacheState, TopicDbColumns,
    TopicTransitionDecision, TopicTransitionEvent,
};
