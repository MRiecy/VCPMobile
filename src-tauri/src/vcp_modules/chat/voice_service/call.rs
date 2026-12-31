//! The call owns admission and explicit interruption. Input, model and narration
//! keep independent cancellation lifetimes; UI events are only projections.
use super::{
    batch::{Began, CallInput, Offer},
    input, network, tts,
};
use crate::vcp_modules::{
    chat::chat_focus::{DeleteScope, FocusSnapshot, FocusTarget, Navigation, CALL_IN_PROGRESS},
    chat::chat_window::{RetainedWindow, StartedRead, WindowId},
    chat::voice_submission::prepare_voice_submission,
    chat_manager::ChatMessage,
    message_service::MessageWriteResultDto,
    settings_manager::{read_config, SettingsState},
    topic_types::TopicKey,
    vcp_client::ActiveGroupTurns,
};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_vcp_mobile::stream::{ForegroundLease, ForegroundTask};
use tauri_plugin_vcp_mobile::voice::VoiceVadConfig;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceCallSnapshot {
    pub call_id: String,
    pub target: TopicKey,
    pub revision: u64,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<&'static str>,
    pub mic_state: &'static str,
    pub mic_stop_reason: Option<String>,
    pub input_state: &'static str,
    pub reply_state: &'static str,
    pub tts_state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaking_message_id: Option<String>,
    pub partial: String,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub input_session_id: Option<String>,
    /// The user's choice for this call. Hardware identities are scoped to the device connection.
    pub input_device_id: Option<String>,
    #[serde(skip)]
    pub tts_id: Option<String>,
    pub last_persisted_message_id: Option<String>,
}

/// Type erasure only hides the runtime type of the native RAII resource, not a
/// second lifecycle or cancellation owner. A bounded batch/reply holds this Arc.
#[derive(Default)]
pub(super) struct WorkLease(Mutex<Option<Box<dyn Send + Sync>>>);

impl WorkLease {
    pub(super) fn acquire<R: Runtime>(app: &AppHandle<R>) -> Arc<Self> {
        let work = Arc::new(Self::default());
        let weak = Arc::downgrade(&work);
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if weak.strong_count() == 0 {
                return;
            }
            match ForegroundLease::acquire(&app, ForegroundTask::Stream, "语音识别与回复") {
                Ok(lease) => {
                    if let Some(work) = weak.upgrade() {
                        if let Ok(mut slot) = work.0.lock() {
                            *slot = Some(Box::new(lease));
                        }
                    }
                }
                Err(error) => log::warn!("[VoiceCall] foreground resource unavailable: {error}"),
            }
        });
        work
    }
}

struct Reply {
    origin: String,
    tts_id: String,
    cancel: CancellationToken,
    finished: AtomicBool,
    done: tokio::sync::Notify,
}
struct SubmissionCompletion {
    reply: Arc<Reply>,
    previous: Option<Arc<Reply>>,
}
impl Drop for SubmissionCompletion {
    fn drop(&mut self) {
        let reply = self.reply.clone();
        if let Some(previous) = self
            .previous
            .take()
            .filter(|previous| !previous.finished.load(Ordering::Acquire))
        {
            // A cancelled queued submission stops waiting immediately, but its
            // successor must not jump past the still-settling real owner.
            tauri::async_runtime::spawn(async move {
                previous.released().await;
                reply.mark_finished();
            });
        } else {
            reply.mark_finished();
        }
    }
}
impl Reply {
    fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
        self.done.notify_waiters();
    }
    async fn wait_previous(&self, previous: Option<&Reply>) -> bool {
        if let Some(previous) = previous {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return false,
                _ = previous.released() => {}
            }
        }
        !self.cancel.is_cancelled()
    }
    async fn released(&self) {
        let notified = self.done.notified();
        if !self.finished.load(Ordering::Acquire) {
            notified.await;
        }
    }
}
struct Pending {
    offer_id: String,
    reply: Arc<Reply>,
}
struct CallInner {
    generation: u64,
    snapshot: VoiceCallSnapshot,
    pending: Option<Pending>,
    reply: Option<Arc<Reply>>,
    last_submission: Option<Arc<Reply>>,
    work: Option<Arc<WorkLease>>,
}
impl CallInner {
    fn begin_speech(&mut self, input: &CallInput) -> Result<(Began, Vec<String>), String> {
        if !self.snapshot.active {
            return Err(network::CANCELLED.into());
        }
        let began = input.begin()?;
        let mut stop = Vec::new();
        if let Some(pending) = self.pending.take() {
            pending.reply.cancel.cancel();
            stop.push(pending.reply.tts_id.clone());
        }
        if began.barge {
            if let Some(reply) = &self.reply {
                reply.cancel.cancel();
                stop.push(reply.tts_id.clone());
                self.snapshot.reply_state = "cancelled";
            }
        }
        self.snapshot.input_state = "recording";
        self.snapshot.error = None;
        self.snapshot.notice = None;
        Ok((began, stop))
    }

