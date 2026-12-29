//! Independent narration job. There is no microphone or chat cancellation parent.
use super::{
    audio_codec::{self, PCM_PACKET_BYTES},
    cache::{self, TtsCache},
    chat_feed::{ChatFeed, MessageSpeech, SpeechPiece},
    network,
    pipeline::{self, PacketConsumer, SegmentBuffer, SegmentSource},
    samples,
    segmentation::{ReplyBuffer, ReplyPiece},
    VoiceReplyPolicy, VoiceServiceConfig, VoiceServiceStart,
};
use crate::vcp_modules::{
    settings_manager::{
        Settings, VoiceConfig, VoiceConnectionConfig, VoiceTtsConfig, VoiceTtsMode,
    },
    topic_types::{MessageKey, TopicKey},
    vcp_client::StreamEvent,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const TTS_EVENT: &str = "vcp-tts";

struct TtsJob {
    id: String,
    origin: Option<String>,
    config: VoiceServiceConfig,
    sample: Option<samples::PreparedCloneSample>,
    cancel: CancellationToken,
    input: Mutex<NarrationInput>,
    ready: Notify,
    worker_started: AtomicBool,
    player_started: AtomicBool,
    #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))]
    playback_observed: AtomicBool,
    startup_frames: u32,
    terminal: AtomicBool,
    stop_lock: tokio::sync::Mutex<()>,
    work: Mutex<Option<Arc<super::call::WorkLease>>>,
}

enum NarrationInput {
    Chat(ChatFeed),
    Bubble(MessageSpeech),
    Preview(ReplyBuffer),
    Sample(Option<Vec<u8>>),
}

impl NarrationInput {
    fn submit_bubble(&mut self, text: &str, finished: bool) -> Result<(), String> {
        let Self::Bubble(message) = self else {
            return Err("此任务不接收气泡朗读文本。".into());
        };
        message.update(text, finished)?;
        if finished && !message.has_spoken_text() {
            return Err("此消息没有可朗读的正文内容。".into());
        }
        Ok(())
    }

    fn submit_preview(&mut self, text: String) -> Result<(), String> {
        let Self::Preview(reply) = self else {
            return Err("此任务不是试听。".into());
        };
        reply.update(text, true)
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BubbleSource {
    topic: TopicKey,
    message_id: String,
}

impl BubbleSource {
    async fn author<R: Runtime>(&self, app: &AppHandle<R>) -> Result<Option<String>, String> {
        let db = app.state::<crate::vcp_modules::db_manager::DbState>();
        crate::vcp_modules::persistence::message_repository::read_narration_author(
            &db.pool,
            &MessageKey::new(self.topic.clone(), self.message_id.clone()),
        )
        .await
    }

    async fn read<R: Runtime>(&self, app: &AppHandle<R>) -> Result<String, String> {
        crate::vcp_modules::message_service::fetch_raw_message_content(
            app.clone(),
            self.topic.owner_id.clone(),
            self.topic.owner_type.clone(),
            self.topic.topic_id.clone(),
            self.message_id.clone(),
        )
        .await
    }
}

#[derive(Clone)]
enum NarrationKind {
    Chat,
    Bubble(BubbleSource),
    Preview,
    SamplePreview,
}

impl NarrationKind {
    fn startup_frames(&self) -> u32 {
        // PCM16 mono at 24 kHz: calls reserve 120 ms, media reserves 240 ms.
        if matches!(self, Self::Chat) {
            2_880
        } else {
            5_760
        }
    }

    fn validate_admission(&self, call_active: bool) -> Result<(), String> {
        match self {
            Self::Bubble(_) if call_active => {
                Err("语音通话进行中，请先结束通话再单独朗读气泡。".into())
            }
            Self::Preview | Self::SamplePreview if call_active => {
                Err("通话结束后可试听声音。".into())
            }
            _ => Ok(()),
        }
    }
}

struct Slot {
    id: String,
    cancel: CancellationToken,
    job: Option<Arc<TtsJob>>,
    kind: NarrationKind,
}
#[derive(Default)]
struct Registry {
    current: Option<Slot>,
    retired: VecDeque<String>,
    document: u64,
    document_ready: bool,
}
#[derive(Default)]
pub struct TtsServiceState(Mutex<Registry>, tokio::sync::Mutex<()>);

impl Registry {
    fn validate_document(&self, document_id: Option<&str>) -> Result<(), String> {
        let document = document_id.and_then(|id| id.parse::<u64>().ok());
        if !self.document_ready || document != Some(self.document) {
            return Err("cancelled: 朗读所属页面已重新加载，请重试。".into());
        }
        Ok(())
    }

    fn reserve(&mut self, id: String, kind: NarrationKind) -> Result<CancellationToken, String> {
        if self.retired.contains(&id) {
            return Err(network::CANCELLED.into());
        }
        if self.current.is_some() {
            return Err("仍有朗读正在进行，请先停止当前朗读。".into());
        }
        let cancel = CancellationToken::new();
        self.current = Some(Slot {
            id,
            cancel: cancel.clone(),
            job: None,
            kind,
        });
        Ok(cancel)
    }

    fn admit_player(&self, job: &Arc<TtsJob>) -> Result<(), String> {
        if job.cancel.is_cancelled()
            || self
                .current
                .as_ref()
                .and_then(|slot| slot.job.as_ref())
                .is_none_or(|current| !Arc::ptr_eq(current, job))
        {
            return Err(network::CANCELLED.into());
        }
        job.player_started.store(true, Ordering::Release);
        Ok(())
    }

    #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))]
    fn playing_job(&self, id: &str) -> Option<&Arc<TtsJob>> {
        let job = self
            .current
            .as_ref()
            .filter(|slot| slot.id == id)?
            .job
            .as_ref()?;
        if !job.player_started.load(Ordering::Acquire)
            || job.cancel.is_cancelled()
            || job.terminal.load(Ordering::Acquire)
        {
            return None;
        }
        Some(job)
    }

    fn complete(&mut self, id: &str) {
        if self.current.as_ref().is_some_and(|slot| slot.id == id) {
            self.current = None;
            self.remember(id);
        }
    }

    fn remember(&mut self, id: &str) {
        if self.retired.iter().any(|old| old == id) {
            return;
        }
        if self.retired.len() == 128 {
            self.retired.pop_front();
        }
        self.retired.push_back(id.into());
    }
    fn stop(&mut self, id: &str) -> Option<Arc<TtsJob>> {
        self.remember(id);
        if self.current.as_ref().is_none_or(|slot| slot.id != id) {
            return None;
        }
        let slot = self.current.as_ref()?;
        slot.cancel.cancel();
        let job = slot.job.clone();
        // Native stop must acknowledge its tombstone before a new job starts.
        if job.is_none() {
            self.current = None;
        }
        job
    }
}

/// Called while the voice document admission lock is held. Independent audio
/// belongs to its document; chat narration belongs to its surviving call.
pub(super) fn adopt_document<R: Runtime>(
    app: &AppHandle<R>,
    document_id: &str,
) -> Result<Option<String>, String> {
    let document = document_id
        .parse::<u64>()
        .map_err(|_| "语音页面标识无效。")?;
    let state = app.state::<TtsServiceState>();
    let mut registry = state.0.lock().map_err(|error| error.to_string())?;
    registry.document = document;
    registry.document_ready = false;
    let previous = registry
        .current
        .as_ref()
        .filter(|slot| !matches!(&slot.kind, NarrationKind::Chat))
        .map(|slot| slot.id.clone());
    if let Some(id) = &previous {
        registry.stop(id);
    }
    Ok(previous)
}

#[tauri::command]
pub async fn connect_tts_document<R: Runtime>(
    app: AppHandle<R>,
    document_id: String,
) -> Result<(), String> {
    let document = document_id
        .parse::<u64>()
        .map_err(|_| "朗读页面标识无效。")?;
    let state = app.state::<TtsServiceState>();
    // Playback has its own physical-stop barrier. It must not delay capture
    // document adoption or restoration of the call's observable snapshot.
    let _connection = state.1.lock().await;
    let previous = app
        .state::<super::document::VoiceDocumentState>()
        .with_current(&document_id, || {
            let mut registry = state.0.lock().map_err(|error| error.to_string())?;
            if document != registry.document {
                return Err("cancelled: 朗读所属页面已重新加载，请重试。".into());
            }
            if registry.document_ready {
                return Ok(None);
            }
            let previous = registry
                .current
                .as_ref()
                .filter(|slot| !matches!(&slot.kind, NarrationKind::Chat))
                .map(|slot| slot.id.clone());
            if let Some(id) = &previous {
                registry.stop(id);
            }
            Ok(previous)
        })?;
    if let Some(id) = previous {
        stop_tts(app.clone(), id).await?;
    }
    // A replacement may be adopted while this resource cleanup awaits native.
    app.state::<super::document::VoiceDocumentState>()
        .with_current(&document_id, || {
            let mut registry = state.0.lock().map_err(|error| error.to_string())?;
            if registry.document != document {
                return Err("cancelled: 朗读所属页面已重新加载，请重试。".into());
            }
            registry.document_ready = true;
            Ok(())
        })
}

pub(super) struct PreparedNarration {
    pub(super) policy: Arc<VoiceReplyPolicy>,
    sample: Result<Option<samples::PreparedCloneSample>, String>,
}

/// Freeze the connection, guidance and inherited defaults once per reply.
/// The actual speaker selects and leases audio only when their message is read.
pub(super) async fn prepare_narration<R: Runtime>(
    app: &AppHandle<R>,
    cancel: &CancellationToken,
) -> Result<PreparedNarration, String> {
    let settings = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(network::CANCELLED.into()),
        settings = crate::vcp_modules::settings_manager::read_config(app.clone(), app.state()) => settings?,
    };
    Ok(PreparedNarration {
        policy: Arc::new(VoiceReplyPolicy::from_settings(&settings)),
        sample: Ok(None),
    })
}

struct PreparedVoice {
    config: VoiceServiceConfig,
    sample: Option<samples::PreparedCloneSample>,
}

async fn prepare_speaker<R: Runtime>(
    app: &AppHandle<R>,
    defaults: &VoiceServiceConfig,
    agent_id: Option<&str>,
    cancel: &CancellationToken,
) -> Result<PreparedVoice, String> {
    let config = if let Some(agent_id) = agent_id {
        let state = app.state::<crate::vcp_modules::agent_service::AgentConfigState>();
        let agent = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(network::CANCELLED.into()),
            agent = crate::vcp_modules::agent_service::read_agent_config_internal(app, &state, agent_id, Some(false)) => agent?,
        };
        defaults.with_agent_voice(&agent.voice)
    } else {
        defaults.clone()
    };
    prepare_voice(app, config, cancel).await
}

async fn prepare_voice<R: Runtime>(
    app: &AppHandle<R>,
    mut config: VoiceServiceConfig,
    cancel: &CancellationToken,
) -> Result<PreparedVoice, String> {
    let sample = if config.tts_mode == VoiceTtsMode::Clone {
        let sample = if config.clone_sample_id.is_empty() {
            None
        } else {
            samples::prepare_clone_sample(app, &config.clone_sample_id, cancel).await?
        };
        // A missing local asset resolves to an empty selection in this job only.
        // The clone model mode and the persisted Agent/global handle stay intact.
        if sample.is_none() {
            config.clone_sample_id.clear();
        }
        sample
    } else {
        None
    };
    // An empty selection leaves the model mode intact. The consumer decides on a
    // skipped group member or an explicit error for independent narration.
    if config.has_selected_voice() {
        config.validate_tts()?;
    }
    Ok(PreparedVoice { config, sample })
}

enum NarrationSource {
    Stored,
    Prepared(PreparedNarration),
    Preview(Arc<VoiceReplyPolicy>),
    Sample(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TtsPreviewSettings {
    connection: VoiceConnectionConfig,
    tts: VoiceTtsConfig,
}

impl TtsPreviewSettings {
    fn into_policy(self) -> Arc<VoiceReplyPolicy> {
        Arc::new(VoiceReplyPolicy::from_settings(&Settings {
            voice: VoiceConfig {
                connection: self.connection,
                tts: self.tts,
                ..Default::default()
            },
            ..Settings::default()
        }))
    }
}

#[tauri::command]
pub async fn preview_tts<R: Runtime>(
    app: AppHandle<R>,
    tts_id: String,
    document_id: String,
    text: String,
    settings: TtsPreviewSettings,
) -> Result<VoiceServiceStart, String> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 500 {
        return Err("试听文本需要包含 1–500 个字符。".into());
    }
    let started = start_narration(
        app.clone(),
        tts_id.clone(),
        None,
        NarrationSource::Preview(settings.into_policy()),
        None,
        Some(document_id),
    )
    .await?;
    if !started.configured {
        return Err("请先配置语音 API Key。".into());
    }
    if super::call::is_active(&app)? {
        stop_tts(app, tts_id).await?;
        return Err("通话结束后可试听声音。".into());
    }
    if let Err(error) = submit_preview_text(&app, &tts_id, text.to_string()) {
        let _ = stop_tts(app, tts_id).await;
        return Err(error);
    }
    Ok(started)
}

#[tauri::command]
pub async fn preview_voice_clone_sample<R: Runtime>(
    app: AppHandle<R>,
    tts_id: String,
    document_id: String,
    sample_id: String,
) -> Result<VoiceServiceStart, String> {
    let started = start_narration(
        app.clone(),
        tts_id.clone(),
        None,
        NarrationSource::Sample(sample_id),
        None,
        Some(document_id),
    )
    .await?;
    if super::call::is_active(&app)? {
        stop_tts(app, tts_id).await?;
        return Err("通话结束后可试听声音。".into());
    }
    if let Some(narration) = job(&app, &tts_id) {
        wake(&app, &narration);
    }
    Ok(started)
}

/// Calls retire only independent message narration. Preview belongs to its page.
pub(super) async fn stop_bubble_narration<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let id = app
        .state::<TtsServiceState>()
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .current
        .as_ref()
        .filter(|slot| matches!(&slot.kind, NarrationKind::Bubble(_)))
        .map(|slot| slot.id.clone());
    if let Some(id) = id {
        stop_tts(app.clone(), id).await?;
    }
    Ok(())
}

/// Mutation owners pass the committed affected IDs, including off-screen messages.
pub(crate) async fn stop_bubble_for_messages<R: Runtime>(
    app: &AppHandle<R>,
    topic: &TopicKey,
    message_ids: &[String],
) -> Result<(), String> {
    let Some(state) = app.try_state::<TtsServiceState>() else {
        return Ok(());
    };
    let id = state
        .0
        .lock()
        .map_err(|error| error.to_string())?
        .current
        .as_ref()
        .filter(|slot| {
            matches!(&slot.kind,
            NarrationKind::Bubble(source) if &source.topic == topic
                && message_ids.contains(&source.message_id))
        })
        .map(|slot| slot.id.clone());
    if let Some(id) = id {
        stop_tts(app.clone(), id).await?;
    }
    Ok(())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TtsEvent {
    tts_id: String,
    kind: &'static str,
    stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

fn emit<R: Runtime>(
    app: &AppHandle<R>,
    job: &TtsJob,
    kind: &'static str,
    stage: &'static str,
    message: Option<String>,
) {
    super::call::tts_status(app, &job.id, stage, message.as_deref(), None);
    let _ = app.emit(
        TTS_EVENT,
        TtsEvent {
            tts_id: job.id.clone(),
            kind,
            stage,
            message,
        },
    );
}

/// Native reports actual playback progress. Serialize publication with stop
/// admission so a delayed callback cannot restore a cancelled job to speaking.
#[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))]
pub fn handle_playback_event<R: Runtime>(
    app: &AppHandle<R>,
    event: tauri_plugin_vcp_mobile::events::NativeVoicePlaybackEvent,
) {
    let Some(state) = app.try_state::<TtsServiceState>() else {
        return;
    };
    let Ok(registry) = state.0.lock() else { return };
    use tauri_plugin_vcp_mobile::events::NativeVoicePlaybackEvent;
    match event {
        NativeVoicePlaybackEvent::Started { playback_id } => {
            if let Some(job) = registry.playing_job(&playback_id) {
                if !job.playback_observed.swap(true, Ordering::AcqRel) {
                    emit(app, job, "status", "speaking", None);
                }
            }
        }
        NativeVoicePlaybackEvent::Message {
            playback_id,
            message_id,
        } => {
            if registry.playing_job(&playback_id).is_some() {
                super::call::tts_status(app, &playback_id, "speaking", None, message_id);
            }
        }
    }
}

fn job<R: Runtime>(app: &AppHandle<R>, id: &str) -> Option<Arc<TtsJob>> {
    app.state::<TtsServiceState>()
        .0
        .lock()
        .ok()?
        .current
        .as_ref()
        .filter(|slot| slot.id == id)?
        .job
        .clone()
}

pub fn has_chat_listener<R: Runtime>(app: &AppHandle<R>, origin: &str) -> bool {
    let Some(state) = app.try_state::<TtsServiceState>() else {
        return false;
    };
    let listening = state.0.lock().is_ok_and(|registry| {
        registry
            .current
            .as_ref()
            .and_then(|slot| slot.job.as_ref())
            .is_some_and(|job| {
                job.origin.as_deref() == Some(origin)
                    && !job.cancel.is_cancelled()
                    && !job.terminal.load(Ordering::Acquire)
            })
    });
    listening
}

fn retire<R: Runtime>(app: &AppHandle<R>, job: &TtsJob) {
    let state = app.state::<TtsServiceState>();
    if let Ok(mut registry) = state.0.lock() {
        registry.complete(&job.id);
    };
    // The job owns its lease until its final Arc is dropped. The registry holds
    // it through native stop acknowledgement; the worker holds it through IO
    // and decode cleanup. Neither can release the other's outstanding work.
}

pub(super) fn attach_work<R: Runtime>(
    app: &AppHandle<R>,
    id: &str,
    work: Arc<super::call::WorkLease>,
) {
    if let Some(job) = job(app, id) {
        if let Ok(mut held) = job.work.lock() {
            *held = Some(work);
        }
    }
}

/// Revoke admission immediately; native stop acknowledgement runs off the
/// native event callback and never blocks confirmed speech processing.
pub(super) fn request_stop<R: Runtime>(app: &AppHandle<R>, id: &str) {
    let narration = app
        .state::<TtsServiceState>()
        .0
        .lock()
        .ok()
        .and_then(|mut registry| registry.stop(id));
    if let Some(narration) = narration {
        if !narration.terminal.swap(true, Ordering::AcqRel) {
            emit(app, &narration, "stopped", "cancelled", None);
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if flush_player(&app, &narration).await.is_ok() {
                retire(&app, &narration);
            }
        });
    }
}

async fn flush_player<R: Runtime>(app: &AppHandle<R>, job: &TtsJob) -> Result<(), String> {
    let _stop = job.stop_lock.lock().await;
    if job.player_started.load(Ordering::Acquire) {
        tauri_plugin_vcp_mobile::voice::stop_playback(app.clone(), job.id.clone()).await?;
        job.player_started.store(false, Ordering::Release);
    }
    Ok(())
}

fn fail<R: Runtime>(app: &AppHandle<R>, job: &Arc<TtsJob>, message: String) {
    if job.terminal.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(mut registry) = app.state::<TtsServiceState>().0.lock() {
        registry.stop(&job.id);
    }
    emit(app, job, "error", "tts", Some(message));
    let app = app.clone();
    let job = job.clone();
    tauri::async_runtime::spawn(async move {
        if flush_player(&app, &job).await.is_ok() {
            retire(&app, &job);
        }
    });
}

fn wake<R: Runtime>(app: &AppHandle<R>, job: &Arc<TtsJob>) {
    job.ready.notify_one();
    if !job.worker_started.swap(true, Ordering::AcqRel) {
        tauri::async_runtime::spawn(speak(app.clone(), job.clone()));
    }
}

#[tauri::command]
pub async fn start_tts_session<R: Runtime>(
    app: AppHandle<R>,
    tts_id: String,
    document_id: String,
    origin_user_message_id: Option<String>,
    bubble_source: Option<BubbleSource>,
) -> Result<VoiceServiceStart, String> {
    start_narration(
        app,
        tts_id,
        origin_user_message_id,
        NarrationSource::Stored,
        bubble_source,
        Some(document_id),
    )
    .await
}

pub(super) async fn start_prepared_narration<R: Runtime>(
    app: AppHandle<R>,
    tts_id: String,
    origin_user_message_id: String,
    prepared: PreparedNarration,
) -> Result<VoiceServiceStart, String> {
    start_narration(
        app,
        tts_id,
        Some(origin_user_message_id),
        NarrationSource::Prepared(prepared),
        None,
        None,
    )
    .await
}

async fn start_narration<R: Runtime>(
    app: AppHandle<R>,
    tts_id: String,
    origin_user_message_id: Option<String>,
    source: NarrationSource,
    bubble_source: Option<BubbleSource>,
    document_id: Option<String>,
) -> Result<VoiceServiceStart, String> {
    if tts_id.is_empty()
        || tts_id.len() > 128
        || !tts_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err("朗读任务标识无效。".into());
    }
    if origin_user_message_id
        .as_ref()
        .is_some_and(|id| id.is_empty() || id.len() > 128)
    {
        return Err("朗读来源标识无效。".into());
    }
    let kind = if matches!(&source, NarrationSource::Sample(_)) {
        NarrationKind::SamplePreview
    } else if matches!(&source, NarrationSource::Preview(_)) {
        NarrationKind::Preview
    } else if origin_user_message_id.is_some() {
        NarrationKind::Chat
    } else {
        let source = bubble_source
            .filter(|source| {
                source.topic.is_valid()
                    && !source.message_id.is_empty()
                    && source.message_id.len() <= 128
            })
            .ok_or("朗读来源消息无效。")?;
        source.read(&app).await?;
        NarrationKind::Bubble(source)
    };
    let reserve = || {
        let state = app.state::<TtsServiceState>();
        let mut registry = state.0.lock().map_err(|error| error.to_string())?;
        if !matches!(&kind, NarrationKind::Chat) {
            registry.validate_document(document_id.as_deref())?;
        }
        // A call reserves itself before stopping the current bubble. Holding
        // the TTS slot lock around this check closes the opposite admission order.
        kind.validate_admission(super::call::is_active(&app)?)?;
        registry.reserve(tts_id.clone(), kind.clone())
    };
    let cancel = if matches!(&kind, NarrationKind::Chat) {
        reserve()?
    } else {
        // Admission and document replacement take locks in the same order.
        // An old command delayed before polling must not acquire a new slot.
        let document = document_id.as_deref().ok_or("语音页面标识无效。")?;
        app.state::<super::document::VoiceDocumentState>()
            .with_current(document, reserve)?
    };
    let work = origin_user_message_id
        .is_none()
        .then(|| super::call::WorkLease::acquire(&app));
    let mut sample_audio = None;
    let prepared = match source {
        NarrationSource::Stored => {
            let prepared = prepare_narration(&app, &cancel).await;
            match (prepared, &kind) {
                (Ok(mut prepared), NarrationKind::Bubble(source)) => {
                    let voice = async {
                        let agent_id = source.author(&app).await?;
                        prepare_speaker(&app, &prepared.policy.config, agent_id.as_deref(), &cancel)
                            .await
                    }
                    .await;
                    match voice {
                        Ok(voice) => {
                            Arc::make_mut(&mut prepared.policy).config = voice.config;
                            prepared.sample = Ok(voice.sample);
                            Ok(prepared)
                        }
                        Err(error) => Err(error),
                    }
                }
                (prepared, _) => prepared,
            }
        }
        NarrationSource::Prepared(prepared) => Ok(prepared),
        NarrationSource::Preview(mut policy) => {
            match prepare_voice(&app, policy.config.clone(), &cancel).await {
                Ok(voice) => {
                    Arc::make_mut(&mut policy).config = voice.config;
                    Ok(PreparedNarration {
                        policy,
                        sample: Ok(voice.sample),
                    })
                }
                Err(error) => Err(error),
            }
        }
        NarrationSource::Sample(sample_id) => {
            match samples::read_clone_sample_audio(
                &app,
                &sample_id,
                samples::MAX_STORED_SAMPLE_BYTES,
                &cancel,
            )
            .await
            {
                Ok(Some((_, bytes))) => {
                    sample_audio = Some(bytes);
                    Ok(PreparedNarration {
                        policy: Arc::new(VoiceReplyPolicy::from_settings(&Settings::default())),
                        sample: Ok(None),
                    })
                }
                Ok(None) => Err("该声音模型已不存在，请重新选择。".into()),
                Err(error) => Err(error),
            }
        }
    };
    let prepared = prepared.and_then(|prepared| {
        if !matches!(&kind, NarrationKind::Chat | NarrationKind::SamplePreview) {
            prepared.policy.config.validate_tts()?;
        }
        kind.validate_admission(super::call::is_active(&app)?)?;
        let sample = prepared.sample?;
        Ok((prepared.policy, sample))
    });
    if cancel.is_cancelled() {
        return Err(network::CANCELLED.into());
    }
    let (policy, sample) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let state = app.state::<TtsServiceState>();
            let mut registry = state.0.lock().map_err(|lock| lock.to_string())?;
            if !cancel.is_cancelled() {
                registry.stop(&tts_id);
            }
            return Err(error);
        }
    };
    let config = policy.config.clone();
    let configured = matches!(&kind, NarrationKind::SamplePreview) || config.configured();
    if !configured {
        let state = app.state::<TtsServiceState>();
        let mut registry = state.0.lock().map_err(|error| error.to_string())?;
        if !cancel.is_cancelled() {
            registry.stop(&tts_id);
        }
        return Ok(VoiceServiceStart { configured: false });
    }
    let narration = Arc::new(TtsJob {
        id: tts_id.clone(),
        startup_frames: kind.startup_frames(),
        work: Mutex::new(work),
        origin: origin_user_message_id,
        input: Mutex::new(match kind {
            NarrationKind::Chat => NarrationInput::Chat(ChatFeed::new()),
            NarrationKind::Bubble(_) => NarrationInput::Bubble(MessageSpeech::new()),
            NarrationKind::Preview => NarrationInput::Preview(ReplyBuffer::new(false)),
            NarrationKind::SamplePreview => NarrationInput::Sample(sample_audio),
        }),
        config,
        sample,
        cancel: cancel.clone(),
        ready: Notify::new(),
        worker_started: AtomicBool::new(false),
        player_started: AtomicBool::new(false),
        playback_observed: AtomicBool::new(false),
        terminal: AtomicBool::new(false),
        stop_lock: tokio::sync::Mutex::new(()),
    });
    {
        let state = app.state::<TtsServiceState>();
        let mut registry = state.0.lock().map_err(|error| error.to_string())?;
        let slot = registry
            .current
            .as_mut()
            .filter(|slot| slot.id == tts_id && !cancel.is_cancelled())
            .ok_or_else(|| network::CANCELLED.to_string())?;
        slot.job = Some(narration.clone());
    }
    emit(&app, &narration, "status", "ready", None);
    Ok(VoiceServiceStart { configured })
}

