//! Active Hub live-stream pool, unified 33ms Aurora flush ticker (eliminating
//! per-delta `tokio::spawn`), detached disconnect cleanup (P0-4), group round
//! tracking, and voice-call activity guard.

use crate::vcp_modules::aurora_pipeline::AuroraBuffer;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::events::HubEventEmitter;
use crate::vcp_modules::hub::shield::global_destructive_gen;
use crate::vcp_modules::hub::types::{
    HubActivityItem, HubGroupRoundDto, HubLiveTurnDeltaEvent, HubLiveTurnEndEvent,
    HubLiveTurnSnapshotDto,
};
use crate::vcp_modules::infra::vcp_ws_activity;
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{
    current_chat_output_channel, next_consumer_revision, ActiveGeneration, ActiveRequests,
    RequestOutput, StreamEvent,
};
use dashmap::DashMap;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{ipc::Channel, AppHandle, Manager, Runtime};
use tokio::sync::{watch, Mutex, Notify};

use super::finalizer::DetachedTurnEnd;

const AURORA_TICK: Duration = Duration::from_millis(33);
const MAX_SETTLED_RECORDS: usize = 64;
const QUESTION_ORIGIN_TTL: Duration = Duration::from_secs(600);
const MAX_QUESTION_ORIGINS: usize = 128;

#[derive(Debug, Clone)]
pub(crate) struct SettledTurnRecord {
    pub topic: TopicKey,
    pub entry_id: Option<String>,
    pub question_id: Option<String>,
    pub phase: String,
    pub error: Option<String>,
}

pub(crate) struct HubLiveTurn {
    pub key: MessageKey,
    pub speaker: Option<String>,
    pub agent_name: Option<String>,
    pub ctx: Option<Value>,
    pub created_at: i64,
    pub aurora: AuroraBuffer,
    pub last_seq: u64,
    pub last_flush: Instant,
    pub dirty: bool,
    pub has_emitted_thinking: bool,
    pub ended: bool,
    pub output: Arc<RequestOutput>,
}

#[derive(Clone)]
pub(crate) struct FinalizingLiveTurn {
    pub key: MessageKey,
    pub speaker: Option<String>,
    pub agent_name: Option<String>,
    pub ctx: Option<Value>,
    pub created_at: i64,
    pub preview_text: String,
    pub output: Arc<RequestOutput>,
}

#[derive(Debug, Clone)]
pub(crate) struct QuestionOriginEntry {
    pub topic: TopicKey,
    pub question_id: String,
    pub origin_msg_id: String,
    pub registered_at: Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct HubActiveGroupRound {
    pub round: HubGroupRoundDto,
    pub revision: u64,
    pub origin_user_message_id: Option<String>,
}

#[derive(Default)]
pub(crate) struct PoolState {
    pub live_turns: HashMap<MessageKey, Arc<Mutex<HubLiveTurn>>>,
    pub finalizing_turns: HashMap<MessageKey, FinalizingLiveTurn>,
    pub active_group_rounds: HashMap<TopicKey, HubActiveGroupRound>,
    pub group_round_revision: u64,
    pub remote_activity: Vec<HubActivityItem>,
    pub question_origins: VecDeque<QuestionOriginEntry>,
    pub settled_turns: VecDeque<SettledTurnRecord>,
    pub cds_ready: bool,
    /// Shared Core activity lease held while any Hub turn or group round is live/finalizing
    /// so `vcp_ws_activity::WsActivity::maintain()` stays true across brief background switches.
    pub activity_guard: Option<vcp_ws_activity::ChatActivityGuard>,
}

impl PoolState {
    pub(crate) fn sync_activity_guard(&mut self, app: &AppHandle) {
        let has_live = !self.live_turns.is_empty()
            || !self.finalizing_turns.is_empty()
            || !self.active_group_rounds.is_empty();
        if has_live && self.activity_guard.is_none() {
            self.activity_guard = Some(vcp_ws_activity::ChatActivityGuard::acquire(app));
        } else if !has_live {
            self.activity_guard = None;
        }
    }