    fn queue_offer(&mut self, input: &CallInput, offer: &Offer, reply: &Arc<Reply>) -> bool {
        if !self.snapshot.active || !input.has_offer(&offer.offer_id) {
            return false;
        }
        self.pending = Some(Pending {
            offer_id: offer.offer_id.clone(),
            reply: reply.clone(),
        });
        self.snapshot.input_state = "submitting";
        self.snapshot.partial = offer.text.clone();
        self.snapshot.error = None;
        self.snapshot.notice = None;
        true
    }

    fn submission_failed(&mut self, input: &CallInput, reply: &Arc<Reply>, error: String) -> bool {
        reply.cancel.cancel();
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.reply, reply))
        {
            return false;
        }
        if let Some(pending) = self.pending.take() {
            input.discard_offer(&pending.offer_id);
        }
        self.work = None;
        self.snapshot.input_state = "error";
        self.snapshot.partial.clear();
        self.snapshot.error = Some(error);
        true
    }

    fn admit(&mut self, input: &CallInput, offer: &Offer, reply: &Arc<Reply>) -> bool {
        let current = self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.reply, reply));
        if !current
            || !self.snapshot.active
            || reply.cancel.is_cancelled()
            || !input.claim(&offer.offer_id).unwrap_or(false)
        {
            return false;
        }
        self.pending = None;
        self.work = None;
        self.reply = Some(reply.clone());
        self.snapshot.input_state = "idle";
        self.snapshot.partial.clear();
        self.snapshot.tts_id = Some(reply.tts_id.clone());
        self.snapshot.speaking_message_id = None;
        self.snapshot.reply_state = "generating";
        true
    }
}
struct Call {
    id: String,
    target: TopicKey,
    input: Arc<CallInput>,
    inner: Mutex<CallInner>,
    vad_config: OnceCell<VoiceVadConfig>,
}

impl Call {
    fn input_config(&self) -> Result<(VoiceVadConfig, Option<String>), String> {
        let inner = self.inner.lock().map_err(|error| error.to_string())?;
        if !inner.snapshot.active || self.input.cancel.is_cancelled() {
            return Err(network::CANCELLED.into());
        }
        let vad = self
            .vad_config
            .get()
            .copied()
            .ok_or("语音通话仍在准备中。")?;
        Ok((vad, inner.snapshot.input_device_id.clone()))
    }
}
#[derive(Default)]
struct Registry {
    current: Option<Arc<Call>>,
    last_ended: Option<Arc<Call>>,
    retired: VecDeque<String>,
    navigation: Navigation,
}

impl Registry {
    fn retire(&mut self, id: &str) -> Option<Arc<Call>> {
        // Hangup can reach Rust before the start command is polled.
        if !self.retired.iter().any(|old| old == id) {
            if self.retired.len() == 128 {
                self.retired.pop_front();
            }
            self.retired.push_back(id.into());
        }
        if !self.current.as_ref().is_some_and(|call| call.id == id) {
            return None;
        }
        self.last_ended.clone_from(&self.current);
        self.current.take()
    }
}
#[derive(Default)]
pub struct VoiceCallState {
    registry: Mutex<Registry>,
    revision: AtomicU64,
    generation: AtomicU64,
}

pub(crate) struct DeleteLease<'a> {
    state: &'a VoiceCallState,
    scope: DeleteScope,
}

impl Drop for DeleteLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.state.registry.lock() {
            registry.navigation.release_delete(&self.scope);
        }
    }
}