#[tauri::command]
pub async fn submit_tts_text<R: Runtime>(
    app: AppHandle<R>,
    tts_id: String,
    text: String,
    finished: bool,
) -> Result<(), String> {
    let narration = job(&app, &tts_id)
        .filter(|job| !job.cancel.is_cancelled())
        .ok_or_else(|| network::CANCELLED.to_string())?;
    if !narration.config.configured() {
        return Err("请先配置语音 API Key。".into());
    }
    let source = {
        let state = app.state::<TtsServiceState>();
        let registry = state.0.lock().map_err(|error| error.to_string())?;
        registry
            .current
            .as_ref()
            .filter(|slot| slot.id == tts_id)
            .and_then(|slot| match &slot.kind {
                NarrationKind::Bubble(source) => Some(source.clone()),
                _ => None,
            })
            .ok_or("此任务不接收气泡朗读文本。")?
    };
    let updated = async {
        // Reading may finish after an edit/delete. Only the persisted source
        // snapshot selected by this bubble can be admitted for playback.
        if source.read(&app).await? != text {
            return Err("消息内容已变化，请重新发起朗读。".into());
        }
        if narration.cancel.is_cancelled() {
            return Err(network::CANCELLED.into());
        }
        narration
            .input
            .lock()
            .map_err(|error| error.to_string())?
            .submit_bubble(&text, finished)
    }
    .await;
    if let Err(error) = updated {
        fail(&app, &narration, error.clone());
        stop_tts(app, tts_id).await?;
        return Err(error);
    }
    wake(&app, &narration);
    Ok(())
}

