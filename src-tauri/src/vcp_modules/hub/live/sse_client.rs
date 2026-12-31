//! Pure `watch::Receiver<Option<OnlineSession>>`-driven HTTP SSE consumer
//! (`GET /hub/live/stream`) and live-stream runtime coordinator.
//!
//! Improvements over legacy `hub/live_receiver.rs`:
//! - Eliminates independent connection FSM and `saw_hub_online`: SSE connects ONLY
//!   when `/ws-hub` has completed bootstrap/reconcile and published `Some(OnlineSession)`,
//!   making pre-bootstrap SQLite write races structurally impossible;
//! - Calls `runtime.on_auth_rejected(generation)` on 401/403;
//! - Preserves `ChatActivityGuard` keepalive inside [`TurnPool`] with zero extra pause logic;
//! - Feeds `turn_end` and `group_round` through per-topic FIFO [`TopicEventCommitter`].

use super::finalizer::{TopicCommitJob, TopicEventCommitter};
use super::turn_pool::TurnPool;
use super::voice_waiter::{self, HubVoiceTurnOutcome};
use crate::vcp_modules::hub::events::HubEventEmitter;
use crate::vcp_modules::hub::runtime::{HubRuntime, SessionLease};
use crate::vcp_modules::hub::transport::HubClientError;
use crate::vcp_modules::hub::types::{
    HubChatStopRequest, HubLiveActivityEvent, HubLiveGroupRoundEvent, HubLiveSnapshotEvent,
    HubLiveTurnDeltaEvent, HubLiveTurnEndEvent, HubLiveTurnSnapshotDto, HubTopicRef,
};
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{ActiveGeneration, StreamEvent};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{ipc::Channel, AppHandle, Runtime};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const SSE_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const SSE_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
const SSE_MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const SSE_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const SSE_MAX_BACKOFF: Duration = Duration::from_secs(30);
const SSE_GRACE_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(750),
    Duration::from_millis(1500),
];