impl VoiceCallState {
    fn registry(&self) -> Result<std::sync::MutexGuard<'_, Registry>, String> {
        self.registry.lock().map_err(|error| error.to_string())
    }

    pub(crate) fn attach_chat_document(&self) -> Result<(u64, FocusSnapshot), String> {
        Ok(self.registry()?.navigation.attach())
    }

    pub(crate) fn document_focus(&self, document: u64) -> Result<FocusSnapshot, String> {
        self.registry()?.navigation.document_focus(document)
    }
    pub(in crate::vcp_modules::chat) fn start_window_read(
        &self,
        document: u64,
        id: &WindowId,
    ) -> Result<StartedRead, String> {
        self.registry()?.navigation.start_window_read(document, id)
    }

    pub(in crate::vcp_modules::chat) fn finish_window_read(
        &self,
        document: u64,
        ticket: u64,
        window: RetainedWindow,
    ) -> Result<(), String> {
        let window = Arc::new(window);
        // Release the old page's member strings after releasing the admission lock.
        let previous = self
            .registry()?
            .navigation
            .finish_window_read(document, ticket, &window)?;
        drop(previous);
        Ok(())
    }

    pub(in crate::vcp_modules::chat) fn release_pinned_window(
        &self,
        key: &TopicKey,
    ) -> Result<bool, String> {
        Ok(self.registry()?.navigation.release_pinned_window(key))
    }

    pub(crate) fn begin_restore(
        &self,
        document: u64,
        scope: Option<DeleteScope>,
    ) -> Result<FocusSnapshot, String> {
        self.registry()?.navigation.begin_restore(document, scope)
    }

    pub(crate) fn commit_restore(
        &self,
        document: u64,
        target: FocusTarget,
    ) -> Result<FocusSnapshot, String> {
        self.registry()?.navigation.commit_restore(document, target)
    }

    pub(crate) fn begin_navigation(
        &self,
        document: u64,
        sequence: u64,
    ) -> Result<FocusSnapshot, String> {
        self.registry()?.navigation.begin(document, sequence)
    }

    pub(crate) fn validate_navigation(
        &self,
        document: u64,
        sequence: u64,
        scope: Option<DeleteScope>,
    ) -> Result<(), String> {
        self.registry()?
            .navigation
            .validate(document, sequence, scope)
    }

    pub(crate) fn commit_navigation(
        &self,
        document: u64,
        sequence: u64,
        target: FocusTarget,
        anchor: Option<String>,
    ) -> Result<FocusSnapshot, String> {
        let mut registry = self.registry()?;
        let Registry {
            navigation,
            current,
            ..
        } = &mut *registry;
        navigation.commit(
            document,
            sequence,
            target,
            anchor,
            current.as_ref().map(|call| &call.target),
        )
    }

    pub(crate) fn reserve_local_delete(
        &self,
        scope: DeleteScope,
    ) -> Result<DeleteLease<'_>, String> {
        let mut registry = self.registry()?;
        let Registry {
            navigation,
            current,
            ..
        } = &mut *registry;
        navigation.reserve_delete(scope.clone(), current.as_ref().map(|call| &call.target))?;
        Ok(DeleteLease { state: self, scope })
    }
}

fn call<R: Runtime>(app: &AppHandle<R>, id: &str) -> Option<Arc<Call>> {
    app.try_state::<VoiceCallState>()?
        .registry
        .lock()
        .ok()?
        .current
        .as_ref()
        .filter(|call| call.id == id)
        .cloned()
}

fn publish<R: Runtime>(app: &AppHandle<R>, inner: &mut CallInner) {
    let Some(state) = app.try_state::<VoiceCallState>() else {
        return;
    };
    // Allocate first: a late publisher from the previous call can never obtain
    // a deliverable revision after the new call's first snapshot.
    let revision = state.revision.fetch_add(1, Ordering::SeqCst) + 1;
    if inner.generation != state.generation.load(Ordering::SeqCst) {
        return;
    }
    inner.snapshot.revision = revision;
    let _ = app.emit("vcp-voice-call", &inner.snapshot);
}

