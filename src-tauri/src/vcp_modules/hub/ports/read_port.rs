//! Unified Hub Read Port for `chat_window`, `chat_navigation`, `turn_index`,
//! `message_service`, `topic_service`, and `db_manager` global search.

pub use crate::vcp_modules::hub::runtime::ActiveTopicView;
pub use crate::vcp_modules::hub::state::{OrdinalRange, TopicCacheState, TopicDbColumns};
pub use crate::vcp_modules::hub::sync::{EnsureOutcome, WindowReadIntent};

use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::storage::{
    prune_stale_local_archived_topics as storage_prune_archived, read_hub_topic_cache_record,
    TopicCacheRecord,
};
use crate::vcp_modules::hub::types::{
    HubArchivedTopicMessagesResponse, HubArchivedTopicsResponse, HubSearchCursor,
    HubSearchRequest, HubSearchResponse,
};
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::topic_types::TopicKey;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::time::Duration;
use tauri::{AppHandle, Manager, Runtime};

pub struct HubReadPort;

impl HubReadPort {
    pub fn is_online<R: Runtime>(app: &AppHandle<R>) -> bool {
        app.try_state::<HubRuntime>()
            .is_some_and(|runtime| runtime.is_online())
    }

    pub fn is_online_runtime(runtime: &HubRuntime) -> bool {
        runtime.is_online()
    }

    pub fn is_live_or_finalizing_turn(
        runtime: &HubRuntime,
        owner_type: &str,
        owner_id: &str,
        topic_id: &str,
        message_id: &str,
    ) -> bool {
        runtime
            .live()
            .is_live_or_finalizing_turn(owner_type, owner_id, topic_id, message_id)
    }

    /// Ensure SQLite contains the remote slice required by `intent`.
    /// Returns `(hub_online_after_ensure, Result<EnsureOutcome, String>)`.
    pub async fn ensure_window_ready<R: Runtime>(
        app: &AppHandle<R>,
        db: &DbState,
        key: &TopicKey,
        intent: WindowReadIntent,
    ) -> (bool, Result<EnsureOutcome, String>) {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return (false, Ok(EnsureOutcome::LocalOnly));
        };
        let Some(lease) = runtime.session_lease() else {
            return (false, Ok(EnsureOutcome::LocalOnly));
        };
        let executor = match runtime.ensure_executor(app) {
            Ok(ex) => ex,
            Err(err) => return (runtime.is_online(), Err(err)),
        };
        let attachments_root = file_manager::get_attachments_root_dir(app).ok();
        match runtime
            .paginator()
            .ensure_window_ready(
                &executor,
                &db.pool,
                &lease.client,
                &lease.hub_epoch,
                attachments_root.as_deref(),
                key,
                intent,
            )
            .await
        {
            Ok(outcome) => (true, Ok(outcome)),
            Err(err) => (runtime.is_online(), Err(err)),
        }
    }

    pub async fn ensure_anchor_hydrated<R: Runtime>(
        app: &AppHandle<R>,
        db: &DbState,
        key: &TopicKey,
        anchor_msg_id: &str,
    ) -> Result<bool, String> {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return Ok(false);
        };
        let Some(lease) = runtime.session_lease() else {
            return Ok(false);
        };
        let executor = runtime.ensure_executor(app)?;
        let attachments_root = file_manager::get_attachments_root_dir(app).ok();
        runtime
            .paginator()
            .ensure_anchor_hydrated(
                &executor,
                &db.pool,
                &lease.client,
                &lease.hub_epoch,
                attachments_root.as_deref(),
                key,
                anchor_msg_id,
            )
            .await
    }

    pub async fn set_active_topic_view<R: Runtime>(
        app: &AppHandle<R>,
        view: Option<ActiveTopicView>,
    ) {
        if let Some(runtime) = app.try_state::<HubRuntime>() {
            runtime.set_active_topic_view(view).await;
        }
    }

    pub async fn read_topic_cache_record(
        pool: &SqlitePool,
        key: &TopicKey,
    ) -> Result<Option<TopicCacheRecord>, String> {
        read_hub_topic_cache_record(pool, key).await
    }

    pub async fn search_messages_for_filter(
        runtime: &HubRuntime,
        filter: &crate::vcp_modules::persistence::db_manager::FtsSearchFilter,
        limit: usize,
        timeout: Duration,
    ) -> Result<Option<HubSearchResponse>, String> {
        let Some(lease) = runtime.session_lease() else {
            return Ok(None);
        };
        let cursor = match (
            filter.before_timestamp,
            &filter.before_owner_type,
            &filter.before_owner_id,
            &filter.before_topic_id,
            &filter.before_message_id,
        ) {
            (Some(ts), Some(ot), Some(oid), Some(tid), Some(mid)) => Some(HubSearchCursor {
                before_timestamp: ts,
                before_owner_type: ot.clone(),
                before_owner_id: oid.clone(),
                before_topic_id: tid.clone(),
                before_message_id: mid.clone(),
            }),
            _ => None,
        };
        let request = HubSearchRequest {
            query: filter.query.trim().to_string(),
            owner_type: filter.owner_type.clone(),
            owner_id: filter.owner_id.clone(),
            topic_id: filter.topic_id.clone(),
            role: filter.role.clone(),
            speaker_agent_id: filter.agent_id.clone(),
            start_time: filter.start_time,
            end_time: filter.end_time,
            sort: filter.sort.clone(),
            limit: Some(limit),
            offset: None,
            cursor,
        };
        lease
            .client
            .search_messages(&request, timeout)
            .await
            .map(Some)
            .map_err(|e| e.to_string())
    }

    pub async fn fetch_archived_topics(
        app: &AppHandle,
        owner_type: &str,
        owner_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Option<HubArchivedTopicsResponse>, String> {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return Ok(None);
        };
        let Some(lease) = runtime.session_lease() else {
            return Ok(None);
        };
        lease
            .client
            .archived_topics(Some(owner_type), Some(owner_id), Some(limit), Some(offset))
            .await
            .map(Some)
            .map_err(|e| e.to_string())
    }

    pub async fn prune_stale_local_archived_topics(
        app: &AppHandle,
        owner_type: &str,
        owner_id: &str,
        remote_archived_ids: HashSet<String>,
    ) -> Result<HashSet<String>, String> {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return Ok(HashSet::new());
        };
        let executor = runtime.ensure_executor(app)?;
        storage_prune_archived(&executor, owner_type, owner_id, remote_archived_ids).await
    }

    pub async fn fetch_archived_topic_messages(
        app: &AppHandle,
        key: &TopicKey,
        limit: usize,
        before_ordinal: Option<i64>,
    ) -> Result<Option<HubArchivedTopicMessagesResponse>, String> {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return Ok(None);
        };
        let Some(lease) = runtime.session_lease() else {
            return Ok(None);
        };
        lease
            .client
            .archived_topic_messages(key, limit, before_ordinal)
            .await
            .map(Some)
            .map_err(|e| e.to_string())
    }
}
