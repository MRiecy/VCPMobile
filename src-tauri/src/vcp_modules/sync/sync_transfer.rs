//! Application payload throughput for one manual sync session. Activity is the union of
//! requests. A streaming response stays active between reads because the transport can keep
//! receiving into its buffers. Local work outside requests and finalization do not run the clock.
use bytes::Bytes;
use futures_util::{stream::BoxStream, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TransferSnapshot {
    uploaded_bytes: u64,
    downloaded_bytes: u64,
    active_duration_ms: f64,
}

#[derive(Debug, Default)]
struct TransferState {
    uploaded: u64,
    downloaded: u64,
    active: usize,
    started: Option<Instant>,
    elapsed: Duration,
    frozen: bool,
}

impl TransferState {
    fn begin(&mut self, now: Instant) {
        if self.frozen {
            return;
        }
        if self.active == 0 {
            self.started = Some(now);
        }
        self.active += 1;
    }

    fn end(&mut self, now: Instant) {
        if self.frozen || self.active == 0 {
            return;
        }
        self.active -= 1;
        if self.active == 0 {
            if let Some(started) = self.started.take() {
                self.elapsed += now.saturating_duration_since(started);
            }
        }
    }

    fn snapshot(&self, now: Instant) -> TransferSnapshot {
        let elapsed = self.elapsed
            + self
                .started
                .map_or(Duration::ZERO, |start| now.saturating_duration_since(start));
        TransferSnapshot {
            uploaded_bytes: self.uploaded,
            downloaded_bytes: self.downloaded,
            active_duration_ms: elapsed.as_secs_f64() * 1000.0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct TransferMeter(Arc<Mutex<TransferState>>);

impl TransferMeter {
    // A telemetry lock must never turn a recoverable sync into a failure.
    fn state(&self) -> std::sync::MutexGuard<'_, TransferState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn begin(&self) -> TransferActivity {
        self.state().begin(Instant::now());
        TransferActivity(self.clone())
    }

    fn uploaded(&self, bytes: usize) {
        let mut state = self.state();
        if !state.frozen {
            state.uploaded = state.uploaded.saturating_add(bytes as u64);
        }
    }

    fn downloaded(&self, bytes: usize) {
        let mut state = self.state();
        if !state.frozen {
            state.downloaded = state.downloaded.saturating_add(bytes as u64);
        }
    }

    pub(super) fn snapshot(&self) -> TransferSnapshot {
        self.state().snapshot(Instant::now())
    }

    pub(super) fn freeze(&self) -> TransferSnapshot {
        let mut state = self.state();
        let now = Instant::now();
        if let Some(started) = state.started.take() {
            state.elapsed += now.saturating_duration_since(started);
        }
        state.frozen = true;
        state.active = 0;
        state.snapshot(now)
    }

    pub(super) fn is_frozen(&self) -> bool {
        self.state().frozen
    }
}

#[derive(Debug)]
pub(super) struct TransferActivity(TransferMeter);

impl Drop for TransferActivity {
    fn drop(&mut self) {
        self.0.state().end(Instant::now());
    }
}

const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

struct UploadStream {
    remaining: Bytes,
    meter: TransferMeter,
    activity: Option<TransferActivity>,
}

impl Stream for UploadStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.remaining.is_empty() {
            self.activity.take();
            return Poll::Ready(None);
        }
        // A peer can respond before its request body has finished. Keep upload activity
        // independently alive from the first consumed chunk through EOF/drop.
        if self.activity.is_none() {
            self.activity = Some(self.meter.begin());
        }
        let length = self.remaining.len().min(UPLOAD_CHUNK_BYTES);
        let chunk = self.remaining.split_to(length);
        self.meter.uploaded(length);
        if self.remaining.is_empty() {
            self.activity.take();
        }
        Poll::Ready(Some(Ok(chunk)))
    }
}

/// Only the sync transport uses this wrapper; request construction and validation stay in
/// the existing executors. Known body lengths are preserved when installing the stream.
#[derive(Clone)]
pub struct SyncHttpClient {
    inner: reqwest::Client,
    meter: TransferMeter,
}

impl SyncHttpClient {
    pub(super) fn new(inner: reqwest::Client, meter: TransferMeter) -> Self {
        Self { inner, meter }
    }

    pub fn post(&self, url: impl reqwest::IntoUrl) -> SyncRequestBuilder {
        SyncRequestBuilder {
            inner: self.inner.post(url),
            meter: self.meter.clone(),
        }
    }

    pub fn get(&self, url: impl reqwest::IntoUrl) -> SyncRequestBuilder {
        SyncRequestBuilder {
            inner: self.inner.get(url),
            meter: self.meter.clone(),
        }
    }
}

pub struct SyncRequestBuilder {
    inner: reqwest::RequestBuilder,
    meter: TransferMeter,
}

impl SyncRequestBuilder {
    pub fn header(mut self, name: &'static str, value: impl AsRef<str>) -> Self {
        self.inner = self.inner.header(name, value.as_ref());
        self
    }

    pub fn body(mut self, body: Vec<u8>) -> Self {
        let length = body.len();
        self.inner = self
            .inner
            .header(reqwest::header::CONTENT_LENGTH, length)
            .body(reqwest::Body::wrap_stream(UploadStream {
                remaining: Bytes::from(body),
                meter: self.meter.clone(),
                activity: None,
            }));
        self
    }

    pub async fn send(self) -> Result<SyncResponse, reqwest::Error> {
        let activity = self.meter.begin();
        let response = self.inner.send().await?;
        Ok(SyncResponse {
            inner: response,
            meter: self.meter,
            activity,
        })
    }
}

pub struct SyncResponse {
    inner: reqwest::Response,
    meter: TransferMeter,
    activity: TransferActivity,
}

impl SyncResponse {
    pub fn status(&self) -> reqwest::StatusCode {
        self.inner.status()
    }
    pub fn content_length(&self) -> Option<u64> {
        self.inner.content_length()
    }
    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        self.inner.headers()
    }

    pub fn bytes_stream(self) -> DownloadStream {
        let remaining = self.inner.content_length();
        DownloadStream {
            inner: self.inner.bytes_stream().boxed(),
            meter: self.meter,
            activity: (remaining != Some(0)).then_some(self.activity),
            remaining,
        }
    }
}

