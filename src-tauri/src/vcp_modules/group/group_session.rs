//! Mutable JEV scheduling state belongs to the existing topic turn lease.
//! This module has no registry: ActiveGroupTurns remains the admission owner.

use crate::vcp_modules::chat::voice_service::VoiceReplyPolicy;
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const MAX_QUEUED_MEMBERS: usize = 254;
const MAX_PENDING_INPUTS: usize = 32;

pub(crate) type SelectedSpeaker = (String, Option<Arc<GroupReplyScope>>);

pub(crate) struct GroupReplyScope {
    pub origin: String,
    pub cancellation: CancellationToken,
    pub policy: Option<Arc<VoiceReplyPolicy>>,
    finished: CancellationToken,
    finished_once: AtomicBool,
    result: Mutex<Option<Result<serde_json::Value, String>>>,
    on_finished: Box<dyn Fn() + Send + Sync>,
    on_cancel: Box<dyn Fn() + Send + Sync>,
}

impl GroupReplyScope {
    pub(crate) fn new(
        origin: String,
        cancellation: CancellationToken,
        policy: Option<Arc<VoiceReplyPolicy>>,
        on_finished: impl Fn() + Send + Sync + 'static,
        on_cancel: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            origin,
            cancellation,
            policy,
            finished: CancellationToken::new(),
            finished_once: AtomicBool::new(false),
            result: Mutex::new(None),
            on_finished: Box::new(on_finished),
            on_cancel: Box::new(on_cancel),
        })
    }

    pub(crate) fn finish(&self) {
        self.finish_with_result(Ok(serde_json::json!({"status":"completed"})));
    }

    fn finish_with_result(&self, result: Result<serde_json::Value, String>) {
        if !self.finished_once.swap(true, Ordering::AcqRel) {
            if let Ok(mut stored) = self.result.lock() {
                *stored = Some(result);
            }
            (self.on_finished)();
            self.finished.cancel();
        }
    }

    pub(crate) async fn wait(&self) -> Result<serde_json::Value, String> {
        self.finished.cancelled().await;
        self.result
            .lock()
            .map_err(|e| e.to_string())?
            .clone()
            .ok_or_else(|| "群聊回复没有完成结果".to_string())?
    }
    fn cancel(&self) {
        self.cancellation.cancel();
        (self.on_cancel)();
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupSessionSnapshot {
    pub mode: &'static str,
    pub phase: &'static str,
    pub queued_agent_ids: Vec<String>,
    pub current_agent_id: Option<String>,
    pub autonomous_rounds: u32,
    pub revision: u64,
    pub stop_reason: Option<String>,
    pub error: Option<String>,
}

struct SessionState {
    queue: VecDeque<String>,
    current: Option<String>,
    current_scope: Option<Arc<GroupReplyScope>>,
    latest_scope: Option<Arc<GroupReplyScope>>,
    latest_input_id: u64,
    current_decision_cancellation: Option<CancellationToken>,
    phase: &'static str,
    revision: u64,
    rounds: u32,
    counts: BTreeMap<String, u32>,
    force_continue: bool,
    trigger: &'static str,
    pending_inputs: BTreeMap<u64, CancellationToken>,
    closed: bool,
    stop_reason: Option<String>,
    error: Option<String>,
}

impl SessionState {
    fn advance_revision(&mut self) {
        self.revision += 1;
        if let Some(cancellation) = self.current_decision_cancellation.take() {
            cancellation.cancel();
        }
    }
}

pub(crate) struct GroupSession {
    pub turn_id: String,
    pub cancellation: CancellationToken,
    state: Mutex<SessionState>,
    changed: Notify,
}

pub(crate) struct GroupDecisionContext {
    pub revision: u64,
    pub cancellation: CancellationToken,
    pub rounds: u32,
    pub counts: BTreeMap<String, u32>,
    pub force_continue: bool,
    pub trigger: &'static str,
    pub scope: Option<Arc<GroupReplyScope>>,
}

pub(crate) struct GroupInputReservation {
    pub session: Arc<GroupSession>,
    id: u64,
    consumed: bool,
}

impl GroupInputReservation {
    pub(crate) fn commit(
        mut self,
        scope: Arc<GroupReplyScope>,
        mentions: &[String],
    ) -> Result<(), String> {
        let old = {
            let mut state = self.session.state.lock().map_err(|e| e.to_string())?;
            if state.closed || self.session.cancellation.is_cancelled() {
                return Err("群聊已停止，消息已保存；请重新发起群聊。".into());
            }
            state.pending_inputs.remove(&self.id);
            self.consumed = true;
            state.advance_revision();
            // Persistence and member reads can settle out of admission order.
            // A late origin must never take cancellation ownership from a newer input.
            let is_latest = self.id > state.latest_input_id;
            let old = if is_latest {
                state.latest_input_id = self.id;
                state.latest_scope.replace(scope.clone())
            } else {
                Some(scope.clone())
            };
            if !scope.cancellation.is_cancelled() {
                if is_latest {
                    for id in mentions.iter().rev() {
                        if state.current.as_deref() != Some(id) {
                            state.queue.retain(|queued| queued != id);
                            if state.queue.len() < MAX_QUEUED_MEMBERS {
                                state.queue.push_front(id.clone());
                            }
                        }
                    }
                } else {
                    // Keep an earlier explicit invitation without moving it ahead
                    // of newer input or manual work already accepted by the owner.
                    for id in mentions {
                        if state.current.as_deref() != Some(id)
                            && !state.queue.contains(id)
                            && state.queue.len() < MAX_QUEUED_MEMBERS
                        {
                            state.queue.push_back(id.clone());
                        }
                    }
                }
            }
            old.filter(|old| {
                !state
                    .current_scope
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(old, current))
            })
        };
        if let Some(old) = old {
            if old.cancellation.is_cancelled() {
                old.finish_with_result(Ok(serde_json::json!({"status":"cancelled"})));
            } else {
                old.finish();
            }
        }
        self.session.changed.notify_one();
        Ok(())
    }
}