fn reserve_conversation<R: Runtime>(
    app: AppHandle<R>,
    call_id: String,
    target: TopicKey,
    document: u64,
    expected_revision: u64,
) -> Result<Arc<Call>, String> {
    if call_id.is_empty() || call_id.len() > 128 || !target.is_valid() {
        return Err("语音通话目标无效。".into());
    }
    let input = Arc::new(CallInput::new(call_id.clone()));
    let inner = CallInner {
        generation: 0,
        snapshot: VoiceCallSnapshot {
            call_id: call_id.clone(),
            target: target.clone(),
            revision: 0,
            active: true,
            end_reason: None,
            mic_state: "closed",
            mic_stop_reason: None,
            input_state: "idle",
            reply_state: "idle",
            tts_state: "idle",
            speaking_message_id: None,
            partial: String::new(),
            error: None,
            notice: None,
            input_session_id: None,
            input_device_id: None,
            tts_id: None,
            last_persisted_message_id: None,
        },
        pending: None,
        reply: None,
        last_submission: None,
        work: None,
    };
    let mut snapshot = inner.snapshot.clone();
    let mut call = Arc::new(Call {
        id: call_id,
        target,
        input,
        inner: Mutex::new(inner),
        vad_config: OnceCell::new(),
    });
    // The candidate is still private. Stamp it without acquiring a second
    // lock, then publish its pointer under the same lock that admits navigation.
    let candidate = Arc::get_mut(&mut call)
        .ok_or("通话预留对象已被共享。")?
        .inner
        .get_mut()
        .map_err(|error| error.to_string())?;
    let state = app.state::<VoiceCallState>();
    let mut registry = state.registry()?;
    if registry.retired.contains(&snapshot.call_id) {
        return Err(network::CANCELLED.into());
    }
    registry
        .navigation
        .check_call(document, expected_revision, &snapshot.target)?;
    if let Some(current) = &registry.current {
        return if current.id == snapshot.call_id && current.target == snapshot.target {
            Ok(current.clone())
        } else {
            Err(CALL_IN_PROGRESS.into())
        };
    }
    candidate.generation = state.generation.fetch_add(1, Ordering::SeqCst) + 1;
    snapshot.revision = state.revision.fetch_add(1, Ordering::SeqCst) + 1;
    candidate.snapshot.revision = snapshot.revision;
    let previous = registry.last_ended.take();
    registry.current = Some(call.clone());
    drop(registry);
    drop(previous);
    let _ = app.emit("vcp-voice-call", snapshot);
    Ok(call)
}

fn retire_conversation<R: Runtime>(
    app: &AppHandle<R>,
    call_id: &str,
) -> Result<Option<Arc<Call>>, String> {
    let state = app.state::<VoiceCallState>();
    let mut registry = state.registry()?;
    Ok(registry.retire(call_id))
}

#[tauri::command]
pub async fn begin_voice_conversation(
    app: AppHandle,
    call_id: String,
    target: TopicKey,
    document_id: u64,
    expected_focus_revision: u64,
) -> Result<VoiceCallSnapshot, String> {
    let current = reserve_conversation(
        app.clone(),
        call_id.clone(),
        target,
        document_id,
        expected_focus_revision,
    )?;
    let result = async {
        // Reserve before the first await so hangup can revoke an initializing
        // call. Repeated begin/microphone intents keep the same VAD snapshot.
        input::register_call(&app, current.input.clone())?;
        tts::stop_bubble_narration(&app).await?;
        current
            .vad_config
            .get_or_try_init(|| async {
                let config = read_config(app.clone(), app.state::<SettingsState>())
                    .await?
                    .voice_vad_config();
                config.validate()?;
                Ok::<_, String>(config)
            })
            .await?;
        validate_input(&app, &call_id)?;
        tauri_plugin_vcp_mobile::voice::begin_voice_call(app.clone(), call_id.clone()).await
    }
    .await;
    if let Err(error) = result {
        if let Some(retired) = retire_conversation(&app, &call_id)? {
            let _ = finish_call(&app, retired, None, Some(error.clone())).await;
        }
        return Err(error);
    }
    // Hangup may win while the native call reservation is in flight.
    if let Err(error) = validate_input(&app, &call_id) {
        let _ = tauri_plugin_vcp_mobile::voice::end_voice_call(app, call_id).await;
        return Err(error);
    }
    let inner = current.inner.lock().map_err(|error| error.to_string())?;
    if !inner.snapshot.active || current.input.cancel.is_cancelled() {
        return Err(network::CANCELLED.into());
    }
    Ok(inner.snapshot.clone())
}

pub(super) fn is_active<R: Runtime>(app: &AppHandle<R>) -> Result<bool, String> {
    let Some(state) = app.try_state::<VoiceCallState>() else {
        return Ok(false);
    };
    let registry = state.registry()?;
    Ok(registry.current.is_some())
}

#[tauri::command]
pub fn get_voice_conversation_snapshot<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Option<VoiceCallSnapshot>, String> {
    let state = app.state::<VoiceCallState>();
    let (current, active) = {
        let registry = state.registry()?;
        (
            registry
                .current
                .as_ref()
                .or(registry.last_ended.as_ref())
                .cloned(),
            registry.current.is_some(),
        )
    };
    current
        .map(|call| {
            call.inner
                .lock()
                // Retiring releases the focus lock before publishing the final
                // call snapshot. A recovering view must not revive that call.
                .map(|inner| (active || !inner.snapshot.active).then(|| inner.snapshot.clone()))
                .map_err(|error| error.to_string())
        })
        .transpose()
        .map(Option::flatten)
}