#[inline]
fn same_lease(a: &SessionLease, b: &SessionLease) -> bool {
    a.generation == b.generation
        && a.hub_epoch == b.hub_epoch
        && !a.cancel.is_cancelled()
        && !b.cancel.is_cancelled()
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

pub struct HubLiveRuntime {
    started: AtomicBool,
    pool: Arc<TurnPool>,
    committer: Arc<TopicEventCommitter>,
}

impl Default for HubLiveRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl HubLiveRuntime {
    pub fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
            pool: Arc::new(TurnPool::new()),
            committer: Arc::new(TopicEventCommitter::new()),
        }
    }

    /// Start the unified 33ms Aurora ticker and the `SessionLease`-driven SSE consumer once.
    pub fn ensure_started(self: &Arc<Self>, app: AppHandle, runtime: HubRuntime) {
        self.pool.ensure_ticker_started();
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let live = self.clone();
        tauri::async_runtime::spawn(async move {
            live.run_sse_loop(app, runtime).await;
        });
    }

    async fn run_sse_loop(self: Arc<Self>, app: AppHandle, runtime: HubRuntime) {
        let mut lease_rx = runtime.subscribe_session_lease();
        let mut backoff = SSE_INITIAL_BACKOFF;
        let mut immediate_retry = true;
        // `Some(k)` (`k in 1..=3`) tracks the active post-healthy reconnect grace attempt
        // (`250ms -> 750ms -> 1500ms`) during which live turns stay `reconnecting` and
        // `cds_ready` remains `true` without detaching.
        let mut grace_attempt: Option<usize> = None;

        'outer: loop {
            let lease_opt = lease_rx
                .borrow_and_update()
                .clone()
                .filter(|l| !l.cancel.is_cancelled());
            let Some(lease) = lease_opt else {
                grace_attempt = None;
                self.pool
                    .clear_all_detached(&app, runtime.emitter(), true)
                    .await;
                backoff = SSE_INITIAL_BACKOFF;
                immediate_retry = true;
                if lease_rx.changed().await.is_err() {
                    break 'outer;
                }
                continue 'outer;
            };

            let connect_res = tokio::select! {
                biased;
                _ = lease.cancel.cancelled() => {
                    grace_attempt = None;
                    self.pool
                        .clear_all_detached(&app, runtime.emitter(), true)
                        .await;
                    backoff = SSE_INITIAL_BACKOFF;
                    immediate_retry = true;
                    continue 'outer;
                }
                changed = lease_rx.changed() => {
                    if changed.is_err() {
                        break 'outer;
                    }
                    let same = lease_rx
                        .borrow()
                        .as_ref()
                        .is_some_and(|cur| same_lease(cur, &lease));
                    if !same {
                        grace_attempt = None;
                        self.pool
                            .clear_all_detached(&app, runtime.emitter(), true)
                            .await;
                        backoff = SSE_INITIAL_BACKOFF;
                        immediate_retry = true;
                    }
                    continue 'outer;
                }
                res = tokio::time::timeout(SSE_CONNECT_TIMEOUT, lease.client.live_stream()) => res,
            };

            let mut healthy = false;
            match connect_res {
                Ok(Ok(resp)) => {
                    grace_attempt = None;
                    healthy = self
                        .consume_sse_stream(&app, &runtime, &lease, resp, &mut lease_rx)
                        .await;
                    let still_same = !lease.cancel.is_cancelled()
                        && lease_rx
                            .borrow()
                            .as_ref()
                            .is_some_and(|cur| same_lease(cur, &lease));
                    if !still_same {
                        self.pool
                            .clear_all_detached(&app, runtime.emitter(), true)
                            .await;
                        backoff = SSE_INITIAL_BACKOFF;
                        immediate_retry = true;
                        continue 'outer;
                    }
                    if healthy {
                        self.pool.mark_live_turns_reconnecting().await;
                        backoff = SSE_INITIAL_BACKOFF;
                        immediate_retry = false;
                        // Enter short reconnect grace window (250ms -> 750ms -> 1500ms).
                        let delay = SSE_GRACE_BACKOFFS[0];
                        grace_attempt = Some(1);
                        tokio::select! {
                            biased;
                            _ = lease.cancel.cancelled() => {
                                grace_attempt = None;
                                self.pool
                                    .clear_all_detached(&app, runtime.emitter(), true)
                                    .await;
                                immediate_retry = true;
                            }
                            changed = lease_rx.changed() => {
                                if changed.is_err() {
                                    break 'outer;
                                }
                                let same = lease_rx
                                    .borrow()
                                    .as_ref()
                                    .is_some_and(|cur| same_lease(cur, &lease));
                                if !same {
                                    grace_attempt = None;
                                    self.pool
                                        .clear_all_detached(&app, runtime.emitter(), true)
                                        .await;
                                    immediate_retry = true;
                                }
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue 'outer;
                    }
                }
                Ok(Err(HubClientError::Unauthorized(msg))) => {
                    log::warn!("[HubLive] /hub/live/stream rejected authentication: {msg}");
                    grace_attempt = None;
                    self.pool
                        .clear_all_detached(&app, runtime.emitter(), true)
                        .await;
                    runtime.on_auth_rejected(&app, lease.generation, msg).await;
                    backoff = SSE_INITIAL_BACKOFF;
                    immediate_retry = true;
                    if lease_rx.changed().await.is_err() {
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
                let still_same = !lease.cancel.is_cancelled()
                    && lease_rx
                        .borrow()
                        .as_ref()
                        .is_some_and(|cur| same_lease(cur, &lease));
                if !still_same {
                    grace_attempt = None;
                    self.pool
                        .clear_all_detached(&app, runtime.emitter(), true)
                        .await;
                    backoff = SSE_INITIAL_BACKOFF;
                    immediate_retry = true;
                    continue 'outer;
                }

                if let Some(attempt_num) = grace_attempt {
                    if attempt_num < SSE_GRACE_BACKOFFS.len() {
                        let delay = SSE_GRACE_BACKOFFS[attempt_num];
                        grace_attempt = Some(attempt_num + 1);
                        tokio::select! {
                            biased;
                            _ = lease.cancel.cancelled() => {
                                grace_attempt = None;
                                self.pool
                                    .clear_all_detached(&app, runtime.emitter(), true)
                                    .await;
                                backoff = SSE_INITIAL_BACKOFF;
                                immediate_retry = true;
                            }
                            changed = lease_rx.changed() => {
                                if changed.is_err() {
                                    break 'outer;
                                }
                                let same = lease_rx
                                    .borrow()
                                    .as_ref()
                                    .is_some_and(|cur| same_lease(cur, &lease));
                                if !same {
                                    grace_attempt = None;
                                    self.pool
                                        .clear_all_detached(&app, runtime.emitter(), true)
                                        .await;
                                    backoff = SSE_INITIAL_BACKOFF;
                                    immediate_retry = true;
                                }
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue 'outer;
                    }
                    // All 3 grace attempts (250ms, 750ms, 1500ms) exhausted; detach now.
                    grace_attempt = None;
                }

                self.pool
                    .clear_all_detached(&app, runtime.emitter(), true)
                    .await;
            }

            if immediate_retry {
                immediate_retry = false;
                continue 'outer;
            }

            let delay = backoff;
            backoff = (backoff * 2).min(SSE_MAX_BACKOFF);
            tokio::select! {
                biased;
                _ = lease.cancel.cancelled() => {
                    backoff = SSE_INITIAL_BACKOFF;
                    immediate_retry = true;
                }
                changed = lease_rx.changed() => {
                    if changed.is_err() {
                        break 'outer;
                    }
                    backoff = SSE_INITIAL_BACKOFF;
                    immediate_retry = true;
                }
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn consume_sse_stream(
        self: &Arc<Self>,
        app: &AppHandle,
        runtime: &HubRuntime,
        lease: &SessionLease,
        resp: reqwest::Response,
        lease_rx: &mut watch::Receiver<Option<SessionLease>>,
    ) -> bool {
        let mut stream = resp.bytes_stream();
        let mut parser = SseEventParser::default();
        let mut events: Vec<(String, String)> = Vec::new();
        let mut received_any_event = false;

        loop {
            let next_chunk = tokio::select! {
                biased;
                _ = lease.cancel.cancelled() => return received_any_event,
                changed = lease_rx.changed() => {
                    if changed.is_err() {
                        return received_any_event;
                    }
                    let same = lease_rx
                        .borrow_and_update()
                        .as_ref()
                        .is_some_and(|cur| same_lease(cur, lease));
                    if !same {
                        return received_any_event;
                    }
                    continue;
                }
                chunk = tokio::time::timeout(SSE_READ_IDLE_TIMEOUT, stream.next()) => chunk,
            };

            match next_chunk {
                Ok(Some(Ok(bytes))) => {
                    events.clear();
                    parser.push_chunk(&bytes, &mut events);
                    for (event_name, data) in events.drain(..) {
                        if self
                            .dispatch_sse_event(app, runtime, lease, &event_name, &data)
                            .await
                        {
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
        runtime: &HubRuntime,
        lease: &SessionLease,
        event_name: &str,
        data: &str,
    ) -> bool {
        match event_name {
            "snapshot" => match serde_json::from_str::<HubLiveSnapshotEvent>(data) {
                Ok(snap) => {
                    self.handle_snapshot(app, runtime, snap).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse snapshot event: {err}");
                    false
                }
            },
            "turn_start" => match serde_json::from_str::<HubLiveTurnSnapshotDto>(data) {
                Ok(turn) => {
                    self.pool
                        .apply_turn_snapshot_or_start(app, turn, false)
                        .await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse turn_start event: {err}");
                    false
                }
            },
            "turn_delta" => match serde_json::from_str::<HubLiveTurnDeltaEvent>(data) {
                Ok(delta) => {
                    self.pool.handle_turn_delta(app, delta).await;
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse turn_delta event: {err}");
                    false
                }
            },
            "turn_end" => match serde_json::from_str::<HubLiveTurnEndEvent>(data) {
                Ok(end) => {
                    if let Some(detached) = self
                        .pool
                        .detach_turn_end(app, end, lease.generation, &lease.hub_epoch)
                        .await
                    {
                        self.committer.submit(
                            app.clone(),
                            runtime.clone(),
                            self.pool.clone(),
                            TopicCommitJob::TurnEnd(Box::new(detached)),
                        );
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
                    let topic = evt.topic.to_topic_key();
                    if topic.owner_type == "group" && topic.is_valid() {
                        self.committer.submit(
                            app.clone(),
                            runtime.clone(),
                            self.pool.clone(),
                            TopicCommitJob::GroupRound {
                                session_generation: lease.generation,
                                topic,
                                round: evt.round,
                            },
                        );
                    }
                    true
                }
                Err(err) => {
                    log::warn!("[HubLive] Failed to parse group_round event: {err}");
                    false
                }
            },
            "activity" => match serde_json::from_str::<HubLiveActivityEvent>(data) {
                Ok(evt) => {
                    self.pool
                        .update_activity(app, runtime.emitter(), evt.items)
                        .await;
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

    async fn handle_snapshot(
        &self,
        app: &AppHandle,
        runtime: &HubRuntime,
        snap: HubLiveSnapshotEvent,
    ) {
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

        let topics_to_refresh = self
            .pool
            .reconcile_snapshot_state(
                app,
                runtime.emitter(),
                snap.cds_ready,
                snap.activity,
                &active_keys,
                &active_round_topics,
            )
            .await;

        if !snap.cds_ready {
            return;
        }

        for topic in topics_to_refresh {
            runtime.refresh_topic_on_demand(app.clone(), topic);
        }

        for entry in snap.active_rounds {
            let topic = entry.topic.to_topic_key();
            self.pool
                .apply_group_round(app, &topic, Some(entry.round))
                .await;
        }

        for turn in snap.active_turns {
            self.pool
                .apply_turn_snapshot_or_start(app, turn, true)
                .await;
        }

        self.pool.bump_voice_epoch();
    }

    // ========================================================================
    // Public Control, Reconnect, Query & D5 Voice Helpers
    // ========================================================================

    pub async fn clear_all_detached(
        &self,
        app: &AppHandle,
        emitter: &HubEventEmitter,
        emit_empty_activity: bool,
    ) {
        self.pool
            .clear_all_detached(app, emitter, emit_empty_activity)
            .await;
    }

    #[inline]
    pub fn is_live_or_finalizing_turn(
        &self,
        owner_type: &str,
        owner_id: &str,
        topic_id: &str,
        message_id: &str,
    ) -> bool {
        if owner_type.is_empty()
            || owner_id.is_empty()
            || topic_id.is_empty()
            || message_id.is_empty()
        {
            return false;
        }
        let key = MessageKey::new(TopicKey::new(owner_type, owner_id, topic_id), message_id);
        self.pool.is_live_or_finalizing_turn(&key)
    }

    pub async fn has_active_streams_in_topic(&self, topic: &TopicKey) -> bool {
        self.pool.has_active_streams_in_topic(topic).await
    }

    pub async fn register_question_origin(
        &self,
        topic: &TopicKey,
        question_id: &str,
        origin_msg_id: &str,
    ) {
        self.pool
            .register_question_origin(topic, question_id, origin_msg_id)
            .await;
    }

    pub async fn remove_question_origin(&self, topic: &TopicKey, question_id: &str) {
        self.pool.remove_question_origin(topic, question_id).await;
    }

    pub async fn interrupt_hub_turn(
        &self,
        runtime: &HubRuntime,
        key: &MessageKey,
    ) -> Option<Result<Value, String>> {
        let is_topic_wide = key.msg_id.is_empty() || key.msg_id.starts_with("__hub_pending__:");

        let (matched_live, topic_lives, has_remote) = {
            let st = self.pool.state().lock().await;
            let exact = (!is_topic_wide)
                .then(|| st.live_turns.get(key).cloned())
                .flatten();
            let topic_lives = st
                .live_turns
                .iter()
                .filter(|(k, _)| k.topic == key.topic)
                .map(|(_, v)| v.clone())
                .collect::<Vec<_>>();
            let has_remote = st.topic_has_remote_activity(&key.topic)
                || st.active_group_rounds.contains_key(&key.topic);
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

            let Some(lease) = runtime.session_lease() else {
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
                lease
                    .client
                    .chat_stop(&req)
                    .await
                    .map(|_| json!({ "success": true, "status": "cancelling" }))
                    .map_err(|e| e.to_string()),
            );
        }

        if is_topic_wide || has_remote || !topic_lives.is_empty() {
            let Some(lease) = runtime.session_lease() else {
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
                lease
                    .client
                    .chat_stop(&req)
                    .await
                    .map(|_| json!({ "success": true, "status": "cancelling" }))
                    .map_err(|e| e.to_string()),
            );
        }

        None
    }

    pub async fn interrupt_hub_group_turn(
        &self,
        runtime: &HubRuntime,
        topic: &TopicKey,
    ) -> Option<Result<Value, String>> {
        let (round_id, has_live, has_remote) = {
            let st = self.pool.state().lock().await;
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

        let Some(lease) = runtime.session_lease() else {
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
            lease
                .client
                .chat_stop(&req)
                .await
                .map(|_| json!({ "status": "cancelling" }))
                .map_err(|e| e.to_string()),
        )
    }

    pub async fn stop_topic_if_active(&self, runtime: &HubRuntime, topic: &TopicKey) -> bool {
        if !self.has_active_streams_in_topic(topic).await {
            return false;
        }
        let Some(lease) = runtime.session_lease() else {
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
        let _ = lease.client.chat_stop(&req).await;
        true
    }

    pub async fn attach_output_channel<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        emitter: &HubEventEmitter,
        channel: Channel<StreamEvent>,
        replace_connection: bool,
    ) -> Result<(Vec<ActiveGeneration>, Vec<Value>, Vec<Value>), String> {
        self.pool
            .attach_output_channel(app, emitter, channel, replace_connection)
            .await
    }

    pub async fn wait_for_voice_turn(
        &self,
        runtime: &HubRuntime,
        topic: &TopicKey,
        entry_id: Option<&str>,
        origin_user_msg_id: Option<&str>,
        replayed: bool,
        cancel: &CancellationToken,
    ) -> HubVoiceTurnOutcome {
        voice_waiter::wait_for_voice_turn(
            &self.pool,
            runtime,
            topic,
            entry_id,
            origin_user_msg_id,
            replayed,
            cancel,
        )
        .await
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
