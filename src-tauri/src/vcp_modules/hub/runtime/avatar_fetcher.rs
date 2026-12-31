//! Bounded-concurrency avatar downloader backed by [`HubWriteExecutor`] and
//! granular `AvatarsUpdated { owners }` broadcasts via [`HubEventEmitter`].

use super::supervisor::HubRuntime;
use crate::vcp_modules::hub::events::{HubAvatarsUpdatedEvent, HubEvent};
use crate::vcp_modules::hub::storage::apply_avatar_downloads_batch;
use crate::vcp_modules::hub::transport::{HubAvatarFetch, HubClient};
use crate::vcp_modules::hub::types::AvatarFetchTarget;
use crate::vcp_modules::topic_types::OwnerKey;
use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use tauri::AppHandle;
use tokio::sync::Semaphore;

const AVATAR_CONCURRENCY: usize = 5;
const AVATAR_DB_BATCH_SIZE: usize = 20;

struct InflightGuard {
    inflight: Arc<StdMutex<HashSet<(String, String)>>>,
    key: (String, String),
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inflight.lock() {
            guard.remove(&self.key);
        }
    }
}

pub(crate) struct AvatarFetcher {
    inflight: Arc<StdMutex<HashSet<(String, String)>>>,
    semaphore: Arc<Semaphore>,
}

impl Default for AvatarFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl AvatarFetcher {
    pub(crate) fn new() -> Self {
        Self {
            inflight: Arc::new(StdMutex::new(HashSet::new())),
            semaphore: Arc::new(Semaphore::new(AVATAR_CONCURRENCY)),
        }
    }

    pub(crate) fn spawn(
        &self,
        app: AppHandle,
        runtime: HubRuntime,
        client: HubClient,
        expected_generation: u64,
        targets: Vec<AvatarFetchTarget>,
    ) {
        if targets.is_empty() {
            return;
        }
        let inflight = self.inflight.clone();
        let semaphore = self.semaphore.clone();

        tauri::async_runtime::spawn(async move {
            let Ok(executor) = runtime.ensure_executor(&app) else {
                return;
            };

            let mut handles = Vec::with_capacity(targets.len());
            for target in targets {
                let dedup_key = (target.owner_type.clone(), target.owner_id.clone());
                {
                    let mut guard = inflight.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.insert(dedup_key.clone()) {
                        continue;
                    }
                }
                let inflight_c = inflight.clone();
                let sem = semaphore.clone();
                let client_c = client.clone();
                let runtime_c = runtime.clone();

                let handle = tokio::spawn(async move {
                    let _inflight_guard = InflightGuard {
                        inflight: inflight_c,
                        key: dedup_key,
                    };
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return None;
                    };
                    if !runtime_c.is_generation_current(expected_generation) {
                        return None;
                    }
                    match client_c
                        .avatar(
                            &target.owner_type,
                            &target.owner_id,
                            target.existing_etag.as_deref(),
                        )
                        .await
                    {
                        Ok(HubAvatarFetch::Fetched { bytes, mime_type }) => {
                            Some((target.owner_type, target.owner_id, mime_type, bytes))
                        }
                        Ok(HubAvatarFetch::NotModified | HubAvatarFetch::NotFound) => None,
                        Err(err) => {
                            log::debug!(
                                "[Hub] Avatar fetch skipped for {}/{}: {err}",
                                target.owner_type,
                                target.owner_id
                            );
                            None
                        }
                    }
                });
                handles.push(handle);
            }

            let mut downloaded: Vec<(String, String, String, Vec<u8>)> = Vec::new();
            for h in handles {
                if let Ok(Some(item)) = h.await {
                    downloaded.push(item);
                }
            }

            if downloaded.is_empty() || !runtime.is_generation_current(expected_generation) {
                return;
            }

            let mut updated_owners: Vec<OwnerKey> = Vec::new();
            for chunk in downloaded.chunks(AVATAR_DB_BATCH_SIZE) {
                if !runtime.is_generation_current(expected_generation) {
                    return;
                }
                match apply_avatar_downloads_batch(&executor, chunk.to_vec()).await {
                    Ok(owners) => updated_owners.extend(owners),
                    Err(err) => {
                        log::warn!(
                            "[Hub] Failed to store avatar batch ({} items): {err}",
                            chunk.len()
                        );
                    }
                }
            }

            if !updated_owners.is_empty() && runtime.is_generation_current(expected_generation) {
                runtime.emitter().emit(
                    &app,
                    &HubEvent::AvatarsUpdated(HubAvatarsUpdatedEvent::for_owners(updated_owners)),
                );
            }
        });
    }
}