fn submit_preview_text<R: Runtime>(
    app: &AppHandle<R>,
    tts_id: &str,
    text: String,
) -> Result<(), String> {
    let narration = job(app, tts_id)
        .filter(|job| !job.cancel.is_cancelled())
        .ok_or_else(|| network::CANCELLED.to_string())?;
    narration
        .input
        .lock()
        .map_err(|error| error.to_string())?
        .submit_preview(text)?;
    wake(app, &narration);
    Ok(())
}

#[tauri::command]
pub async fn stop_tts<R: Runtime>(app: AppHandle<R>, tts_id: String) -> Result<(), String> {
    let narration = app
        .state::<TtsServiceState>()
        .0
        .lock()
        .map_err(|error| error.to_string())?
        .stop(&tts_id);
    if let Some(narration) = narration {
        if !narration.terminal.swap(true, Ordering::AcqRel) {
            emit(&app, &narration, "stopped", "cancelled", None);
        }
        flush_player(&app, &narration).await?;
        retire(&app, &narration);
    }
    Ok(())
}

/// Seal an empty chat attempt or a composed invite-only workflow without
/// replacing the cumulative text supplied by the real Rust output owner.
pub async fn finish_tts_chat<R: Runtime>(app: AppHandle<R>, tts_id: String) -> Result<(), String> {
    let Some(narration) = job(&app, &tts_id).filter(|job| !job.cancel.is_cancelled()) else {
        return Ok(());
    };
    if narration.origin.is_none() {
        return Err("这不是聊天朗读任务。".into());
    }
    {
        let mut input = narration.input.lock().map_err(|error| error.to_string())?;
        let NarrationInput::Chat(feed) = &mut *input else {
            return Err("这不是聊天朗读任务。".into());
        };
        feed.finish_submission();
    }
    wake(&app, &narration);
    Ok(())
}

