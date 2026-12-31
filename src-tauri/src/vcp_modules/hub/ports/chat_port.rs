//! Unified Hub Chat Port consolidating all 5 online chat submission flows
//! (single-chat send/edit-resend/voice, group send/edit-resend/voice, group JEV
//! opening, group member invite, and single/group regenerate) plus live stream
//! stop/interrupt/reconnect hooks.

use crate::vcp_modules::agent_service::{
    load_group_members as load_group_members_batch, read_agent_config_internal, AgentConfigState,
};
use crate::vcp_modules::chat::voice_service::VoiceReplyPolicy;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_service::{read_group_config_internal, GroupManagerState};
use crate::vcp_modules::group_speaking_policy::extract_clean_group_mentions;
use crate::vcp_modules::group_types::GroupChatMode;
use crate::vcp_modules::hub::events::{HubEvent, HubTopicUpdatedEvent};
use crate::vcp_modules::hub::live::HubVoiceTurnOutcome;
use crate::vcp_modules::hub::outbox::{scope_allows_pre_submit_local_fallback, OutboxFlushError};
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::shield::global_destructive_gen;
use crate::vcp_modules::hub::storage::writer::SubmittedQuestionPromotion;
use crate::vcp_modules::hub::transport::{
    build_agent_surface_spec, build_group_surface_spec, surface_to_submit_options,
    AttachmentHealHint,
};
use crate::vcp_modules::hub::types::{
    HubChatSubmitRequest, HubSubmitAttachmentRef, HubSubmitMessage, HubSubmitReceipt, HubTopicRef,
};
use crate::vcp_modules::infra::utils::{calculate_sha256, is_valid_cas_hash, now_millis};
use crate::vcp_modules::infra::vcp_http_endpoint::ChatRequestPurpose;
use crate::vcp_modules::infra::vcp_ws_activity::ChatActivityGuard;
use crate::vcp_modules::settings_manager::Settings;
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{
    freeze_chat_connection, ActiveGeneration, ActiveGroupTurns, StreamEvent,
};
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::sync::Arc;
use tauri::{ipc::Channel, AppHandle, Manager, Runtime};
use tokio_util::sync::CancellationToken;

pub enum HubChatSubmitOutcome {
    Handled(Value),
    FallbackToLocal,
}

pub enum HubChatAction<'a> {
    AgentMessage {
        agent_id: &'a str,
        topic_id: &'a str,
        user_message: &'a ChatMessage,
        reply_policy: Option<Arc<VoiceReplyPolicy>>,
    },
    GroupMessage {
        group_id: &'a str,
        topic_id: &'a str,
        user_message: &'a ChatMessage,
        reply_policy: Option<Arc<VoiceReplyPolicy>>,
    },
    GroupOpening {
        group_id: &'a str,
        topic_id: &'a str,
        action: &'a str,
    },
    GroupInvite {
        group_id: &'a str,
        topic_id: &'a str,
        agent_ids: &'a [String],
    },
    Regenerate {
        owner_type: &'a str,
        owner_id: &'a str,
        topic_id: &'a str,
        target_response_msg_id: &'a str,
        target_agent_id: Option<&'a str>,
        target_is_remote: bool,
    },
}

pub struct HubChatPort;

impl HubChatPort {
    /// Single unified online submission pipeline replacing 5 duplicated call-site copies.
    pub async fn try_submit(
        app: &AppHandle,
        db: &DbState,
        settings: Option<&Settings>,
        action: HubChatAction<'_>,
        cancel: &CancellationToken,
    ) -> Result<HubChatSubmitOutcome, String> {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return Ok(HubChatSubmitOutcome::FallbackToLocal);
        };

