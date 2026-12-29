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
        "SELECT EXISTS (SELECT 1 FROM topics WHERE owner_type=? AND owner_id=? AND topic_id=? AND deleted_at IS NULL)",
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

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::Manager;

    #[test]
    fn a_replaced_webview_cannot_acquire_a_later_document_ticket() {
        let previous_app = tauri::test::mock_app();
        let app = tauri::test::mock_app();
        let view = |app: &tauri::App<tauri::test::MockRuntime>| {
            tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .build()
            .unwrap()
        };
        let old = view(&previous_app);
        let current = view(&app);
        app.manage(VoiceCallState::default());
        let calls = app.state::<VoiceCallState>();
        let active = connect_chat_view(
            app.handle().clone(),
            current.as_ref().clone(),
            calls.clone(),
        )
        .unwrap();
        calls.begin_navigation(active.document_id, 1).unwrap();
        assert_eq!(
            connect_chat_view(app.handle().clone(), old.as_ref().clone(), calls.clone())
                .err()
                .as_deref(),
            Some(STALE)
        );
        assert!(calls.begin_navigation(active.document_id, 2).is_ok());
    }

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../../../migrations/0109_hub_foundation.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO agents(owner_type,agent_id,name,model,updated_at) VALUES('agent','a','A','m',1);
             INSERT INTO groups(owner_type,group_id,name,updated_at) VALUES('group','a','G',1);
             INSERT INTO topics(owner_type,owner_id,topic_id,title,created_at,updated_at) VALUES
               ('agent','a','first','First',1,4),('agent','a','second','Second',2,3),
               ('group','a','first','First group',1,1);
             INSERT INTO messages(owner_type,owner_id,topic_id,msg_id,role,content,timestamp,created_at,updated_at) VALUES
               ('group','a','first','anchor','user','group only',1,1,1),
               ('agent','a','second','newer-anchor','user','accepted anchor',1,1,1);",
        ).execute(&pool).await.unwrap();
        pool
    }

    fn topic(id: &str) -> FocusTarget {
        FocusTarget::Topic {
            owner_type: "agent".into(),
            owner_id: "a".into(),
            topic_id: id.into(),
        }
    }

    #[tokio::test]
    async fn rejected_anchor_keeps_the_previous_focus_and_excludes_superseded_intents() {
        let db = pool().await;
        let calls = VoiceCallState::default();
        let (doc, _) = calls.attach_chat_document().unwrap();
        calls.begin_navigation(doc, 1).unwrap();
        let NavigationResult::Accepted { focus } =
            navigate::<tauri::test::MockRuntime>(None, &db, &calls, doc, 1, topic("second"), Selection::default())
                .await
                .unwrap()
        else {
            panic!("initial topic was not accepted");
        };
        calls.begin_navigation(doc, 2).unwrap();
        calls.begin_navigation(doc, 3).unwrap();
        let anchor = Selection {
            anchor_id: Some("anchor"),
            ..Selection::default()
        };
        assert!(matches!(
            navigate::<tauri::test::MockRuntime>(None, &db, &calls, doc, 3, topic("first"), anchor)
                .await
                .unwrap(),
            NavigationResult::Missing
        ));
        assert!(matches!(
            navigate::<tauri::test::MockRuntime>(None, &db, &calls, doc, 2, topic("first"), Selection::default())
                .await
                .unwrap(),
            NavigationResult::Stale
        ));
        assert_eq!(calls.document_focus(doc).unwrap(), focus);
    }

    #[tokio::test]
    async fn resolve_target_honors_sort_remembered_topic_and_cold_start_fallback() {
        let db = pool().await;
        let owner = DeleteScope::Owner(OwnerKey::new("agent", "a"));
        let mut selected = Selection {
            select_recent: true,
            remembered_topic_id: Some("gone"),
            ..Selection::default()
        };
        assert_eq!(
            resolve_target::<tauri::test::MockRuntime>(None, &db, Some(&owner), &selected)
                .await
                .unwrap(),
            Some(topic("second"))
        );
        selected.sort_mode = TopicSortMode::Updated;
        assert_eq!(
            resolve_target::<tauri::test::MockRuntime>(None, &db, Some(&owner), &selected)
                .await
                .unwrap(),
            Some(topic("first"))
        );
        selected.remembered_topic_id = Some("second");
        assert_eq!(
            resolve_target::<tauri::test::MockRuntime>(None, &db, Some(&owner), &selected)
                .await
                .unwrap(),
            Some(topic("second"))
        );

        // Cold start drops only the missing part of the device preference.
        let cold = Selection {
            restoring: true,
            ..Selection::default()
        };
        let scope = topic("missing").scope().unwrap();
        let owner_target = FocusTarget::Owner {
            owner_type: "agent".into(),
            owner_id: "a".into(),
        };
        assert_eq!(
            resolve_target::<tauri::test::MockRuntime>(None, &db, Some(&scope), &cold)
                .await
                .unwrap(),
            Some(owner_target)
        );
        sqlx::query("UPDATE agents SET deleted_at=7")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            resolve_target::<tauri::test::MockRuntime>(None, &db, Some(&scope), &cold)
                .await
                .unwrap(),
            Some(FocusTarget::Welcome)
        );
    }

    #[tokio::test]
    async fn cold_restore_and_an_explicit_selection_can_finish_in_either_order() {
        let db = pool().await;
        let calls = VoiceCallState::default();
        let (document, _) = calls.attach_chat_document().unwrap();
        calls.begin_navigation(document, 1).unwrap();
        let NavigationResult::Accepted { focus } =
            restore::<tauri::test::MockRuntime>(None, &db, &calls, document, topic("first"))
                .await
                .unwrap()
        else {
            panic!("a pending user choice must still have a baseline");
        };
        assert_eq!(focus.target, topic("first"));
        assert!(matches!(
            navigate::<tauri::test::MockRuntime>(
                None,
                &db,
                &calls,
                document,
                1,
                topic("second"),
                Selection::default()
            )
            .await
            .unwrap(),
            NavigationResult::Accepted { .. }
        ));
        assert_eq!(
            calls.document_focus(document).unwrap().target,
            topic("second")
        );

        let calls = VoiceCallState::default();
        let (document, _) = calls.attach_chat_document().unwrap();
        let db_in_use = db.acquire().await.unwrap();
        let restore_hint =
            restore::<tauri::test::MockRuntime>(None, &db, &calls, document, topic("first"));
        tokio::pin!(restore_hint);
        assert!(futures_util::poll!(&mut restore_hint).is_pending());
        calls.begin_navigation(document, 1).unwrap();
        let accepted = calls
            .commit_navigation(document, 1, topic("second"), Some("newer-anchor".into()))
            .unwrap();
        drop(db_in_use);
        let NavigationResult::Accepted { focus } = restore_hint.await.unwrap() else {
            panic!("restore must return the already accepted user choice");
        };
        assert_eq!(focus, accepted);
    }

    #[tokio::test]
    async fn reselecting_current_topic_without_anchor_preserves_window_revision() {
        let db = pool().await;
        let calls = VoiceCallState::default();
        let (doc, _) = calls.attach_chat_document().unwrap();
        calls.begin_navigation(doc, 1).unwrap();
        let NavigationResult::Accepted { focus: initial } =
            navigate::<tauri::test::MockRuntime>(None, &db, &calls, doc, 1, topic("second"), Selection::default())
                .await
                .unwrap()
        else {
            panic!("initial topic was not accepted");
        };

        // An older in-flight navigation to another topic is still superseded when
        // re-selecting the active owner resolves back to the current topic.
        calls.begin_navigation(doc, 2).unwrap();
        calls.begin_navigation(doc, 3).unwrap();
        let owner = FocusTarget::Owner {
            owner_type: "agent".into(),
            owner_id: "a".into(),
        };
        let reselect = Selection {
            select_recent: true,
            remembered_topic_id: Some("second"),
            ..Selection::default()
        };
        let NavigationResult::Accepted { focus: repeated } =
            navigate::<tauri::test::MockRuntime>(None, &db, &calls, doc, 3, owner.clone(), reselect)
                .await
                .unwrap()
        else {
            panic!("re-selecting active owner was not accepted");
        };
        assert_eq!(repeated, initial);
        assert!(matches!(
            navigate::<tauri::test::MockRuntime>(None, &db, &calls, doc, 2, topic("first"), Selection::default())
                .await
                .unwrap(),
            NavigationResult::Stale
        ));

        // Anchored navigation to the same topic still advances window_revision,
        // while a later unanchored re-selection preserves it.
        calls.begin_navigation(doc, 4).unwrap();
        let NavigationResult::Accepted { focus: anchored } = navigate::<tauri::test::MockRuntime>(
            None,
            &db,
            &calls,
            doc,
            4,
            topic("second"),
            Selection {
                anchor_id: Some("newer-anchor"),
                ..Selection::default()
            },
        )
        .await
        .unwrap()
        else {
            panic!("anchored navigation was not accepted");
        };
        assert_eq!(anchored.focus_revision, initial.focus_revision);
        assert_eq!(anchored.window_revision, initial.window_revision + 1);
        assert_eq!(anchored.anchor_id.as_deref(), Some("newer-anchor"));

        calls.begin_navigation(doc, 5).unwrap();
        let NavigationResult::Accepted { focus: kept } = navigate::<tauri::test::MockRuntime>(
            None,
            &db,
            &calls,
            doc,
            5,
            owner,
            Selection {
                select_recent: true,
                remembered_topic_id: Some("second"),
                ..Selection::default()
            },
        )
        .await
        .unwrap()
        else {
            panic!("unanchored re-selection after anchor was not accepted");
        };
        assert_eq!(kept, anchored);
    }
}
