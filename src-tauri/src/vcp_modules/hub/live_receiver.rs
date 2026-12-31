//! Dedicated, viewport-agnostic HTTP SSE live-stream receiver (`GET /hub/live/stream`).
//!
//! Physically decoupled from `/ws-hub` (directory watermarks) and from chat submit RPCs
//! (Fire-and-Ack). Feeds every live turn directly into Mobile's native
//! `AuroraBuffer -> RequestOutput -> OutputChannel` global pool so both Vue UI streaming
//! and D5 Voice Call (`voice_service::feed_chat_event`) stay continuous across topic
//! switches, WebView reloads, and dual-screen desktop generations.

use super::apply::apply_single_hub_message_from_turn_end;
use super::client::{HubClient, HubClientError};
use super::manager::HubConnectionManager;
use super::outbox::current_destructive_outbox_epoch;
use super::types::{
    HubActivityItem, HubChatStopRequest, HubChatSubmitRequest, HubChatSubmitResponse,
    HubChatWithdrawRequest, HubConnectionState, HubGroupRoundDto, HubLiveActivityEvent,
    HubLiveGroupRoundEvent, HubLiveSnapshotEvent, HubLiveTurnDeltaEvent, HubLiveTurnEndEvent,
    HubLiveTurnSnapshotDto, HubMessageDto, HubSubmitAttachmentRef, HubSubmitMessage,
    HubSubmitReceipt, HubTopicRef,
};
use crate::vcp_modules::aurora_pipeline::AuroraBuffer;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::infra::utils::{calculate_sha256, is_valid_cas_hash};
use crate::vcp_modules::infra::vcp_ws_activity;
use crate::vcp_modules::message_repository::compile_render_async;
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{
    current_chat_output_channel, next_consumer_revision, ActiveGeneration, ActiveRequests,
    RequestOutput, StreamEvent,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{ipc::Channel, AppHandle, Emitter, Manager, Runtime};
use tokio::sync::{watch, Mutex};
use tokio_util::sync::CancellationToken;

const AURORA_TICK: Duration = Duration::from_millis(33);
const SSE_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
const SSE_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SETTLED_RECORDS: usize = 64;

#[derive(Debug, Clone)]
pub enum HubVoiceTurnOutcome {
    Settled,
    Cancelled,
    Failed(String),
    Detached,
}

#[derive(Debug, Clone)]
struct SettledTurnRecord {
    topic: TopicKey,
    entry_id: Option<String>,
    question_id: Option<String>,
    phase: String,
    error: Option<String>,
}

struct HubLiveTurn {
    key: MessageKey,
    speaker: Option<String>,
    agent_name: Option<String>,
    ctx: Option<Value>,
    created_at: i64,
    aurora: AuroraBuffer,
    last_seq: u64,
    last_flush: Instant,
    flush_scheduled: bool,
    has_emitted_thinking: bool,
    ended: bool,
    output: Arc<RequestOutput>,
}

struct DetachedTurnEnd {
    key: MessageKey,
    topic: TopicKey,
    reply_id: String,
    effective_speaker: Option<String>,
    agent_name: Option<String>,
    phase: String,
    finish_reason: String,
    error: Option<String>,
    message: Option<HubMessageDto>,
    expected_destructive_epoch: u64,
    output: Arc<RequestOutput>,
    accumulated: String,
}

#[derive(Debug, Clone)]
struct HubActiveGroupRound {
    round: HubGroupRoundDto,
    revision: u64,
    origin_user_message_id: Option<String>,
}

#[derive(Default)]
struct ReceiverState {
    live_turns: HashMap<MessageKey, Arc<Mutex<HubLiveTurn>>>,
    active_group_rounds: HashMap<TopicKey, HubActiveGroupRound>,
    group_round_revision: u64,
    remote_activity: Vec<HubActivityItem>,
    /// Voice-call origin user message id hints per topic (set during D5 voice turns).
    topic_origins: HashMap<TopicKey, String>,
    settled_turns: VecDeque<SettledTurnRecord>,
    cds_ready: bool,
    /// Shared Core activity lease held while any Hub turn or group round is live
    /// so `vcp_ws_activity::WsActivity::maintain()` stays true across brief background switches.
    activity_guard: Option<vcp_ws_activity::ChatActivityGuard>,
}

impl ReceiverState {
    fn sync_activity_guard(&mut self, app: &AppHandle) {
        let has_live = !self.live_turns.is_empty() || !self.active_group_rounds.is_empty();
        if has_live && self.activity_guard.is_none() {
            self.activity_guard = Some(vcp_ws_activity::ChatActivityGuard::acquire(app));
        } else if !has_live {
            self.activity_guard = None;
        }
    }

    fn record_settled(&mut self, record: SettledTurnRecord) {
        if self.settled_turns.len() >= MAX_SETTLED_RECORDS {
            self.settled_turns.pop_front();
        }
        self.settled_turns.push_back(record);
    }

    fn topic_has_remote_activity(&self, topic: &TopicKey) -> bool {
        self.remote_activity.iter().any(|item| {
            item.owner_type == topic.owner_type
                && item.owner_id == topic.owner_id
                && item.topic_id == topic.topic_id
        })
    }
}

/// Lightweight W3C SSE parser extracting `(event_name, data)` frames.
#[derive(Default)]
struct SseEventParser {
    line_buf: Vec<u8>,
    event_name: Option<String>,
    data_lines: Vec<String>,
}

impl SseEventParser {
    fn push_chunk(&mut self, chunk: &[u8], out: &mut Vec<(String, String)>) {
        for &byte in chunk {
            if byte == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.handle_line(&line, out);
                self.line_buf.clear();
            } else if self.line_buf.len() < SSE_MAX_LINE_BYTES {
                self.line_buf.push(byte);
            }
        }
    }

    fn handle_line(&mut self, line: &str, out: &mut Vec<(String, String)>) {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                let event = self
                    .event_name
                    .take()
                    .unwrap_or_else(|| "message".to_string());
                let data = self.data_lines.join("\n");
                self.data_lines.clear();
                out.push((event, data));
            } else {
                self.event_name = None;
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest).trim();
            if !value.is_empty() {
                self.event_name = Some(value.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(value.to_string());
        }
    }
}

