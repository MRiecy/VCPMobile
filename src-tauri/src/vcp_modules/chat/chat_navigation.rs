use super::chat_focus::{
    DeleteScope, FocusSnapshot, FocusTarget, CALL_IN_PROGRESS, DELETING, STALE,
};
use super::topic_service::{TopicSortMode, TOPIC_LIST_QUERY};
use super::voice_service::{self, VoiceCallState};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::{ActiveTopicView, HubConnectionManager};
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::topic_types::{OwnerKey, TopicKey};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};
use tauri::{AppHandle, Manager, Runtime, State};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedView {
    document_id: u64,
    focus: FocusSnapshot,
}

#[derive(Serialize)]
pub struct RegisteredIntent {
    focus: FocusSnapshot,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NavigationResult {
    Accepted { focus: FocusSnapshot },
    CallInProgress,
    Stale,
    Missing,
}

impl NavigationResult {
    fn from_focus(result: Result<FocusSnapshot, String>) -> Result<Self, String> {
        match result {
            Ok(focus) => Ok(Self::Accepted { focus }),
            Err(error) => Self::from_admission(error),
        }
    }

    fn from_admission(error: String) -> Result<Self, String> {
        match error.as_str() {
            STALE => Ok(Self::Stale),
            CALL_IN_PROGRESS => Ok(Self::CallInProgress),
            DELETING => Ok(Self::Stale),
            _ => Err(error),
        }
    }
}

#[tauri::command]
pub fn connect_chat_view<R: Runtime>(
    app: AppHandle<R>,
    webview: tauri::Webview<R>,
    calls: State<'_, VoiceCallState>,
) -> Result<ConnectedView, String> {
    let (document_id, focus) = calls.attach_chat_document()?;
    // Check after issuing the inert ticket: a replaced native host cannot
    // receive a ticket newer than the host that already superseded it.
    if !crate::vcp_modules::vcp_client::is_current_webview(&app, &webview) {
        return Err(STALE.into());
    }
    Ok(ConnectedView { document_id, focus })
}

#[tauri::command]
pub fn register_chat_navigation_intent(
    calls: State<'_, VoiceCallState>,
    document_id: u64,
    sequence: u64,
) -> Result<Option<RegisteredIntent>, String> {
    match calls.begin_navigation(document_id, sequence) {
        Ok(focus) => Ok(Some(RegisteredIntent { focus })),
        Err(error) if error == STALE => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Default)]
struct Selection<'a> {
    anchor_id: Option<&'a str>,
    select_recent: bool,
    remembered_topic_id: Option<&'a str>,
    sort_mode: TopicSortMode,
    restoring: bool,
}

async fn live_topic(
    connection: &mut SqliteConnection,
    owner: &OwnerKey,
    topic_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM topics WHERE owner_type=? AND owner_id=? AND topic_id=? AND deleted_at IS NULL AND is_archived = 0)",
    )
    .bind(&owner.owner_type)
    .bind(&owner.owner_id)
    .bind(topic_id)
    .fetch_one(connection)
    .await
}

