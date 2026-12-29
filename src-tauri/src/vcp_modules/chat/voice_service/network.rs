use super::{
    audio_codec::{self, ContainerFormat, MAX_AUDIO_FILE_BYTES, MAX_PCM_BYTES, PCM_PACKET_BYTES},
    cache::TtsCacheIdentity,
    samples::PreparedCloneSample,
    sse::SseDecoder,
    InputAudio, VoiceServiceConfig, VoiceTtsMode,
};
use crate::vcp_modules::infra::http_clients::{client, HttpProfile};
use crate::vcp_modules::settings_manager::VOICE_GUIDANCE_MAX_CHARS;
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{future::Future, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 128 * 1024 * 1024;
pub(super) const CANCELLED: &str = "voice_cancelled";
// JSON carries base64 plus the provider's message envelope. This bound is
// independent of ASR's smaller text-only response limit.
const MAX_TTS_JSON_BYTES: usize = MAX_AUDIO_FILE_BYTES.div_ceil(3) * 4 + 64 * 1024;

pub(super) struct SynthesisRequest {
    pub identity: TtsCacheIdentity,
    // Clone references can approach 43 MiB of base64. Cache lookup needs only the
    // identity; retain their existing allocation until HTTP actually needs it.
    voice: Arc<str>,
    stream: bool,
}

impl SynthesisRequest {
    fn body(&self) -> Value {
        let mut messages = Vec::with_capacity(2);
        if let Some(prompt) = &self.identity.guidance {
            messages.push(json!({"role": "user", "content": prompt}));
        }
        messages.push(json!({"role": "assistant", "content": self.identity.text}));
        let mut audio = json!({"format": if self.stream { "pcm16" } else { "wav" }});
        audio["voice"] = Value::String(self.voice.to_string());
        let mut body = json!({"model": self.identity.model, "stream": self.stream});
        // Assign owned Values instead of passing them through json!, which
        // serializes borrowed Values and would copy the reference audio again.
        body["messages"] = Value::Array(messages);
        body["audio"] = audio;
        body
    }
}

#[derive(Debug)]
pub(super) enum SynthesizedAudio {
    Encoded {
        format: ContainerFormat,
        bytes: Bytes,
    },
    /// The output owner already holds every PCM byte. Returning only completion
    /// avoids retaining a second full segment, including during direct preview.
    StreamedPcm,
}

async fn request(
    config: &VoiceServiceConfig,
    body: &Value,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, String> {
    let request = client(HttpProfile::ChatStream)
        .post(config.endpoint()?)
        .bearer_auth(&config.api_key)
        .timeout(Duration::from_secs(120))
        .json(body)
        .send();
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(CANCELLED.into()),
        result = request => result.map_err(|error| if error.is_timeout() {
            "语音服务请求超时，请重试。".to_string()
        } else { "无法连接语音服务，请检查网络和配置。".to_string() })?,
    };
    if !response.status().is_success() {
        // Do not echo provider bodies: they can contain credentials or the
        // submitted audio data. There is deliberately no automatic retry.
        return Err(format!(
            "语音服务返回 HTTP {}，请检查连接和 API 配置。",
            response.status().as_u16()
        ));
    }
    Ok(response)
}

async fn read_json(
    response: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(CANCELLED.into()),
            next = stream.next() => next,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|_| "语音服务响应传输失败。")?;
        if body.len().saturating_add(chunk.len()) > MAX_JSON_BYTES {
            return Err("语音服务响应过大。".into());
        }
        body.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&body).map_err(|_| "语音服务返回了无效 JSON。")?;
    check_provider_error(&value)?;
    Ok(value)
}

fn check_provider_error(value: &Value) -> Result<(), String> {
    if value.get("error").is_some_and(|error| !error.is_null()) {
        Err("语音服务报告处理失败，请检查配置后重试。".into())
    } else {
        Ok(())
    }
}