#[tauri::command]
pub async fn end_voice_conversation(app: AppHandle, call_id: String) -> Result<(), String> {
    let Some(call) = retire_conversation(&app, &call_id)? else {
        return Ok(());
    };
    finish_call(&app, call, None, None).await
}

pub(crate) async fn target_deleted<R: Runtime>(
    app: &AppHandle<R>,
    scope: &DeleteScope,
) -> Result<(), String> {
    let Some(state) = app.try_state::<VoiceCallState>() else {
        return Ok(());
    };
    let (focus, call) = {
        let mut registry = state.registry()?;
        let focus = registry.navigation.deleted(scope);
        let id = registry
            .current
            .as_ref()
            .filter(|call| scope.contains(&call.target))
            .map(|call| call.id.clone());
        (focus, id.and_then(|id| registry.retire(&id)))
    };
    if let Some(focus) = focus {
        let _ = app.emit("vcp-chat-focus", focus);
    }
    if let Some(call) = call {
        finish_call(app, call, Some("target_deleted"), None).await?;
    }
    Ok(())
}

async fn finish_call<R: Runtime>(
    app: &AppHandle<R>,
    call: Arc<Call>,
    reason: Option<&'static str>,
    error: Option<String>,
) -> Result<(), String> {
    let call_id = call.id.clone();
    let startup_failed = error.is_some();
    let ids = {
        let mut inner = call.inner.lock().map_err(|error| error.to_string())?;
        call.input.cancel.cancel();
        inner.snapshot.active = false;
        inner.snapshot.end_reason = reason;
        if reason == Some("target_deleted") {
            inner.snapshot.notice = Some("通话目标已删除。".into());
        }
        if error.is_some() {
            inner.snapshot.error = error;
        }
        inner.snapshot.speaking_message_id = None;
        inner.snapshot.mic_state = "closed";
        inner.snapshot.input_state = "idle";
        inner.snapshot.partial.clear();
        inner.work = None;
        let mut ids = Vec::new();
        if let Some(pending) = inner.pending.take() {
            pending.reply.cancel.cancel();
            ids.push(pending.reply.tts_id.clone());
        }
        if let Some(reply) = inner.reply.take() {
            reply.cancel.cancel();
            ids.push(reply.tts_id.clone());
            inner.snapshot.reply_state = "cancelled";
        }
        publish(app, &mut inner);
        ids
    };
    for id in &ids {
        tts::request_stop(app, id);
    }
    // Revoke input work immediately. The native call route stays alive until
    // playback stop acknowledges its physical fade/cleanup, then capture and
    // the shared audio session can be torn down together.
    let mut result = input::stop_voice_call_inputs(app.clone(), call_id.clone()).await;
    for id in ids {
        if let Err(error) = tts::stop_tts(app.clone(), id).await {
            result = Err(error);
        }
    }
    let route_result = tauri_plugin_vcp_mobile::voice::end_voice_call(app.clone(), call_id).await;
    // Always finish native cleanup; retain the existing TTS > input > route
    // error precedence when more than one owner reports a failure.
    if result.is_ok() {
        result = route_result;
    }
    if let Err(error) = &result {
        if startup_failed {
            log::warn!("[VoiceCall] Cleanup after failed start: {error}");
        } else if let Ok(mut inner) = call.inner.lock() {
            inner.snapshot.error = Some(error.clone());
            publish(app, &mut inner);
        }
    }
    result
}

/// Must precede any native capture/ASR setup, including retries after mute.
pub(super) fn validate_input<R: Runtime>(app: &AppHandle<R>, id: &str) -> Result<(), String> {
    input_config(app, id).map(|_| ())
}

pub(super) fn input_config<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
) -> Result<(VoiceVadConfig, Option<String>), String> {
    let call = call(app, id).ok_or_else(|| "语音通话已结束。".to_string())?;
    call.input_config()
}

#[tauri::command]
pub async fn voice_call_list_inputs(
    app: AppHandle,
    call_id: String,
    document_id: String,
) -> Result<tauri_plugin_vcp_mobile::voice::VoiceInputDevices, String> {
    let validate = || {
        app.state::<super::VoiceDocumentState>()
            .with_current(&document_id, || validate_input(&app, &call_id))
    };
    validate()?;
    let devices = tauri_plugin_vcp_mobile::voice::list_voice_input_devices(app.clone()).await?;
    validate()?;
    Ok(devices)
}