pub async fn stop_chat_reply_by_origin<R: Runtime>(
    app: &AppHandle<R>,
    origin: &str,
) -> Result<(), String> {
    let Some(state) = app.try_state::<TtsServiceState>() else {
        return Ok(());
    };
    let id = state
        .0
        .lock()
        .map_err(|error| error.to_string())?
        .current
        .as_ref()
        .and_then(|slot| slot.job.as_ref())
        .filter(|job| job.origin.as_deref() == Some(origin))
        .map(|job| job.id.clone());
    if let Some(id) = id {
        stop_tts(app.clone(), id).await?;
    }
    Ok(())
}

pub fn feed_chat_event<R: Runtime>(app: &AppHandle<R>, event: &StreamEvent) {
    let Some(origin) = event
        .context
        .as_ref()
        .and_then(|context| context["originUserMessageId"].as_str())
    else {
        return;
    };
    let Some(state) = app.try_state::<TtsServiceState>() else {
        return;
    };
    let narration = state.0.lock().ok().and_then(|registry| {
        registry
            .current
            .as_ref()
            .and_then(|slot| slot.job.as_ref())
            .filter(|job| {
                job.origin.as_deref() == Some(origin)
                    && job.config.configured()
                    && !job.cancel.is_cancelled()
            })
            .cloned()
    });
    let Some(narration) = narration else {
        return;
    };
    let result = narration
        .input
        .lock()
        .map_err(|_| "朗读状态已失效。".to_string())
        .and_then(|mut input| match &mut *input {
            NarrationInput::Chat(feed) => feed.accept(event),
            _ => Ok(false),
        });
    match result {
        Ok(true) => wake(app, &narration),
        Ok(false) => {}
        Err(error) => fail(app, &narration, error),
    }
}