async fn read_events<F, Fut>(
    response: reqwest::Response,
    cancel: &CancellationToken,
    mut consume: F,
) -> Result<(), String>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut total = 0usize;
    let mut complete = false;
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(CANCELLED.into()),
            next = stream.next() => next,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|_| "语音服务流式响应中断。")?;
        total = total.saturating_add(chunk.len());
        if total > MAX_STREAM_BYTES {
            return Err("语音服务流式响应超过大小限制。".into());
        }
        for data in decoder.push(&chunk)? {
            if cancel.is_cancelled() {
                return Err(CANCELLED.into());
            }
            if data.trim() == "[DONE]" {
                return Ok(());
            }
            if data.trim().is_empty() {
                continue;
            }
            let value: Value =
                serde_json::from_str(&data).map_err(|_| "语音服务返回了无效流式 JSON。")?;
            check_provider_error(&value)?;
            complete |= value
                .pointer("/choices/0/finish_reason")
                .is_some_and(|reason| !reason.is_null());
            consume(value).await?;
        }
    }
    decoder.finish()?;
    if complete {
        Ok(())
    } else {
        Err("语音服务在完成响应前断开连接。".into())
    }
}

pub(super) async fn recognize<F: FnMut(&str)>(
    config: &VoiceServiceConfig,
    audio: &InputAudio,
    cancel: &CancellationToken,
    mut partial: F,
) -> Result<String, String> {
    let mime = match audio.encoding {
        super::VoiceInputEncoding::Wav => "audio/wav",
        super::VoiceInputEncoding::Mp3 => "audio/mpeg",
    };
    let body = json!({
        "model": "mimo-v2.5-asr", "stream": config.asr_stream,
        "messages": [{ "role": "user", "content": [{ "type": "input_audio", "input_audio": {
            "data": format!("data:{mime};base64,{}", STANDARD.encode(&audio.bytes))
        }}]}],
        "asr_options": { "language": config.language },
    });
    let response = request(config, &body, cancel).await?;
    if !config.asr_stream {
        let value = read_json(response, cancel).await?;
        let text = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| "语音识别服务未返回转写文本。".to_string())?;
        if text.len() > MAX_TEXT_BYTES {
            return Err("语音识别结果过长。".into());
        }
        return Ok(text.to_string());
    }
    let mut text = String::new();
    read_events(response, cancel, |value| {
        let result = if let Some(delta) = value
            .pointer("/choices/0/delta/content")
            .and_then(Value::as_str)
        {
            if text.len().saturating_add(delta.len()) > MAX_TEXT_BYTES {
                Err("语音识别结果过长。".into())
            } else {
                text.push_str(delta);
                partial(&text);
                Ok(())
            }
        } else {
            Ok(())
        };
        std::future::ready(result)
    })
    .await?;
    Ok(text)
}

#[derive(Default)]
struct PcmPackets {
    trailing: Option<u8>,
    total: usize,
}

impl PcmPackets {
    fn push(&mut self, audio: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        self.total = self.total.saturating_add(audio.len());
        if self.total > MAX_PCM_BYTES {
            return Err("单段语音合成结果过大。".into());
        }
        let mut bytes = Vec::with_capacity(audio.len() + 1);
        if let Some(byte) = self.trailing.take() {
            bytes.push(byte);
        }
        bytes.extend_from_slice(audio);
        if bytes.len() % 2 == 1 {
            self.trailing = bytes.pop();
        }
        Ok(bytes.chunks(PCM_PACKET_BYTES).map(<[u8]>::to_vec).collect())
    }
    fn finish(&self) -> Result<(), String> {
        if self.trailing.is_some() {
            Err("语音合成返回了不完整的 PCM 样本。".into())
        } else if self.total == 0 {
            Err("语音合成未返回音频。".into())
        } else {
            Ok(())
        }
    }
}

