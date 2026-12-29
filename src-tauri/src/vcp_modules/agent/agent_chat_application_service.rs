use crate::vcp_modules::agent_service::{read_agent_config_internal, AgentConfigState};
use crate::vcp_modules::chat::voice_service::VoiceReplyPolicy;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::outbox::{
    scope_allows_pre_submit_local_fallback, OutboxFlushError,
};
use crate::vcp_modules::hub::stream_bridge::{
    await_hub_turn, build_hub_submit_message, build_submit_receipt, inspect_message_remote_state,
    submit_chat_with_attachment_heal, HubTurnOutcome,
};
use crate::vcp_modules::hub::surface::{build_agent_surface_spec, surface_to_submit_options};
use crate::vcp_modules::hub::types::{HubChatSubmitRequest, HubTopicRef};
use crate::vcp_modules::hub::HubConnectionManager;
use crate::vcp_modules::infra::vcp_http_endpoint::ChatRequestPurpose;
use crate::vcp_modules::infra::vcp_ws_activity::ChatActivityGuard;
use crate::vcp_modules::message_service;
use crate::vcp_modules::settings_manager::{read_config, ChatEndpointMode, Settings, SettingsState};
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{
    freeze_chat_connection, message_transport_request_id, perform_vcp_request_registered,
    ActiveRequestLease, ActiveRequests, ChatConnectionSnapshot, StreamEvent, VcpRequestPayload,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{ipc::Channel, AppHandle, Manager, State};
use tauri_plugin_vcp_mobile::stream::{ForegroundLease, ForegroundTask};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentChatPayload {
    pub agent_id: String,
    pub topic_id: String,
    pub user_message: ChatMessage,
}

/// Register the real request before preparation awaits, without creating a
/// pending database message until configuration and context are ready.
pub(crate) struct PreparedAgentRequest {
    key: MessageKey,
    _lease: ActiveRequestLease,
    _activity: ChatActivityGuard,
    cancellation_token: CancellationToken,
}

impl PreparedAgentRequest {
    pub(crate) fn acquire(
        app: &AppHandle<impl tauri::Runtime>,
        requests: &ActiveRequests,
        agent_id: &str,
        topic_id: &str,
        origin_user_message_id: &str,
        channel: Option<Channel<StreamEvent>>,
        cancellation_token: CancellationToken,
    ) -> Result<Self, String> {
        let key = MessageKey::new(
            TopicKey::new("agent", agent_id, topic_id),
            format!("msg_{}", uuid::Uuid::new_v4()),
        );
        let (lease, cancellation_token) = ActiveRequestLease::try_acquire_with_cancellation(
            requests.0.clone(),
            key.clone(),
            cancellation_token,
        )?;
        let activity = ChatActivityGuard::acquire(app);
        lease.set_origin_user_message(origin_user_message_id)?;
        lease.bind_output(app, channel)?;
        Ok(Self {
            key,
            _lease: lease,
            _activity: activity,
            cancellation_token,
        })
    }
}

enum HubAgentAttempt {
    Handled(Value),
    FallbackToLocal,
}

#[allow(clippy::too_many_arguments)]
async fn try_hub_agent_chat(
    app_handle: &AppHandle,
    agent_state: &AgentConfigState,
    db_state: &DbState,
    settings: &Settings,
    payload: &AgentChatPayload,
    stream_channel: Option<Channel<StreamEvent>>,
    reply_policy: Option<Arc<VoiceReplyPolicy>>,
    cancel: &CancellationToken,
) -> Result<HubAgentAttempt, String> {
    let Some(hub) = app_handle.try_state::<HubConnectionManager>() else {
        return Ok(HubAgentAttempt::FallbackToLocal);
    };
    let topic_key = TopicKey::new("agent", &payload.agent_id, &payload.topic_id);
    let Some(client) = hub
        .resolve_online_chat_client(db_state, &topic_key, cancel)
        .await
    else {
        return Ok(HubAgentAttempt::FallbackToLocal);
    };

    if cancel.is_cancelled() {
        return Ok(HubAgentAttempt::Handled(json!({ "status": "cancelled" })));
    }

    let _activity = ChatActivityGuard::acquire(app_handle);
    let bridge = hub.stream_bridge();
    let (request_id, done_rx) = bridge
        .begin_preparing_turn(
            app_handle,
            topic_key.clone(),
            Some(payload.user_message.id.clone()),
            stream_channel,
            cancel.clone(),
        )
        .await;

    // 1. Flush owner + topic Outbox barrier (uploads raw CAS attachments, flushes edits/truncations/topic.create).
    if let Err(err) = hub
        .outbox()
        .flush_scope(app_handle, hub.inner(), &topic_key, cancel)
        .await
    {
        match err {
            OutboxFlushError::Cancelled => {
                bridge
                    .finish_preparing(request_id, HubTurnOutcome::Cancelled)
                    .await;
                return Ok(HubAgentAttempt::Handled(json!({ "status": "cancelled" })));
            }
            OutboxFlushError::Offline(msg) => {
                // Step 3 Q4-A: BEFORE `submit` is sent, if only attachment uploads remain and
                // local ToolBox URL is configured, allow graceful fallback to LocalDirectBackend.
                let can_fallback = scope_allows_pre_submit_local_fallback(&db_state.pool, &topic_key)
                    .await
                    .unwrap_or(false)
                    && freeze_chat_connection(settings, ChatRequestPurpose::Interactive).is_ok();
                bridge
                    .finish_preparing(request_id, HubTurnOutcome::Detached)
                    .await;
                if can_fallback {
                    log::info!(
                        "[AgentChatAppService] Hub went offline during pre-submit flush; falling back to LocalDirectBackend"
                    );
                    return Ok(HubAgentAttempt::FallbackToLocal);
                }
                return Err(format!("发送前同步失败: {msg}"));
            }
            other => {
                bridge
                    .finish_preparing(request_id, HubTurnOutcome::Failed(other.to_string()))
                    .await;
                return Err(format!("发送前同步失败: {other}"));
            }
        }
    }

    if cancel.is_cancelled() {
        bridge
            .finish_preparing(request_id, HubTurnOutcome::Cancelled)
            .await;
        return Ok(HubAgentAttempt::Handled(json!({ "status": "cancelled" })));
    }

    // 2. Build SurfaceSpec from local AgentConfig + mobile injection rules + optional voice guidance.
    let agent_config =
        match read_agent_config_internal(app_handle, agent_state, &payload.agent_id, Some(true))
            .await
        {
            Ok(cfg) => cfg,
            Err(err) => {
                bridge
                    .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                    .await;
                return Err(err);
            }
        };
    let surface = match build_agent_surface_spec(
        db_state,
        &topic_key,
        &agent_config,
        reply_policy.as_deref(),
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            bridge
                .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                .await;
            return Err(err);
        }
    };
    let options = match surface_to_submit_options(surface) {
        Ok(opt) => Some(opt),
        Err(err) => {
            bridge
                .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                .await;
            return Err(err);
        }
    };

    // 3. Distinguish edit_resend (message already on desktop -> trigger="reply", NO duplicate message)
    //    vs brand-new user message (message=Some(...)).
    let (is_remote, updated_at) =
        inspect_message_remote_state(&db_state.pool, &topic_key, &payload.user_message.id)
            .await
            .unwrap_or((false, 0));

    let submit_req = if is_remote {
        let receipt = build_submit_receipt(
            &topic_key,
            "edit_resend",
            &format!("{}:{updated_at}", payload.user_message.id),
            &format!(
                "edit_resend:{}:{updated_at}:{}",
                payload.user_message.id, payload.user_message.content
            ),
        );
        HubChatSubmitRequest {
            topic: HubTopicRef::from(&topic_key),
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
        let submit_msg =
            match build_hub_submit_message(&db_state.pool, &topic_key, &payload.user_message).await
            {
                Ok(m) => m,
                Err(err) => {
                    bridge
                        .finish_preparing(request_id, HubTurnOutcome::Failed(err.clone()))
                        .await;
                    return Err(err);
                }
            };
        let receipt = build_submit_receipt(
            &topic_key,
            "send",
            &payload.user_message.id,
            &format!("send:{}:{}", payload.user_message.id, payload.user_message.content),
        );
        HubChatSubmitRequest {
            topic: HubTopicRef::from(&topic_key),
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

    // 4. Submit to Desktop Hub (once dispatched, NEVER fall back to LocalDirectBackend!).
    let submit_resp =
        match submit_chat_with_attachment_heal(app_handle, hub.inner(), &client, &submit_req).await
        {
            Ok(resp) => resp,
            Err(err) => {
                let msg = err.to_string();
                bridge
                    .finish_preparing(request_id, HubTurnOutcome::Failed(msg.clone()))
                    .await;
                return Err(msg);
            }
        };

    bridge
        .mark_submitted(request_id, submit_resp.entry_id.clone())
        .await;

    // 5. Await authoritative turn settlement via /ws-hub (turn_snapshot / turn_delta / turn_end).
    let outcome = await_hub_turn(app_handle, hub.inner(), &topic_key, request_id, done_rx, cancel).await;
    match outcome {
        HubTurnOutcome::Settled { reply_id, .. } => Ok(HubAgentAttempt::Handled(json!({
            "status": "sent",
            "messageId": reply_id,
        }))),
        HubTurnOutcome::Cancelled => Ok(HubAgentAttempt::Handled(json!({
            "status": "cancelled",
        }))),
        HubTurnOutcome::OrphanReconciled | HubTurnOutcome::Detached => {
            Ok(HubAgentAttempt::Handled(json!({
                "status": "recovery_pending",
            })))
        }
        HubTurnOutcome::Failed(err) => Err(err),
    }
}

#[tauri::command]
pub async fn handle_agent_chat_message(
    app_handle: AppHandle,
    agent_state: State<'_, AgentConfigState>,
    db_state: State<'_, DbState>,
    active_requests: State<'_, ActiveRequests>,
    settings_state: State<'_, SettingsState>,
    payload: AgentChatPayload,
    stream_channel: Channel<crate::vcp_modules::vcp_client::StreamEvent>,
) -> Result<Value, String> {
    let settings = read_config(app_handle.clone(), settings_state).await?;
    let cancel = CancellationToken::new();
    match try_hub_agent_chat(
        &app_handle,
        &agent_state,
        &db_state,
        &settings,
        &payload,
        Some(stream_channel.clone()),
        None,
        &cancel,
    )
    .await?
    {
        HubAgentAttempt::Handled(val) => return Ok(val),
        HubAgentAttempt::FallbackToLocal => {}
    }

    let request = PreparedAgentRequest::acquire(
        &app_handle,
        &active_requests,
        &payload.agent_id,
        &payload.topic_id,
        &payload.user_message.id,
        Some(stream_channel.clone()),
        cancel,
    )?;
    let endpoint_mode = settings.server.endpoint_mode;
    let connection = freeze_chat_connection(&settings, ChatRequestPurpose::Interactive)?;
    let wry_app = app_handle.clone();
    process_prepared_agent_chat_message_inner(
        app_handle,
        Some(wry_app),
        Some(endpoint_mode),
        agent_state,
        db_state,
        request,
        payload,
        connection,
        Some(stream_channel),
        false, // append_user_msg
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn internal_process_agent_chat_message(
    app_handle: AppHandle,
    agent_state: State<'_, AgentConfigState>,
    db_state: State<'_, DbState>,
    active_requests: State<'_, ActiveRequests>,
    payload: AgentChatPayload,
    connection: ChatConnectionSnapshot,
    stream_channel: Channel<crate::vcp_modules::vcp_client::StreamEvent>,
    append_user_msg: bool,
) -> Result<Value, String> {
    let request = PreparedAgentRequest::acquire(
        &app_handle,
        &active_requests,
        &payload.agent_id,
        &payload.topic_id,
        &payload.user_message.id,
        Some(stream_channel.clone()),
        CancellationToken::new(),
    )?;
    let wry_app = app_handle.clone();
    process_prepared_agent_chat_message_inner(
        app_handle,
        Some(wry_app),
        None,
        agent_state,
        db_state,
        request,
        payload,
        connection,
        Some(stream_channel),
        append_user_msg,
        None,
    )
    .await
}

fn infer_endpoint_mode_from_url(endpoint_url: &str) -> ChatEndpointMode {
    let path_part = endpoint_url
        .split(['?', '#'])
        .next()
        .unwrap_or(endpoint_url);
    if path_part
        .trim_end_matches('/')
        .ends_with("/v1/chatvcp/completions")
    {
        ChatEndpointMode::VcpTools
    } else {
        ChatEndpointMode::Standard
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_prepared_agent_chat_message(
    app_handle: AppHandle,
    agent_state: State<'_, AgentConfigState>,
    db_state: State<'_, DbState>,
    request: PreparedAgentRequest,
    payload: AgentChatPayload,
    connection: Option<ChatConnectionSnapshot>,
    stream_channel: Option<Channel<StreamEvent>>,
    append_user_msg: bool,
    reply_policy: Option<Arc<VoiceReplyPolicy>>,
) -> Result<Value, String> {
    let settings = read_config(app_handle.clone(), app_handle.state::<SettingsState>()).await?;
    let cancel = request.cancellation_token.clone();

    if !append_user_msg {
        if let Some(hub) = app_handle.try_state::<HubConnectionManager>() {
            let topic_key = TopicKey::new("agent", &payload.agent_id, &payload.topic_id);
            if hub
                .resolve_online_chat_client(&db_state, &topic_key, &cancel)
                .await
                .is_some()
            {
                // Release local fake-ID lease before HubStreamBridge takes ownership under authoritative replyId.
                drop(request);
                match try_hub_agent_chat(
                    &app_handle,
                    &agent_state,
                    &db_state,
                    &settings,
                    &payload,
                    stream_channel.clone(),
                    reply_policy.clone(),
                    &cancel,
                )
                .await?
                {
                    HubAgentAttempt::Handled(val) => return Ok(val),
                    HubAgentAttempt::FallbackToLocal => {
                        let reacquired = PreparedAgentRequest::acquire(
                            &app_handle,
                            &app_handle.state::<ActiveRequests>(),
                            &payload.agent_id,
                            &payload.topic_id,
                            &payload.user_message.id,
                            stream_channel.clone(),
                            cancel,
                        )?;
                        let conn = match connection {
                            Some(c) => c,
                            None => {
                                freeze_chat_connection(&settings, ChatRequestPurpose::Interactive)?
                            }
                        };
                        let wry_app = app_handle.clone();
                        return process_prepared_agent_chat_message_inner(
                            app_handle,
                            Some(wry_app),
                            Some(settings.server.endpoint_mode),
                            agent_state,
                            db_state,
                            reacquired,
                            payload,
                            conn,
                            stream_channel,
                            append_user_msg,
                            reply_policy,
                        )
                        .await;
                    }
                }
            }
        }
    }

    let conn = match connection {
        Some(c) => c,
        None => freeze_chat_connection(&settings, ChatRequestPurpose::Interactive)?,
    };
    let wry_app = app_handle.clone();
    process_prepared_agent_chat_message_inner(
        app_handle,
        Some(wry_app),
        Some(settings.server.endpoint_mode),
        agent_state,
        db_state,
        request,
        payload,
        conn,
        stream_channel,
        append_user_msg,
        reply_policy,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn process_prepared_agent_chat_message_inner(
    app_handle: AppHandle<impl tauri::Runtime>,
    wry_app: Option<AppHandle>,
    endpoint_mode_override: Option<ChatEndpointMode>,
    agent_state: State<'_, AgentConfigState>,
    db_state: State<'_, DbState>,
    request: PreparedAgentRequest,
    payload: AgentChatPayload,
    connection: ChatConnectionSnapshot,
    stream_channel: Option<Channel<StreamEvent>>,
    append_user_msg: bool,
    reply_policy: Option<Arc<VoiceReplyPolicy>>,
) -> Result<Value, String> {
    let agent_id = payload.agent_id;
    let topic_id = payload.topic_id;
    let topic_key = TopicKey::new("agent", &agent_id, &topic_id);
    let user_message = payload.user_message;

    let request_key = request.key;
    let cancellation_token = request.cancellation_token;
    let thinking_id = request_key.msg_id.clone();

    if cancellation_token.is_cancelled() {
        return Ok(json!({ "status": "cancelled", "messageId": thinking_id }));
    }

    // 1. 读取 Agent 配置
    let agent_config =
        read_agent_config_internal(&app_handle, &agent_state, &agent_id, Some(true)).await?;

    // 2. 只有在需要时才将用户消息追加到数据库 (重新生成时设为 false)
    if append_user_msg {
        if cancellation_token.is_cancelled() {
            return Ok(json!({ "status": "cancelled", "messageId": thinking_id }));
        }
        message_service::append_single_message(
            app_handle.clone(),
            &db_state.pool,
            &agent_id,
            "agent",
            topic_id.clone(),
            user_message.clone(),
        )
        .await?;
    }

    // 3. 加载轻量级纯文本和附件历史记录用于大模型上下文组装 (从底层隔离 UI 渲染反序列化和 Shell 计算)
    let history = message_service::load_chat_text_history_for_context(
        &app_handle,
        &topic_key,
        None,
        None,
        true, // include_extracted_text: 组装上下文发送给 VCP 时需要包含附件提取文本内容
    )
    .await?;

    // 4. 委派上下文级联装配外观中枢，完成微观编织与宏观 Tavern 规则流水线拦截
    let effective_prompt = if !agent_config.mobile_system_prompt.is_empty() {
        agent_config.mobile_system_prompt.clone()
    } else {
        agent_config.system_prompt.clone()
    };

    let endpoint_mode = match endpoint_mode_override {
        Some(mode) => mode,
        None => match app_handle.try_state::<SettingsState>() {
            Some(settings_state) => settings_state
                .read_config(&db_state)
                .await
                .map(|cfg| cfg.server.endpoint_mode)
                .unwrap_or_else(|_| infer_endpoint_mode_from_url(&connection.endpoint_url)),
            None => infer_endpoint_mode_from_url(&connection.endpoint_url),
        },
    };

    let orchestrated =
        crate::vcp_modules::context_assembler::orchestrate_chat_context_with_plugins(
            wry_app.as_ref(),
            endpoint_mode,
            &db_state,
            &history,
            &topic_key,
            &agent_config.name,
            effective_prompt,
            None,
            reply_policy.as_deref(),
        )
        .await?;
    let messages = orchestrated.messages;
    let active_local_plugins = orchestrated.active_local_plugins;

    // 6. 构造 VCP 请求载荷
    let mut model_config = json!({
        "model": agent_config.model,
        "max_tokens": agent_config.max_output_tokens,
        "contextTokenLimit": agent_config.context_token_limit,
        "stream": agent_config.stream_output
    });
    if agent_config.use_temperature {
        model_config["temperature"] = json!(agent_config.temperature);
    }

    let context = Some(json!({
        "agentId": agent_id,
        "ownerId": agent_id,
        "ownerType": "agent",
        "topicId": topic_id,
        "agentName": agent_config.name
    }));

    if cancellation_token.is_cancelled() {
        crate::vcp_modules::hub::outbox::enqueue_offline_turn_if_tracking(
            &app_handle,
            &db_state,
            &topic_key,
            std::slice::from_ref(&user_message.id),
        )
        .await;
        return Ok(json!({ "status": "cancelled", "messageId": thinking_id }));
    }
    message_service::begin_stream_message(
        &db_state,
        &request_key,
        Some(&agent_id),
        Some(&agent_config.name),
    )
    .await?;

    // A separate lease per operation also releases on cancellation of this future.
    // Acquisition reports native failure through the shared notification channel.
    let _foreground_lease =
        ForegroundLease::acquire(&app_handle, ForegroundTask::Stream, &agent_config.name).ok();

    // 在发起 VCP 请求前，向前端发射 thinking 事件以初始化气泡
    crate::vcp_modules::vcp_client::deliver_request_event(
        &app_handle,
        &request_key,
        stream_channel.clone(),
        StreamEvent::thinking(thinking_id.clone(), context.clone()),
    );

    let request_payload = VcpRequestPayload {
        vcp_url: connection.endpoint_url,
        vcp_api_key: connection.api_key,
        messages,
        model_config,
        message_id: thinking_id.clone(),
        context: context.clone(),
        transport_request_id: Some(message_transport_request_id(&request_key)),
    };

    // 8. 发起请求
    #[cfg(target_os = "ios")]
    let ios_reply = agent_config.stream_output.then(|| {
        crate::vcp_modules::chat::ios_reply_task::ReplyTask::begin(&app_handle, &agent_config.name)
    });
    let use_local_tool_loop = endpoint_mode != ChatEndpointMode::VcpTools
        && !active_local_plugins.is_empty()
        && reply_policy.is_none();

    let result = match (use_local_tool_loop, wry_app.as_ref()) {
        (true, Some(wry_app)) => {
            crate::vcp_modules::chat::local_tool_loop::execute_local_tool_loop(
                wry_app,
                &request_key,
                request_payload,
                &active_local_plugins,
                stream_channel.clone(),
                cancellation_token,
            )
            .await
        }
        _ => {
            perform_vcp_request_registered(
                &app_handle,
                request_payload,
                stream_channel.clone(),
                cancellation_token,
            )
            .await
        }
    };

    // Keep the native lease through the durable finalizer (including errors).
    // 8. 流式结束后（含中断），将最终内容委派统一的 Finalizer 进行存盘与事件分发
    match result {
        Ok(response) => {
            let committed = message_service::finalize_stream_message(
                app_handle.clone(),
                &db_state.pool,
                &request_key,
                response.full_content,
                response.is_aborted,
                response.finish_reason,
                stream_channel,
                Some(agent_id.clone()),
            )
            .await;
            if committed.is_err() {
                return Ok(json!({ "status": "recovery_pending", "messageId": thinking_id }));
            }
            // Step 5A Q2-B: enqueue offline turn replay for ALL finalized outcomes
            // (normal stop, cancelled_by_user, empty content, etc.).
            crate::vcp_modules::hub::outbox::enqueue_offline_turn_if_tracking(
                &app_handle,
                &db_state,
                &topic_key,
                &[user_message.id.clone(), thinking_id.clone()],
            )
            .await;
            #[cfg(target_os = "ios")]
            if let Some(task) = ios_reply {
                task.finish(committed.is_ok_and(|saved| {
                    saved.is_some_and(|message| {
                        message.newly_committed
                            && !matches!(
                                message.finish_reason.as_str(),
                                "error" | "cancelled_by_user"
                            )
                    })
                }));
            }
        }
        Err(failure) => {
            log::error!(
                "[AgentChatAppService] perform_vcp_request failed: {}",
                failure
            );
            let stop_pending = failure.is_stop_pending();
            let recovery_pending = failure.is_recovery_pending();
            let (error, partial_content) = failure.into_parts();
            if stop_pending {
                crate::vcp_modules::vcp_client::deliver_request_event(
                    &app_handle,
                    &request_key,
                    stream_channel,
                    StreamEvent {
                        r#type: "stopping".to_string(),
                        message_id: thinking_id.clone(),
                        context,
                        content: partial_content,
                        ..Default::default()
                    },
                );
                return Ok(json!({ "status": "stopping", "messageId": thinking_id }));
            }
            if recovery_pending {
                let notice = format!("后台生成连接中断，稍后返回前台可继续接管：{error}");
                let mut event = StreamEvent::error(thinking_id.clone(), context, notice.clone());
                event.content = partial_content;
                crate::vcp_modules::vcp_client::deliver_request_event(
                    &app_handle,
                    &request_key,
                    stream_channel,
                    event,
                );
                return Ok(json!({ "status": "recovery_pending", "messageId": thinking_id }));
            }
            if crate::vcp_modules::vcp_client::finalize_stream_error(
                &app_handle,
                &db_state.pool,
                &request_key,
                partial_content.unwrap_or_default(),
                error.clone(),
                stream_channel,
                Some(agent_id.clone()),
            )
            .await
            .is_err()
            {
                return Ok(json!({ "status": "recovery_pending", "messageId": thinking_id }));
            }
            // Step 5A Q2-B: also replay finalized error assistant messages faithfully.
            crate::vcp_modules::hub::outbox::enqueue_offline_turn_if_tracking(
                &app_handle,
                &db_state,
                &topic_key,
                &[user_message.id.clone(), thinking_id.clone()],
            )
            .await;
            return Err(error);
        }
    }

    Ok(json!({ "status": "sent", "messageId": thinking_id }))
}