/// Selection uses one SQLite read snapshot. Its result is only a candidate until
/// the call owner rechecks the document, intent and deletion scope at commit.
async fn resolve_target<R: Runtime>(
    app: Option<&AppHandle<R>>,
    pool: &SqlitePool,
    scope: Option<&DeleteScope>,
    selection: &Selection<'_>,
) -> Result<Option<FocusTarget>, sqlx::Error> {
    let Some(scope) = scope else {
        return Ok(selection
            .anchor_id
            .is_none()
            .then_some(FocusTarget::Welcome));
    };
    let (owner, requested_topic) = match scope {
        DeleteScope::Owner(owner) => (owner.clone(), None),
        DeleteScope::Topic(topic) => (
            OwnerKey::new(&topic.owner_type, &topic.owner_id),
            Some(topic.topic_id.as_str()),
        ),
    };
    // Hydrate an uncached remote anchor via Hub `around_msg_id` BEFORE opening
    // the SQLite read snapshot so search-to-message jumps never falsely return Missing.
    if let (Some(app), Some(anchor), DeleteScope::Topic(topic)) = (app, selection.anchor_id, scope)
    {
        if let (Some(hub), Some(db)) = (
            app.try_state::<HubConnectionManager>(),
            app.try_state::<DbState>(),
        ) {
            if let Some(client) = hub.online_client().await {
                let attachments_root = file_manager::get_attachments_root_dir(app).ok();
                if let Err(err) = hub
                    .paginator()
                    .ensure_anchor_hydrated(
                        db.inner(),
                        &client,
                        attachments_root.as_deref(),
                        topic,
                        anchor,
                    )
                    .await
                {
                    log::warn!(
                        "[ChatNavigation] Hub anchor hydration failed for {}/{}: {err}",
                        topic.topic_id,
                        anchor
                    );
                }
            }
        }
    }
    let mut tx = pool.begin().await?;
    let owner_query = match owner.owner_type.as_str() {
        "agent" => "SELECT EXISTS (SELECT 1 FROM agents WHERE owner_type='agent' AND agent_id=? AND deleted_at IS NULL)",
        "group" => "SELECT EXISTS (SELECT 1 FROM groups WHERE owner_type='group' AND group_id=? AND deleted_at IS NULL)",
        _ => return Ok(selection.restoring.then_some(FocusTarget::Welcome)),
    };
    let available: bool = sqlx::query_scalar(owner_query)
        .bind(&owner.owner_id)
        .fetch_one(&mut *tx)
        .await?;
    if !available {
        return Ok(selection.restoring.then_some(FocusTarget::Welcome));
    }
    let mut topic_id = None;
    if let Some(requested) = requested_topic {
        if live_topic(&mut tx, &owner, requested).await? {
            topic_id = Some(requested.to_owned());
        } else if !selection.restoring {
            return Ok(None);
        }
    } else if selection.select_recent {
        if let Some(remembered) = selection.remembered_topic_id {
            if live_topic(&mut tx, &owner, remembered).await? {
                topic_id = Some(remembered.to_owned());
            }
        }
        if topic_id.is_none() {
            let query = format!("{TOPIC_LIST_QUERY} LIMIT 1");
            topic_id = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
                .bind(&owner.owner_id)
                .bind(&owner.owner_type)
                .bind(selection.sort_mode.query_code())
                .fetch_optional(&mut *tx)
                .await?;
        }
    }
    if let Some(anchor) = selection.anchor_id {
        let Some(topic) = &topic_id else {
            return Ok(None);
        };
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE owner_type=? AND owner_id=? AND topic_id=? AND msg_id=? AND deleted_at IS NULL)",
        )
        .bind(&owner.owner_type)
        .bind(&owner.owner_id)
        .bind(topic)
        .bind(anchor)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            return Ok(None);
        }
    }
    tx.commit().await?;
    Ok(Some(match topic_id {
        Some(topic_id) => FocusTarget::Topic {
            owner_type: owner.owner_type,
            owner_id: owner.owner_id,
            topic_id,
        },
        None => FocusTarget::Owner {
            owner_type: owner.owner_type,
            owner_id: owner.owner_id,
        },
    }))
}

async fn sync_hub_active_topic_view<R: Runtime>(app: &AppHandle<R>, result: &NavigationResult) {
    let NavigationResult::Accepted { focus } = result else {
        return;
    };
    let Some(hub) = app.try_state::<HubConnectionManager>() else {
        return;
    };
    let view = match &focus.target {
        FocusTarget::Topic {
            owner_type,
            owner_id,
            topic_id,
        } => Some(ActiveTopicView {
            key: TopicKey::new(owner_type, owner_id, topic_id),
            pinned: focus.anchor_id.is_some(),
            anchor_id: focus.anchor_id.clone(),
        }),
        FocusTarget::Welcome | FocusTarget::Owner { .. } => None,
    };
    hub.set_active_topic_view(view).await;
}

async fn navigate<R: Runtime>(
    app: Option<&AppHandle<R>>,
    pool: &SqlitePool,
    calls: &VoiceCallState,
    document_id: u64,
    sequence: u64,
    target: FocusTarget,
    selection: Selection<'_>,
) -> Result<NavigationResult, String> {
    let scope = target.scope();
    if let Err(error) = calls.validate_navigation(document_id, sequence, scope.clone()) {
        return NavigationResult::from_admission(error);
    }
    let candidate = resolve_target(app, pool, scope.as_ref(), &selection).await;
    let target = match candidate {
        Ok(Some(target)) => target,
        other => {
            if let Err(error) = calls.validate_navigation(document_id, sequence, scope) {
                return NavigationResult::from_admission(error);
            }
            return match other {
                Err(error) => Err(error.to_string()),
                _ => Ok(NavigationResult::Missing),
            };
        }
    };
    NavigationResult::from_focus(calls.commit_navigation(
        document_id,
        sequence,
        target,
        selection.anchor_id.map(str::to_owned),
    ))
}