pub(super) fn prepare_synthesis(
    config: &VoiceServiceConfig,
    text: &str,
    guidance: Option<&str>,
    sample: Option<&PreparedCloneSample>,
) -> Result<SynthesisRequest, String> {
    config.validate_tts()?;
    let endpoint = config.endpoint()?;
    let endpoint = url::Url::parse(&endpoint)
        .map_err(|_| String::from("语音 API 地址无效。"))?
        .to_string();
    let stream = config.tts_streaming();
    let (model, voice) = match config.tts_mode {
        VoiceTtsMode::Builtin => ("mimo-v2.5-tts", Arc::from(config.voice.as_str())),
        VoiceTtsMode::Clone => {
            let sample = sample.ok_or_else(|| String::from("音色复刻参考音频未准备完成。"))?;
            ("mimo-v2.5-tts-voiceclone", sample.data_url.clone())
        }
    };
    let prompt = guidance.unwrap_or_default().trim();
    if text.len() > MAX_TEXT_BYTES || prompt.chars().count() > VOICE_GUIDANCE_MAX_CHARS {
        return Err(String::from("单段语音正文或指导过长。"));
    }
    Ok(SynthesisRequest {
        identity: TtsCacheIdentity {
            endpoint,
            mode: config.tts_mode,
            model: Some(model.to_string()),
            voice: (config.tts_mode == VoiceTtsMode::Builtin).then(|| config.voice.clone()),
            clone_sample_id: (config.tts_mode == VoiceTtsMode::Clone)
                .then(|| config.clone_sample_id.trim().to_string()),
            guidance: (!prompt.is_empty()).then(|| prompt.to_string()),
            text: text.to_string(),
        },
        voice,
        stream,
    })
}

pub(super) async fn synthesize<F, Fut>(
    config: &VoiceServiceConfig,
    text: &str,
    guidance: Option<&str>,
    sample: Option<&PreparedCloneSample>,
    cancel: &CancellationToken,
    output: F,
) -> Result<SynthesizedAudio, String>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if cancel.is_cancelled() {
        return Err(String::from(CANCELLED));
    }
    let request = prepare_synthesis(config, text, guidance, sample)?;
    synthesize_prepared(config, &request, cancel, output).await
}

fn transport_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        String::from("语音服务请求超时，请重试。")
    } else if error.is_connect() || error.is_request() || error.is_body() {
        String::from("语音服务连接或响应传输失败。")
    } else {
        String::from("语音服务请求无效，请检查连接配置。")
    }
}

async fn request_synthesis(
    config: &VoiceServiceConfig,
    prepared: &SynthesisRequest,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, String> {
    let request = client(HttpProfile::ChatStream)
        .post(&prepared.identity.endpoint)
        .bearer_auth(&config.api_key)
        .timeout(Duration::from_secs(120))
        .json(&prepared.body())
        .send();
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(String::from(CANCELLED)),
        result = request => result.map_err(transport_error)?,
    };
    let status = response.status();
    if !status.is_success() {
        // Provider bodies can echo credentials or submitted audio.
        return Err(format!(
            "语音服务返回 HTTP {}，请检查连接和 API 配置。",
            status.as_u16()
        ));
    }
    Ok(response)
}

async fn read_synthesis_body(
    response: reqwest::Response,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(String::from("语音服务响应过大。"));
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(String::from(CANCELLED)),
            next = stream.next() => next,
        };
        let Some(chunk) = chunk else {
            return Ok(body);
        };
        let chunk = chunk.map_err(|_| String::from("语音服务响应传输失败。"))?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(String::from("语音服务响应过大。"));
        }
        body.extend_from_slice(&chunk);
    }
}

async fn emit_packet<F, Fut>(
    output: &mut F,
    packet: Vec<u8>,
    cancel: &CancellationToken,
) -> Result<(), String>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if cancel.is_cancelled() {
        return Err(String::from(CANCELLED));
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(String::from(CANCELLED)),
        result = output(packet) => result,
    }
}

