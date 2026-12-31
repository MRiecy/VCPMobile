//! Unified Mobile Cloud Profile synchronization & VChat Account Login engine.
//!
//! Architecture:
//! - Single-sovereignty SQLite tables (`sovereignty.rs`)
//! - Self-contained `ProfileSection` contributors (`registry.rs`, `sections.rs`)
//! - Two-lane non-blocking pipeline (`engine.rs`): fast JSON snapshot control lane +
//!   attachment-grade background CAS Blob Worker (`voice_library`, `user_plugins`).

pub mod engine;
pub mod registry;
pub mod sections;
pub mod sovereignty;

pub use engine::{
    hub_account_login, hub_skip_login_onboarding, hub_switch_to_standalone, CloudProfileEngine,
};

use tauri::{AppHandle, Manager, Runtime};

/// Non-blocking signal invoked by `MobileCloud` write owners after committing local state.
pub fn notify_changed<R: Runtime>(app: &AppHandle<R>) {
    if let Some(engine) = app.try_state::<CloudProfileEngine>() {
        engine.notify_changed_bound();
    }
}

/// Triggered when `HubRuntime` transitions online so dirty offline config changes flush immediately.
pub fn notify_hub_online(app: &AppHandle) {
    if let Some(engine) = app.try_state::<CloudProfileEngine>() {
        engine.notify_hub_online(app);
    }
}