pub struct HubLiveReceiver {
    started: AtomicBool,
    state: Mutex<ReceiverState>,
    voice_epoch_tx: watch::Sender<u64>,
}

impl Default for HubLiveReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl HubLiveReceiver {
    pub fn new() -> Self {
        let (voice_epoch_tx, _rx) = watch::channel(0u64);
        Self {
            started: AtomicBool::new(false),
            state: Mutex::new(ReceiverState::default()),
            voice_epoch_tx,
        }
    }

    fn bump_voice_epoch(&self) {
        self.voice_epoch_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Starts the dedicated long-lived HTTP SSE consumer task once.
    pub fn ensure_started(self: &Arc<Self>, app: AppHandle, hub: HubConnectionManager) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let receiver = self.clone();
        tauri::async_runtime::spawn(async move {
            receiver.run_supervisor(app, hub).await;
        });
    }

    async fn run_supervisor(self: Arc<Self>, app: AppHandle, hub: HubConnectionManager) {
        let mut config_rx = hub.subscribe_config();
        let mut state_rx = hub.subscribe_state();
        let mut activity_rx = vcp_ws_activity::subscribe(&app);
        let mut retry = vcp_ws_activity::Retry::default();

        'outer: loop {
            let activity = *activity_rx.borrow_and_update();
            let (_rev, cfg) = config_rx.borrow_and_update().clone();
            let _ = state_rx.borrow_and_update();
            let settings_gen = hub.current_settings_generation();

            if cfg.standalone_mode
                || cfg.url.trim().is_empty()
                || cfg.token.trim().is_empty()
                || hub.is_auth_blocked()
            {
                self.clear_all_live_state(&app, true).await;
                retry = vcp_ws_activity::Retry::default();
                let wake = tokio::select! {
                    r = config_rx.changed() => r,
                    r = state_rx.changed() => r,
                    r = activity_rx.changed() => r,
                };
                if wake.is_err() {
                    break 'outer;
                }
                continue 'outer;
            }

            if !activity.maintain() {
                retry = vcp_ws_activity::Retry::default();
                let wake = tokio::select! {
                    r = config_rx.changed() => r,
                    r = activity_rx.changed() => r,
                };
                if wake.is_err() {
                    break 'outer;
                }
                continue 'outer;
            }

            let Some(client) = hub.configured_client().await else {
                self.clear_all_live_state(&app, true).await;
                retry = vcp_ws_activity::Retry::default();
                let wake = tokio::select! {
                    r = config_rx.changed() => r,
                    r = state_rx.changed() => r,
                };
                if wake.is_err() {
                    break 'outer;
                }
                continue 'outer;
            };

            let connect_res = tokio::select! {
                biased;
                res = config_rx.changed() => {
                    if res.is_err() {
                        break 'outer;
                    }
                    if hub.current_settings_generation() != settings_gen {
                        self.clear_all_live_state(&app, true).await;
                        retry = vcp_ws_activity::Retry::default();
                    }
                    continue 'outer;
                }
                _ = vcp_ws_activity::until_idle(&mut activity_rx) => continue 'outer,
                res = tokio::time::timeout(Duration::from_secs(12), client.live_stream()) => res,
            };

            let mut healthy = false;
            match connect_res {
                Ok(Ok(resp)) => {
                    healthy = self
                        .consume_sse_stream(
                            &app,
                            &hub,
                            resp,
                            settings_gen,
                            &mut config_rx,
                            &mut state_rx,
                            &mut activity_rx,
                        )
                        .await;
                    if hub.current_settings_generation() != settings_gen || hub.is_auth_blocked() {
                        self.clear_all_live_state(&app, true).await;
                        retry = vcp_ws_activity::Retry::default();
                        continue 'outer;
                    }
                    if !activity_rx.borrow().maintain() {
                        retry = vcp_ws_activity::Retry::default();
                        continue 'outer;
                    }
                    if healthy {
                        self.mark_live_turns_reconnecting().await;
                    }
                }
                Ok(Err(HubClientError::Unauthorized(_))) => {
                    log::warn!("[HubLive] /hub/live/stream rejected authentication; waiting for config update");
                    self.clear_all_live_state(&app, true).await;
                    retry = vcp_ws_activity::Retry::default();
                    let wake = tokio::select! {
                        r = config_rx.changed() => r,
                        r = state_rx.changed() => r,
                    };
                    if wake.is_err() {
                        break 'outer;
                    }
                    continue 'outer;
                }
                Ok(Err(err)) => {
                    log::debug!("[HubLive] /hub/live/stream connect failed: {err}");
                }
                Err(_) => {
                    log::debug!("[HubLive] /hub/live/stream connect timed out");
                }
            }

            if !healthy {
                // Desktop is unreachable on a fresh dial: settle stale local reconnecting turns
                // so the UI never hangs indefinitely in "生成中".
                self.clear_all_live_state(&app, true).await;
            }

            if !retry.disconnected(healthy) {
                tokio::select! {
                    biased;
                    res = state_rx.changed() => {
                        if res.is_err() {
                            break 'outer;
                        }
                        if *state_rx.borrow_and_update() == HubConnectionState::HubOnline {
                            retry = vcp_ws_activity::Retry::default();
                        }
                    }
                    () = retry.wait(&mut config_rx, &mut activity_rx) => {}
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn consume_sse_stream(
        self: &Arc<Self>,
        app: &AppHandle,
        hub: &HubConnectionManager,
        resp: reqwest::Response,
        settings_gen: u64,
        config_rx: &mut watch::Receiver<(u64, crate::vcp_modules::infra::settings_manager::HubConfig)>,
        state_rx: &mut watch::Receiver<HubConnectionState>,
        activity_rx: &mut watch::Receiver<vcp_ws_activity::WsActivity>,
    ) -> bool {
        let mut stream = resp.bytes_stream();
        let mut parser = SseEventParser::default();
        let mut events: Vec<(String, String)> = Vec::new();
        let mut received_any_event = false;
        let mut saw_hub_online = *state_rx.borrow_and_update() == HubConnectionState::HubOnline;

        loop {
            let next_chunk = tokio::select! {
                biased;
                res = config_rx.changed() => {
                    let _ = res;
                    if hub.current_settings_generation() != settings_gen {
                        return received_any_event;
                    }
                    continue;
                }
                res = state_rx.changed() => {
                    if res.is_err() {
                        return received_any_event;
                    }
                    let next_state = *state_rx.borrow_and_update();
                    if hub.is_auth_blocked() {
                        return false;
                    }
                    if next_state == HubConnectionState::HubOnline {
                        saw_hub_online = true;
                    } else if saw_hub_online {
                        // Primary `/ws-hub` Heartbeat detected a dead peer/network handoff:
                        // recycle SSE immediately instead of waiting for the 35s idle timeout.
                        return received_any_event;
                    }
                    continue;
                }
                res = activity_rx.changed() => {
                    if res.is_err() {
                        return received_any_event;
                    }
                    if !activity_rx.borrow_and_update().maintain() {
                        return received_any_event;
                    }
                    // Keep healthy SSE stream intact on foreground/network probe ticks;
                    // `/ws-hub` Heartbeat validates the link in <=5s and signals via `state_rx`.
                    continue;
                }
                chunk = tokio::time::timeout(SSE_READ_IDLE_TIMEOUT, stream.next()) => chunk,
            };

            match next_chunk {
                Ok(Some(Ok(bytes))) => {
                    events.clear();
                    parser.push_chunk(&bytes, &mut events);
                    for (event_name, data) in events.drain(..) {
                        if self.dispatch_sse_event(app, hub, &event_name, &data).await {
                            received_any_event = true;
                        }
                    }
                }
                Ok(Some(Err(err))) => {
                    log::warn!("[HubLive] /hub/live/stream read error: {err}");
                    return received_any_event;
                }
                Ok(None) => {
                    log::info!("[HubLive] /hub/live/stream closed by remote");
                    return received_any_event;
                }
                Err(_) => {
                    log::warn!("[HubLive] /hub/live/stream idle timeout (>35s); reconnecting");
                    return received_any_event;
                }
            }
        }
    }

    async fn dispatch_sse_event(
        self: &Arc<Self>,
        app: &AppHandle,
        hub: &HubConnectionManager,
        event_name: &str,
        data: &str,
    ) -> bool {
        match event_name {
            "snapshot" => match serde_json::from_str::<HubLiveSnapshotEvent>(data) {
                Ok(snap) => {
                    self.handle_snapshot(app, hub, snap).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse snapshot event: {err}");
                    false
                }
            },
            "turn_start" => match serde_json::from_str::<HubLiveTurnSnapshotDto>(data) {
                Ok(turn) => {
                    self.apply_turn_snapshot_or_start(app, turn, false).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse turn_start event: {err}");
                    false
                }
            },
            "turn_delta" => match serde_json::from_str::<HubLiveTurnDeltaEvent>(data) {
                Ok(delta) => {
                    self.handle_turn_delta(app, delta).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse turn_delta event: {err}");
                    false
                }
            },
            "turn_end" => match serde_json::from_str::<HubLiveTurnEndEvent>(data) {
                Ok(end) => {
                    if let Some(detached) = self.detach_turn_end(app, end).await {
                        let app_c = app.clone();
                        let hub_c = hub.clone();
                        tauri::async_runtime::spawn(async move {
                            Self::finalize_detached_turn_end(app_c, hub_c, detached).await;
                        });
                    }
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse turn_end event: {err}");
                    false
                }
            },
            "group_round" => match serde_json::from_str::<HubLiveGroupRoundEvent>(data) {
                Ok(evt) => {
                    self.handle_group_round(app, evt.topic, evt.round).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse group_round event: {err}");
                    false
                }
            },
            "activity" => match serde_json::from_str::<HubLiveActivityEvent>(data) {
                Ok(evt) => {
                    self.handle_activity(app, evt.items).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse activity event: {err}");
                    false
                }
            },
            other => {
                log::debug!("[HubLive] Ignoring unknown SSE event '{other}'");
                false
            }
        }
    }

    // ========================================================================
    // Authoritative SSE Event Handlers
    // ========================================================================

    async fn handle_snapshot(
        self: &Arc<Self>,
        app: &AppHandle,
        hub: &HubConnectionManager,
        snap: HubLiveSnapshotEvent,
    ) {
        let effective_activity = if snap.cds_ready {
            snap.activity
        } else {
            Vec::new()
        };
        {
            let mut st = self.state.lock().await;
            st.cds_ready = snap.cds_ready;
            st.remote_activity = effective_activity.clone();
        }
        if crate::vcp_modules::infra::lifecycle_manager::is_app_in_foreground(app) {
            let _ = app.emit("vcp-hub-activity", &effective_activity);
        }

        if !snap.cds_ready {
            self.clear_all_live_state(app, false).await;
            return;
        }

        let active_keys: HashSet<MessageKey> = snap
            .active_turns
            .iter()
            .filter_map(|t| {
                let topic = t.topic.to_topic_key();
                (topic.is_valid() && !t.reply_id.is_empty())
                    .then(|| MessageKey::new(topic, t.reply_id.clone()))
            })
            .collect();

        let active_round_topics: HashSet<TopicKey> = snap
            .active_rounds
            .iter()
            .map(|r| r.topic.to_topic_key())
            .filter(|t| t.owner_type == "group" && t.is_valid())
            .collect();

        let (orphans, surviving_live, idle_round_events) = {
            let mut st = self.state.lock().await;
            let orphan_keys: Vec<MessageKey> = st
                .live_turns
                .keys()
                .filter(|k| !active_keys.contains(*k))
                .cloned()
                .collect();
            let mut removed_live = Vec::with_capacity(orphan_keys.len());
            for key in orphan_keys {
                if let Some(handle) = st.live_turns.remove(&key) {
                    removed_live.push(handle);
                }
            }
            let surviving: Vec<Arc<Mutex<HubLiveTurn>>> = st.live_turns.values().cloned().collect();

            let stale_round_topics: Vec<TopicKey> = st
                .active_group_rounds
                .keys()
                .filter(|t| !active_round_topics.contains(*t))
                .cloned()
                .collect();
            let mut events = Vec::with_capacity(stale_round_topics.len());
            for topic in stale_round_topics {
                if let Some(prev) = st.active_group_rounds.remove(&topic) {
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
            }
            st.sync_activity_guard(app);
            (removed_live, surviving, events)
        };

        // Reset monotonic seq on surviving turns so a gateway-rebuilt snapshot starts cleanly.
        for handle in surviving_live {
            let mut live = handle.lock().await;
            live.last_seq = 0;
        }

        // Reconcile orphaned local turns (desktop finished them while mobile was disconnected).
        let mut topics_to_refresh: HashSet<TopicKey> = HashSet::new();
        for handle in orphans {
            let mut live = handle.lock().await;
            live.ended = true;
            topics_to_refresh.insert(live.key.topic.clone());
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

        for topic in topics_to_refresh {
            hub.refresh_topic_on_demand(app.clone(), topic);
        }

        // Apply active group rounds first so any active turn inherits group round context.
        for entry in snap.active_rounds {
            self.handle_group_round(app, entry.topic, Some(entry.round))
                .await;
        }

        // Hydrate every active turn from the authoritative snapshot.
        for turn in snap.active_turns {
            self.apply_turn_snapshot_or_start(app, turn, true).await;
        }

        self.bump_voice_epoch();
    }

    async fn apply_turn_snapshot_or_start(
        self: &Arc<Self>,
        app: &AppHandle,
        turn: HubLiveTurnSnapshotDto,
        from_snapshot: bool,
    ) {
        let topic = turn.topic.to_topic_key();
        if !topic.is_valid() || turn.reply_id.is_empty() {
            return;
        }
        let key = MessageKey::new(topic.clone(), turn.reply_id.clone());

        let handle = self
            .get_or_create_live_turn(
                app,
                &key,
                turn.question_id.as_deref(),
                turn.speaker.clone(),
            )
            .await;

        let needs_name = {
            let mut live = handle.lock().await;
            if live.ended {
                return;
            }
            if live.speaker.is_none() && turn.speaker.is_some() {
                live.speaker = turn.speaker.clone();
                live.ctx = Some(build_turn_context(
                    &live.key,
                    live.speaker.as_deref(),
                    live.agent_name.as_deref(),
                ));
            }
            live.agent_name.is_none() && live.speaker.is_some()
        };
        if needs_name {
            if let Some(resolved) = resolve_speaker_name(app, &topic, turn.speaker.as_deref()).await
            {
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
        if !from_snapshot && turn.seq > 0 && live.last_seq > 0 {
            if turn.seq < live.last_seq {
                return;
            }
            if turn.seq == live.last_seq
                && turn.content == live.aurora.full_text
                && live.has_emitted_thinking
            {
                return;
            }
        }

        if !live.has_emitted_thinking {
            let _ = live
                .output
                .send(StreamEvent::thinking(turn.reply_id.clone(), live.ctx.clone()));
            live.has_emitted_thinking = true;
        } else if from_snapshot {
            let _ = live.output.send(StreamEvent {
                r#type: "connected".to_string(),
                message_id: turn.reply_id.clone(),
                context: live.ctx.clone(),
                ..Default::default()
            });
        }

        let mut force_snapshot = from_snapshot;
        if !turn.content.is_empty() {
            if turn.content.starts_with(live.aurora.full_text.as_str())
                && turn.content.len() > live.aurora.full_text.len()
            {
                let suffix = &turn.content[live.aurora.full_text.len()..];
                live.aurora.append_chunk(suffix);
                let _ = live.aurora.process_queue();
            } else if turn.content != live.aurora.full_text {
                live.aurora = AuroraBuffer::new();
                live.aurora.append_chunk(&turn.content);
                let _ = live.aurora.process_queue();
                force_snapshot = true;
            } else {
                let _ = live.aurora.process_queue();
                force_snapshot = true;
            }
            let live_mut = &mut *live;
            live_mut.output.send_aurora(
                &mut live_mut.aurora,
                &turn.reply_id,
                &live_mut.ctx,
                None,
                force_snapshot,
            );
        }
        live.last_seq = live.last_seq.max(turn.seq);
        live.last_flush = Instant::now();
        drop(live);

        self.bump_voice_epoch();
    }

    async fn handle_turn_delta(
        self: &Arc<Self>,
        app: &AppHandle,
        evt: HubLiveTurnDeltaEvent,
    ) {
        let topic = evt.topic.to_topic_key();
        if !topic.is_valid() || evt.reply_id.is_empty() || evt.delta.is_empty() {
            return;
        }
        let key = MessageKey::new(topic.clone(), evt.reply_id.clone());

        let handle = self
            .get_or_create_live_turn(app, &key, None, evt.speaker.clone())
            .await;

        let mut live = handle.lock().await;
        if live.ended || (evt.seq > 0 && evt.seq <= live.last_seq) {
            return;
        }
        if live.speaker.is_none() && evt.speaker.is_some() {
            live.speaker = evt.speaker;
            live.ctx = Some(build_turn_context(
                &live.key,
                live.speaker.as_deref(),
                live.agent_name.as_deref(),
            ));
        }

        if !live.has_emitted_thinking {
            let _ = live
                .output
                .send(StreamEvent::thinking(evt.reply_id.clone(), live.ctx.clone()));
            live.has_emitted_thinking = true;
        }

        live.aurora.append_chunk(&evt.delta);
        if evt.seq > 0 {
            live.last_seq = evt.seq;
        }

        let elapsed = live.last_flush.elapsed();
        if elapsed >= AURORA_TICK {
            let _ = live.aurora.process_queue();
            let live_mut = &mut *live;
            live_mut.output.send_aurora(
                &mut live_mut.aurora,
                &evt.reply_id,
                &live_mut.ctx,
                None,
                false,
            );
            live.last_flush = Instant::now();
        } else if !live.flush_scheduled {
            live.flush_scheduled = true;
            let wait = AURORA_TICK.saturating_sub(elapsed);
            let handle_c = handle.clone();
            let reply_id_c = evt.reply_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let mut live = handle_c.lock().await;
                live.flush_scheduled = false;
                if live.ended {
                    return;
                }
                let _ = live.aurora.process_queue();
                let live_mut = &mut *live;
                live_mut.output.send_aurora(
                    &mut live_mut.aurora,
                    &reply_id_c,
                    &live_mut.ctx,
                    None,
                    false,
                );
                live.last_flush = Instant::now();
            });
        }
    }

    async fn detach_turn_end(
        self: &Arc<Self>,
        app: &AppHandle,
        evt: HubLiveTurnEndEvent,
    ) -> Option<DetachedTurnEnd> {
        let topic = evt.topic.to_topic_key();
        if !topic.is_valid() || evt.reply_id.is_empty() {
            return None;
        }
        let key = MessageKey::new(topic.clone(), evt.reply_id.clone());

        let expected_destructive_epoch = current_destructive_outbox_epoch();
        let (live_opt, topic_origin) = {
            let mut st = self.state.lock().await;
            let live = st.live_turns.remove(&key);
            let origin = st.topic_origins.get(&topic).cloned();
            st.record_settled(SettledTurnRecord {
                topic: topic.clone(),
                entry_id: evt.entry_id.clone(),
                question_id: evt.question_id.clone(),
                phase: evt.phase.clone(),
                error: evt.error.clone(),
            });
            st.sync_activity_guard(app);
            (live, origin)
        };
        self.bump_voice_epoch();

        let finish_reason = match evt.phase.as_str() {
            "completed" => "completed".to_string(),
            "cancelled" | "retracted" => "cancelled_by_user".to_string(),
            "failed" => "error".to_string(),
            _ => "completed".to_string(),
        };

        let mut effective_speaker = evt.speaker.or_else(|| {
            evt.message
                .as_ref()
                .and_then(|m| m.speaker_agent_id.clone())
        });

        let (output, accumulated, cached_agent_name) = match live_opt {
            Some(handle) => {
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
                        &evt.reply_id,
                        &live_mut.ctx,
                        None,
                        false,
                    );
                }
                let text = std::mem::take(&mut live.aurora.full_text);
                (live.output.clone(), text, live.agent_name.clone())
            }
            None => {
                let origin = evt.question_id.as_deref().or(topic_origin.as_deref());
                (make_hub_request_output(app, origin), String::new(), None)
            }
        };

        Some(DetachedTurnEnd {
            key,
            topic,
            reply_id: evt.reply_id,
            effective_speaker,
            agent_name: cached_agent_name,
            phase: evt.phase,
            finish_reason,
            error: evt.error,
            message: evt.message,
            expected_destructive_epoch,
            output,
            accumulated,
        })
    }

    async fn finalize_detached_turn_end(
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
            expected_destructive_epoch,
            output,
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

        if let Some(hub_msg) = message {
            let db_res = if let Some(db) = app.try_state::<DbState>() {
                let att_root = file_manager::get_attachments_root_dir(&app).ok();
                apply_single_hub_message_from_turn_end(
                    db.inner(),
                    att_root.as_deref(),
                    &topic,
                    &hub_msg,
                    Some(expected_destructive_epoch),
                )
                .await
            } else {
                Err("数据库尚未初始化".to_string())
            };

            match db_res {
                Ok(Some(persisted)) => {
                    let mut evt = StreamEvent::end(
                        reply_id.clone(),
                        ctx,
                        Some(finish_reason),
                        Some(hub_msg.content),
                        Some(persisted.blocks),
                        Some(persisted.timestamp),
                        Some(persisted.topic_updated_at),
                    );
                    if phase == "failed" {
                        evt.error = error;
                    }
                    let _ = output.send(evt);
                    if persisted.needs_refresh {
                        hub.refresh_topic_on_demand(app.clone(), topic);
                    }
                }
                Ok(None) => {
                    // Skipped due to concurrent destructive Outbox op or active shield:
                    // emit deterministic terminal end so UI exits generating without resurrecting rows.
                    let mut evt = StreamEvent::end(
                        reply_id.clone(),
                        ctx,
                        Some(finish_reason),
                        Some(accumulated),
                        None,
                        None,
                        None,
                    );
                    if phase == "failed" {
                        evt.error = error;
                    }
                    let _ = output.send(evt);
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to persist turn_end message {reply_id}: {err}");
                    let blocks = compile_render_async(hub_msg.content.clone()).await.ok();
                    let mut evt = StreamEvent::end(
                        reply_id.clone(),
                        ctx,
                        Some(finish_reason),
                        Some(hub_msg.content),
                        blocks,
                        Some(hub_msg.timestamp.max(0) as u64),
                        None,
                    );
                    if phase == "failed" {
                        evt.error = error;
                    }
                    let _ = output.send(evt);
                    hub.refresh_topic_on_demand(app.clone(), topic);
                }
            }
        } else if phase == "failed" {
            // Desktop failed without persisting a message: ALWAYS emit deterministic terminal
            // `StreamEvent::end` (NEVER local-direct retryable `StreamEvent::error`) so UI exits
            // "生成中" cleanly while surfacing the error message.
            let blocks = if !accumulated.is_empty() {
                compile_render_async(accumulated.clone()).await.ok()
            } else {
                None
            };
            let mut evt = StreamEvent::end(
                reply_id,
                ctx,
                Some("error".to_string()),
                Some(accumulated),
                blocks,
                None,
                None,
            );
            evt.error = Some(error.unwrap_or_else(|| "桌面端回复失败".to_string()));
            let _ = output.send(evt);
            hub.refresh_topic_on_demand(app.clone(), topic);
        } else {
            let blocks = if !accumulated.is_empty() {
                compile_render_async(accumulated.clone()).await.ok()
            } else {
                None
            };
            let _ = output.send(StreamEvent::end(
                reply_id,
                ctx,
                Some(finish_reason),
                Some(accumulated),
                blocks,
                None,
                None,
            ));
            hub.refresh_topic_on_demand(app.clone(), topic);
        }
    }

    async fn handle_group_round(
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
                        .or_else(|| st.topic_origins.get(&topic).cloned());
                    let snapshot = HubActiveGroupRound {
                        round: r.clone(),
                        revision: rev,
                        origin_user_message_id: origin.clone(),
                    };
                    st.active_group_rounds.insert(topic.clone(), snapshot);
                    st.sync_activity_guard(app);
                    group_round_to_stream_event(&topic, &r, rev, true, origin.as_deref())
                }
                None => {
                    let Some(prev) = st.active_group_rounds.remove(&topic) else {
                        return;
                    };
                    st.sync_activity_guard(app);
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

        crate::vcp_modules::chat::voice_service::feed_chat_event(app, &event);
        if let Some(requests) = app.try_state::<ActiveRequests>() {
            if let Some(ch) = current_chat_output_channel(&requests) {
                let _ = ch.send(event);
            }
        }
        self.bump_voice_epoch();
    }

    async fn handle_activity(&self, app: &AppHandle, items: Vec<HubActivityItem>) {
        {
            let mut st = self.state.lock().await;
            st.remote_activity = items.clone();
        }
        if crate::vcp_modules::infra::lifecycle_manager::is_app_in_foreground(app) {
            let _ = app.emit("vcp-hub-activity", &items);
        }
        self.bump_voice_epoch();
    }

    async fn mark_live_turns_reconnecting(&self) {
        let handles: Vec<Arc<Mutex<HubLiveTurn>>> = {
            let st = self.state.lock().await;
            st.live_turns.values().cloned().collect()
        };
        for handle in handles {
            let live = handle.lock().await;
            if live.ended {
                continue;
            }
            let ctx = build_turn_context(&live.key, live.speaker.as_deref(), live.agent_name.as_deref());
            let _ = live.output.send(StreamEvent {
                r#type: "reconnecting".to_string(),
                message_id: live.key.msg_id.clone(),
                context: Some(ctx),
                ..Default::default()
            });
        }
    }

    pub async fn clear_all_live_state(&self, app: &AppHandle, emit_empty_activity: bool) {
        let (live_handles, idle_round_events) = {
            let mut st = self.state.lock().await;
            st.cds_ready = false;
            st.remote_activity.clear();
            let lives: Vec<Arc<Mutex<HubLiveTurn>>> =
                st.live_turns.drain().map(|(_, v)| v).collect();
            let drained_rounds: Vec<(TopicKey, HubActiveGroupRound)> =
                st.active_group_rounds.drain().collect();
            st.activity_guard = None;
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
            let mut live = handle.lock().await;
            if live.ended {
                continue;
            }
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

        if emit_empty_activity
            && crate::vcp_modules::infra::lifecycle_manager::is_app_in_foreground(app)
        {
            let _ = app.emit("vcp-hub-activity", Vec::<HubActivityItem>::new());
        }
        self.bump_voice_epoch();
    }

    // ========================================================================
    // Public Query, Stop, Reconnect & D5 Voice Helpers
    // ========================================================================

    pub async fn has_active_streams_in_topic(&self, topic: &TopicKey) -> bool {
        let st = self.state.lock().await;
        st.live_turns.keys().any(|k| &k.topic == topic)
            || st.active_group_rounds.contains_key(topic)
            || st.topic_has_remote_activity(topic)
    }

    pub async fn register_topic_origin(&self, topic: &TopicKey, origin: Option<String>) {
        let mut st = self.state.lock().await;
        match origin.filter(|s| !s.is_empty()) {
            Some(id) => {
                if let Some(round) = st.active_group_rounds.get_mut(topic) {
                    round.origin_user_message_id = Some(id.clone());
                }
                st.topic_origins.insert(topic.clone(), id);
            }
            None => {
                st.topic_origins.remove(topic);
            }
        }
    }

    /// Called by `vcp_client::interruptRequest`. Handles exact live `reply_id`,
    /// optimistic placeholder (`__hub_pending__:*`), empty `msg_id`, or any topic
    /// with active remote Hub generation.
    pub async fn interrupt_hub_turn(
        &self,
        hub: &HubConnectionManager,
        key: &MessageKey,
    ) -> Option<Result<Value, String>> {
        let is_topic_wide =
            key.msg_id.is_empty() || key.msg_id.starts_with("__hub_pending__:");

        let (matched_live, topic_lives, has_remote) = {
            let st = self.state.lock().await;
            let exact = (!is_topic_wide)
                .then(|| st.live_turns.get(key).cloned())
                .flatten();
            let topic_lives: Vec<Arc<Mutex<HubLiveTurn>>> = st
                .live_turns
                .iter()
                .filter(|(k, _)| k.topic == key.topic)
                .map(|(_, v)| v.clone())
                .collect();
            let has_remote =
                st.topic_has_remote_activity(&key.topic) || st.active_group_rounds.contains_key(&key.topic);
            (exact, topic_lives, has_remote)
        };

        if let Some(handle) = matched_live {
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

        if is_topic_wide || has_remote || !topic_lives.is_empty() {
            let Some(client) = hub.online_client().await else {
                return if has_remote || !topic_lives.is_empty() {
                    Some(Err("VChat 中枢当前未在线，无法发送停止指令".to_string()))
                } else {
                    None
                };
            };
            for handle in &topic_lives {
                let live = handle.lock().await;
                let _ = live.output.send(StreamEvent {
                    r#type: "stopping".to_string(),
                    message_id: live.key.msg_id.clone(),
                    context: live.ctx.clone(),
                    content: Some(live.aurora.full_text.clone()),
                    ..Default::default()
                });
            }
            let req = HubChatStopRequest {
                topic: HubTopicRef::from(&key.topic),
                scope: if key.topic.owner_type == "group" {
                    Some("all".to_string())
                } else {
                    None
                },
                round: None,
                reply: None,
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

        None
    }

    /// Called by `vcp_client::interruptGroupTurn` and `delete_topic`.
    pub async fn interrupt_hub_group_turn(
        &self,
        hub: &HubConnectionManager,
        topic: &TopicKey,
    ) -> Option<Result<Value, String>> {
        let (round_id, has_live, has_remote) = {
            let st = self.state.lock().await;
            let round_id = st
                .active_group_rounds
                .get(topic)
                .map(|r| r.round.id.clone());
            let has_live = st.live_turns.keys().any(|k| &k.topic == topic);
            let has_remote = st.topic_has_remote_activity(topic);
            (round_id, has_live, has_remote)
        };

        if round_id.is_none() && !has_live && !has_remote {
            return None;
        }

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
        Some(
            client
                .chat_stop(&req)
                .await
                .map(|_| json!({ "status": "cancelling" }))
                .map_err(|e| e.to_string()),
        )
    }

    /// Stop any active Hub generation on a topic (used by `delete_topic` / `cancel_preparing_chat_request`).
    pub async fn stop_topic_if_active(&self, hub: &HubConnectionManager, topic: &TopicKey) -> bool {
        if !self.has_active_streams_in_topic(topic).await {
            return false;
        }
        let Some(client) = hub.online_client().await else {
            return false;
        };
        let req = HubChatStopRequest {
            topic: HubTopicRef::from(topic),
            scope: if topic.owner_type == "group" {
                Some("all".to_string())
            } else {
                None
            },
            round: None,
            reply: None,
            retract_within_ms: None,
        };
        let _ = client.chat_stop(&req).await;
        true
    }

    /// Called by `vcp_client::reconnect_chat_streams` when WebView reconnects.
    /// Re-attaches all live Hub turns & active group rounds to the new Channel, returns
    /// live Hub `ActiveGeneration` entries so `resolve_chat_placeholders` never tombstones
    /// unsaved Hub streams, and replays the current `vcp-hub-activity` snapshot.
    pub async fn attach_output_channel<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        channel: Channel<StreamEvent>,
        replace_connection: bool,
    ) -> Result<(Vec<ActiveGeneration>, Vec<Value>, Vec<Value>), String> {
        let mut hub_generations = Vec::new();
        let active_requests = Vec::new();
        let mut group_turns = Vec::new();

        let (live_list, rounds, activity_snapshot) = {
            let st = self.state.lock().await;
            let live_list: Vec<Arc<Mutex<HubLiveTurn>>> = st.live_turns.values().cloned().collect();
            let rounds: Vec<(TopicKey, HubActiveGroupRound)> = st
                .active_group_rounds
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let activity_snapshot = st.remote_activity.clone();
            (live_list, rounds, activity_snapshot)
        };

        let _ = app.emit("vcp-hub-activity", &activity_snapshot);

        for handle in live_list {
            let mut live = handle.lock().await;
            if live.ended {
                continue;
            }
            hub_generations.push(ActiveGeneration {
                msg_id: live.key.msg_id.clone(),
                topic_id: live.key.topic.topic_id.clone(),
                owner_id: live.key.topic.owner_id.clone(),
                owner_type: live.key.topic.owner_type.clone(),
                created_at: live.created_at,
                agent_id: if live.key.topic.owner_type == "group" {
                    live.speaker.clone()
                } else {
                    Some(live.key.topic.owner_id.clone())
                },
                agent_name: live.agent_name.clone(),
                stop_requested: false,
            });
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
                    live_mut.output.send_aurora(
                        &mut live_mut.aurora,
                        &msg_id,
                        &live_mut.ctx,
                        None,
                        true,
                    );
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

        Ok((hub_generations, active_requests, group_turns))
    }

    /// Lightweight read-only completion waiter used EXCLUSIVELY by D5 Voice Call
    /// (`reply_policy.is_some()`). Never called on interactive text chat paths.
    pub async fn wait_for_voice_turn(
        &self,
        hub: &HubConnectionManager,
        topic: &TopicKey,
        entry_id: Option<&str>,
        origin_user_msg_id: Option<&str>,
        replayed: bool,
        cancel: &CancellationToken,
    ) -> HubVoiceTurnOutcome {
        if replayed {
            return HubVoiceTurnOutcome::Settled;
        }
        let mut rx = self.voice_epoch_tx.subscribe();
        let mut saw_active = false;
        let mut idle_grace_deadline: Option<Instant> = None;

        loop {
            rx.mark_unchanged();
            let check = {
                let st = self.state.lock().await;
                // 1. Check exact settled record by entry_id or question_id (single chat).
                let matched_settled = st.settled_turns.iter().rev().find(|rec| {
                    &rec.topic == topic
                        && (entry_id.is_some_and(|e| rec.entry_id.as_deref() == Some(e))
                            || origin_user_msg_id
                                .is_some_and(|q| rec.question_id.as_deref() == Some(q)))
                });
                let topic_active = st.live_turns.keys().any(|k| &k.topic == topic)
                    || st.active_group_rounds.contains_key(topic)
                    || st.topic_has_remote_activity(topic);
                let cds_ready = st.cds_ready;
                (matched_settled.cloned(), topic_active, cds_ready)
            };

            let (matched_settled, topic_active, cds_ready) = check;
            if topic_active {
                saw_active = true;
                idle_grace_deadline = None;
            }
            if topic.owner_type != "group" {
                if let Some(rec) = matched_settled {
                    return match rec.phase.as_str() {
                        "cancelled" | "retracted" => HubVoiceTurnOutcome::Cancelled,
                        "failed" => HubVoiceTurnOutcome::Failed(
                            rec.error.unwrap_or_else(|| "桌面端回复失败".to_string()),
                        ),
                        _ => HubVoiceTurnOutcome::Settled,
                    };
                }
            } else if saw_active && !topic_active {
                return HubVoiceTurnOutcome::Settled;
            }

            if !cds_ready && saw_active {
                return HubVoiceTurnOutcome::Detached;
            }
            if !saw_active && idle_grace_deadline.is_none() {
                idle_grace_deadline = Some(Instant::now() + Duration::from_secs(12));
            }

            let timeout_fut = async {
                match idle_grace_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Some(client) = hub.online_client().await {
                        if let Some(eid) = entry_id {
                            let withdraw = HubChatWithdrawRequest {
                                topic: HubTopicRef::from(topic),
                                entry_id: eid.to_string(),
                            };
                            if client.chat_withdraw(&withdraw).await.is_ok() {
                                return HubVoiceTurnOutcome::Cancelled;
                            }
                        }
                        let _ = client
                            .chat_stop(&HubChatStopRequest {
                                topic: HubTopicRef::from(topic),
                                scope: if topic.owner_type == "group" {
                                    Some("all".to_string())
                                } else {
                                    None
                                },
                                round: None,
                                reply: None,
                                retract_within_ms: None,
                            })
                            .await;
                    }
                    return HubVoiceTurnOutcome::Cancelled;
                }
                _ = timeout_fut => {
                    return HubVoiceTurnOutcome::Detached;
                }
                res = rx.changed() => {
                    if res.is_err() {
                        return HubVoiceTurnOutcome::Detached;
                    }
                }
            }
        }
    }

    async fn get_or_create_live_turn(
        &self,
        app: &AppHandle,
        key: &MessageKey,
        question_id: Option<&str>,
        speaker: Option<String>,
    ) -> Arc<Mutex<HubLiveTurn>> {
        {
            let st = self.state.lock().await;
            if let Some(existing) = st.live_turns.get(key) {
                return existing.clone();
            }
        }

        let agent_name = resolve_speaker_name(app, &key.topic, speaker.as_deref()).await;

        let mut st = self.state.lock().await;
        if let Some(existing) = st.live_turns.get(key) {
            return existing.clone();
        }

        let origin = question_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                if key.topic.owner_type == "group" {
                    st.active_group_rounds
                        .get(&key.topic)
                        .and_then(|r| r.origin_user_message_id.clone())
                } else {
                    None
                }
            })
            .or_else(|| st.topic_origins.get(&key.topic).cloned());

        let output = make_hub_request_output(app, origin.as_deref());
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
            created_at: crate::vcp_modules::infra::utils::now_millis(),
            aurora: AuroraBuffer::new(),
            last_seq: 0,
            last_flush: Instant::now()
                .checked_sub(AURORA_TICK)
                .unwrap_or_else(Instant::now),
            flush_scheduled: false,
            has_emitted_thinking: false,
            ended: false,
            output,
        }));
        st.live_turns.insert(key.clone(), live.clone());
        st.sync_activity_guard(app);
        live
    }
}

fn make_hub_request_output<R: Runtime>(
    app: &AppHandle<R>,
    origin_user_message_id: Option<&str>,
) -> Arc<RequestOutput> {
    let output = Arc::new(RequestOutput::default());
    output.bind_chat_feed(app);
    if let Some(origin) = origin_user_message_id.filter(|s| !s.is_empty()) {
        output.set_origin_user_message(origin);
    }
    let active_channel = app
        .try_state::<ActiveRequests>()
        .and_then(|requests| current_chat_output_channel(&requests));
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
    if let Some(agent_state) =
        app.try_state::<crate::vcp_modules::agent_service::AgentConfigState>()
    {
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

/// Call `POST /hub/chat/submit` with automatic one-shot self-healing on `422 attachment_missing`.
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
                let att_meta = request.message.as_ref().and_then(|m| {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_event_parser_splits_named_events_and_ignores_keepalive() {
        let mut parser = SseEventParser::default();
        let mut out = Vec::new();
        parser.push_chunk(
            b": keepalive\r\nevent: snapshot\r\ndata: {\"cdsReady\":true,",
            &mut out,
        );
        assert!(out.is_empty());
        parser.push_chunk(
            b"\"activeTurns\":[]}\r\n\r\nevent: turn_delta\ndata: {\"seq\":1}\n\n",
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "snapshot");
        assert_eq!(out[0].1, r#"{"cdsReady":true,"activeTurns":[]}"#);
        assert_eq!(out[1].0, "turn_delta");
        assert_eq!(out[1].1, r#"{"seq":1}"#);
    }
}