async fn playback_call<F: Future<Output = Result<(), String>>>(
    cancel: &CancellationToken,
    call: F,
) -> Result<(), String> {
    tokio::select! { biased; _=cancel.cancelled()=>Err(network::CANCELLED.into()), result=call=>result.map_err(|_|"语音播放失败，请重新发起朗读。".into()) }
}

async fn speak<R: Runtime>(app: AppHandle<R>, narration: Arc<TtsJob>) {
    let result = speak_inner(&app, &narration).await;
    match result {
        Ok(()) => {
            if !narration.terminal.swap(true, Ordering::AcqRel) {
                retire(&app, &narration);
                emit(&app, &narration, "stopped", "finished", None);
            }
        }
        Err(error) if !narration.cancel.is_cancelled() => fail(&app, &narration, error),
        Err(_) => {}
    }
    if narration.cancel.is_cancelled() {
        let _ = flush_player(&app, &narration).await;
    }
}

async fn speak_inner<R: Runtime>(
    app: &AppHandle<R>,
    narration: &Arc<TtsJob>,
) -> Result<(), String> {
    if narration.cancel.is_cancelled() || narration.terminal.load(Ordering::Acquire) {
        return Err(network::CANCELLED.into());
    }
    let (preview, sample_audio) = {
        let mut input = narration.input.lock().map_err(|error| error.to_string())?;
        match &mut *input {
            NarrationInput::Sample(audio) => {
                (false, Some(audio.take().ok_or("原声试听已经结束。")?))
            }
            NarrationInput::Preview(_) => (true, None),
            _ => (false, None),
        }
    };
    let mut source = NarrationReader {
        app,
        narration,
        speech_queue: VecDeque::new(),
        chat_finished: false,
        current_voice: None,
        last_spoken_voice: None,
    };
    let mut player = NativeConsumer {
        app,
        narration,
        started: false,
        message_marker: None,
    };
    if let Some(audio) = sample_audio {
        audio_codec::decode_stream(audio.into(), &narration.cancel, &mut player).await?;
        return player.finish().await;
    }
    let mut synthesis_announced = false;
    if preview {
        // Preview is literal input and deliberately never opens the cache or
        // enters the prefetch scheduler.
        while let Some(piece) = source.next(&narration.cancel).await? {
            if !synthesis_announced {
                synthesis_announced = true;
                emit(app, narration, "status", "synthesizing", None);
            }
            // The output closure cannot lend its mutable consumer across calls;
            // the mutex only serializes this one direct synthesize callback.
            let player = tokio::sync::Mutex::new(&mut player);
            network::synthesize(
                &narration.config,
                &piece.text,
                None,
                narration.sample.as_ref(),
                &narration.cancel,
                |pcm| {
                    let player = &player;
                    async move { player.lock().await.append(pcm, &narration.cancel).await }
                },
            )
            .await?;
            player.lock().await.end_segment(&narration.cancel).await?;
        }
    } else {
        let cache = match crate::vcp_modules::file_manager::get_tts_cache_root_dir(app) {
            Ok(root) => match TtsCache::open(root).await {
                Ok(cache) => Some(cache),
                Err(error) => {
                    log::warn!("[VoiceTts] cache unavailable: {error}");
                    None
                }
            },
            Err(error) => {
                log::warn!("[VoiceTts] cache path unavailable: {error}");
                None
            }
        };
        pipeline::run(
            &narration.cancel,
            source,
            |piece, segment, cancel| {
                // Waiting for stable text is not synthesis. Announce only the
                // first actual piece; later prefetch must not overwrite speaking.
                if !synthesis_announced {
                    synthesis_announced = true;
                    emit(app, narration, "status", "synthesizing", None);
                }
                prepare_segment(narration, cache.as_ref(), piece, segment, cancel)
            },
            &mut player,
        )
        .await?;
    }
    player.finish().await
}