        let (topic_key, allow_pre_submit_fallback, is_regenerate, reply_policy, origin_msg_id) =
            match &action {
                HubChatAction::AgentMessage {
                    agent_id,
                    topic_id,
                    user_message,
                    reply_policy,
                } => (
                    TopicKey::new("agent", *agent_id, *topic_id),
                    true,
                    false,
                    reply_policy.clone(),
                    Some(user_message.id.clone()),
                ),
                HubChatAction::GroupMessage {
                    group_id,
                    topic_id,
                    user_message,
                    reply_policy,
                } => (
                    TopicKey::new("group", *group_id, *topic_id),
                    true,
                    false,
                    reply_policy.clone(),
                    Some(user_message.id.clone()),
                ),
                HubChatAction::GroupOpening {
                    group_id, topic_id, ..
                }
                | HubChatAction::GroupInvite {
                    group_id, topic_id, ..
                } => (
                    TopicKey::new("group", *group_id, *topic_id),
                    false,
                    false,
                    None,
                    None,
                ),
                HubChatAction::Regenerate {
                    owner_type,
                    owner_id,
                    topic_id,
                    target_is_remote,
                    ..
                } => {
                    if !*target_is_remote {
                        return Ok(HubChatSubmitOutcome::FallbackToLocal);
                    }
                    (
                        TopicKey::new(*owner_type, *owner_id, *topic_id),
                        false,
                        true,
                        None,
                        None,
                    )
                }
            };

        let Some(session) = runtime
            .resolve_online_chat_session(db, &topic_key, cancel)
            .await
        else {
            return Ok(HubChatSubmitOutcome::FallbackToLocal);
        };

        if cancel.is_cancelled() {
            return Ok(HubChatSubmitOutcome::Handled(
                cancelled_response(&db.pool, &topic_key, is_regenerate).await,
            ));
        }

        // Pre-flush validation for explicit group member invitations.
        if let HubChatAction::GroupInvite {
            group_id,
            agent_ids,
            ..
        } = &action
        {
            if agent_ids.is_empty() {
                return Err("请至少邀请一位群成员".to_string());
            }
            let group_state = app.state::<GroupManagerState>();
            let config = read_group_config_internal(app, &group_state, group_id).await?;
            for agent_id in *agent_ids {
                if !config.members.contains(agent_id) {
                    return Err(format!("成员 {agent_id} 不属于群组 {group_id}"));
                }
            }
        }

        let _activity = reply_policy
            .is_some()
            .then(|| ChatActivityGuard::acquire(app));

        // 1. Flush owner + topic Outbox barrier BEFORE submitting.
        if let Err(err) = runtime
            .outbox()
            .flush_scope(app, runtime.inner(), &topic_key, cancel)
            .await
        {
            match err {
                OutboxFlushError::Cancelled => {
                    return Ok(HubChatSubmitOutcome::Handled(
                        cancelled_response(&db.pool, &topic_key, is_regenerate).await,
                    ));
                }
                OutboxFlushError::Offline(msg) if allow_pre_submit_fallback => {
                    let can_fallback =
                        scope_allows_pre_submit_local_fallback(&db.pool, &topic_key)
                            .await
                            .unwrap_or(false)
                            && settings.is_some_and(|s| {
                                freeze_chat_connection(s, ChatRequestPurpose::Interactive).is_ok()
                            });
                    if can_fallback {
                        log::info!(
                            "[HubChatPort] Hub went offline during pre-submit flush; falling back to LocalDirectBackend"
                        );
                        return Ok(HubChatSubmitOutcome::FallbackToLocal);
                    }
                    return Err(format!("发送前同步失败: {msg}"));
                }
                other => {
                    let label = match &action {
                        HubChatAction::GroupOpening { .. } => "操作前同步失败",
                        HubChatAction::GroupInvite { .. } => "邀请前同步失败",
                        HubChatAction::Regenerate { .. } => "重新生成前同步失败",
                        _ => "发送前同步失败",
                    };
                    return Err(format!("{label}: {other}"));
                }
            }
        }

        if cancel.is_cancelled() {
            return Ok(HubChatSubmitOutcome::Handled(
                cancelled_response(&db.pool, &topic_key, is_regenerate).await,
            ));
        }

        // Apply group JEV `"continue"` debounce strictly AFTER `flush_scope` succeeds so
        // pre-submit flush retries never burn the debounce window.
        if let HubChatAction::GroupOpening {
            group_id, action, ..
        } = &action
        {
            if *action == "continue" {
                let group_state = app.state::<GroupManagerState>();
                let config = read_group_config_internal(app, &group_state, group_id).await?;
                app.state::<ActiveGroupTurns>().accept_continue(
                    &topic_key,
                    config.local_settings.mode_settings.jev.continue_debounce_ms,
                )?;
            }
        }

        // 2. Build SurfaceSpec + HubChatSubmitRequest.
        let (submit_req, invite_only_no_speakers) =
            build_submit_request(app, db, &topic_key, &action).await?;