#[tauri::command]
pub async fn voice_call_select_input(
    app: AppHandle,
    call_id: String,
    document_id: String,
    input_device_id: Option<String>,
    expected_session_id: Option<String>,
    expected_lifecycle_epoch: Option<u64>,
) -> Result<(), String> {
    if let Some(id) = input_device_id.as_deref() {
        let inputs =
            voice_call_list_inputs(app.clone(), call_id.clone(), document_id.clone()).await?;
        if !inputs
            .devices
            .iter()
            .chain(&inputs.route_options)
            .any(|device| device.id == id)
        {
            return Err("voice_input_device_unavailable".into());
        }
    }
    let current = call(&app, &call_id).ok_or_else(|| network::CANCELLED.to_string())?;
    let switch = app
        .state::<super::VoiceDocumentState>()
        .with_current(&document_id, || {
            let mut inner = current.inner.lock().map_err(|error| error.to_string())?;
            if !inner.snapshot.active {
                return Err(network::CANCELLED.into());
            }
            if inner.snapshot.input_session_id != expected_session_id
                || !matches!(inner.snapshot.mic_state, "listening" | "closed")
            {
                return Err("voice_session_busy".into());
            }
            if inner.snapshot.input_device_id == input_device_id {
                return Ok(None);
            }
            let switch = input::prepare_device_switch(
                &app,
                &call_id,
                expected_session_id.as_deref(),
                &document_id,
            )?;
            inner.snapshot.input_device_id = input_device_id;
            publish(&app, &mut inner);
            Ok(switch)
        })?;
    if let Some(switch) = switch {
        input::finish_device_switch(app, switch, document_id, expected_lifecycle_epoch).await?;
    }
    Ok(())
}

pub(super) fn input_work(app: &AppHandle, id: &str) -> Option<Arc<WorkLease>> {
    call(app, id)?.inner.lock().ok()?.work.clone()
}

pub(super) fn input_starting<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    session: &str,
    cancelled: &CancellationToken,
) {
    let Some(call) = call(app, id) else {
        return;
    };
    let Ok(mut inner) = call.inner.lock() else {
        return;
    };
    // Cancellation is checked while holding the projection lock, so a close
    // accepted before this publication cannot be overwritten by late readiness.
    if !inner.snapshot.active || cancelled.is_cancelled() {
        return;
    }
    inner.snapshot.input_session_id = Some(session.into());
    inner.snapshot.mic_state = "starting";
    inner.snapshot.mic_stop_reason = None;
    inner.snapshot.error = None;
    publish(app, &mut inner);
}

pub(super) fn input_stop_failed<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    session: &str,
    error: &str,
) {
    let Some(call) = call(app, id) else {
        return;
    };
    let Ok(mut inner) = call.inner.lock() else {
        return;
    };
    if !inner.snapshot.active || inner.snapshot.input_session_id.as_deref() != Some(session) {
        return;
    }
    inner.snapshot.mic_state = "stopping";
    inner.snapshot.mic_stop_reason = Some(error.into());
    publish(app, &mut inner);
}

pub(super) fn input_status<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    session: &str,
    stage: &str,
    text: Option<&str>,
    error: Option<&str>,
) {
    let Some(call) = call(app, id) else {
        return;
    };
    let Ok(mut inner) = call.inner.lock() else {
        return;
    };
    if !inner.snapshot.active {
        return;
    }
    match stage {
        "ready" | "local-only" => {
            if inner.snapshot.input_session_id.as_deref() != Some(session)
                || inner.snapshot.mic_state != "starting"
            {
                return;
            }
            inner.snapshot.mic_stop_reason = None;
            inner.snapshot.input_state = "idle";
            inner.snapshot.notice = (stage == "local-only")
                .then(|| "尚未配置语音 API Key，当前仅显示本地麦克风状态。".into());
        }
        "listening" => {
            if inner.snapshot.input_session_id.as_deref() != Some(session)
                || inner.snapshot.mic_state != "starting"
            {
                return;
            }
            inner.snapshot.mic_state = "listening";
            inner.snapshot.mic_stop_reason = None;
        }
        "stopping" => {
            if inner.snapshot.input_session_id.as_deref() != Some(session) {
                return;
            }
            inner.snapshot.mic_state = "stopping";
        }
        "closed" => {
            if inner.snapshot.input_session_id.as_deref() == Some(session) {
                inner.snapshot.mic_state = "closed";
                inner.snapshot.input_session_id = None;
            }
        }
        "recording" => inner.snapshot.input_state = "recording",
        "asr" | "recognizing" | "transcribing" => inner.snapshot.input_state = "transcribing",
        "empty" => {
            inner.snapshot.input_state = "idle";
            inner.snapshot.partial.clear();
            inner.work = None;
        }
        _ => {}
    }
    if let Some(text) = text {
        inner.snapshot.partial = text.into();
    }
    if let Some(error) = error {
        inner.snapshot.error = Some(error.into());
        inner.snapshot.input_state = "error";
        // Failed ASR retains text for a spoken retry, but no active background work.
        inner.work = None;
    }
    publish(app, &mut inner);
}