struct NarrationPiece {
    text: String,
    guidance: Option<Arc<str>>,
    voice: Option<Arc<PreparedVoice>>,
}

struct NarrationReader<'a, R: Runtime> {
    app: &'a AppHandle<R>,
    narration: &'a Arc<TtsJob>,
    speech_queue: VecDeque<SpeechPiece>,
    chat_finished: bool,
    // Keep the current resolution and at most one preceding playable voice for
    // the fixed truncation notice. Prefetched pieces own their own Arc leases;
    // a group turn never accumulates every imported audio file.
    current_voice: Option<(String, Arc<PreparedVoice>)>,
    last_spoken_voice: Option<(String, Arc<PreparedVoice>)>,
}

impl<R: Runtime> SegmentSource for NarrationReader<'_, R> {
    type Piece = NarrationPiece;

    fn message_id(&self) -> Option<&str> {
        self.last_spoken_voice.as_ref().map(|(id, _)| id.as_str())
    }

    async fn next(&mut self, cancel: &CancellationToken) -> Result<Option<NarrationPiece>, String> {
        loop {
            if cancel.is_cancelled() {
                return Err(network::CANCELLED.into());
            }
            let notified = self.narration.ready.notified();
            let mut speaker = None;
            let (piece, guidance, notice) = {
                let mut input = self
                    .narration
                    .input
                    .lock()
                    .map_err(|error| error.to_string())?;
                match &mut *input {
                    NarrationInput::Chat(feed) => {
                        if let Some(update) = feed.take_update()? {
                            self.speech_queue.extend(update.pieces);
                            self.chat_finished = update.finished;
                        }
                        if let Some(piece) = self.speech_queue.pop_front() {
                            log::debug!("[VoiceTts] preparing message={}", piece.message_id);
                            speaker = Some((piece.message_id, piece.agent_id, feed.is_group()));
                            (
                                ReplyPiece::Text(piece.text),
                                piece.instruction,
                                piece.notice,
                            )
                        } else if self.chat_finished {
                            (ReplyPiece::Finished, None, false)
                        } else {
                            (ReplyPiece::Wait, None, false)
                        }
                    }
                    NarrationInput::Bubble(message) => message.next_piece(),
                    NarrationInput::Preview(reply) => (reply.next(), None, false),
                    NarrationInput::Sample(_) => return Err("原声试听不接受合成文本。".into()),
                }
            };
            match piece {
                ReplyPiece::Text(text) => {
                    if notice {
                        // An unvoiced final group member must not swallow the
                        // task's explanation. Reuse the last playable voice;
                        // without one, honor the already chosen global voice.
                        let voice = if let Some((message_id, agent_id, _)) = &speaker {
                            if let Some((_, voice)) = &self.last_spoken_voice {
                                Some(voice.clone())
                            } else {
                                // A message containing only suppressed syntax
                                // may reach its cap before any ordinary piece.
                                // Its independently selected voice still owns
                                // the explanation even without prior playback.
                                let current = if let Some((_, voice)) = self
                                    .current_voice
                                    .as_ref()
                                    .filter(|(id, _)| id == message_id)
                                {
                                    voice.clone()
                                } else {
                                    Arc::new(
                                        prepare_speaker(
                                            self.app,
                                            &self.narration.config,
                                            agent_id.as_deref(),
                                            cancel,
                                        )
                                        .await?,
                                    )
                                };
                                let voice = if current.config.has_selected_voice() {
                                    current
                                } else {
                                    Arc::new(
                                        prepare_voice(
                                            self.app,
                                            self.narration.config.clone(),
                                            cancel,
                                        )
                                        .await?,
                                    )
                                };
                                if !voice.config.has_selected_voice() {
                                    continue;
                                }
                                self.last_spoken_voice = Some((message_id.clone(), voice.clone()));
                                Some(voice)
                            }
                        } else {
                            None
                        };
                        return Ok(Some(NarrationPiece {
                            text,
                            guidance: None,
                            voice,
                        }));
                    }
                    let voice = if let Some((message_id, agent_id, group)) = speaker {
                        if self
                            .current_voice
                            .as_ref()
                            .is_none_or(|(id, _)| id != &message_id)
                        {
                            let agent_id = agent_id
                                .as_deref()
                                .ok_or("无法确定回复的发言者，已停止朗读。")?;
                            let voice = prepare_speaker(
                                self.app,
                                &self.narration.config,
                                Some(agent_id),
                                cancel,
                            )
                            .await?;
                            self.current_voice = Some((message_id, Arc::new(voice)));
                        }
                        if self
                            .current_voice
                            .as_ref()
                            .is_some_and(|(_, voice)| !voice.config.has_selected_voice())
                        {
                            if group {
                                continue;
                            }
                            return Err("当前未选择朗读音色，请先选择音色。".into());
                        }
                        self.last_spoken_voice.clone_from(&self.current_voice);
                        self.current_voice.as_ref().map(|(_, voice)| voice.clone())
                    } else {
                        None
                    };
                    return Ok(Some(NarrationPiece {
                        text,
                        guidance,
                        voice,
                    }));
                }
                ReplyPiece::Finished => return Ok(None),
                ReplyPiece::Wait => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(network::CANCELLED.into()),
                    _ = notified => {},
                },
            }
        }
    }
}