        // Bump per-topic destructive generation BEFORE online regenerate (`remove_from` / `remove`)
        // so any concurrent pre-regenerate HTTP fetch rolls back rather than resurrecting old replies.
        if is_regenerate || submit_req.remove_from.is_some() || submit_req.remove.is_some() {
            global_destructive_gen().bump_topic(&topic_key);
        }

        // Uniformly register short-lived `question_id -> origin` mapping in `TurnPool`
        // for BOTH single-chat and group-chat submissions.
        if let Some(ref origin) = origin_msg_id {
            runtime
                .live()
                .register_question_origin(&topic_key, origin, origin)
                .await;
        }

        // 3. Submit to Desktop Hub with unified 422 attachment self-heal (NEVER fall back after dispatch).
        let hints = build_submit_attachment_hints(&submit_req);
        let submit_resp = match runtime
            .attachments()
            .run_with_heal(
                app,
                db,
                &session.client,
                Some(&session.hub_epoch),
                &hints,
                || session.client.chat_submit(&submit_req),
            )
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                if let Some(ref origin) = origin_msg_id {
                    runtime
                        .live()
                        .remove_question_origin(&topic_key, origin)
                        .await;
                }
                let prefix = if is_regenerate {
                    "在线重新生成提交失败: "
                } else {
                    ""
                };
                return Err(format!("{prefix}{err}"));
            }
        };

        if let (Some(ref origin), Some(ref server_msg_id)) =
            (&origin_msg_id, &submit_resp.message_id)
        {
            if !server_msg_id.is_empty() && server_msg_id != origin {
                runtime
                    .live()
                    .register_question_origin(&topic_key, server_msg_id, origin)
                    .await;
            }
        }

        // In-place watermark promotion for immediately admitted online user questions:
        // promotes local question row to `sync_origin = 'hub', remote_ordinal = q_ord` right away,
        // eliminating 100% false-gap refetches and question/answer bubble inversion.
        if !submit_resp.queued {
            if let (Some(q_ord), Some(q_msg_id)) = (
                submit_resp.question_ordinal.filter(|&o| o >= 0),
                origin_msg_id
                    .as_deref()
                    .or(submit_resp.message_id.as_deref())
                    .filter(|s| !s.is_empty()),
            ) {
                let writer_res = match runtime.writer() {
                    Some(w) => Ok(w),
                    None => runtime.ensure_executor(app),
                };
                if let Ok(writer) = writer_res {
                    let hub_epoch = submit_resp
                        .hub_epoch
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&session.hub_epoch)
                        .to_string();
                    match writer
                        .promote_submitted_question(SubmittedQuestionPromotion {
                            topic: topic_key.clone(),
                            message_id: q_msg_id.to_string(),
                            hub_epoch,
                            history_reset_seq: submit_resp.history_reset_seq.unwrap_or(0),
                            remote_msg_count: submit_resp
                                .remote_msg_count
                                .unwrap_or_else(|| q_ord.saturating_add(1)),
                            topic_seq: submit_resp.topic_seq.unwrap_or(0),
                            question_ordinal: q_ord,
                        })
                        .await
                    {
                        Ok(outcome) => {
                            if outcome.promoted {
                                runtime.emitter().emit(
                                    app,
                                    &HubEvent::TopicUpdated(HubTopicUpdatedEvent::from_key(
                                        &topic_key,
                                        1,
                                        false,
                                    )),
                                );
                            }
                            if outcome.needs_refresh {
                                runtime.refresh_topic_on_demand(app.clone(), topic_key.clone());
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                "[HubChatPort] Failed to promote submitted question {q_msg_id}: {err}"
                            );
                            runtime.refresh_topic_on_demand(app.clone(), topic_key.clone());
                        }
                    }
                }
            }
        }

        // 4. Format response / await D5 voice turn completion.
        if invite_only_no_speakers {
            if let Some(ref origin) = origin_msg_id {
                runtime
                    .live()
                    .remove_question_origin(&topic_key, origin)
                    .await;
            }
            return Ok(HubChatSubmitOutcome::Handled(json!({
                "status": "no_ai_response",
                "reason": "invite_only",
            })));
        }

        if reply_policy.is_some() {
            let outcome = runtime
                .live()
                .wait_for_voice_turn(
                    runtime.inner(),
                    &topic_key,
                    submit_resp.entry_id.as_deref(),
                    origin_msg_id.as_deref(),
                    submit_resp.replayed,
                    cancel,
                )
                .await;
            if let Some(ref origin) = origin_msg_id {
                runtime
                    .live()
                    .remove_question_origin(&topic_key, origin)
                    .await;
            }
            return match (&action, outcome) {
                (_, HubVoiceTurnOutcome::Cancelled) => {
                    Ok(HubChatSubmitOutcome::Handled(json!({ "status": "cancelled" })))
                }
                (_, HubVoiceTurnOutcome::Failed(err)) => Err(err),
                (HubChatAction::AgentMessage { .. }, HubVoiceTurnOutcome::Settled) => {
                    Ok(HubChatSubmitOutcome::Handled(json!({ "status": "sent" })))
                }
                (HubChatAction::AgentMessage { .. }, HubVoiceTurnOutcome::Detached) => {
                    Ok(HubChatSubmitOutcome::Handled(json!({
                        "status": "recovery_pending",
                    })))
                }
                (_, _) => Ok(HubChatSubmitOutcome::Handled(json!({
                    "status": "completed",
                }))),
            };
        }

        if is_regenerate {
            let msg_count = count_live_topic_messages(&db.pool, &topic_key).await?;
            return Ok(HubChatSubmitOutcome::Handled(json!({
                "generation": {
                    "status": "accepted",
                    "entryId": submit_resp.entry_id,
                    "queued": submit_resp.queued,
                    "replayed": submit_resp.replayed,
                },
                "msgCount": msg_count,
            })));
        }

        if matches!(
            action,
            HubChatAction::GroupOpening { .. } | HubChatAction::GroupInvite { .. }
        ) {
            return Ok(HubChatSubmitOutcome::Handled(json!({
                "status": "accepted",
            })));
        }

        Ok(HubChatSubmitOutcome::Handled(json!({
            "status": "accepted",
            "entryId": submit_resp.entry_id,
            "queued": submit_resp.queued,
            "replayed": submit_resp.replayed,
        })))
    }

    pub async fn has_active_streams_in_topic(app: &AppHandle, key: &TopicKey) -> bool {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return false;
        };
        runtime.live().has_active_streams_in_topic(key).await
    }

    pub async fn interrupt_turn(
        app: &AppHandle,
        key: &MessageKey,
    ) -> Option<Result<Value, String>> {
        let runtime = app.try_state::<HubRuntime>()?;
        runtime
            .live()
            .interrupt_hub_turn(runtime.inner(), key)
            .await
    }

    pub async fn interrupt_group_turn(
        app: &AppHandle,
        topic: &TopicKey,
    ) -> Option<Result<Value, String>> {
        let runtime = app.try_state::<HubRuntime>()?;
        runtime
            .live()
            .interrupt_hub_group_turn(runtime.inner(), topic)
            .await
    }

    pub async fn stop_topic_if_active(app: &AppHandle, topic: &TopicKey) -> bool {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return false;
        };
        runtime
            .live()
            .stop_topic_if_active(runtime.inner(), topic)
            .await
    }

    pub async fn attach_output_channel<R: Runtime>(
        app: &AppHandle<R>,
        channel: Channel<StreamEvent>,
        replace_connection: bool,
    ) -> Result<(Vec<ActiveGeneration>, Vec<Value>, Vec<Value>), String> {
        let Some(runtime) = app.try_state::<HubRuntime>() else {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        };
        runtime
            .live()
            .attach_output_channel(app, runtime.emitter(), channel, replace_connection)
            .await
    }
}