pub(super) fn input_stopped<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    session: &str,
    reason: &str,
    failed: bool,
) {
    let Some(call) = call(app, id) else {
        return;
    };
    let Ok(mut inner) = call.inner.lock() else {
        return;
    };
    // A sealed older input may finish after the user has opened a new one.
    if inner
        .snapshot
        .input_session_id
        .as_deref()
        .is_some_and(|current| current != session)
    {
        return;
    }
    if failed
        && inner.snapshot.input_session_id.is_none()
        && inner.snapshot.mic_stop_reason.is_some()
    {
        // The native terminal can precede a failed start's IPC response. Keep
        // that concrete reason (in particular ordinary background closure).
        return;
    }
    inner.snapshot.mic_state = "closed";
    inner.snapshot.input_session_id = None;
    inner.snapshot.mic_stop_reason = Some(reason.into());
    if failed && !reason.contains("background") && !reason.starts_with("cancelled") {
        inner.snapshot.error = Some(reason.into());
    }
    publish(app, &mut inner);
}

pub(super) fn interrupt_reply(app: &AppHandle, id: &str) {
    let Some(call) = call(app, id) else {
        return;
    };
    let tts = {
        let Ok(mut inner) = call.inner.lock() else {
            return;
        };
        let Some(reply) = &inner.reply else {
            return;
        };
        reply.cancel.cancel();
        let tts = reply.tts_id.clone();
        inner.snapshot.reply_state = "cancelled";
        publish(app, &mut inner);
        tts
    };
    tts::request_stop(app, &tts);
}

pub(super) fn begin_speech<R: Runtime>(
    app: &AppHandle<R>,
    input: &Arc<CallInput>,
) -> Result<Began, String> {
    let call = call(app, &input.id).ok_or_else(|| network::CANCELLED.to_string())?;
    let (began, stop, target) = {
        let mut inner = call.inner.lock().map_err(|error| error.to_string())?;
        let (began, stop) = inner.begin_speech(input)?;
        inner.work.get_or_insert_with(|| WorkLease::acquire(app));
        publish(app, &mut inner);
        (began, stop, inner.snapshot.target.clone())
    };
    for id in stop {
        tts::request_stop(app, &id);
    }
    // Cancellation may publish group events; never call it under the call lock.
    if target.owner_type == "group" {
        app.state::<ActiveGroupTurns>().cancel(&target);
    }
    Ok(began)
}