#[tauri::command]
pub async fn restore_chat_view<R: Runtime>(
    app: AppHandle<R>,
    db: State<'_, DbState>,
    calls: State<'_, VoiceCallState>,
    document_id: u64,
    hint: Option<FocusTarget>,
) -> Result<NavigationResult, String> {
    let result = restore(
        Some(&app),
        &db.pool,
        &calls,
        document_id,
        hint.unwrap_or_default(),
    )
    .await?;
    sync_hub_active_topic_view(&app, &result).await;
    Ok(result)
}

async fn restore<R: Runtime>(
    app: Option<&AppHandle<R>>,
    pool: &SqlitePool,
    calls: &VoiceCallState,
    document_id: u64,
    hint: FocusTarget,
) -> Result<NavigationResult, String> {
    let scope = hint.scope();
    match calls.begin_restore(document_id, scope.clone()) {
        Ok(focus) if focus.focus_revision != 0 => return Ok(NavigationResult::Accepted { focus }),
        Err(error) if error == DELETING => return restore_welcome(calls, document_id),
        Err(error) => return NavigationResult::from_admission(error),
        _ => {}
    }
    let candidate = resolve_target(
        app,
        pool,
        scope.as_ref(),
        &Selection {
            restoring: true,
            ..Selection::default()
        },
    )
    .await;
    let target = match candidate {
        Ok(target) => target.unwrap_or_default(),
        Err(error) => {
            return match calls.document_focus(document_id) {
                Ok(focus) if focus.focus_revision != 0 => Ok(NavigationResult::Accepted { focus }),
                Err(error) => NavigationResult::from_admission(error),
                _ => Err(error.to_string()),
            }
        }
    };
    match calls.commit_restore(document_id, target) {
        // A committed deletion can invalidate this hint between reading and
        // applying it. Establish a baseline without overriding a newer winner.
        Err(error) if error == STALE || error == DELETING => restore_welcome(calls, document_id),
        result => NavigationResult::from_focus(result),
    }
}

fn restore_welcome(calls: &VoiceCallState, document_id: u64) -> Result<NavigationResult, String> {
    match calls.begin_restore(document_id, None) {
        Ok(focus) if focus.focus_revision != 0 => Ok(NavigationResult::Accepted { focus }),
        Ok(_) => {
            NavigationResult::from_focus(calls.commit_restore(document_id, FocusTarget::Welcome))
        }
        Err(error) => NavigationResult::from_admission(error),
    }
}

#[tauri::command]
#[allow(
    clippy::too_many_arguments,
    reason = "Tauri IPC exposes named arguments"
)]
pub async fn request_chat_navigation<R: Runtime>(
    app: AppHandle<R>,
    db: State<'_, DbState>,
    calls: State<'_, VoiceCallState>,
    document_id: u64,
    sequence: u64,
    target: FocusTarget,
    anchor_id: Option<String>,
    select_recent: Option<bool>,
    remembered_topic_id: Option<String>,
    sort_mode: Option<TopicSortMode>,
) -> Result<NavigationResult, String> {
    if sequence == 0 {
        return Ok(NavigationResult::Stale);
    }
    let result = navigate(
        Some(&app),
        &db.pool,
        &calls,
        document_id,
        sequence,
        target,
        Selection {
            anchor_id: anchor_id.as_deref(),
            select_recent: select_recent.unwrap_or_default(),
            remembered_topic_id: remembered_topic_id.as_deref(),
            sort_mode: sort_mode.unwrap_or_default(),
            restoring: false,
        },
    )
    .await?;
    sync_hub_active_topic_view(&app, &result).await;
    Ok(result)
}

/// The tombstone is already committed. Report cleanup errors separately, so a
/// native audio teardown failure cannot turn a successful deletion into a retry.
pub(crate) async fn observe_target_deletion<R: Runtime>(app: &AppHandle<R>, scope: &DeleteScope) {
    if let Err(error) = voice_service::target_deleted(app, scope).await {
        log::error!("[Chat] Cleanup after target deletion failed: {error}");
    }
}