async fn prepare_segment(
    narration: &TtsJob,
    cache: Option<&TtsCache>,
    piece: NarrationPiece,
    segment: Arc<SegmentBuffer>,
    cancel: CancellationToken,
) -> Result<(), String> {
    let config = piece
        .voice
        .as_ref()
        .map_or(&narration.config, |voice| &voice.config);
    let sample = piece
        .voice
        .as_ref()
        .map_or(narration.sample.as_ref(), |voice| voice.sample.as_ref());
    // Preparation validates the identity and shares reference audio. The large
    // JSON body is materialized only if synthesis is needed after this lookup.
    let request =
        network::prepare_synthesis(config, &piece.text, piece.guidance.as_deref(), sample)?;
    let key = cache::segment_key(&request.identity);
    if let Some(cache) = cache {
        match cache.lookup(&key, &cancel).await {
            Ok(Some(pcm)) => {
                log::debug!(
                    "[VoiceTts] cache hit job={} key={key} pcm_bytes={}",
                    narration.id,
                    pcm.len()
                );
                segment.push(pcm)?;
                return segment.finish();
            }
            Ok(None) => {}
            Err(_) if cancel.is_cancelled() => return Err(network::CANCELLED.into()),
            Err(error) => log::warn!("[VoiceTts] cache lookup failed: {error}"),
        }
    }
    log::debug!(
        "[VoiceTts] network synthesis job={} key={key} cache_enabled={}",
        narration.id,
        cache.is_some()
    );
    let audio = network::synthesize_prepared(config, &request, &cancel, |pcm| {
        std::future::ready(if cancel.is_cancelled() {
            Err(network::CANCELLED.into())
        } else {
            segment.push(pcm)
        })
    })
    .await?;
    // The consumer can hand over the segment as soon as its last PCM packet is
    // accepted; cache publication is owned and awaited separately by producer.
    segment.finish()?;
    if let Some(cache) = cache {
        let encoded = match audio {
            network::SynthesizedAudio::Encoded { format, bytes } => Ok((format, bytes)),
            network::SynthesizedAudio::StreamedPcm => segment
                .wav(&cancel)
                .await
                .map(|bytes| (super::audio_codec::ContainerFormat::Wav, bytes.into())),
        };
        let committed = match encoded {
            Ok((format, bytes)) => cache.commit(&key, format, &bytes, &cancel).await,
            Err(error) => Err(error),
        };
        if let Err(error) = committed {
            if cancel.is_cancelled() {
                return Err(network::CANCELLED.into());
            }
            log::warn!("[VoiceTts] segment cache write failed; playback continues: {error}");
        } else {
            log::debug!("[VoiceTts] cache stored job={} key={key}", narration.id);
        }
    }
    Ok(())
}