async fn build_submit_request(
    app: &AppHandle,
    db: &DbState,
    topic_key: &TopicKey,
    action: &HubChatAction<'_>,
) -> Result<(HubChatSubmitRequest, bool), String> {
    let agent_state = app.state::<AgentConfigState>();

    match action {
        HubChatAction::AgentMessage {
            agent_id,
            user_message,
            reply_policy,
            ..
        } => {
            let agent_config =
                read_agent_config_internal(app, &agent_state, agent_id, Some(true)).await?;
            let surface =
                build_agent_surface_spec(db, topic_key, &agent_config, reply_policy.as_deref())
                    .await?;
            let options = Some(surface_to_submit_options(surface)?);
            let (is_remote, updated_at) =
                inspect_message_remote_state(&db.pool, topic_key, &user_message.id)
                    .await
                    .unwrap_or((false, 0));

            let req = if is_remote {
                let receipt = build_submit_receipt(
                    topic_key,
                    "edit_resend",
                    &format!("{}:{updated_at}", user_message.id),
                    &format!(
                        "edit_resend:{}:{updated_at}:{}",
                        user_message.id, user_message.content
                    ),
                );
                HubChatSubmitRequest {
                    topic: HubTopicRef::from(topic_key),
                    message: None,
                    remove_from: None,
                    remove: None,
                    trigger: Some("reply".to_string()),
                    prompt: None,
                    immediate: None,
                    speakers: None,
                    opening: None,
                    receipt,
                    options,
                }
            } else {
                let submit_msg = build_hub_submit_message(&db.pool, topic_key, user_message).await?;
                let receipt = build_submit_receipt(
                    topic_key,
                    "send",
                    &user_message.id,
                    &format!("send:{}:{}", user_message.id, user_message.content),
                );
                HubChatSubmitRequest {
                    topic: HubTopicRef::from(topic_key),
                    message: Some(submit_msg),
                    remove_from: None,
                    remove: None,
                    trigger: None,
                    prompt: None,
                    immediate: None,
                    speakers: None,
                    opening: None,
                    receipt,
                    options,
                }
            };
            Ok((req, false))
        }
        HubChatAction::GroupMessage {
            group_id,
            user_message,
            reply_policy,
            ..
        } => {
            let group_state = app.state::<GroupManagerState>();
            let group_config = read_group_config_internal(app, &group_state, group_id).await?;
            let members = load_group_members(app, &agent_state, &group_config.members).await;
            let surface = build_group_surface_spec(
                db,
                topic_key,
                &group_config,
                &members,
                reply_policy.as_deref(),
            )
            .await?;
            let options = Some(surface_to_submit_options(surface)?);
            let (is_remote, updated_at) =
                inspect_message_remote_state(&db.pool, topic_key, &user_message.id)
                    .await
                    .unwrap_or((false, 0));

            let invite_only_mode = group_config.effective_mode() == GroupChatMode::InviteOnly;
            let mentioned_speakers: Option<Vec<String>> = if invite_only_mode {
                let pairs: Vec<(&str, &str)> = members
                    .iter()
                    .map(|m| (m.id.as_str(), m.name.as_str()))
                    .collect();
                let found = extract_clean_group_mentions(&user_message.content, &pairs);
                (!found.is_empty()).then_some(found)
            } else {
                None
            };
            let invite_only_no_speakers = invite_only_mode && mentioned_speakers.is_none();

            let req = if is_remote {
                let receipt = build_submit_receipt(
                    topic_key,
                    "edit_resend",
                    &format!("{}:{updated_at}", user_message.id),
                    &format!(
                        "group_edit_resend:{}:{updated_at}:{}",
                        user_message.id, user_message.content
                    ),
                );
                HubChatSubmitRequest {
                    topic: HubTopicRef::from(topic_key),
                    message: None,
                    remove_from: None,
                    remove: None,
                    trigger: Some("reply".to_string()),
                    prompt: None,
                    immediate: None,
                    speakers: mentioned_speakers,
                    opening: None,
                    receipt,
                    options,
                }
            } else {
                let submit_msg = build_hub_submit_message(&db.pool, topic_key, user_message).await?;
                let receipt = build_submit_receipt(
                    topic_key,
                    "send",
                    &user_message.id,
                    &format!("group_send:{}:{}", user_message.id, user_message.content),
                );
                HubChatSubmitRequest {
                    topic: HubTopicRef::from(topic_key),
                    message: Some(submit_msg),
                    remove_from: None,
                    remove: None,
                    trigger: None,
                    prompt: None,
                    immediate: None,
                    speakers: mentioned_speakers,
                    opening: None,
                    receipt,
                    options,
                }
            };
            Ok((req, invite_only_no_speakers))
        }
        HubChatAction::GroupOpening {
            group_id, action, ..
        } => {
            let group_state = app.state::<GroupManagerState>();
            let group_config = read_group_config_internal(app, &group_state, group_id).await?;
            let members = load_group_members(app, &agent_state, &group_config.members).await;
            let surface =
                build_group_surface_spec(db, topic_key, &group_config, &members, None).await?;
            let options = Some(surface_to_submit_options(surface)?);
            let opening = if *action == "start" {
                "random"
            } else {
                "continue"
            };
            let nonce = uuid::Uuid::new_v4().to_string();
            let req = HubChatSubmitRequest {
                topic: HubTopicRef::from(topic_key),
                message: None,
                remove_from: None,
                remove: None,
                trigger: Some("reply".to_string()),
                prompt: None,
                immediate: None,
                speakers: None,
                opening: Some(opening.to_string()),
                receipt: build_submit_receipt(
                    topic_key,
                    "opening",
                    &nonce,
                    &format!("opening:{opening}:{nonce}"),
                ),
                options,
            };
            Ok((req, false))
        }
        HubChatAction::GroupInvite {
            group_id,
            agent_ids,
            ..
        } => {
            let group_state = app.state::<GroupManagerState>();
            let group_config = read_group_config_internal(app, &group_state, group_id).await?;
            let mut invited_ids = Vec::with_capacity(agent_ids.len());
            for id in *agent_ids {
                if !invited_ids.contains(id) {
                    invited_ids.push(id.clone());
                }
            }
            let members = load_group_members(app, &agent_state, &group_config.members).await;
            let surface =
                build_group_surface_spec(db, topic_key, &group_config, &members, None).await?;
            let options = Some(surface_to_submit_options(surface)?);
            let nonce = uuid::Uuid::new_v4().to_string();
            let req = HubChatSubmitRequest {
                topic: HubTopicRef::from(topic_key),
                message: None,
                remove_from: None,
                remove: None,
                trigger: Some("reply".to_string()),
                prompt: None,
                immediate: None,
                speakers: Some(invited_ids.clone()),
                opening: None,
                receipt: build_submit_receipt(
                    topic_key,
                    "invite",
                    &nonce,
                    &format!("invite:{}:{nonce}", invited_ids.join(",")),
                ),
                options,
            };
            Ok((req, false))
        }
        HubChatAction::Regenerate {
            owner_type,
            owner_id,
            target_response_msg_id,
            target_agent_id,
            ..
        } => {
            let now = now_millis();
            let req = match *owner_type {
                "agent" => {
                    let agent_config =
                        read_agent_config_internal(app, &agent_state, owner_id, Some(true)).await?;
                    let surface =
                        build_agent_surface_spec(db, topic_key, &agent_config, None).await?;
                    let options = Some(surface_to_submit_options(surface)?);
                    let receipt = build_submit_receipt(
                        topic_key,
                        "regen",
                        &format!("{target_response_msg_id}:{now}"),
                        &format!("regen:{target_response_msg_id}:{now}"),
                    );
                    HubChatSubmitRequest {
                        topic: HubTopicRef::from(topic_key),
                        message: None,
                        remove_from: Some((*target_response_msg_id).to_string()),
                        remove: None,
                        trigger: Some("reply".to_string()),
                        prompt: None,
                        immediate: Some(true),
                        speakers: None,
                        opening: None,
                        receipt,
                        options,
                    }
                }
                "group" => {
                    let speaker_id = target_agent_id
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "该群聊回复缺少发言成员标识，无法重新生成".to_string())?
                        .to_string();
                    let group_state = app.state::<GroupManagerState>();
                    let group_config =
                        read_group_config_internal(app, &group_state, owner_id).await?;
                    let members = load_group_members(app, &agent_state, &group_config.members).await;
                    let surface =
                        build_group_surface_spec(db, topic_key, &group_config, &members, None)
                            .await?;
                    let options = Some(surface_to_submit_options(surface)?);
                    let receipt = build_submit_receipt(
                        topic_key,
                        "group_regen",
                        &format!("{target_response_msg_id}:{speaker_id}:{now}"),
                        &format!("group_regen:{target_response_msg_id}:{speaker_id}:{now}"),
                    );
                    HubChatSubmitRequest {
                        topic: HubTopicRef::from(topic_key),
                        message: None,
                        remove_from: None,
                        remove: Some((*target_response_msg_id).to_string()),
                        trigger: Some("reply".to_string()),
                        prompt: None,
                        immediate: Some(true),
                        speakers: Some(vec![speaker_id]),
                        opening: None,
                        receipt,
                        options,
                    }
                }
                other => return Err(format!("Unsupported conversation owner type: {other}")),
            };
            Ok((req, false))
        }
    }
}