    pub(crate) fn prune_expired_origins(&mut self) {
        let now = Instant::now();
        self.question_origins
            .retain(|e| now.saturating_duration_since(e.registered_at) < QUESTION_ORIGIN_TTL);
    }

    pub(crate) fn register_question_origin(
        &mut self,
        topic: &TopicKey,
        question_id: &str,
        origin_msg_id: &str,
    ) {
        self.prune_expired_origins();
        let qid = question_id.trim();
        let oid = origin_msg_id.trim();
        if qid.is_empty() || oid.is_empty() {
            return;
        }
        self.question_origins
            .retain(|e| !(e.topic == *topic && e.question_id == qid));
        while self.question_origins.len() >= MAX_QUESTION_ORIGINS {
            self.question_origins.pop_front();
        }
        self.question_origins.push_back(QuestionOriginEntry {
            topic: topic.clone(),
            question_id: qid.to_string(),
            origin_msg_id: oid.to_string(),
            registered_at: Instant::now(),
        });
        if let Some(round) = self.active_group_rounds.get_mut(topic) {
            if round.origin_user_message_id.is_none() {
                round.origin_user_message_id = Some(oid.to_string());
            }
        }
    }

    pub(crate) fn remove_question_origin(&mut self, topic: &TopicKey, question_id: &str) {
        let qid = question_id.trim();
        if qid.is_empty() {
            return;
        }
        self.question_origins
            .retain(|e| !(e.topic == *topic && (e.question_id == qid || e.origin_msg_id == qid)));
    }

    pub(crate) fn resolve_origin(
        &mut self,
        topic: &TopicKey,
        question_id: Option<&str>,
    ) -> Option<String> {
        self.prune_expired_origins();
        if let Some(qid) = question_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(found) = self
                .question_origins
                .iter()
                .rev()
                .find(|e| &e.topic == topic && e.question_id == qid)
            {
                return Some(found.origin_msg_id.clone());
            }
            return Some(qid.to_string());
        }
        if topic.owner_type == "group" {
            if let Some(origin) = self
                .active_group_rounds
                .get(topic)
                .and_then(|r| r.origin_user_message_id.clone())
            {
                return Some(origin);
            }
        }
        self.question_origins
            .iter()
            .rev()
            .find(|e| &e.topic == topic)
            .map(|e| e.origin_msg_id.clone())
    }

    pub(crate) fn record_settled(&mut self, record: SettledTurnRecord) {
        if self.settled_turns.len() >= MAX_SETTLED_RECORDS {
            self.settled_turns.pop_front();
        }
        self.settled_turns.push_back(record);
    }

    pub(crate) fn topic_has_remote_activity(&self, topic: &TopicKey) -> bool {
        self.remote_activity.iter().any(|item| {
            item.owner_type == topic.owner_type
                && item.owner_id == topic.owner_id
                && item.topic_id == topic.topic_id
        })
    }
}

pub(crate) struct TurnPool {
    state: Mutex<PoolState>,
    live_or_finalizing_keys: DashMap<MessageKey, ()>,
    flush_notify: Arc<Notify>,
    ticker_started: AtomicBool,
    voice_epoch_tx: watch::Sender<u64>,
}

impl Default for TurnPool {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnPool {
    pub(crate) fn new() -> Self {
        let (voice_epoch_tx, _rx) = watch::channel(0u64);
        Self {
            state: Mutex::new(PoolState::default()),
            live_or_finalizing_keys: DashMap::new(),
            flush_notify: Arc::new(Notify::new()),
            ticker_started: AtomicBool::new(false),
            voice_epoch_tx,
        }
    }

    #[inline]
    pub(crate) fn is_live_or_finalizing_turn(&self, key: &MessageKey) -> bool {
        self.live_or_finalizing_keys.contains_key(key)
    }

    pub(crate) fn subscribe_voice_epoch(&self) -> watch::Receiver<u64> {
        self.voice_epoch_tx.subscribe()
    }