pub(super) async fn synthesize_prepared<F, Fut>(
    config: &VoiceServiceConfig,
    prepared: &SynthesisRequest,
    cancel: &CancellationToken,
    mut output: F,
) -> Result<SynthesizedAudio, String>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let response = request_synthesis(config, prepared, cancel).await?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if prepared.stream {
        if content_type != "text/event-stream" {
            return Err(String::from("语音服务未返回 PCM16 流式响应。"));
        }
        return synthesize_pcm_stream(response, cancel, output).await;
    }

    let bytes = if matches!(content_type.as_str(), "audio/wav" | "audio/mpeg") {
        read_synthesis_body(response, MAX_AUDIO_FILE_BYTES, cancel).await?
    } else {
        let body = read_synthesis_body(response, MAX_TTS_JSON_BYTES, cancel).await?;
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| String::from("语音服务返回了无效 JSON。"))?;
        check_provider_error(&value)?;
        let encoded = value
            .pointer("/choices/0/message/audio/data")
            .and_then(Value::as_str)
            .ok_or_else(|| String::from("语音合成未返回音频。"))?;
        if encoded.len() > MAX_AUDIO_FILE_BYTES.div_ceil(3) * 4 {
            return Err(String::from("单段语音合成结果过大。"));
        }
        STANDARD
            .decode(encoded)
            .map_err(|_| String::from("语音合成返回了无效的音频编码。"))?
    };
    // The codec validates and bounds decoded PCM as it grows, including when
    // the source is compressed or requires resampling. It owns its worker until
    // completion, so cancellation does not leave an orphaned decode task.
    // Bytes shares the original allocation with the blocking decoder and cache.
    let bytes = Bytes::from(bytes);
    let decoded = audio_codec::decode(bytes.clone(), cancel)
        .await
        .map_err(|error| error.to_string())?;
    // Complete PCM transfers ownership once. Only the playback boundary splits
    // it into native-sized packets; the segment buffer must not reassemble them.
    emit_packet(&mut output, decoded.pcm_24k_mono, cancel).await?;
    if cancel.is_cancelled() {
        return Err(String::from(CANCELLED));
    }
    Ok(SynthesizedAudio::Encoded {
        format: decoded.format,
        bytes,
    })
}

async fn synthesize_pcm_stream<F, Fut>(
    response: reqwest::Response,
    cancel: &CancellationToken,
    mut output: F,
) -> Result<SynthesizedAudio, String>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut packets = PcmPackets::default();
    let mut total = 0usize;
    let mut complete = false;
    let mut done_marker = false;
    'response: loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(String::from(CANCELLED)),
            next = stream.next() => next,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|_| String::from("语音服务流式响应中断。"))?;
        total = total.saturating_add(chunk.len());
        if total > MAX_STREAM_BYTES {
            return Err(String::from("语音服务流式响应超过大小限制。"));
        }
        for data in decoder.push(&chunk)? {
            if cancel.is_cancelled() {
                return Err(String::from(CANCELLED));
            }
            if data.trim() == "[DONE]" {
                complete = true;
                done_marker = true;
                break 'response;
            }
            if data.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&data)
                .map_err(|_| String::from("语音服务返回了无效流式 JSON。"))?;
            check_provider_error(&value)?;
            complete |= value
                .pointer("/choices/0/finish_reason")
                .is_some_and(|reason| !reason.is_null());
            if let Some(encoded) = value
                .pointer("/choices/0/delta/audio/data")
                .and_then(Value::as_str)
            {
                let audio = STANDARD
                    .decode(encoded)
                    .map_err(|_| String::from("语音合成返回了无效的音频编码。"))?;
                let chunks = packets.push(&audio)?;
                for packet in chunks {
                    // The output contract is the segment buffer, not the native
                    // player. Each SSE event can advance independently of playback.
                    emit_packet(&mut output, packet, cancel).await?;
                }
            }
        }
    }
    if !complete {
        return Err(String::from("语音服务在完成响应前断开连接。"));
    }
    if !done_marker {
        decoder.finish()?;
    }
    packets.finish()?;
    if cancel.is_cancelled() {
        return Err(String::from(CANCELLED));
    }
    Ok(SynthesizedAudio::StreamedPcm)
}