async fn load_group_members(
    app: &AppHandle,
    agent_state: &AgentConfigState,
    member_ids: &[String],
) -> Vec<crate::vcp_modules::agent_types::AgentConfig> {
    load_group_members_batch(app, agent_state, member_ids).await
}

async fn count_live_topic_messages(pool: &SqlitePool, key: &TopicKey) -> Result<i32, String> {
    sqlx::query_scalar::<_, i32>(
        "SELECT COUNT(*) FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

async fn cancelled_response(pool: &SqlitePool, key: &TopicKey, is_regenerate: bool) -> Value {
    if is_regenerate {
        let msg_count = count_live_topic_messages(pool, key).await.unwrap_or(0);
        json!({
            "generation": { "status": "cancelled" },
            "msgCount": msg_count,
        })
    } else {
        json!({ "status": "cancelled" })
    }
}

async fn inspect_message_remote_state(
    pool: &SqlitePool,
    key: &TopicKey,
    msg_id: &str,
) -> Result<(bool, i64), String> {
    let row: Option<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT remote_ordinal, updated_at FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
           AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(msg_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(match row {
        Some((ord, updated_at)) => (ord.is_some(), updated_at),
        None => (false, 0),
    })
}

async fn build_hub_submit_message(
    pool: &SqlitePool,
    key: &TopicKey,
    msg: &ChatMessage,
) -> Result<HubSubmitMessage, String> {
    let rows = sqlx::query(
        "SELECT ma.hash, ma.display_name, ma.hidden_in_context, a.mime_type, a.size
         FROM message_attachments ma
         JOIN attachments a ON a.hash = ma.hash
         WHERE ma.owner_type = ? AND ma.owner_id = ? AND ma.topic_id = ? AND ma.msg_id = ?
         ORDER BY ma.attachment_order ASC",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(&msg.id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    let mut attachments = Vec::new();
    if !rows.is_empty() {
        for row in rows {
            let hash: String = row.try_get("hash").map_err(|e| e.to_string())?;
            let normalized = hash.trim().to_ascii_lowercase();
            if !is_valid_cas_hash(&normalized) {
                continue;
            }
            attachments.push(HubSubmitAttachmentRef {
                hash: normalized,
                name: row.try_get("display_name").unwrap_or_default(),
                mime_type: row
                    .try_get("mime_type")
                    .unwrap_or_else(|_| "application/octet-stream".to_string()),
                size: row.try_get::<i64, _>("size").unwrap_or(0).max(0) as u64,
                hidden_in_context: row.try_get::<i64, _>("hidden_in_context").unwrap_or(0) != 0,
            });
        }
    } else if let Some(atts) = msg.attachments.as_deref() {
        for att in atts {
            if let Some(hash) = att.hash.as_deref() {
                let normalized = hash.trim().to_ascii_lowercase();
                if is_valid_cas_hash(&normalized) {
                    attachments.push(HubSubmitAttachmentRef {
                        hash: normalized,
                        name: att.name.clone(),
                        mime_type: if att.r#type.is_empty() {
                            "application/octet-stream".to_string()
                        } else {
                            att.r#type.clone()
                        },
                        size: att.size,
                        hidden_in_context: att.hidden_in_context,
                    });
                }
            }
        }
    }

    Ok(HubSubmitMessage {
        id: msg.id.clone(),
        role: if msg.role.is_empty() {
            "user".to_string()
        } else {
            msg.role.clone()
        },
        name: msg.name.clone(),
        content: msg.content.clone(),
        timestamp: msg.timestamp,
        attachments,
    })
}

fn build_submit_receipt(
    key: &TopicKey,
    action: &str,
    discriminator: &str,
    fingerprint_source: &str,
) -> HubSubmitReceipt {
    let receipt_key = format!(
        "mobile:{}:{}:{}:{action}:{discriminator}",
        key.owner_type, key.owner_id, key.topic_id
    );
    let fingerprint = calculate_sha256(fingerprint_source.as_bytes());
    HubSubmitReceipt {
        key: receipt_key,
        fingerprint,
    }
}

fn build_submit_attachment_hints(
    request: &HubChatSubmitRequest,
) -> HashMap<String, AttachmentHealHint> {
    let mut hints = HashMap::new();
    if let Some(msg) = request.message.as_ref() {
        for att in &msg.attachments {
            hints
                .entry(att.hash.to_ascii_lowercase())
                .or_insert_with(|| AttachmentHealHint {
                    name: att.name.clone(),
                    mime_type: (!att.mime_type.trim().is_empty()).then(|| att.mime_type.clone()),
                });
        }
    }
    hints
}