pub(super) fn offer(app: &AppHandle, offer: Offer) {
    let Some(call) = call(app, &offer.call_id) else {
        return;
    };
    let reply = Arc::new(Reply {
        origin: format!("msg_voice_{}", uuid::Uuid::new_v4()),
        tts_id: uuid::Uuid::new_v4().to_string(),
        cancel: CancellationToken::new(),
        finished: AtomicBool::new(false),
        done: tokio::sync::Notify::new(),
    });
    let (target, work, previous_submission, previous_tts) = {
        let Ok(mut inner) = call.inner.lock() else {
            return;
        };
        if !inner.queue_offer(&call.input, &offer, &reply) {
            return;
        }
        inner.work.get_or_insert_with(|| WorkLease::acquire(app));
        let previous = inner.last_submission.replace(reply.clone());
        publish(app, &mut inner);
        (
            inner.snapshot.target.clone(),
            inner.work.clone(),
            previous,
            inner.reply.as_ref().map(|reply| reply.tts_id.clone()),
        )
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _completion = SubmissionCompletion {
            reply: reply.clone(),
            previous: previous_submission.clone(),
        };
        // Includes cancelled preparations: a successor may only register after
        // its predecessor's real owner has dropped, never after a timer.
        if !reply.wait_previous(previous_submission.as_deref()).await {
            return;
        }
        let narration = match tts::prepare_narration(&app, &reply.cancel).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if !reply.cancel.is_cancelled() {
                    submission_failed(&app, &call, &reply, error);
                }
                return;
            }
        };
        let prepared = match prepare_voice_submission(
            &app,
            target,
            reply.origin.clone(),
            &offer.text,
            reply.cancel.clone(),
            narration.policy.clone(),
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                submission_failed(&app, &call, &reply, error);
                return;
            }
        };
        if let Some(id) = previous_tts {
            let _ = tts::stop_tts(app.clone(), id).await;
        }
        let tts_result = tts::start_prepared_narration(
            app.clone(),
            reply.tts_id.clone(),
            reply.origin.clone(),
            narration,
        )
        .await;
        if let Some(work) = &work {
            tts::attach_work(&app, &reply.tts_id, work.clone());
        }
        let accepted = {
            let Ok(mut inner) = call.inner.lock() else {
                return;
            };
            if !inner.admit(&call.input, &offer, &reply) {
                false
            } else {
                inner.snapshot.tts_state =
                    if tts_result.as_ref().is_ok_and(|result| result.configured) {
                        "ready"
                    } else {
                        "idle"
                    };
                if let Err(error) = &tts_result {
                    inner.snapshot.error = Some(error.clone());
                    inner.snapshot.tts_state = "error";
                }
                publish(&app, &mut inner);
                true
            }
        };
        if !accepted {
            reply.cancel.cancel();
            let _ = tts::stop_tts(app, reply.tts_id.clone()).await;
            return;
        }
        let result = prepared
            .execute(|message, saved| message_persisted(&app, &call, message, saved))
            .await;
        // The producer closes even for an empty group turn and without any UI.
        let _ = tts::finish_tts_chat(app.clone(), reply.tts_id.clone()).await;
        if let Ok(mut inner) = call.inner.lock() {
            if inner
                .reply
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &reply))
            {
                inner.snapshot.reply_state = if reply.cancel.is_cancelled() {
                    "cancelled"
                } else {
                    match result
                        .as_ref()
                        .ok()
                        .and_then(|value| value["status"].as_str())
                    {
                        Some("recovery_pending") => "recovering",
                        Some("stopping") => "stopping",
                        Some("cancelled") => "cancelled",
                        _ if result.is_ok() => "finished",
                        _ => "error",
                    }
                };
                inner.snapshot.notice =
                    result
                        .as_ref()
                        .ok()
                        .and_then(|value| match value["status"].as_str() {
                            Some("no_ai_response") => Some(
                                match value["reason"].as_str() {
                                    Some("invite_only") => {
                                        "语音文本已保存；当前群聊为邀请发言模式。"
                                    }
                                    Some("no_speakers") => "语音文本已保存；本轮没有发言成员。",
                                    _ => "语音文本已保存；当前群聊模式尚未提供自动回复。",
                                }
                                .into(),
                            ),
                            Some("recovery_pending") => {
                                Some("回复尚未完成保存或连接恢复，返回前台后可继续接管。".into())
                            }
                            Some("stopping") => Some("正在等待这次回复停止。".into()),
                            _ => None,
                        });
                if let Err(error) = result {
                    inner.snapshot.error = Some(error);
                }
                publish(&app, &mut inner);
            }
        }
        drop(work); // narration retains the same lease until actual native cleanup
    });
}

fn submission_failed(app: &AppHandle, call: &Call, reply: &Arc<Reply>, error: String) {
    if let Ok(mut inner) = call.inner.lock() {
        if inner.submission_failed(&call.input, reply, error) {
            publish(app, &mut inner);
        }
    }
}

fn message_persisted(
    app: &AppHandle,
    call: &Call,
    message: ChatMessage,
    saved: MessageWriteResultDto,
) {
    if let Ok(mut inner) = call.inner.lock() {
        inner.snapshot.last_persisted_message_id = Some(message.id.clone());
        publish(app, &mut inner);
        let _ = app.emit("vcp-voice-message-persisted", serde_json::json!({
            "callId": call.id, "target": inner.snapshot.target, "revision": inner.snapshot.revision,
            "message": message, "topicUpdatedAt": saved.topic_updated_at,
        }));
    }
}

pub(super) fn tts_status<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    stage: &'static str,
    error: Option<&str>,
    speaking_message_id: Option<String>,
) {
    let Some(state) = app.try_state::<VoiceCallState>() else {
        return;
    };
    let current = state
        .registry
        .lock()
        .ok()
        .and_then(|registry| registry.current.clone());
    let Some(call) = current else {
        return;
    };
    if let Ok(mut inner) = call.inner.lock() {
        if !inner.snapshot.active || inner.snapshot.tts_id.as_deref() != Some(id) {
            return;
        }
        inner.snapshot.tts_state = if error.is_some() { "error" } else { stage };
        inner.snapshot.speaking_message_id = speaking_message_id;
        if let Some(error) = error {
            inner.snapshot.error = Some(error.into());
        }
        publish(app, &mut inner);
    };
}