struct NativeConsumer<'a, R: Runtime> {
    app: &'a AppHandle<R>,
    narration: &'a Arc<TtsJob>,
    started: bool,
    message_marker: Option<String>,
}

impl<R: Runtime> PacketConsumer for NativeConsumer<'_, R> {
    fn mark_message(&mut self, message_id: String) {
        self.message_marker = Some(message_id);
    }

    async fn append(&mut self, pcm: Vec<u8>, cancel: &CancellationToken) -> Result<(), String> {
        if !self.started {
            // Mark before async admission so stop can install its native
            // tombstone even when native start has not been dispatched yet.
            {
                let state = self.app.state::<TtsServiceState>();
                let registry = state.0.lock().map_err(|error| error.to_string())?;
                registry.admit_player(self.narration)?;
            }
            playback_call(
                cancel,
                tauri_plugin_vcp_mobile::voice::start_playback(
                    self.app.clone(),
                    self.narration.id.clone(),
                    self.narration.startup_frames,
                ),
            )
            .await?;
            self.started = true;
        }
        // Preview may deliver a complete decoded response here. Bound each
        // native handoff without splitting and rebuilding the PCM upstream.
        for packet in pcm.chunks(PCM_PACKET_BYTES) {
            playback_call(
                cancel,
                tauri_plugin_vcp_mobile::voice::append_playback(
                    self.app.clone(),
                    self.narration.id.clone(),
                    STANDARD.encode(packet),
                    self.message_marker.take(),
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn end_segment(&mut self, cancel: &CancellationToken) -> Result<(), String> {
        if self.started {
            playback_call(
                cancel,
                tauri_plugin_vcp_mobile::voice::end_playback_segment(
                    self.app.clone(),
                    self.narration.id.clone(),
                ),
            )
            .await?;
        }
        Ok(())
    }
}

impl<R: Runtime> NativeConsumer<'_, R> {
    async fn finish(&mut self) -> Result<(), String> {
        if self.started {
            playback_call(
                &self.narration.cancel,
                tauri_plugin_vcp_mobile::voice::finish_playback(
                    self.app.clone(),
                    self.narration.id.clone(),
                ),
            )
            .await?;
            self.narration
                .player_started
                .store(false, Ordering::Release);
        }
        Ok(())
    }
}
