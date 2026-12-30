//! Bidirectional `/ws-hub` live-stream bridge, pre-receipt preparing-turn registry,
//! `AuroraBuffer` (33ms tick) feeder, `#588` `view_reset` orphan reconciler,
//! and group round (`group_round` -> `group_turn`) projector.
//!
//! All outbound events route through `vcp_client::RequestOutput` so Vue UI
//! streaming and D5 Voice Call (`voice_service::feed_chat_event`) work identically
//! even when `stream_channel == None`.

use super::apply::apply_single_hub_message_from_turn_end;
use super::client::{HubClient, HubClientError};
use super::manager::HubConnectionManager;
use super::types::{
    HubChatStopRequest, HubChatSubmitRequest, HubChatSubmitResponse, HubChatWithdrawRequest,
    HubGroupRoundDto, HubMessageDto, HubSubmitAttachmentRef, HubSubmitMessage, HubSubmitReceipt,
    HubTopicRef, HubWsClientFrame,
};
use crate::vcp_modules::aurora_pipeline::AuroraBuffer;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::utils::{calculate_sha256, is_valid_cas_hash};
use crate::vcp_modules::message_repository::compile_render_async;
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{
    current_chat_output_channel, next_consumer_revision, ActiveRequests, RequestOutput, StreamEvent,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{ipc::Channel, AppHandle, Manager, Runtime};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const AURORA_TICK: Duration = Duration::from_millis(33);

#[derive(Debug, Clone)]
pub enum HubTurnOutcome {
    Settled {
        reply_id: String,
        finish_reason: String,
    },
    Cancelled,
    Failed(String),
    OrphanReconciled,
    Detached,
}

struct HubPendingTurn {
    request_id: Uuid,
    topic: TopicKey,
    origin_user_message_id: Option<String>,
    cancel: CancellationToken,
    output: Arc<RequestOutput>,
    entry_id: Option<String>,
    submitted: bool,
    done_tx: Option<oneshot::Sender<HubTurnOutcome>>,
}

struct HubLiveTurn {
    key: MessageKey,
    speaker: Option<String>,
    agent_name: Option<String>,
    ctx: Option<Value>,
    entry_id: Option<String>,
    request_id: Option<Uuid>,
    origin_user_message_id: Option<String>,
    aurora: AuroraBuffer,
    last_seq: u64,
    last_flush: Instant,
    flush_scheduled: bool,
    has_emitted_thinking: bool,
    ended: bool,
    output: Arc<RequestOutput>,
    done_tx: Option<oneshot::Sender<HubTurnOutcome>>,
}

/// Detached turn payload ready for off-WS-loop AST compilation and SQLite persistence.
pub struct DetachedTurnEnd {
    key: MessageKey,
    topic: TopicKey,
    reply_id: String,
    effective_speaker: Option<String>,
    agent_name: Option<String>,
    phase: String,
    finish_reason: String,
    error: Option<String>,
    message: Option<HubMessageDto>,
    output: Arc<RequestOutput>,
    request_id: Option<Uuid>,
    done_tx: Option<oneshot::Sender<HubTurnOutcome>>,
    accumulated: String,
}

#[derive(Debug, Clone)]
struct HubActiveGroupRound {
    round: HubGroupRoundDto,
    revision: u64,
    origin_user_message_id: Option<String>,
}

#[derive(Default)]
struct BridgeState {
    ws_tx: Option<mpsc::UnboundedSender<String>>,
    active_viewed_topic: Option<TopicKey>,
    turn_subscriptions: HashMap<TopicKey, usize>,
    subscribed_on_socket: HashSet<TopicKey>,
    pending_turns: HashMap<Uuid, HubPendingTurn>,
    live_turns: HashMap<MessageKey, Arc<Mutex<HubLiveTurn>>>,
    active_group_rounds: HashMap<TopicKey, HubActiveGroupRound>,
    group_round_revision: u64,
}

impl BridgeState {
    fn desired_topics(&self) -> HashSet<TopicKey> {
        let mut set: HashSet<TopicKey> = self
            .turn_subscriptions
            .iter()
            .filter_map(|(k, &cnt)| (cnt > 0 && k.is_valid()).then(|| k.clone()))
            .collect();
        if let Some(viewed) = &self.active_viewed_topic {
            if viewed.is_valid() {
                set.insert(viewed.clone());
            }
        }
        set
    }

    fn sync_socket_subscriptions(&mut self) {
        let Some(tx) = self.ws_tx.as_ref() else {
            return;
        };
        let desired = self.desired_topics();
        let to_unsub: Vec<TopicKey> = self
            .subscribed_on_socket
            .difference(&desired)
            .cloned()
            .collect();
        for key in to_unsub {
            let frame = HubWsClientFrame::UnsubscribeTopic {
                owner_type: key.owner_type.clone(),
                owner_id: key.owner_id.clone(),
                topic_id: key.topic_id.clone(),
            };
            if let Ok(text) = serde_json::to_string(&frame) {
                let _ = tx.send(text);
            }
            self.subscribed_on_socket.remove(&key);
        }

        let to_sub: Vec<TopicKey> = desired
            .difference(&self.subscribed_on_socket)
            .cloned()
            .collect();
        for key in to_sub {
            let frame = HubWsClientFrame::SubscribeTopic {
                owner_type: key.owner_type.clone(),
                owner_id: key.owner_id.clone(),
                topic_id: key.topic_id.clone(),
            };
            if let Ok(text) = serde_json::to_string(&frame) {
                let _ = tx.send(text);
            }
            self.subscribed_on_socket.insert(key);
        }
    }

    fn inc_turn_subscription(&mut self, topic: &TopicKey) {
        if !topic.is_valid() {
            return;
        }
        *self.turn_subscriptions.entry(topic.clone()).or_insert(0) += 1;
        self.sync_socket_subscriptions();
    }

    fn dec_turn_subscription(&mut self, topic: &TopicKey) {
        if let Some(cnt) = self.turn_subscriptions.get_mut(topic) {
            if *cnt > 1 {
                *cnt -= 1;
            } else {
                self.turn_subscriptions.remove(topic);
            }
        }
        self.sync_socket_subscriptions();
    }
}

pub struct HubStreamBridge {
    state: Mutex<BridgeState>,
}

impl Default for HubStreamBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl HubStreamBridge {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(BridgeState::default()),
        }
    }

    pub async fn set_viewed_topic(&self, topic: Option<TopicKey>) {
        let mut st = self.state.lock().await;
        st.active_viewed_topic = topic.filter(|k| k.is_valid());
        st.sync_socket_subscriptions();
    }

    pub async fn on_ws_connected(&self, tx: mpsc::UnboundedSender<String>) {
        let mut st = self.state.lock().await;
        st.subscribed_on_socket.clear();
        st.ws_tx = Some(tx);
        st.sync_socket_subscriptions();
    }

    pub async fn on_ws_ready_resubscribe(&self) {
        let mut st = self.state.lock().await;
        st.subscribed_on_socket.clear();
        st.sync_socket_subscriptions();
    }

    pub async fn on_ws_disconnected(&self, app: &AppHandle) {
        let (live_handles, idle_round_events): (Vec<Arc<Mutex<HubLiveTurn>>>, Vec<StreamEvent>) = {
            let mut st = self.state.lock().await;
            st.ws_tx = None;
            st.subscribed_on_socket.clear();
            let lives = st.live_turns.values().cloned().collect();
            let drained_rounds: Vec<(TopicKey, HubActiveGroupRound)> =
                st.active_group_rounds.drain().collect();
            let mut events = Vec::with_capacity(drained_rounds.len());
            for (topic, prev) in drained_rounds {
                st.group_round_revision = st.group_round_revision.saturating_add(1);
                let rev = st.group_round_revision;
                events.push(group_round_to_stream_event(
                    &topic,
                    &prev.round,
                    rev,
                    false,
                    prev.origin_user_message_id.as_deref(),
                ));
            }
            (lives, events)
        };
        for handle in live_handles {
            let live = handle.lock().await;
            let ctx = build_turn_context(&live.key, live.speaker.as_deref(), live.agent_name.as_deref());
            let _ = live.output.send(StreamEvent {
                r#type: "reconnecting".to_string(),
                message_id: live.key.msg_id.clone(),
                context: Some(ctx),
                ..Default::default()
            });
        }
        if !idle_round_events.is_empty() {
            let out_ch = app
                .try_state::<ActiveRequests>()
                .and_then(|requests| current_chat_output_channel(&requests));
            for event in idle_round_events {
                crate::vcp_modules::chat::voice_service::feed_chat_event(app, &event);
                if let Some(ref ch) = out_ch {
                    let _ = ch.send(event);
                }
            }
        }
    }

    pub async fn has_active_streams_in_topic(&self, topic: &TopicKey) -> bool {
        let st = self.state.lock().await;
        st.live_turns.keys().any(|k| &k.topic == topic)
            || st.pending_turns.values().any(|p| &p.topic == topic)
            || st.active_group_rounds.contains_key(topic)
    }

    /// Register a mobile-initiated preparing turn before `flush_scope` and `POST /hub/chat/submit`.
    pub async fn begin_preparing_turn<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        topic: TopicKey,
        origin_user_message_id: Option<String>,
        channel: Option<Channel<StreamEvent>>,
        cancel: CancellationToken,
    ) -> (Uuid, oneshot::Receiver<HubTurnOutcome>) {
        let request_id = Uuid::new_v4();
        let (done_tx, done_rx) = oneshot::channel();
        let output = make_hub_request_output(app, channel, origin_user_message_id.as_deref());
        let dummy_key = MessageKey::new(topic.clone(), "");
        output.send_activity(&dummy_key, request_id, true);

        let mut st = self.state.lock().await;
        st.inc_turn_subscription(&topic);
        st.pending_turns.insert(
            request_id,
            HubPendingTurn {
                request_id,
                topic,
                origin_user_message_id,
                cancel,
                output,
                entry_id: None,
                submitted: false,
                done_tx: Some(done_tx),
            },
        );
        (request_id, done_rx)
    }

    /// Record desktop's queued `entryId` after `POST /hub/chat/submit` succeeds.
    pub async fn mark_submitted(&self, request_id: Uuid, entry_id: Option<String>) {
        let mut st = self.state.lock().await;
        if let Some(pending) = st.pending_turns.get_mut(&request_id) {
            pending.submitted = true;
            pending.entry_id = entry_id.clone();
        }
        // Handle the rare race where `turn_snapshot` arrived before the HTTP 200 returned.
        if let Some(ref eid) = entry_id {
            let matching_live: Option<Arc<Mutex<HubLiveTurn>>> = {
                let mut found = None;
                for handle in st.live_turns.values() {
                    if let Ok(live) = handle.try_lock() {
                        if live.entry_id.as_deref() == Some(eid.as_str()) && live.request_id.is_none()
                        {
                            found = Some(handle.clone());
                            break;
                        }
                    }
                }
                found
            };
            if let (Some(live_arc), Some(mut pending)) =
                (matching_live, st.pending_turns.remove(&request_id))
            {
                drop(st);
                let mut live = live_arc.lock().await;
                live.request_id = Some(pending.request_id);
                if live.origin_user_message_id.is_none() {
                    live.origin_user_message_id = pending.origin_user_message_id.clone();
                    if let Some(ref origin) = pending.origin_user_message_id {
                        live.output.set_origin_user_message(origin);
                    }
                }
                if live.done_tx.is_none() {
                    live.done_tx = pending.done_tx.take();
                }
            }
        }
    }

    /// Finish a preparing turn that did not transition into a live Hub stream
    /// (e.g. cancelled during `flush_scope`, fell back to local, or accepted async group control).
    pub async fn finish_preparing(&self, request_id: Uuid, outcome: HubTurnOutcome) {
        let removed = {
            let mut st = self.state.lock().await;
            let removed = st.pending_turns.remove(&request_id);
            if let Some(ref p) = removed {
                st.dec_turn_subscription(&p.topic);
            }
            removed
        };
        if let Some(mut p) = removed {
            let dummy_key = MessageKey::new(p.topic.clone(), "");
            p.output.send_activity(&dummy_key, p.request_id, false);
            if let Some(tx) = p.done_tx.take() {
                let _ = tx.send(outcome);
            }
        }
    }

    /// Release only the preparing `request_activity` indicator for async group commands
    /// (`control_group_session`, `invite_group_member_to_speak`) while leaving the topic subscribed.
    pub async fn detach_async_group_submit(&self, request_id: Uuid) {
        let removed = {
            let mut st = self.state.lock().await;
            let removed = st.pending_turns.remove(&request_id);
            if let Some(ref p) = removed {
                st.dec_turn_subscription(&p.topic);
            }
            removed
        };
        if let Some(mut p) = removed {
            let dummy_key = MessageKey::new(p.topic.clone(), "");
            p.output.send_activity(&dummy_key, p.request_id, false);
            if let Some(tx) = p.done_tx.take() {
                let _ = tx.send(HubTurnOutcome::Detached);
            }
        }
    }

    // ========================================================================
    // Inbound `/ws-hub` Frame Handlers
    // ========================================================================

    pub async fn handle_view_reset(
        self: &Arc<Self>,
        app: &AppHandle,
        hub: &HubConnectionManager,
        topic_ref: HubTopicRef,
        active_reply_ids: Vec<String>,
    ) {
        let topic = topic_ref.to_topic_key();
        let active_set: HashSet<&str> = active_reply_ids.iter().map(String::as_str).collect();

        let (orphans, surviving_live, orphan_pending, deferred_pending_ids) = {
            let mut st = self.state.lock().await;
            let orphan_keys: Vec<MessageKey> = st
                .live_turns
                .keys()
                .filter(|k| k.topic == topic && !active_set.contains(k.msg_id.as_str()))
                .cloned()
                .collect();
            let mut removed_live = Vec::with_capacity(orphan_keys.len());
            for key in orphan_keys {
                if let Some(handle) = st.live_turns.remove(&key) {
                    removed_live.push(handle);
                }
            }
            let surviving: Vec<Arc<Mutex<HubLiveTurn>>> = st
                .live_turns
                .iter()
                .filter(|(k, _)| k.topic == topic)
                .map(|(_, h)| h.clone())
                .collect();

            // MOB-G1: also reconcile submitted `pending_turns` on this topic so `await_hub_turn`
            // can never hang when a turn finishes while `/ws-hub` is disconnected.
            let has_unbound_active_reply = active_reply_ids
                .iter()
                .any(|rid| !st.live_turns.contains_key(&MessageKey::new(topic.clone(), rid.clone())));
            let submitted_pending_ids: Vec<Uuid> = st
                .pending_turns
                .values()
                .filter(|p| p.topic == topic && p.submitted)
                .map(|p| p.request_id)
                .collect();

            let (removed_pending, deferred_ids) = if !has_unbound_active_reply {
                let mut taken = Vec::with_capacity(submitted_pending_ids.len());
                for req_id in submitted_pending_ids {
                    if let Some(p) = st.pending_turns.remove(&req_id) {
                        taken.push(p);
                    }
                }
                (taken, Vec::new())
            } else {
                // Gateway emits `turn_snapshot` immediately after `view_reset` for every active
                // reply; allow a brief grace window for that burst to bind matching pending turns,
                // then reconcile any still-unbound submitted pending turns as orphans.
                (Vec::new(), submitted_pending_ids)
            };

            (removed_live, surviving, removed_pending, deferred_ids)
        };

        // Reset `last_seq` on surviving live turns so a gateway-rebuilt `turn_snapshot` after
        // `view_reset` (whose `seq` restarts from 1) is never dropped by the monotonic seq guard.
        for handle in surviving_live {
            let mut live = handle.lock().await;
            live.last_seq = 0;
        }

        if !deferred_pending_ids.is_empty() {
            let bridge = self.clone();
            let app_c = app.clone();
            let hub_c = hub.clone();
            let topic_c = topic.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let still_unbound: Vec<HubPendingTurn> = {
                    let mut st = bridge.state.lock().await;
                    let mut taken = Vec::new();
                    for req_id in deferred_pending_ids {
                        if let Some(p) = st.pending_turns.remove(&req_id) {
                            taken.push(p);
                        }
                    }
                    taken
                };
                if still_unbound.is_empty() {
                    return;
                }
                let dec_count = still_unbound.len();
                for mut p in still_unbound {
                    let dummy_key = MessageKey::new(p.topic.clone(), "");
                    p.output.send_activity(&dummy_key, p.request_id, false);
                    if let Some(tx) = p.done_tx.take() {
                        let _ = tx.send(HubTurnOutcome::OrphanReconciled);
                    }
                }
                {
                    let mut st = bridge.state.lock().await;
                    for _ in 0..dec_count {
                        st.dec_turn_subscription(&topic_c);
                    }
                }
                hub_c.refresh_topic_on_demand(app_c, topic_c);
            });
        }

        if orphans.is_empty() && orphan_pending.is_empty() {
            return;
        }

        let mut dec_count = 0usize;
        for handle in orphans {
            let mut live = handle.lock().await;
            live.ended = true;
            let mut ctx =
                build_turn_context(&live.key, live.speaker.as_deref(), live.agent_name.as_deref());
            if let Some(obj) = ctx.as_object_mut() {
                obj.insert("replayed".to_string(), json!(true));
            }
            let final_text = live.aurora.full_text.clone();
            let _ = live.output.send(StreamEvent::end(
                live.key.msg_id.clone(),
                Some(ctx),
                Some("completed".to_string()),
                Some(final_text),
                None,
                None,
                None,
            ));
            if let Some(req_id) = live.request_id.take() {
                live.output.send_activity(&live.key, req_id, false);
                dec_count += 1;
            }
            if let Some(tx) = live.done_tx.take() {
                let _ = tx.send(HubTurnOutcome::OrphanReconciled);
            }
        }

        for mut p in orphan_pending {
            let dummy_key = MessageKey::new(p.topic.clone(), "");
            p.output.send_activity(&dummy_key, p.request_id, false);
            dec_count += 1;
            if let Some(tx) = p.done_tx.take() {
                let _ = tx.send(HubTurnOutcome::OrphanReconciled);
            }
        }

        if dec_count > 0 {
            let mut st = self.state.lock().await;
            for _ in 0..dec_count {
                st.dec_turn_subscription(&topic);
            }
        }

        // Reconcile topic messages from desktop so the final message converges seamlessly.
        hub.refresh_topic_on_demand(app.clone(), topic);
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_turn_snapshot(
        self: &Arc<Self>,
        app: &AppHandle,
        topic_ref: HubTopicRef,
        reply_id: String,
        entry_id: Option<String>,
        question_id: Option<String>,
        speaker: Option<String>,
        _phase: String,
        seq: u64,
        content: String,
    ) {
        let topic = topic_ref.to_topic_key();
        if !topic.is_valid() || reply_id.is_empty() {
            return;
        }
        let key = MessageKey::new(topic.clone(), reply_id.clone());

        let handle = self
            .get_or_create_live_turn(
                app,
                &key,
                entry_id.as_deref(),
                question_id.as_deref(),
                speaker.clone(),
            )
            .await;

        let needs_name = {
            let mut live = handle.lock().await;
            if live.ended {
                return;
            }
            if live.speaker.is_none() && speaker.is_some() {
                live.speaker = speaker.clone();
                live.ctx = Some(build_turn_context(
                    &live.key,
                    live.speaker.as_deref(),
                    live.agent_name.as_deref(),
                ));
            }
            live.agent_name.is_none() && live.speaker.is_some()
        };
        if needs_name {
            if let Some(resolved) = resolve_speaker_name(app, &topic, speaker.as_deref()).await {
                let mut live = handle.lock().await;
                if live.agent_name.is_none() {
                    live.agent_name = Some(resolved);
                    live.ctx = Some(build_turn_context(
                        &live.key,
                        live.speaker.as_deref(),
                        live.agent_name.as_deref(),
                    ));
                }
            }
        }

        let mut live = handle.lock().await;
        if live.ended {
            return;
        }
        // MOB-G8: monotonic seq guard prevents stale/reordered snapshots from rolling back text.
        if seq > 0 && live.last_seq > 0 {
            if seq < live.last_seq {
                return;
            }
            if seq == live.last_seq
                && content == live.aurora.full_text
                && live.has_emitted_thinking
            {
                return;
            }
        }

        if !live.has_emitted_thinking {
            let _ = live
                .output
                .send(StreamEvent::thinking(reply_id.clone(), live.ctx.clone()));
            live.has_emitted_thinking = true;
        }

        let mut force_snapshot = false;
        if !content.is_empty() {
            if content.starts_with(live.aurora.full_text.as_str())
                && content.len() > live.aurora.full_text.len()
            {
                let suffix = &content[live.aurora.full_text.len()..];
                live.aurora.append_chunk(suffix);
                let _ = live.aurora.process_queue();
            } else if content != live.aurora.full_text {
                live.aurora = AuroraBuffer::new();
                live.aurora.append_chunk(&content);
                let _ = live.aurora.process_queue();
                force_snapshot = true;
            } else {
                let _ = live.aurora.process_queue();
                force_snapshot = true;
            }
            let live_mut = &mut *live;
            live_mut
                .output
                .send_aurora(&mut live_mut.aurora, &reply_id, &live_mut.ctx, None, force_snapshot);
        }
        live.last_seq = live.last_seq.max(seq);
        live.last_flush = Instant::now();
    }

    pub async fn handle_turn_delta(
        self: &Arc<Self>,
        app: &AppHandle,
        topic_ref: HubTopicRef,
        reply_id: String,
        speaker: Option<String>,
        seq: u64,
        delta: String,
    ) {
        let topic = topic_ref.to_topic_key();
        if !topic.is_valid() || reply_id.is_empty() || delta.is_empty() {
            return;
        }
        let key = MessageKey::new(topic.clone(), reply_id.clone());

        // Fast path: reuse existing `HubLiveTurn` with zero speaker DB/cache lookup per token.
        let handle = self
            .get_or_create_live_turn(app, &key, None, None, speaker.clone())
            .await;

        let mut live = handle.lock().await;
        if live.ended || (seq > 0 && seq <= live.last_seq) {
            return;
        }
        if live.speaker.is_none() && speaker.is_some() {
            live.speaker = speaker;
            live.ctx = Some(build_turn_context(
                &live.key,
                live.speaker.as_deref(),
                live.agent_name.as_deref(),
            ));
        }

        if !live.has_emitted_thinking {
            let _ = live
                .output
                .send(StreamEvent::thinking(reply_id.clone(), live.ctx.clone()));
            live.has_emitted_thinking = true;
        }

        // Append raw text only; batch `process_queue()` + `send_aurora()` on the 33ms tick.
        live.aurora.append_chunk(&delta);
        if seq > 0 {
            live.last_seq = seq;
        }

        let elapsed = live.last_flush.elapsed();
        if elapsed >= AURORA_TICK {
            let _ = live.aurora.process_queue();
            let live_mut = &mut *live;
            live_mut
                .output
                .send_aurora(&mut live_mut.aurora, &reply_id, &live_mut.ctx, None, false);
            live.last_flush = Instant::now();
        } else if !live.flush_scheduled {
            live.flush_scheduled = true;
            let wait = AURORA_TICK.saturating_sub(elapsed);
            let handle_c = handle.clone();
            let reply_id_c = reply_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let mut live = handle_c.lock().await;
                live.flush_scheduled = false;
                if live.ended {
                    return;
                }
                let _ = live.aurora.process_queue();
                let live_mut = &mut *live;
                live_mut
                    .output
                    .send_aurora(&mut live_mut.aurora, &reply_id_c, &live_mut.ctx, None, false);
                live.last_flush = Instant::now();
            });
        }
    }

    /// Phase 1 of `TurnEnd` (microseconds, zero I/O — safe to run synchronously on the WS loop):
    /// removes the active turn from `live_turns`, sets `ended = true` so no trailing 33ms timer
    /// fires after `StreamEvent::end`, flushes pending Aurora chunks, and returns a detached
    /// payload for off-loop AST compilation + SQLite persistence.
    #[allow(clippy::too_many_arguments)]
    pub async fn detach_turn_end(
        self: &Arc<Self>,
        app: &AppHandle,
        topic_ref: HubTopicRef,
        reply_id: String,
        entry_id: Option<String>,
        question_id: Option<String>,
        speaker: Option<String>,
        phase: String,
        error: Option<String>,
        message: Option<HubMessageDto>,
    ) -> Option<DetachedTurnEnd> {
        let topic = topic_ref.to_topic_key();
        if !topic.is_valid() || reply_id.is_empty() {
            return None;
        }
        let key = MessageKey::new(topic.clone(), reply_id.clone());

        let (live_opt, matched_pending) = {
            let mut st = self.state.lock().await;
            let live = st.live_turns.remove(&key);
            let pending = if live.is_none() {
                take_matching_pending_turn(
                    &mut st.pending_turns,
                    &topic,
                    entry_id.as_deref(),
                    question_id.as_deref(),
                )
            } else {
                None
            };
            (live, pending)
        };

        let finish_reason = match phase.as_str() {
            "completed" => "completed".to_string(),
            "cancelled" | "retracted" => "cancelled_by_user".to_string(),
            "failed" => "error".to_string(),
            _ => "completed".to_string(),
        };

        let mut effective_speaker = speaker.or_else(|| {
            message
                .as_ref()
                .and_then(|m| m.speaker_agent_id.clone())
        });

        let (output, request_id, done_tx, accumulated, cached_agent_name) =
            match (live_opt, matched_pending) {
                (Some(handle), _) => {
                    let mut live = handle.lock().await;
                    live.ended = true;
                    if effective_speaker.is_none() {
                        effective_speaker = live.speaker.clone();
                    }
                    if !live.aurora.full_text.is_empty() {
                        let _ = live.aurora.process_queue();
                        let live_mut = &mut *live;
                        live_mut.output.send_aurora(
                            &mut live_mut.aurora,
                            &reply_id,
                            &live_mut.ctx,
                            None,
                            false,
                        );
                    }
                    let text = std::mem::take(&mut live.aurora.full_text);
                    (
                        live.output.clone(),
                        live.request_id.take(),
                        live.done_tx.take(),
                        text,
                        live.agent_name.clone(),
                    )
                }
                (None, Some(mut p)) => (
                    p.output.clone(),
                    Some(p.request_id),
                    p.done_tx.take(),
                    String::new(),
                    None,
                ),
                (None, None) => (
                    make_hub_request_output(app, None, question_id.as_deref()),
                    None,
                    None,
                    String::new(),
                    None,
                ),
            };

        if request_id.is_some() {
            let mut st = self.state.lock().await;
            st.dec_turn_subscription(&topic);
        }

        Some(DetachedTurnEnd {
            key,
            topic,
            reply_id,
            effective_speaker,
            agent_name: cached_agent_name,
            phase,
            finish_reason,
            error,
            message,
            output,
            request_id,
            done_tx,
            accumulated,
        })
    }

    /// Phase 2 of `TurnEnd` (spawned off the WS reader loop): compiles AST blocks,
    /// persists to SQLite, emits `StreamEvent::end`/`error`, and settles `done_tx`.
    pub async fn finalize_detached_turn_end(
        app: AppHandle,
        hub: HubConnectionManager,
        detached: DetachedTurnEnd,
    ) {
        let DetachedTurnEnd {
            key,
            topic,
            reply_id,
            effective_speaker,
            agent_name,
            phase,
            finish_reason,
            error,
            message,
            output,
            request_id,
            done_tx,
            accumulated,
        } = detached;

        let resolved_agent_name = match agent_name {
            Some(name) => Some(name),
            None => resolve_speaker_name(&app, &topic, effective_speaker.as_deref()).await,
        };
        let ctx = Some(build_turn_context(
            &key,
            effective_speaker.as_deref(),
            resolved_agent_name.as_deref(),
        ));

        let outcome = if let Some(hub_msg) = message {
            let db_res = if let Some(db) = app.try_state::<DbState>() {
                let att_root = file_manager::get_attachments_root_dir(&app).ok();
                apply_single_hub_message_from_turn_end(
                    db.inner(),
                    att_root.as_deref(),
                    &topic,
                    &hub_msg,
                )
                .await
            } else {
                Err("数据库尚未初始化".to_string())
            };

            match db_res {
                Ok((blocks, ts, topic_updated_at)) => {
                    let _ = output.send(StreamEvent::end(
                        reply_id.clone(),
                        ctx,
                        Some(finish_reason.clone()),
                        Some(hub_msg.content),
                        Some(blocks),
                        Some(ts),
                        Some(topic_updated_at),
                    ));
                }
                Err(err) => {
                    log::warn!("[HubStream] Failed to persist turn_end message {reply_id}: {err}");
                    let blocks = compile_render_async(hub_msg.content.clone()).await.ok();
                    let _ = output.send(StreamEvent::end(
                        reply_id.clone(),
                        ctx,
                        Some(finish_reason.clone()),
                        Some(hub_msg.content),
                        blocks,
                        Some(hub_msg.timestamp.max(0) as u64),
                        None,
                    ));
                    hub.refresh_topic_on_demand(app.clone(), topic.clone());
                }
            }
            if phase == "cancelled" || phase == "retracted" {
                HubTurnOutcome::Cancelled
            } else {
                HubTurnOutcome::Settled {
                    reply_id: reply_id.clone(),
                    finish_reason,
                }
            }
        } else if phase == "failed" {
            let err_msg = error.unwrap_or_else(|| "桌面端回复失败".to_string());
            let mut evt = StreamEvent::error(reply_id.clone(), ctx, err_msg.clone());
            if !accumulated.is_empty() {
                evt.content = Some(accumulated);
            }
            let _ = output.send(evt);
            HubTurnOutcome::Failed(err_msg)
        } else {
            let blocks = if !accumulated.is_empty() {
                compile_render_async(accumulated.clone()).await.ok()
            } else {
                None
            };
            let _ = output.send(StreamEvent::end(
                reply_id.clone(),
                ctx,
                Some(finish_reason.clone()),
                Some(accumulated),
                blocks,
                None,
                None,
            ));
            hub.refresh_topic_on_demand(app.clone(), topic.clone());
            if phase == "cancelled" || phase == "retracted" {
                HubTurnOutcome::Cancelled
            } else {
                HubTurnOutcome::Settled {
                    reply_id: reply_id.clone(),
                    finish_reason,
                }
            }
        };

        if let Some(req_id) = request_id {
            output.send_activity(&key, req_id, false);
        }

        if let Some(tx) = done_tx {
            let _ = tx.send(outcome);
        }
    }

    pub async fn handle_group_round(
        &self,
        app: &AppHandle,
        topic_ref: HubTopicRef,
        round: Option<HubGroupRoundDto>,
    ) {
        let topic = topic_ref.to_topic_key();
        if topic.owner_type != "group" || !topic.is_valid() {
            return;
        }

        let event = {
            let mut st = self.state.lock().await;
            st.group_round_revision = st.group_round_revision.saturating_add(1);
            let rev = st.group_round_revision;

            match round {
                Some(r) => {
                    let origin = st
                        .active_group_rounds
                        .get(&topic)
                        .and_then(|prev| prev.origin_user_message_id.clone())
                        .or_else(|| {
                            st.pending_turns
                                .values()
                                .find(|p| p.topic == topic)
                                .and_then(|p| p.origin_user_message_id.clone())
                        });
                    let snapshot = HubActiveGroupRound {
                        round: r.clone(),
                        revision: rev,
                        origin_user_message_id: origin.clone(),
                    };
                    st.active_group_rounds.insert(topic.clone(), snapshot);
                    group_round_to_stream_event(&topic, &r, rev, true, origin.as_deref())
                }
                None => {
                    let Some(prev) = st.active_group_rounds.remove(&topic) else {
                        return;
                    };
                    group_round_to_stream_event(
                        &topic,
                        &prev.round,
                        rev,
                        false,
                        prev.origin_user_message_id.as_deref(),
                    )
                }
            }
        };

        // Always feed voice_service (D5: works even when stream_channel == None)
        crate::vcp_modules::chat::voice_service::feed_chat_event(app, &event);
        if let Some(requests) = app.try_state::<ActiveRequests>() {
            if let Some(ch) = current_chat_output_channel(&requests) {
                let _ = ch.send(event);
            }
        }
    }

    /// Record `origin_user_message_id` on an active/upcoming Hub group round for voice TTS linkage.
    pub async fn set_group_round_origin(&self, topic: &TopicKey, origin: Option<String>) {
        let mut st = self.state.lock().await;
        if let Some(active) = st.active_group_rounds.get_mut(topic) {
            active.origin_user_message_id = origin;
        }
    }

    // ========================================================================
    // Interrupt / Cancel / WebView Reconnect Integration
    // ========================================================================

    /// Called by `vcp_client::interruptRequest`. Returns `Some(result)` if the
    /// target belongs to a Hub live or preparing turn.
    pub async fn interrupt_hub_turn(
        &self,
        app: &AppHandle,
        hub: &HubConnectionManager,
        key: &MessageKey,
    ) -> Option<Result<Value, String>> {
        // 1. Check live Hub stream turns first.
        let live_arc = {
            let st = self.state.lock().await;
            st.live_turns.get(key).cloned()
        };
        if let Some(handle) = live_arc {
            let live = handle.lock().await;
            let _ = live.output.send(StreamEvent {
                r#type: "stopping".to_string(),
                message_id: key.msg_id.clone(),
                context: live.ctx.clone(),
                content: Some(live.aurora.full_text.clone()),
                ..Default::default()
            });
            drop(live);

            let Some(client) = hub.online_client().await else {
                return Some(Err("VChat 中枢当前未在线，无法发送停止指令".to_string()));
            };
            let req = HubChatStopRequest {
                topic: HubTopicRef::from(&key.topic),
                scope: if key.topic.owner_type == "group" {
                    Some("reply".to_string())
                } else {
                    None
                },
                round: None,
                reply: Some(key.msg_id.clone()),
                retract_within_ms: None,
            };
            return Some(
                client
                    .chat_stop(&req)
                    .await
                    .map(|_| json!({ "success": true, "status": "cancelling" }))
                    .map_err(|e| e.to_string()),
            );
        }

        // 2. Check preparing / queued turns on this topic (e.g. cancelling while uploading attachments).
        let matched_pending_id = {
            let st = self.state.lock().await;
            st.pending_turns
                .values()
                .find(|p| {
                    p.topic == key.topic
                        && (key.msg_id.is_empty() || p.request_id.to_string() == key.msg_id)
                })
                .map(|p| (p.request_id, p.entry_id.clone(), p.submitted))
        };
        if let Some((req_id, entry_id, submitted)) = matched_pending_id {
            let res = self
                .cancel_preparing_by_id(app, hub, req_id, &key.topic, entry_id, submitted)
                .await;
            return Some(res);
        }

        None
    }

    /// Called by `vcp_client::interruptGroupTurn`. Returns `Some(result)` if the
    /// topic has an active Hub group round, live Hub turns, or preparing Hub turns.
    pub async fn interrupt_hub_group_turn(
        &self,
        app: &AppHandle,
        hub: &HubConnectionManager,
        topic: &TopicKey,
    ) -> Option<Result<Value, String>> {
        let (round_id, pending_list, has_live) = {
            let st = self.state.lock().await;
            let round_id = st
                .active_group_rounds
                .get(topic)
                .map(|r| r.round.id.clone());
            let pending_list: Vec<(Uuid, Option<String>, bool)> = st
                .pending_turns
                .values()
                .filter(|p| &p.topic == topic)
                .map(|p| (p.request_id, p.entry_id.clone(), p.submitted))
                .collect();
            let has_live = st.live_turns.keys().any(|k| &k.topic == topic);
            (round_id, pending_list, has_live)
        };

        if round_id.is_none() && pending_list.is_empty() && !has_live {
            return None;
        }

        for (req_id, entry_id, submitted) in pending_list {
            let _ = self
                .cancel_preparing_by_id(app, hub, req_id, topic, entry_id, submitted)
                .await;
        }

        if round_id.is_some() || has_live {
            let Some(client) = hub.online_client().await else {
                return Some(Err("VChat 中枢当前未在线，无法停止群聊".to_string()));
            };
            let req = HubChatStopRequest {
                topic: HubTopicRef::from(topic),
                scope: Some("all".to_string()),
                round: round_id,
                reply: None,
                retract_within_ms: None,
            };
            return Some(
                client
                    .chat_stop(&req)
                    .await
                    .map(|_| json!({ "status": "cancelling" }))
                    .map_err(|e| e.to_string()),
            );
        }

        Some(Ok(json!({ "status": "cancelling" })))
    }

    /// Cancel preparing/queued Hub turns on `topic` (called by `cancel_preparing_chat_request`).
    pub async fn cancel_preparing_turns_in_topic(
        &self,
        app: &AppHandle,
        hub: &HubConnectionManager,
        topic: &TopicKey,
        request_id: Option<&str>,
    ) -> Result<bool, String> {
        let targets: Vec<(Uuid, Option<String>, bool)> = {
            let st = self.state.lock().await;
            st.pending_turns
                .values()
                .filter(|p| {
                    &p.topic == topic
                        && request_id
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .is_none_or(|rid| p.request_id.to_string() == rid)
                })
                .map(|p| (p.request_id, p.entry_id.clone(), p.submitted))
                .collect()
        };
        if targets.is_empty() {
            return Ok(false);
        }
        for (req_id, entry_id, submitted) in targets {
            let _ = self
                .cancel_preparing_by_id(app, hub, req_id, topic, entry_id, submitted)
                .await?;
        }
        Ok(true)
    }

    async fn cancel_preparing_by_id(
        &self,
        _app: &AppHandle,
        hub: &HubConnectionManager,
        req_id: Uuid,
        topic: &TopicKey,
        entry_id: Option<String>,
        submitted: bool,
    ) -> Result<Value, String> {
        {
            let st = self.state.lock().await;
            if let Some(p) = st.pending_turns.get(&req_id) {
                p.cancel.cancel();
            }
        }
        if submitted {
            if let (Some(client), Some(eid)) = (hub.online_client().await, entry_id) {
                let withdraw = HubChatWithdrawRequest {
                    topic: HubTopicRef::from(topic),
                    entry_id: eid,
                };
                match client.chat_withdraw(&withdraw).await {
                    Ok(_) => {
                        self.finish_preparing(req_id, HubTurnOutcome::Cancelled)
                            .await;
                        return Ok(json!({ "success": true, "status": "cancelled" }));
                    }
                    Err(err) if err.is_not_found() => {
                        // Already started executing on desktop -> issue stop instead.
                        let _ = client
                            .chat_stop(&HubChatStopRequest {
                                topic: HubTopicRef::from(topic),
                                scope: None,
                                round: None,
                                reply: None,
                                retract_within_ms: None,
                            })
                            .await;
                        return Ok(json!({ "success": true, "status": "cancelling" }));
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
        }
        self.finish_preparing(req_id, HubTurnOutcome::Cancelled).await;
        Ok(json!({ "success": true, "status": "cancelled" }))
    }

    /// Called by `vcp_client::reconnect_chat_streams` when the WebView reconnects.
    /// Re-attaches all live/preparing Hub turns to the new Channel and returns snapshot DTOs.
    pub async fn attach_output_channel(
        &self,
        channel: Channel<StreamEvent>,
        replace_connection: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), String> {
        let mut active_requests = Vec::new();
        let mut group_turns = Vec::new();

        let (live_list, pending_list, rounds) = {
            let st = self.state.lock().await;
            let live_list: Vec<Arc<Mutex<HubLiveTurn>>> = st.live_turns.values().cloned().collect();
            let pending_list: Vec<(TopicKey, Uuid, Arc<RequestOutput>)> = st
                .pending_turns
                .values()
                .map(|p| (p.topic.clone(), p.request_id, p.output.clone()))
                .collect();
            let rounds: Vec<(TopicKey, HubActiveGroupRound)> = st
                .active_group_rounds
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (live_list, pending_list, rounds)
        };

        for (topic, req_id, output) in pending_list {
            let dummy_key = MessageKey::new(topic.clone(), "");
            if output.attach_connection(channel.clone(), replace_connection)?
                && output.send_activity(&dummy_key, req_id, true)
            {
                active_requests.push(json!({
                    "ownerType": topic.owner_type,
                    "ownerId": topic.owner_id,
                    "topicId": topic.topic_id,
                    "requestId": req_id,
                }));
            }
        }

        for handle in live_list {
            let mut live = handle.lock().await;
            if live.ended {
                continue;
            }
            if live
                .output
                .attach_connection(channel.clone(), replace_connection)?
            {
                let _ = live.output.send(StreamEvent {
                    r#type: "connected".to_string(),
                    message_id: live.key.msg_id.clone(),
                    context: live.ctx.clone(),
                    ..Default::default()
                });
                if !live.aurora.full_text.is_empty() {
                    let _ = live.aurora.process_queue();
                    let msg_id = live.key.msg_id.clone();
                    let live_mut = &mut *live;
                    live_mut
                        .output
                        .send_aurora(&mut live_mut.aurora, &msg_id, &live_mut.ctx, None, true);
                }
                if let Some(req_id) = live.request_id {
                    if live.output.send_activity(&live.key, req_id, true) {
                        active_requests.push(json!({
                            "ownerType": live.key.topic.owner_type,
                            "ownerId": live.key.topic.owner_id,
                            "topicId": live.key.topic.topic_id,
                            "requestId": req_id,
                        }));
                    }
                }
            }
        }

        for (topic, active_round) in rounds {
            let evt = group_round_to_stream_event(
                &topic,
                &active_round.round,
                active_round.revision,
                true,
                active_round.origin_user_message_id.as_deref(),
            );
            let _ = channel.send(evt);
            let phase = round_phase(&active_round.round);
            group_turns.push(json!({
                "ownerType": "group",
                "ownerId": topic.owner_id,
                "topicId": topic.topic_id,
                "turnId": active_round.round.id,
                "mode": active_round.round.mode,
                "phase": phase,
                "queuedAgentIds": active_round.round.plan,
                "currentAgentId": active_round.round.speaking,
                "autonomousRounds": 0,
                "revision": active_round.revision,
            }));
        }

        Ok((active_requests, group_turns))
    }

    async fn get_or_create_live_turn(
        &self,
        app: &AppHandle,
        key: &MessageKey,
        entry_id: Option<&str>,
        question_id: Option<&str>,
        speaker: Option<String>,
    ) -> Arc<Mutex<HubLiveTurn>> {
        // Fast path: live turn already exists (zero speaker lookup).
        {
            let st = self.state.lock().await;
            if let Some(existing) = st.live_turns.get(key) {
                return existing.clone();
            }
        }

        // Cache miss: resolve speaker display name outside the bridge lock.
        let agent_name = resolve_speaker_name(app, &key.topic, speaker.as_deref()).await;

        let mut st = self.state.lock().await;
        if let Some(existing) = st.live_turns.get(key) {
            return existing.clone();
        }

        let matched = take_matching_pending_turn(
            &mut st.pending_turns,
            &key.topic,
            entry_id,
            question_id,
        );
        let (request_id, origin_user_message_id, output, done_tx) = match matched {
            Some(mut p) => (
                Some(p.request_id),
                p.origin_user_message_id.take(),
                p.output,
                p.done_tx.take(),
            ),
            None => {
                // Desktop-initiated turn (dual-screen live streaming) OR subsequent speaker in a group round.
                let group_origin = if key.topic.owner_type == "group" {
                    st.active_group_rounds
                        .get(&key.topic)
                        .and_then(|r| r.origin_user_message_id.clone())
                } else {
                    None
                };
                let origin = group_origin.or_else(|| question_id.map(str::to_owned));
                let out = make_hub_request_output(app, None, origin.as_deref());
                (None, origin, out, None)
            }
        };

        let ctx = Some(build_turn_context(
            key,
            speaker.as_deref(),
            agent_name.as_deref(),
        ));
        let live = Arc::new(Mutex::new(HubLiveTurn {
            key: key.clone(),
            speaker,
            agent_name,
            ctx,
            entry_id: entry_id.map(str::to_owned),
            request_id,
            origin_user_message_id,
            aurora: AuroraBuffer::new(),
            last_seq: 0,
            last_flush: Instant::now()
                .checked_sub(AURORA_TICK)
                .unwrap_or_else(Instant::now),
            flush_scheduled: false,
            has_emitted_thinking: false,
            ended: false,
            output,
            done_tx,
        }));
        st.live_turns.insert(key.clone(), live.clone());
        live
    }
}

fn take_matching_pending_turn(
    pending: &mut HashMap<Uuid, HubPendingTurn>,
    topic: &TopicKey,
    entry_id: Option<&str>,
    question_id: Option<&str>,
) -> Option<HubPendingTurn> {
    // 1. Exact entryId match
    if let Some(eid) = entry_id.filter(|s| !s.is_empty()) {
        if let Some(req_id) = pending
            .values()
            .find(|p| &p.topic == topic && p.entry_id.as_deref() == Some(eid))
            .map(|p| p.request_id)
        {
            return pending.remove(&req_id);
        }
    }
    // 2. Exact origin_user_message_id == questionId match
    if let Some(qid) = question_id.filter(|s| !s.is_empty()) {
        if let Some(req_id) = pending
            .values()
            .find(|p| &p.topic == topic && p.origin_user_message_id.as_deref() == Some(qid))
            .map(|p| p.request_id)
        {
            return pending.remove(&req_id);
        }
    }
    // 3. Fallback: single submitted pending turn on this topic whose entryId does not conflict
    let submitted_ids: Vec<Uuid> = pending
        .values()
        .filter(|p| {
            &p.topic == topic
                && p.submitted
                && match (entry_id.filter(|s| !s.is_empty()), p.entry_id.as_deref()) {
                    (Some(frame_eid), Some(pending_eid)) => frame_eid == pending_eid,
                    _ => true,
                }
        })
        .map(|p| p.request_id)
        .collect();
    if submitted_ids.len() == 1 {
        return pending.remove(&submitted_ids[0]);
    }
    None
}

fn make_hub_request_output<R: Runtime>(
    app: &AppHandle<R>,
    channel: Option<Channel<StreamEvent>>,
    origin_user_message_id: Option<&str>,
) -> Arc<RequestOutput> {
    let output = Arc::new(RequestOutput::default());
    output.bind_chat_feed(app);
    if let Some(origin) = origin_user_message_id.filter(|s| !s.is_empty()) {
        output.set_origin_user_message(origin);
    }
    let active_channel = app
        .try_state::<ActiveRequests>()
        .and_then(|requests| current_chat_output_channel(&requests))
        .or(channel);
    output.bind_initial(active_channel);
    output
}

fn build_turn_context(
    key: &MessageKey,
    speaker: Option<&str>,
    agent_name: Option<&str>,
) -> Value {
    if key.topic.owner_type == "group" {
        json!({
            "ownerId": key.topic.owner_id,
            "ownerType": "group",
            "groupId": key.topic.owner_id,
            "topicId": key.topic.topic_id,
            "agentId": speaker,
            "agentName": agent_name,
            "isGroupMessage": true,
        })
    } else {
        json!({
            "ownerId": key.topic.owner_id,
            "ownerType": "agent",
            "agentId": key.topic.owner_id,
            "topicId": key.topic.topic_id,
            "agentName": agent_name,
        })
    }
}

fn round_phase(round: &HubGroupRoundDto) -> &'static str {
    if round.closing {
        "stopping"
    } else if round.deciding {
        "deciding"
    } else if round.speaking.is_some() {
        "speaking"
    } else {
        "waiting"
    }
}

fn group_round_to_stream_event(
    topic: &TopicKey,
    round: &HubGroupRoundDto,
    revision: u64,
    active: bool,
    origin_user_message_id: Option<&str>,
) -> StreamEvent {
    let phase = if active { round_phase(round) } else { "idle" };
    let mut ctx = json!({
        "ownerType": "group",
        "ownerId": topic.owner_id,
        "topicId": topic.topic_id,
        "turnId": round.id,
    });
    if let Some(origin) = origin_user_message_id {
        ctx["originUserMessageId"] = json!(origin);
    }
    let chunk = if active {
        json!({
            "active": true,
            "mode": round.mode,
            "phase": phase,
            "queuedAgentIds": round.plan,
            "currentAgentId": round.speaking,
            "autonomousRounds": 0,
            "revision": revision,
        })
    } else {
        json!({
            "active": false,
            "mode": round.mode,
            "phase": "idle",
            "queuedAgentIds": [],
            "currentAgentId": Value::Null,
            "autonomousRounds": 0,
            "revision": revision,
        })
    };
    StreamEvent {
        r#type: "group_turn".to_string(),
        context: Some(ctx),
        chunk: Some(chunk),
        consumer_revision: next_consumer_revision(),
        ..Default::default()
    }
}

async fn resolve_speaker_name(
    app: &AppHandle,
    topic: &TopicKey,
    speaker: Option<&str>,
) -> Option<String> {
    let target_agent_id = if topic.owner_type == "group" {
        speaker?
    } else {
        topic.owner_id.as_str()
    };
    if let Some(agent_state) = app.try_state::<crate::vcp_modules::agent_service::AgentConfigState>() {
        if let Some(cached) = agent_state.caches.get(target_agent_id) {
            return Some(cached.name.clone());
        }
    }
    if let Some(db) = app.try_state::<DbState>() {
        if let Ok(Some(name)) = sqlx::query_scalar::<_, String>(
            "SELECT name FROM agents WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL",
        )
        .bind(target_agent_id)
        .fetch_optional(&db.pool)
        .await
        {
            return Some(name);
        }
    }
    None
}

// ============================================================================
// Shared Online Hub Chat Submission Helpers (Single Chat, Group Chat, Regen)
// ============================================================================

/// Returns `(is_remote, updated_at)` for a message in SQLite.
/// Used to distinguish `edit_resend` (already on desktop -> `trigger: "reply"`)
/// from fresh user sends (`message: Some(...)`).
pub(crate) async fn inspect_message_remote_state(
    pool: &sqlx::SqlitePool,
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

/// Build the lightweight `HubSubmitMessage` carrying only `{ hash, name, type, size, hiddenInContext }`
/// attachment refs (never local `src`, `extractedText`, or `imageFrames`).
pub(crate) async fn build_hub_submit_message(
    pool: &sqlx::SqlitePool,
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
        use sqlx::Row;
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

pub(crate) fn build_submit_receipt(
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

/// Call `POST /hub/chat/submit` with automatic one-shot self-healing on `422 attachment_missing`:
/// invalidates cached upload receipts, force-uploads missing hashes from local CAS,
/// and retries with the EXACT same `receipt`.
pub(crate) async fn submit_chat_with_attachment_heal(
    app: &AppHandle,
    hub: &HubConnectionManager,
    client: &HubClient,
    request: &HubChatSubmitRequest,
) -> Result<HubChatSubmitResponse, HubClientError> {
    match client.chat_submit(request).await {
        Ok(resp) => Ok(resp),
        Err(HubClientError::AttachmentMissing {
            missing_hashes,
            message,
        }) if !missing_hashes.is_empty() => {
            log::info!(
                "[HubSubmit] 422 attachment_missing ({} hashes), force re-uploading & retrying",
                missing_hashes.len()
            );
            for hash in &missing_hashes {
                hub.invalidate_uploaded_attachment_hash(hash);
                let att_meta = request
                    .message
                    .as_ref()
                    .and_then(|m| {
                        m.attachments
                            .iter()
                            .find(|a| a.hash.eq_ignore_ascii_case(hash))
                    });
                let name = att_meta.map(|a| a.name.as_str()).unwrap_or("");
                let mime = att_meta.map(|a| a.mime_type.as_str());
                hub.upload_cas_attachment(app, hash, name, mime, true)
                    .await
                    .map_err(|err| {
                        HubClientError::Transport(format!("附件补传失败 ({hash}): {err}"))
                    })?;
            }
            client.chat_submit(request).await.map_err(|err| match err {
                HubClientError::AttachmentMissing { .. } => HubClientError::AttachmentMissing {
                    missing_hashes,
                    message,
                },
                other => other,
            })
        }
        Err(err) => Err(err),
    }
}

/// Await a submitted Hub turn while forwarding local `cancel` signals (e.g. voice barge-in)
/// to Desktop `stop`/`withdraw`.
pub(crate) async fn await_hub_turn(
    app: &AppHandle,
    hub: &HubConnectionManager,
    topic: &TopicKey,
    request_id: Uuid,
    done_rx: oneshot::Receiver<HubTurnOutcome>,
    cancel: &CancellationToken,
) -> HubTurnOutcome {
    tokio::pin!(done_rx);
    let mut cancel_forwarded = false;
    loop {
        tokio::select! {
            biased;
            res = &mut done_rx => {
                return res.unwrap_or(HubTurnOutcome::Detached);
            }
            _ = cancel.cancelled(), if !cancel_forwarded => {
                cancel_forwarded = true;
                let bridge = hub.stream_bridge();
                let _ = bridge
                    .cancel_preparing_turns_in_topic(app, hub, topic, Some(&request_id.to_string()))
                    .await;
                // Also stop any already-streaming turn on this topic if it already bound a replyId.
                if topic.owner_type == "group" {
                    let _ = bridge.interrupt_hub_group_turn(app, hub, topic).await;
                } else {
                    let live_keys: Vec<MessageKey> = {
                        let st = bridge.state.lock().await;
                        st.live_turns
                            .keys()
                            .filter(|k| &k.topic == topic)
                            .cloned()
                            .collect()
                    };
                    for lk in live_keys {
                        let _ = bridge.interrupt_hub_turn(app, hub, &lk).await;
                    }
                }
            }
        }
    }
}