impl Drop for GroupInputReservation {
    fn drop(&mut self) {
        if !self.consumed {
            if let Ok(mut state) = self.session.state.lock() {
                state.pending_inputs.remove(&self.id);
            }
            self.session.changed.notify_one();
        }
    }
}

impl GroupSession {
    pub(crate) fn new(
        turn_id: String,
        cancellation: CancellationToken,
        trigger: &'static str,
        force_continue: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            turn_id,
            cancellation,
            changed: Notify::new(),
            state: Mutex::new(SessionState {
                queue: VecDeque::new(),
                current: None,
                current_scope: None,
                latest_scope: None,
                latest_input_id: 0,
                current_decision_cancellation: None,
                phase: "waiting",
                revision: 0,
                rounds: 0,
                counts: BTreeMap::new(),
                force_continue,
                trigger,
                pending_inputs: BTreeMap::new(),
                closed: false,
                stop_reason: None,
                error: None,
            }),
        })
    }

    pub(crate) fn snapshot(&self) -> Result<GroupSessionSnapshot, String> {
        let state = self.state.lock().map_err(|e| e.to_string())?;
        Ok(GroupSessionSnapshot {
            mode: "jev",
            phase: if self.cancellation.is_cancelled() && !state.closed {
                "stopping"
            } else {
                state.phase
            },
            queued_agent_ids: state.queue.iter().cloned().collect(),
            current_agent_id: state.current.clone(),
            autonomous_rounds: state.rounds,
            revision: state.revision,
            stop_reason: state.stop_reason.clone(),
            error: state.error.clone(),
        })
    }

    pub(crate) fn reserve(self: &Arc<Self>) -> Result<GroupInputReservation, String> {
        self.reserve_with_cancellation(self.cancellation.child_token())
    }

    pub(crate) fn reserve_with_cancellation(
        self: &Arc<Self>,
        cancellation: CancellationToken,
    ) -> Result<GroupInputReservation, String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.closed || self.cancellation.is_cancelled() {
            return Err("群聊正在停止，请在结束后重试。".into());
        }
        if state.pending_inputs.len() >= MAX_PENDING_INPUTS {
            return Err("等待保存的群消息过多，请稍后重试。".into());
        }
        state.advance_revision(); // Admission preempts the old decision before input IO.
        let id = state.revision;
        state.pending_inputs.insert(id, cancellation);
        Ok(GroupInputReservation {
            session: self.clone(),
            id,
            consumed: false,
        })
    }

    pub(crate) fn enqueue(&self, ids: &[String]) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.closed || self.cancellation.is_cancelled() {
            return Err("群聊正在停止，请在结束后重试。".into());
        }
        if state
            .latest_scope
            .as_ref()
            .is_some_and(|scope| scope.cancellation.is_cancelled())
        {
            return Err("当前回复正在取消，请结束后重新邀请成员。".into());
        }
        let mut next = state.queue.clone();
        for id in ids.iter().rev() {
            if state.current.as_deref() == Some(id) {
                continue;
            }
            next.retain(|queued| queued != id);
            next.push_front(id.clone());
        }
        if next.len() > MAX_QUEUED_MEMBERS {
            return Err("群聊待发言队列已满。".into());
        }
        state.queue = next;
        state.advance_revision();
        self.changed.notify_one();
        Ok(())
    }

    pub(crate) fn next_speaker(&self, revision: u64) -> Result<Option<SelectedSpeaker>, String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.closed
            || self.cancellation.is_cancelled()
            || state.revision != revision
            || !state.pending_inputs.is_empty()
        {
            return Ok(None);
        }
        let Some(id) = state.queue.pop_front() else {
            return Ok(None);
        };
        let scope = state.latest_scope.clone();
        state.current = Some(id.clone());
        state.current_scope = scope.clone();
        state.phase = "speaking";
        state.advance_revision();
        Ok(Some((id, scope)))
    }

    pub(crate) fn speaker_finished(
        &self,
        persisted: bool,
        result: Result<serde_json::Value, String>,
    ) -> Result<(), String> {
        let finished = {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            if let Some(id) = state.current.take() {
                if persisted {
                    *state.counts.entry(id).or_default() += 1;
                }
            }
            state.advance_revision();
            state.phase = "waiting";
            state.current_scope.take().filter(|old| {
                !state
                    .latest_scope
                    .as_ref()
                    .is_some_and(|latest| Arc::ptr_eq(old, latest))
            })
        };
        if let Some(finished) = finished {
            finished.finish_with_result(result);
        }
        Ok(())
    }

    pub(crate) async fn await_inputs(&self) -> Result<(), String> {
        loop {
            let changed = self.changed.notified();
            if self
                .state
                .lock()
                .map_err(|e| e.to_string())?
                .pending_inputs
                .is_empty()
            {
                return Ok(());
            }
            tokio::select! { _ = changed => {}, _ = self.cancellation.cancelled() => return Ok(()) }
        }
    }

    pub(crate) fn decision_context(
        &self,
        revision: u64,
    ) -> Result<Option<GroupDecisionContext>, String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.revision != revision
            || !state.pending_inputs.is_empty()
            || !state.queue.is_empty()
            || state.closed
            || self.cancellation.is_cancelled()
        {
            return Ok(None);
        }
        state.phase = "deciding";
        state.advance_revision();
        let cancellation = self.cancellation.child_token();
        state.current_decision_cancellation = Some(cancellation.clone());
        state.current_scope = state.latest_scope.clone();
        Ok(Some(GroupDecisionContext {
            revision: state.revision,
            cancellation,
            rounds: state.rounds,
            counts: state.counts.clone(),
            force_continue: state.force_continue,
            trigger: state.trigger,
            scope: state.latest_scope.clone(),
        }))
    }

    pub(crate) fn decision_finished(&self) {
        let retired = self.state.lock().ok().and_then(|mut state| {
            state.current_decision_cancellation = None;
            state.current_scope.take().filter(|old| {
                !state
                    .latest_scope
                    .as_ref()
                    .is_some_and(|latest| Arc::ptr_eq(old, latest))
            })
        });
        if let Some(retired) = retired {
            retired.finish();
        }
    }

    pub(crate) fn accept_decision(
        &self,
        revision: u64,
        ids: &[String],
        stop_reason: Option<String>,
    ) -> Result<bool, String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        if state.closed
            || self.cancellation.is_cancelled()
            || state.revision != revision
            || !state.pending_inputs.is_empty()
            || !state.queue.is_empty()
        {
            return Ok(false);
        }
        state.rounds += 1;
        state.advance_revision();
        state.force_continue = false;
        state.phase = "waiting";
        state
            .queue
            .extend(ids.iter().take(MAX_QUEUED_MEMBERS).cloned());
        if let Some(reason) = stop_reason {
            state.stop_reason = Some(reason);
            state.closed = true;
        }
        Ok(true)
    }

    pub(crate) fn revision_is_current(&self, revision: u64) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.revision == revision && state.pending_inputs.is_empty())
    }

    pub(crate) fn invalidate(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.advance_revision();
        }
        self.changed.notify_one();
    }

    pub(crate) fn latest_scope_cancelled(&self) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .latest_scope
                .as_ref()
                .is_some_and(|scope| scope.cancellation.is_cancelled())
        })
    }

    pub(crate) fn fail(&self, error: String) {
        self.finish(Err(error));
    }

    pub(crate) fn close_if_current(&self, revision: u64, reason: &str) -> Result<bool, String> {
        {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            if state.closed || state.revision != revision || !state.pending_inputs.is_empty() {
                return Ok(false);
            }
            state.closed = true;
            state.stop_reason = Some(reason.into());
        }
        self.close(None);
        Ok(true)
    }

    pub(crate) fn cancel_scopes(&self) {
        if let Ok(state) = self.state.lock() {
            for cancellation in state.pending_inputs.values() {
                cancellation.cancel();
            }
        }
        let scopes = self
            .state
            .lock()
            .map(|state| [state.current_scope.clone(), state.latest_scope.clone()])
            .unwrap_or([None, None]);
        for scope in scopes.into_iter().flatten() {
            scope.cancel();
        }
    }

    pub(crate) fn finish_cancelled_scope(&self, scope: &Arc<GroupReplyScope>) {
        let owns_work = self.state.lock().is_ok_and(|mut state| {
            let owns_work = state
                .current_scope
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, scope));
            let is_latest = state
                .latest_scope
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, scope));
            if owns_work || is_latest {
                state.advance_revision();
            }
            owns_work
        });
        if !owns_work {
            scope.finish_with_result(Ok(serde_json::json!({"status":"cancelled"})));
        }
        self.changed.notify_one();
    }

    pub(crate) fn close(&self, reason: Option<String>) {
        self.finish(Ok(reason));
    }

    fn finish(&self, outcome: Result<Option<String>, String>) {
        let (scopes, result) = if let Ok(mut state) = self.state.lock() {
            if !state.closed {
                state.closed = true;
                state.stop_reason = match outcome {
                    Err(error) => {
                        state.error = Some(error);
                        Some("error".into())
                    }
                    Ok(None) if self.cancellation.is_cancelled() => {
                        Some("cancelled_by_user".into())
                    }
                    Ok(reason) => reason,
                };
            }
            state.phase = "idle";
            state.queue.clear();
            state.current = None;
            state.advance_revision();
            let result = if let Some(error) = &state.error {
                Err(error.clone())
            } else {
                let status = match state.stop_reason.as_deref() {
                    Some("cancelled_by_user" | "cancelled") => "cancelled",
                    Some("stopping") => "stopping",
                    Some("recovery_pending") => "recovery_pending",
                    Some("discarded") => "discarded",
                    _ => "completed",
                };
                Ok(serde_json::json!({"status":status}))
            };
            (
                [state.current_scope.take(), state.latest_scope.take()],
                result,
            )
        } else {
            ([None, None], Err("群聊状态已失效".into()))
        };
        for scope in scopes.into_iter().flatten() {
            if self.cancellation.is_cancelled() {
                scope.cancel();
            }
            scope.finish_with_result(result.clone());
        }
        self.changed.notify_waiters();
    }
}

/// Bridges a voice reply's cancellation to one real request. Dropping this
/// guard only ends the idle signal watcher, never the request/finalizer task.
pub(crate) struct ScopeCancellation {
    pub token: CancellationToken,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl ScopeCancellation {
    pub(crate) fn new(parent: CancellationToken, scope: Option<&Arc<GroupReplyScope>>) -> Self {
        let token = parent.child_token();
        let watcher = scope.map(|scope| {
            let source = scope.cancellation.clone(); let target = token.clone();
            if source.is_cancelled() { target.cancel(); }
            tokio::spawn(async move { tokio::select! { _ = source.cancelled() => target.cancel(), _ = target.cancelled() => {} } })
        });
        Self { token, watcher }
    }
}

impl Drop for ScopeCancellation {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
    }
}