    pub(crate) fn bump_voice_epoch(&self) {
        self.voice_epoch_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(crate) fn state(&self) -> &Mutex<PoolState> {
        &self.state
    }

    /// Start the single unified 33ms Aurora flush ticker (parks with zero wakeups when idle).
    pub(crate) fn ensure_ticker_started(self: &Arc<Self>) {
        if self.ticker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                pool.flush_notify.notified().await;
                loop {
                    tokio::time::sleep(AURORA_TICK).await;
                    let flushed_any = pool.flush_dirty_turns().await;
                    if !flushed_any {
                        break;
                    }
                }
            }
        });
    }

    async fn flush_dirty_turns(&self) -> bool {
        let handles: Vec<Arc<Mutex<HubLiveTurn>>> = {
            let st = self.state.lock().await;
            st.live_turns.values().cloned().collect()
        };
        let mut any_dirty = false;
        for handle in handles {
            let mut live = handle.lock().await;
            if live.ended || !live.dirty {
                continue;
            }
            any_dirty = true;
            live.dirty = false;
            let _ = live.aurora.process_queue();
            let reply_id = live.key.msg_id.clone();
            let live_mut = &mut *live;
            live_mut.output.send_aurora(
                &mut live_mut.aurora,
                &reply_id,
                &live_mut.ctx,
                None,
                false,
            );
            live.last_flush = Instant::now();
        }
        any_dirty
    }

    pub(crate) async fn apply_turn_snapshot_or_start(
        &self,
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
        if let Some(qid) = turn.question_id.as_deref().filter(|s| !s.is_empty()) {
            let resolved_origin = {
                let mut st = self.state.lock().await;
                st.resolve_origin(&topic, Some(qid))
            };
            if let Some(orig) = resolved_origin {
                live.output.set_origin_user_message(&orig);
            }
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
            live.dirty = false;
        }
        live.last_seq = live.last_seq.max(turn.seq);
        live.last_flush = Instant::now();
        drop(live);

        self.bump_voice_epoch();
    }

    pub(crate) async fn handle_turn_delta(&self, app: &AppHandle, evt: HubLiveTurnDeltaEvent) {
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

        if live.last_flush.elapsed() >= AURORA_TICK {
            live.dirty = false;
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
        } else {
            live.dirty = true;
            self.flush_notify.notify_one();
        }
    }

    /// Detach the in-memory live turn on `turn_end` and move it atomically into
    /// `finalizing_turns` BEFORE handing it to `TopicEventCommitter`.
    /// Remains visible to `is_live_or_finalizing_turn` and `attach_output_channel` until
    /// `finalize_turn_end` commits to SQLite and emits `StreamEvent::end`.
    pub(crate) async fn detach_turn_end(
        &self,
        app: &AppHandle,
        evt: HubLiveTurnEndEvent,
        session_generation: u64,
        session_hub_epoch: &str,
    ) -> Option<DetachedTurnEnd> {
        let topic = evt.topic.to_topic_key();
        if !topic.is_valid() || evt.reply_id.is_empty() {
            return None;
        }
        let key = MessageKey::new(topic.clone(), evt.reply_id.clone());
        let expected_gen = global_destructive_gen().snapshot(&topic);

        let existing_handle = {
            let st = self.state.lock().await;
            st.live_turns.get(&key).cloned()
        };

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

        let pre_extracted = match existing_handle {
            Some(handle) => {
                let mut live = handle.lock().await;
                live.ended = true;
                live.dirty = false;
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
                Some((
                    live.output.clone(),
                    text,
                    live.agent_name.clone(),
                    live.ctx.clone(),
                    live.created_at,
                ))
            }
            None => None,
        };

        let (output, accumulated, cached_agent_name) = {
            let mut st = self.state.lock().await;
            st.live_turns.remove(&key);
            let (out, acc, name, ctx, created_at) = match pre_extracted {
                Some((out, acc, name, ctx, created_at)) => (out, acc, name, ctx, created_at),
                None => {
                    let origin = st.resolve_origin(&topic, evt.question_id.as_deref());
                    let out = make_hub_request_output(app, origin.as_deref());
                    let ctx = Some(build_turn_context(
                        &key,
                        effective_speaker.as_deref(),
                        None,
                    ));
                    let created_at = evt
                        .message
                        .as_ref()
                        .map(|m| m.timestamp)
                        .filter(|&ts| ts > 0)
                        .unwrap_or_else(crate::vcp_modules::infra::utils::now_millis);
                    let preview = evt
                        .message
                        .as_ref()
                        .map(|m| m.content.clone())
                        .unwrap_or_default();
                    (out, preview, None, ctx, created_at)
                }
            };
            st.finalizing_turns.insert(
                key.clone(),
                FinalizingLiveTurn {
                    key: key.clone(),
                    speaker: effective_speaker.clone(),
                    agent_name: name.clone(),
                    ctx,
                    created_at,
                    preview_text: acc.clone(),
                    output: out.clone(),
                },
            );
            self.live_or_finalizing_keys.insert(key.clone(), ());
            st.sync_activity_guard(app);
            (out, acc, name)
        };

        let effective_hub_epoch = evt
            .hub_epoch
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                (!session_hub_epoch.trim().is_empty()).then(|| session_hub_epoch.to_string())
            });

        Some(DetachedTurnEnd {
            session_generation,
            key,
            topic,
            reply_id: evt.reply_id,
            entry_id: evt.entry_id,
            question_id: evt.question_id,
            effective_speaker,
            agent_name: cached_agent_name,
            phase: evt.phase,
            finish_reason,
            error: evt.error,
            message: evt.message,
            hub_epoch: effective_hub_epoch,
            history_reset_seq: evt.history_reset_seq,
            topic_seq: evt.topic_seq,
            expected_gen,
            output,
            accumulated,
        })
    }

    pub(crate) async fn remove_finalizing_turn(&self, app: &AppHandle, key: &MessageKey) {
        let mut st = self.state.lock().await;
        st.finalizing_turns.remove(key);
        if !st.live_turns.contains_key(key) {
            self.live_or_finalizing_keys.remove(key);
        }
        st.sync_activity_guard(app);
    }

    pub(crate) async fn finish_finalizing_turn(
        &self,
        app: &AppHandle,
        key: &MessageKey,
        record: SettledTurnRecord,
    ) {
        {
            let mut st = self.state.lock().await;
            st.finalizing_turns.remove(key);
            if !st.live_turns.contains_key(key) {
                self.live_or_finalizing_keys.remove(key);
            }
            if record.topic.owner_type != "group" {
                if let Some(ref qid) = record.question_id {
                    st.remove_question_origin(&record.topic, qid);
                }
            }
            st.record_settled(record);
            st.sync_activity_guard(app);
        }
        self.bump_voice_epoch();
    }

    pub(crate) async fn apply_group_round(
        &self,
        app: &AppHandle,
        topic: &TopicKey,
        round: Option<HubGroupRoundDto>,
    ) {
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
                        .get(topic)
                        .and_then(|prev| prev.origin_user_message_id.clone())
                        .or_else(|| st.resolve_origin(topic, None));
                    let snapshot = HubActiveGroupRound {
                        round: r.clone(),
                        revision: rev,
                        origin_user_message_id: origin.clone(),
                    };
                    st.active_group_rounds.insert(topic.clone(), snapshot);
                    st.sync_activity_guard(app);
                    group_round_to_stream_event(topic, &r, rev, true, origin.as_deref())
                }
                None => {
                    let Some(prev) = st.active_group_rounds.remove(topic) else {
                        return;
                    };
                    if let Some(ref orig) = prev.origin_user_message_id {
                        st.remove_question_origin(topic, orig);
                    }
                    st.sync_activity_guard(app);
                    group_round_to_stream_event(
                        topic,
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

    pub(crate) async fn update_activity(
        &self,
        app: &AppHandle,
        emitter: &HubEventEmitter,
        items: Vec<HubActivityItem>,
    ) {
        {
            let mut st = self.state.lock().await;
            st.remote_activity = items.clone();
        }
        emitter.publish_activities(app, items);
        self.bump_voice_epoch();
    }

    pub(crate) async fn reconcile_snapshot_state(
        &self,
        app: &AppHandle,
        emitter: &HubEventEmitter,
        cds_ready: bool,
        activity: Vec<HubActivityItem>,
        active_keys: &HashSet<MessageKey>,
        active_round_topics: &HashSet<TopicKey>,
    ) -> HashSet<TopicKey> {
        let effective_activity = if cds_ready { activity } else { Vec::new() };
        {
            let mut st = self.state.lock().await;
            st.cds_ready = cds_ready;
            st.remote_activity = effective_activity.clone();
        }
        emitter.publish_activities(app, effective_activity);

        if !cds_ready {
            self.clear_all_detached(app, emitter, false).await;
            return HashSet::new();
        }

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
                if !st.finalizing_turns.contains_key(&key) {
                    self.live_or_finalizing_keys.remove(&key);
                }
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

        for handle in surviving_live {
            let mut live = handle.lock().await;
            live.last_seq = 0;
        }

        // P0-4: emit `finish_reason: "detached"` + `context.detached = true` for orphans
        // (NEVER fake `"completed"` -> never triggers 24h tombstone on Vue!).
        let mut topics_to_refresh = HashSet::new();
        for handle in orphans {
            let mut live = handle.lock().await;
            topics_to_refresh.insert(live.key.topic.clone());
            emit_detached_end(&mut live);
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

        topics_to_refresh
    }

    pub(crate) async fn mark_live_turns_reconnecting(&self) {
        let handles: Vec<Arc<Mutex<HubLiveTurn>>> = {
            let st = self.state.lock().await;
            st.live_turns.values().cloned().collect()
        };
        for handle in handles {
            let live = handle.lock().await;
            if live.ended {
                continue;
            }
            let ctx =
                build_turn_context(&live.key, live.speaker.as_deref(), live.agent_name.as_deref());
            let _ = live.output.send(StreamEvent {
                r#type: "reconnecting".to_string(),
                message_id: live.key.msg_id.clone(),
                context: Some(ctx),
                ..Default::default()
            });
        }
    }

    /// P0-4: Disconnect/reset cleanup emits `finish_reason: "detached"` + `context.detached = true`
    /// and clears BOTH `settled_turns` and `question_origins` alongside active turns/rounds.
    /// Any turn already in `finalizing_turns` is finished deterministically by `TopicEventCommitter`.
    pub(crate) async fn clear_all_detached(
        &self,
        app: &AppHandle,
        emitter: &HubEventEmitter,
        emit_empty_activity: bool,
    ) {
        let (live_handles, idle_round_events) = {
            let mut st = self.state.lock().await;
            st.cds_ready = false;
            st.remote_activity.clear();
            st.settled_turns.clear();
            st.question_origins.clear();
            let drained_lives: Vec<(MessageKey, Arc<Mutex<HubLiveTurn>>)> =
                st.live_turns.drain().collect();
            let mut lives = Vec::with_capacity(drained_lives.len());
            for (key, handle) in drained_lives {
                if !st.finalizing_turns.contains_key(&key) {
                    self.live_or_finalizing_keys.remove(&key);
                }
                lives.push(handle);
            }
            let drained_rounds: Vec<(TopicKey, HubActiveGroupRound)> =
                st.active_group_rounds.drain().collect();
            st.sync_activity_guard(app);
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
            emit_detached_end(&mut live);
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

        if emit_empty_activity {
            emitter.publish_activities(app, Vec::new());
        }
        self.bump_voice_epoch();
    }

    pub(crate) async fn has_active_streams_in_topic(&self, topic: &TopicKey) -> bool {
        let st = self.state.lock().await;
        st.live_turns.keys().any(|k| &k.topic == topic)
            || st.finalizing_turns.keys().any(|k| &k.topic == topic)
            || st.active_group_rounds.contains_key(topic)
            || st.topic_has_remote_activity(topic)
    }

    pub(crate) async fn register_question_origin(
        &self,
        topic: &TopicKey,
        question_id: &str,
        origin_msg_id: &str,
    ) {
        let mut st = self.state.lock().await;
        st.register_question_origin(topic, question_id, origin_msg_id);
    }

    pub(crate) async fn remove_question_origin(&self, topic: &TopicKey, question_id: &str) {
        let mut st = self.state.lock().await;
        st.remove_question_origin(topic, question_id);
    }

    pub(crate) async fn attach_output_channel<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        emitter: &HubEventEmitter,
        channel: Channel<StreamEvent>,
        replace_connection: bool,
    ) -> Result<(Vec<ActiveGeneration>, Vec<Value>, Vec<Value>), String> {
        let mut hub_generations = Vec::new();
        let active_requests = Vec::new();
        let mut group_turns = Vec::new();

        let (live_list, finalizing_list, rounds, activity_snapshot) = {
            let st = self.state.lock().await;
            let live_list: Vec<Arc<Mutex<HubLiveTurn>>> = st.live_turns.values().cloned().collect();
            let finalizing_list: Vec<FinalizingLiveTurn> =
                st.finalizing_turns.values().cloned().collect();
            let rounds: Vec<(TopicKey, HubActiveGroupRound)> = st
                .active_group_rounds
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let activity_snapshot = st.remote_activity.clone();
            (live_list, finalizing_list, rounds, activity_snapshot)
        };

        emitter.publish_activities(app, activity_snapshot);

        let mut seen_keys = HashSet::new();
        for handle in live_list {
            let mut live = handle.lock().await;
            if live.ended {
                continue;
            }
            seen_keys.insert(live.key.clone());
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

        for fin in finalizing_list {
            if !seen_keys.insert(fin.key.clone()) {
                continue;
            }
            if !fin
                .output
                .attach_connection(channel.clone(), replace_connection)?
            {
                // `StreamEvent::end` already closed `fin.output`; SQLite already has the durable row.
                continue;
            }
            hub_generations.push(ActiveGeneration {
                msg_id: fin.key.msg_id.clone(),
                topic_id: fin.key.topic.topic_id.clone(),
                owner_id: fin.key.topic.owner_id.clone(),
                owner_type: fin.key.topic.owner_type.clone(),
                created_at: fin.created_at,
                agent_id: if fin.key.topic.owner_type == "group" {
                    fin.speaker.clone()
                } else {
                    Some(fin.key.topic.owner_id.clone())
                },
                agent_name: fin.agent_name.clone(),
                stop_requested: false,
            });
            let _ = fin.output.send(StreamEvent {
                r#type: "connected".to_string(),
                message_id: fin.key.msg_id.clone(),
                context: fin.ctx.clone(),
                ..Default::default()
            });
            if !fin.preview_text.is_empty() {
                let mut snap_buf = AuroraBuffer::new();
                snap_buf.append_chunk(&fin.preview_text);
                let _ = snap_buf.process_queue();
                fin.output
                    .send_aurora(&mut snap_buf, &fin.key.msg_id, &fin.ctx, None, true);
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

        let origin = st.resolve_origin(&key.topic, question_id);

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
            dirty: false,
            has_emitted_thinking: false,
            ended: false,
            output,
        }));
        st.live_turns.insert(key.clone(), live.clone());
        self.live_or_finalizing_keys.insert(key.clone(), ());
        st.sync_activity_guard(app);
        live
    }
}

pub(crate) fn emit_detached_end(live: &mut HubLiveTurn) {
    live.ended = true;
    live.dirty = false;
    let mut ctx = build_turn_context(&live.key, live.speaker.as_deref(), live.agent_name.as_deref());
    if let Some(obj) = ctx.as_object_mut() {
        obj.insert("detached".to_string(), json!(true));
    }
    let final_text = live.aurora.full_text.clone();
    let _ = live.output.send(StreamEvent::end(
        live.key.msg_id.clone(),
        Some(ctx),
        Some("detached".to_string()),
        Some(final_text),
        None,
        None,
        None,
    ));
}

pub(crate) fn make_hub_request_output<R: Runtime>(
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

pub(crate) fn build_turn_context(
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

pub(crate) fn round_phase(round: &HubGroupRoundDto) -> &'static str {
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

pub(crate) fn group_round_to_stream_event(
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

pub(crate) async fn resolve_speaker_name(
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
