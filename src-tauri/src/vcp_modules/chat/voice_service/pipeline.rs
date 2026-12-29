//! Bounded segment prefetch; native playback never backpressures an HTTP body.
use super::{
    audio_codec::{MAX_PCM_BYTES, PCM_PACKET_BYTES},
    network::CANCELLED,
};
use std::{
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

const PREFETCH_SEGMENTS: usize = 6;

#[derive(Default)]
struct SegmentState {
    pcm: Vec<u8>,
    cursor: usize,
    finished: bool,
}

/// One continuous allocation avoids an allocation/queue entry for every tiny
/// SSE delta. The cap measures the complete segment, including consumed bytes.
#[derive(Default)]
pub(super) struct SegmentBuffer {
    state: Mutex<SegmentState>,
    changed: Notify,
}

impl SegmentBuffer {
    pub(super) fn push(&self, pcm: Vec<u8>) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|error| error.to_string())?;
        if state.finished || !pcm.len().is_multiple_of(2) {
            return Err("语音分段的 PCM 数据无效。".into());
        }
        if state.pcm.len().saturating_add(pcm.len()) > MAX_PCM_BYTES {
            return Err("语音分段超过音频大小限制。".into());
        }
        if state.pcm.is_empty() {
            state.pcm = pcm;
        } else {
            state.pcm.extend_from_slice(&pcm);
        }
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<(), String> {
        self.state
            .lock()
            .map_err(|error| error.to_string())?
            .finished = true;
        self.changed.notify_one();
        Ok(())
    }

    fn ensure_finished(&self) -> Result<(), String> {
        if self
            .state
            .lock()
            .map_err(|error| error.to_string())?
            .finished
        {
            Ok(())
        } else {
            Err("语音分段准备结束，但未确认音频完整。".into())
        }
    }

    /// The streaming collector itself is the cache source. Only the final WAV
    /// container is copied; network does not retain another complete PCM body.
    pub(super) async fn wav(
        self: &Arc<Self>,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, String> {
        let segment = self.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(CANCELLED.into());
            }
            let state = segment.state.lock().map_err(|error| error.to_string())?;
            if !state.finished {
                return Err("语音分段尚未完整接收。".into());
            }
            let wav = super::audio_codec::pcm_wav(&state.pcm)?;
            if cancel.is_cancelled() {
                return Err(CANCELLED.into());
            }
            Ok(wav)
        })
        .await
        .map_err(|_| "语音缓存封装任务失败。".to_string())?
    }

    async fn next(&self, cancel: &CancellationToken) -> Result<Option<Vec<u8>>, String> {
        loop {
            if cancel.is_cancelled() {
                return Err(CANCELLED.into());
            }
            let notified = self.changed.notified();
            {
                let mut state = self.state.lock().map_err(|error| error.to_string())?;
                if state.cursor < state.pcm.len() {
                    let end = (state.cursor + PCM_PACKET_BYTES).min(state.pcm.len());
                    let packet = state.pcm[state.cursor..end].to_vec();
                    state.cursor = end;
                    return Ok(Some(packet));
                }
                if state.finished {
                    return Ok(None);
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CANCELLED.into()),
                _ = notified => {},
            }
        }
    }
}

pub(super) trait SegmentSource {
    type Piece;
    /// The chat message owning the piece most recently returned by next().
    fn message_id(&self) -> Option<&str> {
        None
    }
    fn next(
        &mut self,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<Option<Self::Piece>, String>> + Send;
}

pub(super) trait PacketConsumer {
    fn mark_message(&mut self, _message_id: String) {}

    fn append(
        &mut self,
        pcm: Vec<u8>,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Confirms the preceding segment is complete, not that it has played.
    fn end_segment(
        &mut self,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

/// There is one HTTP producer and one native consumer. A permit is acquired
/// before reading the next text piece or touching its cache/network, so the budget
/// includes a segment which is still being synthesized. The prepare owner must
/// finish its buffer once the complete audio has been received and validated.
pub(super) async fn run<S, P, F, C>(
    cancel: &CancellationToken,
    mut source: S,
    mut prepare: P,
    consumer: &mut C,
) -> Result<(), String>
where
    S: SegmentSource,
    P: FnMut(S::Piece, Arc<SegmentBuffer>, CancellationToken) -> F,
    F: Future<Output = Result<(), String>>,
    C: PacketConsumer,
{
    let local = cancel.child_token();
    let (sender, mut receiver) = mpsc::channel(PREFETCH_SEGMENTS);
    let produce = async {
        let result: Result<(), String> = async {
            loop {
                let permit = tokio::select! {
                    biased;
                    _ = local.cancelled() => return Err(CANCELLED.into()),
                    permit = sender.reserve() => permit.map_err(|_| CANCELLED.to_string())?,
                };
                let Some(piece) = source.next(&local).await? else {
                    return Ok(());
                };
                let segment = Arc::new(SegmentBuffer::default());
                permit.send((source.message_id().map(str::to_owned), segment.clone()));
                // Do not select/drop prepare: cache IO and decode workers own
                // their cancellation and must be awaited to actual completion.
                prepare(piece, segment.clone(), local.clone()).await?;
                segment.ensure_finished()?;
            }
        }
        .await;
        drop(sender);
        if result.is_err() {
            local.cancel();
        }
        result
    };
    let consume = async {
        let result: Result<(), String> = async {
            let mut last_message = None;
            loop {
                let segment = tokio::select! {
                    biased;
                    _ = local.cancelled() => return Err(CANCELLED.into()),
                    segment = receiver.recv() => segment,
                };
                let Some((mut message, segment)) = segment else {
                    return Ok(());
                };
                while let Some(pcm) = segment.next(&local).await? {
                    if let Some(id) = message
                        .take()
                        .filter(|id| Some(id) != last_message.as_ref())
                    {
                        consumer.mark_message(id.clone());
                        last_message = Some(id);
                    }
                    consumer.append(pcm, &local).await?;
                }
                consumer.end_segment(&local).await?;
            }
        }
        .await;
        if result.is_err() {
            local.cancel();
        }
        result
    };
    // Both sides finish their cleanup even when one side fails. Internal failure
    // cancels only this child token; the caller still reports the original error.
    let (produced, consumed) = tokio::join!(produce, consume);
    for result in [&produced, &consumed] {
        if let Err(error) = result {
            if error != CANCELLED {
                return Err(error.clone());
            }
        }
    }
    produced.and(consumed)
}
