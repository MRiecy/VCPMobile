//! A voice turn enters the same chat owners as a typed message. Group admission
//! waits for the interrupted turn to release its owner before any
//! persistence or model request starts. The call owner claims each stable origin
//! once; a database upsert is not a substitute for that admission.

use crate::vcp_modules::agent_chat_application_service::{
    process_prepared_agent_chat_message, AgentChatPayload, PreparedAgentRequest,
};
use crate::vcp_modules::agent_service::AgentConfigState;
use crate::vcp_modules::chat::voice_service::VoiceReplyPolicy;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_chat_application_service::{
    process_prepared_group_chat_message, GroupChatParams,
};
use crate::vcp_modules::group_service::GroupManagerState;
use crate::vcp_modules::infra::vcp_http_endpoint::ChatRequestPurpose;
use crate::vcp_modules::message_service::{self, MessageWriteResultDto};
use crate::vcp_modules::settings_manager::{read_config, SettingsState};
use crate::vcp_modules::topic_types::TopicKey;
use crate::vcp_modules::vcp_client::{
    freeze_chat_connection, ActiveGroupTurnLease, ActiveGroupTurns, ActiveRequests,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tauri::{AppHandle, Manager, Runtime};
use tokio_util::sync::CancellationToken;

enum PreparedChatOwner {
    Agent(PreparedAgentRequest),
    Group(ActiveGroupTurnLease),
}

pub(crate) struct PreparedVoiceSubmission {
    app: AppHandle,
    target: TopicKey,
    message: ChatMessage,
    cancellation: CancellationToken,
    owner: PreparedChatOwner,
    reply_policy: Arc<VoiceReplyPolicy>,
}

/// Register only in memory. Admission observes the voice cancellation token;
/// dropping an unaccepted preparation releases its owner without persistence.
/// Output binding can call the Rust narration consumer, so call this outside
/// the voice call's state lock.
pub(crate) async fn prepare_voice_submission(
    app: &AppHandle,
    target: TopicKey,
    origin: String,
    text: &str,
    cancellation: CancellationToken,
    reply_policy: Arc<VoiceReplyPolicy>,
) -> Result<PreparedVoiceSubmission, String> {
    let message = ChatMessage {
        id: origin,
        role: "user".into(),
        content: text.to_owned(),
        timestamp: chrono::Utc::now().timestamp_millis().max(0) as u64,
        ..Default::default()
    };
    let owner = if target.owner_type == "group" {
        let turn =
            acquire_voice_group_turn(&app.state::<ActiveGroupTurns>(), &target, &cancellation)
                .await?;
        turn.set_origin_user_message(&message.id)?;
        turn.bind_optional_output(app, None)?;
        PreparedChatOwner::Group(turn)
    } else {
        let request = PreparedAgentRequest::acquire(
            app,
            &app.state::<ActiveRequests>(),
            &target.owner_id,
            &target.topic_id,
            &message.id,
            None,
            cancellation.clone(),
        )?;
        PreparedChatOwner::Agent(request)
    };
    Ok(PreparedVoiceSubmission {
        app: app.clone(),
        target,
        message,
        cancellation,
        owner,
        reply_policy,
    })
}

async fn acquire_voice_group_turn(
    turns: &ActiveGroupTurns,
    target: &TopicKey,
    cancellation: &CancellationToken,
) -> Result<ActiveGroupTurnLease, String> {
    if cancellation.is_cancelled() {
        return Err("语音提交已取消。".into());
    }
    // Speech already requested a stop. Repeat once at submission in case
    // another input started a turn meanwhile; never remove a live owner's lease.
    turns.cancel(target);
    loop {
        if cancellation.is_cancelled() {
            return Err("语音提交已取消。".into());
        }
        // A new group turn has its own hard-stop lifetime. A later typed
        // input may join it independently of this voice origin's token.
        let released = match turns.try_acquire_or_wait(target.clone()) {
            Ok(turn) => return Ok(turn),
            Err(released) => released,
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err("语音提交已取消。".into()),
            _ = released => {}
        }
    }
}

impl PreparedVoiceSubmission {
    /// Consume an admitted turn once. The caller must await this future through
    /// persistence; cancellation signals the token, never aborts the transaction.
    /// The callback reports committed user content even if a simultaneous stop
    /// prevents the model request, or later model preparation fails.
    pub(crate) async fn execute(
        self,
        on_persisted: impl FnOnce(ChatMessage, MessageWriteResultDto),
    ) -> Result<Value, String> {
        let Self {
            app,
            target,
            mut message,
            cancellation,
            owner,
            reply_policy,
        } = self;
        if cancellation.is_cancelled() {
            return Ok(json!({ "status": "cancelled" }));
        }
        let settings = read_config(app.clone(), app.state::<SettingsState>()).await?;
        message.name = Some(settings.identity.user_name.clone());
        if !persist_voice_message(&app, &target, &mut message, &cancellation, on_persisted).await? {
            return Ok(json!({ "status": "cancelled" }));
        }
        let connection = freeze_chat_connection(&settings, ChatRequestPurpose::Interactive)?;
        match owner {
            PreparedChatOwner::Agent(request) => {
                process_prepared_agent_chat_message(
                    app.clone(),
                    app.state::<AgentConfigState>(),
                    app.state::<DbState>(),
                    request,
                    AgentChatPayload {
                        agent_id: target.owner_id,
                        topic_id: target.topic_id,
                        user_message: message,
                    },
                    connection,
                    None,
                    false,
                    Some(reply_policy),
                )
                .await
            }
            PreparedChatOwner::Group(turn) => {
                process_prepared_group_chat_message(
                    app.clone(),
                    app.state::<GroupManagerState>(),
                    app.state::<AgentConfigState>(),
                    app.state::<DbState>(),
                    app.state::<ActiveRequests>(),
                    turn,
                    GroupChatParams {
                        group_id: target.owner_id,
                        topic_id: target.topic_id,
                        user_message: message,
                        connection,
                        stream_channel: None,
                    },
                    false,
                    Some(reply_policy),
                    Some(cancellation),
                )
                .await
            }
        }
    }
}

async fn persist_voice_message<R: Runtime>(
    app: &AppHandle<R>,
    target: &TopicKey,
    message: &mut ChatMessage,
    cancellation: &CancellationToken,
    on_persisted: impl FnOnce(ChatMessage, MessageWriteResultDto),
) -> Result<bool, String> {
    if cancellation.is_cancelled() {
        return Ok(false);
    }
    let db = app.state::<DbState>();
    // Once admitted to append, await the actual commit result. Selecting the
    // cancellation token against database IO could lose knowledge of a commit.
    let persisted = message_service::append_single_message(
        app.clone(),
        &db.pool,
        &target.owner_id,
        &target.owner_type,
        target.topic_id.clone(),
        message.clone(),
    )
    .await?;
    message.blocks = Some(json!(&persisted.blocks));
    on_persisted(message.clone(), persisted);
    Ok(!cancellation.is_cancelled())
}
