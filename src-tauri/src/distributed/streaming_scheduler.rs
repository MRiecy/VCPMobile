//! Session-scoped scheduler for enabled `static` placeholder plugins.
//!
//! Authorization and plugin list are frozen when a Distributed WebSocket session starts;
//! changing enabled plugins closes the old session and reconnects with a fresh plan.
//! When zero `static` plugins are enabled, `StreamingScheduler::new` returns `None`
//! so no background timer or foreground lease is created.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use tauri::AppHandle;
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::vcp_modules::plugin_host::PluginHostState;

const DEFAULT_STATIC_POLL_SECS: u64 = 30;
const MIN_STATIC_POLL_SECS: u64 = 5;

#[derive(Clone)]
pub struct StreamingPluginSpec {
    pub name: String,
    pub placeholders: Vec<String>,
    pub interval: Duration,
    pub plugin_host: PluginHostState,
}

impl StreamingPluginSpec {
    pub fn from_manifest(
        name: String,
        placeholders: Vec<String>,
        poll_interval_secs: Option<u64>,
        plugin_host: PluginHostState,
    ) -> Self {
        let secs = poll_interval_secs
            .unwrap_or(DEFAULT_STATIC_POLL_SECS)
            .max(MIN_STATIC_POLL_SECS);
        Self {
            name,
            placeholders,
            interval: Duration::from_secs(secs),
            plugin_host,
        }
    }
}

#[derive(Clone, Default)]
pub struct StreamingPlan {
    pub plugins: Vec<StreamingPluginSpec>,
}

impl StreamingPlan {
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }
}

struct ScheduledPlugin {
    spec: StreamingPluginSpec,
    next_due: Instant,
}

pub struct StreamingScheduler {
    plugins: Vec<ScheduledPlugin>,
}

impl StreamingScheduler {
    pub fn new(plan: StreamingPlan) -> Option<Self> {
        if plan.is_empty() {
            return None;
        }
        let now = Instant::now();
        Some(Self {
            plugins: plan
                .plugins
                .into_iter()
                .map(|spec| ScheduledPlugin {
                    spec,
                    next_due: now,
                })
                .collect(),
        })
    }

    fn next_deadline(&self) -> Instant {
        self.plugins
            .iter()
            .map(|item| item.next_due)
            .min()
            .unwrap_or_else(Instant::now)
    }

    fn take_due(&mut self, now: Instant) -> Vec<StreamingPluginSpec> {
        let mut due = Vec::new();
        for scheduled in &mut self.plugins {
            if scheduled.next_due > now {
                continue;
            }
            due.push(scheduled.spec.clone());
            let interval = scheduled
                .spec
                .interval
                .max(Duration::from_secs(MIN_STATIC_POLL_SECS));
            while scheduled.next_due <= now {
                scheduled.next_due += interval;
            }
        }
        due
    }

    pub async fn run<F, Fut>(
        mut self,
        app: AppHandle,
        cancel_token: CancellationToken,
        mut publish: F,
    ) where
        F: FnMut(HashMap<String, String>) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        loop {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                _ = time::sleep_until(self.next_deadline()) => {}
            }

            let due = self.take_due(Instant::now());
            if due.is_empty() {
                continue;
            }

            let tag = format!("distributed:static-poll:{}", Uuid::new_v4());
            let _lease = StreamingForegroundLease::acquire(&app, tag);

            let mut placeholders = HashMap::new();
            for spec in due {
                match spec.plugin_host.poll_static_plugin(&app, &spec.name).await {
                    Ok(map) => {
                        for (k, v) in map {
                            placeholders.insert(k, v);
                        }
                    }
                    Err(error) => {
                        log::warn!(
                            "[Distributed] Static plugin '{}' poll failed: {}",
                            spec.name,
                            error
                        );
                        for key in spec.placeholders {
                            placeholders.insert(key, format!("本次采样不可用: {error}"));
                        }
                    }
                }
            }

            if placeholders.is_empty() {
                continue;
            }
            if let Err(error) = publish(placeholders).await {
                log::warn!("[Distributed] Static placeholder publish failed: {error}");
                break;
            }
        }
    }
}

struct StreamingForegroundLease {
    app: AppHandle,
    tag: String,
}

impl StreamingForegroundLease {
    fn acquire(app: &AppHandle, tag: String) -> Self {
        acquire_foreground(app, &tag);
        Self {
            app: app.clone(),
            tag,
        }
    }
}

impl Drop for StreamingForegroundLease {
    fn drop(&mut self) {
        release_foreground(&self.app, &self.tag);
    }
}

#[cfg(target_os = "android")]
fn acquire_foreground(app: &AppHandle, tag: &str) {
    if let Err(error) = tauri_plugin_vcp_mobile::stream::acquire_foreground_inner(
        app,
        tag,
        10,
        "distributed",
        false,
    ) {
        log::warn!("[Distributed] Failed to acquire static-poll foreground lease: {error}");
    }
}

#[cfg(not(target_os = "android"))]
fn acquire_foreground(_app: &AppHandle, _tag: &str) {}

#[cfg(target_os = "android")]
fn release_foreground(app: &AppHandle, tag: &str) {
    if let Err(error) = tauri_plugin_vcp_mobile::stream::release_foreground_inner(app, tag) {
        log::warn!("[Distributed] Failed to release static-poll foreground lease: {error}");
    }
}

#[cfg(not(target_os = "android"))]
fn release_foreground(_app: &AppHandle, _tag: &str) {}