pub struct DownloadStream {
    inner: BoxStream<'static, Result<Bytes, reqwest::Error>>,
    meter: TransferMeter,
    activity: Option<TransferActivity>,
    remaining: Option<u64>,
}

impl Stream for DownloadStream {
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = self.inner.as_mut().poll_next(cx);
        if let Poll::Ready(chunk) = &result {
            if let Some(Ok(bytes)) = chunk {
                self.meter.downloaded(bytes.len());
                if let Some(remaining) = &mut self.remaining {
                    *remaining = remaining.saturating_sub(bytes.len() as u64);
                }
                // Exclude parsing after a known-length body's last chunk. Decompressed or
                // chunked bodies keep their activity until the transport reports EOF.
                if self.remaining == Some(0) {
                    self.activity.take();
                }
            } else {
                self.activity.take();
            }
        }
        result
    }
}

type RawWebSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransferFrame {
    #[serde(rename = "type")]
    kind: String,
    nonce: Option<String>,
    session_id: Option<u64>,
    attempt_id: Option<u64>,
    phase: Option<String>,
}

impl TransferFrame {
    fn expected_response(&self) -> Option<String> {
        match self.kind.as_str() {
            "VERSION_CHECK" => Some("VERSION_ACK".into()),
            "SYNC_MANIFEST_REQUEST" => Some("SYNC_MANIFEST_RESULT".into()),
            "SYNC_TOPIC_DIFF_REQUEST" => Some("SYNC_TOPIC_DIFF_RESULT".into()),
            "SYNC_MESSAGE_DIFF_REQUEST" => Some("SYNC_MESSAGE_DIFF_RESULT".into()),
            "PHASE_COMPLETED" => self.final_ack_key(),
            _ => None,
        }
    }

    fn final_ack_key(&self) -> Option<String> {
        Some(format!(
            "PHASE_ACK:{}:{}:{}:{}",
            self.session_id?,
            self.attempt_id?,
            self.phase.as_deref()?,
            self.nonce.as_deref()?
        ))
    }

    fn response_key(&self) -> Option<String> {
        match self.kind.as_str() {
            "PHASE_ACK" => self.final_ack_key(),
            _ => Some(self.kind.clone()),
        }
    }
}

#[derive(Debug)]
pub(super) struct SyncWebSocket {
    inner: RawWebSocket,
    meter: TransferMeter,
    pending: HashMap<String, TransferActivity>,
}

async fn send_websocket_payload<S>(
    socket: &mut S,
    message: Message,
    meter: &TransferMeter,
) -> Result<Option<(String, TransferActivity)>, S::Error>
where
    S: futures_util::Sink<Message> + Unpin,
{
    use futures_util::SinkExt;
    let transfer = match &message {
        Message::Text(text) => Some((
            text.len(),
            serde_json::from_str::<TransferFrame>(text)
                .ok()
                .and_then(|frame| frame.expected_response()),
        )),
        _ => None,
    };
    let activity = transfer.as_ref().map(|_| meter.begin());
    socket.feed(message).await?;
    // feed has handed this frame to the transport. A subsequent flush failure must
    // retain those accepted bytes, just as an HTTP body remains counted after a failure.
    if let Some((length, _)) = &transfer {
        meter.uploaded(*length);
    }
    socket.flush().await?;
    Ok(match (transfer, activity) {
        (Some((_, Some(response))), Some(activity)) => Some((response, activity)),
        _ => None,
    })
}

impl SyncWebSocket {
    pub(super) fn new(inner: RawWebSocket, meter: TransferMeter) -> Self {
        Self {
            inner,
            meter,
            pending: HashMap::new(),
        }
    }

    pub(super) async fn send(
        &mut self,
        message: Message,
    ) -> Result<(), tokio_tungstenite::tungstenite::Error> {
        if let Some((response, activity)) =
            send_websocket_payload(&mut self.inner, message, &self.meter).await?
        {
            self.pending.insert(response, activity);
        }
        Ok(())
    }

    pub(super) async fn next(
        &mut self,
    ) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
        let message = self.inner.next().await;
        match &message {
            Some(Ok(Message::Text(text))) => {
                if let Ok(frame) = serde_json::from_str::<TransferFrame>(text) {
                    if frame.kind == "SYNC_ERROR" && !self.pending.is_empty() {
                        self.meter.downloaded(text.len());
                        self.pending.clear();
                    } else if let Some(key) = frame.response_key() {
                        if self.pending.contains_key(&key) {
                            self.meter.downloaded(text.len());
                            self.pending.remove(&key);
                        }
                    }
                }
                // Diagnostics, unsolicited phase notifications, stale and malformed replies
                // have no owned request interval. Forward them unchanged without counting them.
            }
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => self.pending.clear(),
            _ => {}
        }
        message
    }

    pub(super) fn clear_pending_transfer(&mut self) {
        self.pending.clear();
    }

    pub(super) async fn close(
        &mut self,
        frame: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
    ) -> Result<(), tokio_tungstenite::tungstenite::Error> {
        self.pending.clear();
        self.inner.close(frame).await
    }
}
