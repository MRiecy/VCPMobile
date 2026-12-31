//! Wire-speed streaming `POST /hub/bulk/messages` consumer.
//!
//! Architecture:
//!   reqwest `bytes_stream()`
//!     -> bounded `mpsc::channel(16)` of raw `Bytes`
//!     -> off-runtime `spawn_blocking` incremental `zstd::stream::raw::Decoder` (128 KiB buffer)
//!        + NDJSON parser folding small topics (`<= batch_size`) into `WholeTopic`
//!     -> bounded `tokio::sync::mpsc::channel` (backpressure)
//!     -> coalesced SQLite turbo writer using a persistent `rusqlite::Connection`
//!        serialized through `DbState::write_coordinator().acquire_lease("hub.bulk")`
//!        with `prepare_cached` + multi-row chunked `INSERT ... RETURNING` (`2,500` rows/tx,
//!        up to `100` small topics/tx, ZERO `render_cache` pre-compilation, topic-level
//!        crash resumability & ~100ms throttled progress events).

use super::apply::{
    is_forward_revision_reset, is_stale_revision, normalized_message_hash,
    resolve_cas_attachments_for_batch, ResolvedCasAttachment,
};
use super::client::HubClient;
use super::outbox::current_destructive_outbox_epoch;
use super::types::{
    clamp_loaded_ranges, merge_loaded_ranges, parse_loaded_ranges, serialize_loaded_ranges,
    HubAttachmentDto, HubBulkFrame, HubBulkProgress, HubBulkRequest, HubBulkStatus,
    HubBulkTopicTarget, HubLiveReferenceDto, HubMessageDto, LoadedRange,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::infra::utils::{is_valid_cas_hash, now_millis};
use crate::vcp_modules::persistence::db_health;
use crate::vcp_modules::topic_types::TopicKey;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use rusqlite::{params_from_iter, Connection, ToSql, Transaction, TransactionBehavior};
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio_util::sync::CancellationToken;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const DECOMPRESS_BUF_SIZE: usize = 128 * 1024;
const MAX_NDJSON_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Commit up to 2,500 rows (or 100 small topics) per SQLite transaction.
const DEFAULT_BULK_BATCH_SIZE: usize = 2_500;
const MAX_COALESCED_TOPICS: usize = 100;
const RAW_CHUNK_CHANNEL_CAPACITY: usize = 16;
const BULK_CHANNEL_CAPACITY: usize = 8;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const SQLITE_MAX_PARAMS: usize = 999;
const MAX_BULK_STALE_RESTARTS: usize = 2;

#[derive(Debug)]
struct WholeTopicBatch {
    key: TopicKey,
    messages: Vec<HubMessageDto>,
    incremental: bool,
    deleted_ids: Vec<String>,
    range_start: Option<i64>,
    range_end: Option<i64>,
    history_revision: String,
    remote_msg_count: i64,
    topic_seq: i64,
}

#[derive(Debug)]
enum BulkWriteItem {
    TopicStart {
        key: TopicKey,
    },
    Messages {
        key: TopicKey,
        messages: Vec<HubMessageDto>,
    },
    TopicEnd {
        key: TopicKey,
        messages: Vec<HubMessageDto>,
        incremental: bool,
        deleted_ids: Vec<String>,
        snapshot_msg_ids: Option<HashSet<String>>,
        range_start: Option<i64>,
        range_end: Option<i64>,
        history_revision: String,
        remote_msg_count: i64,
        topic_seq: i64,
    },
    /// Small topic (`<= batch_size` messages, no intermediate flush) folded into one item
    /// so consecutive small topics coalesce into a single SQLite transaction.
    WholeTopic(WholeTopicBatch),
}

/// Query SQLite (`<1ms`) for live synced topics behind their causal watermark
/// (`last_synced_seq < remote_change_seq`, or non-empty topics with `last_synced_seq == 0`).
/// Passes each topic's `last_synced_seq` directly as `since_seq` (`0` = full delta from zero,
/// `> 0` = incremental delta since watermark).
pub async fn find_pending_bulk_topics(
    pool: &SqlitePool,
    filter_keys: Option<&[TopicKey]>,
) -> Result<Vec<HubBulkTopicTarget>, String> {
    let rows = sqlx::query(
        "SELECT owner_type, owner_id, topic_id, remote_msg_count, remote_change_seq, last_synced_seq
         FROM topics
         WHERE deleted_at IS NULL
           AND is_archived = 0
           AND remote_msg_count IS NOT NULL
           AND (
             last_synced_seq < remote_change_seq
             OR (remote_msg_count > 0 AND last_synced_seq = 0)
           )
         ORDER BY remote_last_message_at DESC, owner_type, owner_id, topic_id",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("查询待缓存话题失败: {e}"))?;

    let filter_set: Option<std::collections::HashSet<&TopicKey>> =
        filter_keys.map(|keys| keys.iter().collect());

    let mut pending = Vec::new();
    for row in rows {
        let owner_type: String = row.try_get("owner_type").map_err(|e| e.to_string())?;
        let owner_id: String = row.try_get("owner_id").map_err(|e| e.to_string())?;
        let topic_id: String = row.try_get("topic_id").map_err(|e| e.to_string())?;
        let key = TopicKey::new(&owner_type, &owner_id, &topic_id);
        if let Some(ref set) = filter_set {
            if !set.contains(&key) {
                continue;
            }
        }
        let last_synced_seq: i64 = row.try_get("last_synced_seq").map_err(|e| e.to_string())?;
        pending.push(HubBulkTopicTarget {
            owner_type,
            owner_id,
            topic_id,
            since_seq: Some(last_synced_seq.max(0)),
        });
    }
    Ok(pending)
}

/// Incremental stream decoder: auto-detects raw zstd magic (`0x28 0xB5 0x2F 0xFD`)
/// vs plain NDJSON and yields complete lines without buffering the entire stream.
enum StreamMode {
    Undecided(Vec<u8>),
    Zstd(zstd::stream::raw::Decoder<'static>),
    Plain,
}

struct StreamingNdjsonDecoder {
    mode: StreamMode,
    zstd_frame_remaining: usize,
    out_buf: Vec<u8>,
    line_buf: Vec<u8>,
}

impl StreamingNdjsonDecoder {
    fn new() -> Self {
        Self {
            mode: StreamMode::Undecided(Vec::with_capacity(4)),
            zstd_frame_remaining: 0,
            out_buf: vec![0u8; DECOMPRESS_BUF_SIZE],
            line_buf: Vec::with_capacity(8192),
        }
    }

    fn push_chunk(
        &mut self,
        chunk: &[u8],
        on_line: &mut impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        if chunk.is_empty() {
            return Ok(());
        }
        let pending_initial: Option<Vec<u8>> = match &mut self.mode {
            StreamMode::Undecided(buf) => {
                buf.extend_from_slice(chunk);
                if buf.len() < 4 {
                    return Ok(());
                }
                let data = std::mem::take(buf);
                if data[..4] == ZSTD_MAGIC {
                    let decoder = zstd::stream::raw::Decoder::new()
                        .map_err(|e| format!("初始化 zstd 流解码器失败: {e}"))?;
                    self.mode = StreamMode::Zstd(decoder);
                    self.zstd_frame_remaining = 1;
                } else {
                    self.mode = StreamMode::Plain;
                }
                Some(data)
            }
            _ => None,
        };

        let input = pending_initial.as_deref().unwrap_or(chunk);
        self.process_bytes(input, on_line)
    }

    fn finish(
        &mut self,
        on_line: &mut impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        // Flush any <4 byte plain trailing buffer
        let leftover = match &mut self.mode {
            StreamMode::Undecided(buf) if !buf.is_empty() => {
                let data = std::mem::take(buf);
                self.mode = StreamMode::Plain;
                Some(data)
            }
            _ => None,
        };
        if let Some(data) = leftover {
            self.process_bytes(&data, on_line)?;
        }

        if let StreamMode::Zstd(decoder) = &mut self.mode {
            use zstd::stream::raw::Operation;
            // Only drain buffered output if the current frame has not already completed
            // (`zstd_frame_remaining == 0`). Calling `run_on_buffers(&[], ...)` after a
            // completed frame starts expecting a new frame header and returns non-zero remaining.
            while self.zstd_frame_remaining != 0 {
                let status = decoder
                    .run_on_buffers(&[], &mut self.out_buf)
                    .map_err(|e| format!("zstd 流尾部解码失败: {e}"))?;
                if status.bytes_written > 0 {
                    self.zstd_frame_remaining = status.remaining;
                    feed_lines(
                        &mut self.line_buf,
                        &self.out_buf[..status.bytes_written],
                        on_line,
                    )?;
                } else {
                    break;
                }
            }
            if self.zstd_frame_remaining != 0 {
                return Err("zstd 批量流在帧结束前被截断".to_string());
            }
        }

        if !self.line_buf.is_empty() {
            let line = trim_cr(&self.line_buf);
            if !line.is_empty() {
                on_line(line)?;
            }
            self.line_buf.clear();
        }
        Ok(())
    }

    fn process_bytes(
        &mut self,
        input: &[u8],
        on_line: &mut impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        match &mut self.mode {
            StreamMode::Plain => feed_lines(&mut self.line_buf, input, on_line),
            StreamMode::Zstd(decoder) => {
                use zstd::stream::raw::Operation;
                let mut offset = 0usize;
                while offset < input.len() {
                    let status = decoder
                        .run_on_buffers(&input[offset..], &mut self.out_buf)
                        .map_err(|e| format!("zstd 流解压失败: {e}"))?;
                    offset += status.bytes_read;
                    self.zstd_frame_remaining = status.remaining;
                    if status.bytes_written > 0 {
                        feed_lines(
                            &mut self.line_buf,
                            &self.out_buf[..status.bytes_written],
                            on_line,
                        )?;
                    }
                    if status.remaining == 0 && offset < input.len() {
                        // Support concatenated zstd frames transparently.
                        decoder
                            .reinit()
                            .map_err(|e| format!("重置 zstd 帧解码器失败: {e}"))?;
                    } else if status.bytes_read == 0 && status.bytes_written == 0 {
                        break;
                    }
                }
                Ok(())
            }
            StreamMode::Undecided(_) => Ok(()),
        }
    }
}

fn trim_cr(slice: &[u8]) -> &[u8] {
    slice.strip_suffix(b"\r").unwrap_or(slice)
}

fn feed_lines(
    line_buf: &mut Vec<u8>,
    bytes: &[u8],
    on_line: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let segment = &bytes[start..idx];
            if line_buf.is_empty() {
                let trimmed = trim_cr(segment);
                if !trimmed.is_empty() {
                    on_line(trimmed)?;
                }
            } else {
                if line_buf.len() + segment.len() > MAX_NDJSON_LINE_BYTES {
                    return Err("Bulk NDJSON 单行超出 32 MiB 上限".to_string());
                }
                line_buf.extend_from_slice(segment);
                let trimmed = trim_cr(line_buf);
                if !trimmed.is_empty() {
                    on_line(trimmed)?;
                }
                line_buf.clear();
            }
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        let tail = &bytes[start..];
        if line_buf.len() + tail.len() > MAX_NDJSON_LINE_BYTES {
            return Err("Bulk NDJSON 单行超出 32 MiB 上限".to_string());
        }
        line_buf.extend_from_slice(tail);
    }
    Ok(())
}

/// Run a streaming bulk cache job against `POST /hub/bulk/messages`.
#[allow(clippy::too_many_arguments)]
pub async fn run_bulk_cache<F, C>(
    db: DbState,
    client: HubClient,
    attachments_root: Option<PathBuf>,
    filter_keys: Option<Vec<TopicKey>>,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: F,
    on_topic_committed: C,
) -> Result<HubBulkProgress, String>
where
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
    C: Fn(&TopicKey, bool) + Send + Sync + 'static,
{
    let on_progress = Arc::new(on_progress);
    let on_topic_committed = Arc::new(on_topic_committed);
    for attempt in 0..=MAX_BULK_STALE_RESTARTS {
        let targets = find_pending_bulk_topics(&db.pool, filter_keys.as_deref()).await?;
        let total_topics = targets.len();
        {
            let mut p = progress_state.write().await;
            *p = HubBulkProgress {
                status: if total_topics == 0 {
                    HubBulkStatus::Completed
                } else {
                    HubBulkStatus::Running
                },
                completed_topics: 0,
                total_topics,
                synced_messages: 0,
                current_topic_id: None,
                last_error: None,
            };
            on_progress(&p);
        }

        if total_topics == 0 {
            return Ok(progress_state.read().await.clone());
        }

        let epoch_before = current_destructive_outbox_epoch();
        let request = HubBulkRequest {
            mode: "topics".to_string(),
            topics: Some(targets),
        };
        let response = match tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let mut p = progress_state.write().await;
                p.status = HubBulkStatus::Cancelled;
                on_progress(&p);
                return Ok(p.clone());
            }
            res = client.bulk_messages_stream(&request) => res,
        } {
            Ok(resp) => resp,
            Err(error) => {
                let msg = error.to_string();
                let mut p = progress_state.write().await;
                p.status = HubBulkStatus::Error;
                p.last_error = Some(msg.clone());
                on_progress(&p);
                return Err(msg);
            }
        };

        let byte_stream = response
            .bytes_stream()
            .map(|res| res.map_err(|e| format!("读取 bulk 响应流失败: {e}")));

        let cb = on_progress.clone();
        let commit_cb = on_topic_committed.clone();
        let (prog, stale_epoch) = run_bulk_from_byte_stream_inner(
            db.clone(),
            attachments_root.clone(),
            byte_stream,
            DEFAULT_BULK_BATCH_SIZE,
            Some(epoch_before),
            cancel.clone(),
            progress_state.clone(),
            cb,
            commit_cb,
        )
        .await?;
        if !stale_epoch || cancel.is_cancelled() || attempt == MAX_BULK_STALE_RESTARTS {
            return Ok(prog);
        }
        log::info!(
            "[HubBulk] Destructive outbox op occurred mid-stream; restarting remaining topics cleanly (attempt {})",
            attempt + 1
        );
    }
    Ok(progress_state.read().await.clone())
}

/// Core reusable streaming ingestion pipeline (tested directly with synthetic zstd streams).
#[cfg(test)]
pub(crate) async fn run_bulk_from_byte_stream<S, F>(
    db: DbState,
    attachments_root: Option<PathBuf>,
    byte_stream: S,
    batch_size: usize,
    expected_destructive_epoch: Option<u64>,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: F,
) -> Result<HubBulkProgress, String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin + Send + 'static,
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
{
    let (prog, _) = run_bulk_from_byte_stream_inner(
        db,
        attachments_root,
        byte_stream,
        batch_size,
        expected_destructive_epoch,
        cancel,
        progress_state,
        Arc::new(on_progress),
        Arc::new(|_: &TopicKey, _: bool| {}),
    )
    .await?;
    Ok(prog)
}

#[allow(clippy::too_many_arguments)]
async fn run_bulk_from_byte_stream_inner<S, F, C>(
    db: DbState,
    attachments_root: Option<PathBuf>,
    byte_stream: S,
    batch_size: usize,
    expected_destructive_epoch: Option<u64>,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: Arc<F>,
    on_topic_committed: Arc<C>,
) -> Result<(HubBulkProgress, bool), String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin + Send + 'static,
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
    C: Fn(&TopicKey, bool) + Send + Sync + 'static,
{
    let batch_size = batch_size.clamp(1, 5_000);
    let (raw_tx, raw_rx) = mpsc::channel::<Bytes>(RAW_CHUNK_CHANNEL_CAPACITY);
    let (tx, rx) = mpsc::channel::<BulkWriteItem>(BULK_CHANNEL_CAPACITY);
    let stale_abort = CancellationToken::new();

    // Stage 3: Batched SQLite writer task (persistent rusqlite connection + WriteCoordinator)
    let writer_db = db.clone();
    let writer_cancel = cancel.clone();
    let writer_stale = stale_abort.clone();
    let writer_progress = progress_state.clone();
    let writer_cb = on_progress.clone();
    let writer_commit_cb = on_topic_committed.clone();
    let writer_handle = tokio::spawn(async move {
        bulk_writer_loop(
            writer_db,
            attachments_root.as_deref(),
            rx,
            batch_size,
            expected_destructive_epoch,
            writer_cancel,
            writer_stale,
            writer_progress,
            writer_cb,
            writer_commit_cb,
        )
        .await
    });

    // Stage 2: Off-runtime zstd decode + NDJSON JSON parse task (keeps Tokio async workers free)
    let decode_cancel = cancel.clone();
    let decode_stale = stale_abort.clone();
    let decode_handle = tokio::task::spawn_blocking(move || {
        bulk_decode_blocking_loop(raw_rx, tx, batch_size, decode_cancel, decode_stale)
    });

    // Stage 1: Async network chunk feeder
    let feed_res = bulk_feed_raw_chunks(byte_stream, raw_tx, &cancel, &stale_abort).await;
    let decode_res = decode_handle
        .await
        .map_err(|e| format!("Bulk 解码任务崩溃: {e}"))?;
    let writer_res = writer_handle
        .await
        .map_err(|e| format!("Bulk SQLite 写任务崩溃: {e}"))?;

    if cancel.is_cancelled() {
        let mut p = progress_state.write().await;
        p.status = HubBulkStatus::Cancelled;
        p.current_topic_id = None;
        on_progress(&p);
        return Ok((p.clone(), false));
    }

    if stale_abort.is_cancelled() {
        let p = progress_state.read().await.clone();
        return Ok((p, true));
    }

    match (feed_res, decode_res, writer_res) {
        (Ok(()), Ok(()), Ok(stale_epoch)) => {
            if stale_epoch {
                let p = progress_state.read().await.clone();
                return Ok((p, true));
            }
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Completed;
            p.current_topic_id = None;
            p.last_error = None;
            on_progress(&p);
            Ok((p.clone(), false))
        }
        (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Error;
            p.current_topic_id = None;
            p.last_error = Some(err.clone());
            on_progress(&p);
            Err(err)
        }
    }
}

async fn bulk_feed_raw_chunks<S>(
    mut stream: S,
    raw_tx: mpsc::Sender<Bytes>,
    cancel: &CancellationToken,
    stale_abort: &CancellationToken,
) -> Result<(), String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin,
{
    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            _ = stale_abort.cancelled() => return Ok(()),
            item = stream.next() => item,
        };
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res?;
        if chunk.is_empty() {
            continue;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            _ = stale_abort.cancelled() => return Ok(()),
            send_res = raw_tx.send(chunk) => {
                if send_res.is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

struct DecoderTopicState {
    current_topic: Option<TopicKey>,
    current_incremental: bool,
    had_intermediate_batches: bool,
    streamed_msg_ids: HashSet<String>,
    pending_msgs: Vec<HubMessageDto>,
    batch_size: usize,
}

impl DecoderTopicState {
    fn new(batch_size: usize) -> Self {
        Self {
            current_topic: None,
            current_incremental: false,
            had_intermediate_batches: false,
            streamed_msg_ids: HashSet::new(),
            pending_msgs: Vec::with_capacity(batch_size.min(4096)),
            batch_size,
        }
    }

    fn take_pending_keeping_capacity(&mut self) -> Vec<HubMessageDto> {
        if self.pending_msgs.is_empty() {
            Vec::new()
        } else {
            std::mem::replace(
                &mut self.pending_msgs,
                Vec::with_capacity(self.batch_size.min(4096)),
            )
        }
    }
}

fn bulk_decode_blocking_loop(
    mut raw_rx: mpsc::Receiver<Bytes>,
    tx: mpsc::Sender<BulkWriteItem>,
    batch_size: usize,
    cancel: CancellationToken,
    stale_abort: CancellationToken,
) -> Result<(), String> {
    let mut decoder = StreamingNdjsonDecoder::new();
    let mut state = DecoderTopicState::new(batch_size);
    let mut outgoing: Vec<BulkWriteItem> = Vec::with_capacity(8);

    while let Some(chunk) = raw_rx.blocking_recv() {
        if cancel.is_cancelled() || stale_abort.is_cancelled() {
            return Ok(());
        }
        decoder.push_chunk(&chunk, &mut |line| {
            handle_bulk_frame_line(line, &mut state, &mut outgoing)
        })?;
        for item in outgoing.drain(..) {
            if cancel.is_cancelled() || stale_abort.is_cancelled() {
                return Ok(());
            }
            if tx.blocking_send(item).is_err() {
                return if stale_abort.is_cancelled() {
                    Ok(())
                } else {
                    Err("Bulk SQLite 写通道已提前关闭".to_string())
                };
            }
        }
    }

    if cancel.is_cancelled() || stale_abort.is_cancelled() {
        return Ok(());
    }

    decoder.finish(&mut |line| handle_bulk_frame_line(line, &mut state, &mut outgoing))?;
    for item in outgoing.drain(..) {
        if cancel.is_cancelled() || stale_abort.is_cancelled() {
            return Ok(());
        }
        if tx.blocking_send(item).is_err() {
            return if stale_abort.is_cancelled() {
                Ok(())
            } else {
                Err("Bulk SQLite 写通道已提前关闭".to_string())
            };
        }
    }

    if let Some(unfinished) = state.current_topic {
        return Err(format!(
            "Bulk 流提前结束：话题 {} 缺少 topic_end 帧",
            unfinished.topic_id
        ));
    }

    Ok(())
}

fn handle_bulk_frame_line(
    line: &[u8],
    state: &mut DecoderTopicState,
    outgoing: &mut Vec<BulkWriteItem>,
) -> Result<(), String> {
    let frame: HubBulkFrame = serde_json::from_slice(line)
        .map_err(|e| format!("解析 Bulk NDJSON 帧失败: {e}"))?;
    match frame {
        HubBulkFrame::TopicStart {
            owner_type,
            owner_id,
            topic_id,
            incremental,
        } => {
            // Defer emitting TopicStart until either batch_size is exceeded or TopicEnd arrives,
            // so small topics fold into a single `WholeTopic` item for multi-topic coalescing.
            state.pending_msgs.clear();
            state.streamed_msg_ids.clear();
            state.had_intermediate_batches = false;
            state.current_incremental = incremental;
            state.current_topic = Some(TopicKey::new(owner_type, owner_id, topic_id));
        }
        HubBulkFrame::Message(msg) => {
            if let Some(key) = state.current_topic.as_ref().cloned() {
                state.pending_msgs.push(msg);
                if state.pending_msgs.len() >= state.batch_size {
                    if !state.had_intermediate_batches {
                        state.had_intermediate_batches = true;
                        outgoing.push(BulkWriteItem::TopicStart { key: key.clone() });
                    }
                    let batch = state.take_pending_keeping_capacity();
                    if !state.current_incremental {
                        for m in &batch {
                            if !m.id.is_empty() {
                                state.streamed_msg_ids.insert(m.id.clone());
                            }
                        }
                    }
                    outgoing.push(BulkWriteItem::Messages {
                        key,
                        messages: batch,
                    });
                }
            }
        }
        HubBulkFrame::TopicEnd {
            owner_type,
            owner_id,
            topic_id,
            incremental,
            range_start,
            range_end,
            history_revision,
            remote_msg_count,
            topic_seq,
            deleted_ids,
        } => {
            let key = TopicKey::new(owner_type, owner_id, topic_id);
            let tail_batch = state.take_pending_keeping_capacity();
            let was_streamed = state.had_intermediate_batches;
            let effective_incremental = incremental || state.current_incremental;
            state.current_topic = None;
            state.current_incremental = false;
            state.had_intermediate_batches = false;
            if was_streamed {
                let snapshot_msg_ids = if !effective_incremental {
                    let mut ids = std::mem::take(&mut state.streamed_msg_ids);
                    for m in &tail_batch {
                        if !m.id.is_empty() {
                            ids.insert(m.id.clone());
                        }
                    }
                    Some(ids)
                } else {
                    state.streamed_msg_ids.clear();
                    None
                };
                outgoing.push(BulkWriteItem::TopicEnd {
                    key,
                    messages: tail_batch,
                    incremental: effective_incremental,
                    deleted_ids,
                    snapshot_msg_ids,
                    range_start,
                    range_end,
                    history_revision,
                    remote_msg_count,
                    topic_seq,
                });
            } else {
                state.streamed_msg_ids.clear();
                outgoing.push(BulkWriteItem::WholeTopic(WholeTopicBatch {
                    key,
                    messages: tail_batch,
                    incremental: effective_incremental,
                    deleted_ids,
                    range_start,
                    range_end,
                    history_revision,
                    remote_msg_count,
                    topic_seq,
                }));
            }
        }
    }
    Ok(())
}

// ============================================================================
// Turbo Persistent-rusqlite Bulk Writer (serialized via WriteCoordinator)
// ============================================================================

enum BulkRusqliteBatch {
    Messages {
        key: TopicKey,
        messages: Vec<HubMessageDto>,
        cas_map: HashMap<String, ResolvedCasAttachment>,
    },
    TopicEnd {
        key: TopicKey,
        messages: Vec<HubMessageDto>,
        cas_map: HashMap<String, ResolvedCasAttachment>,
        incremental: bool,
        deleted_ids: Vec<String>,
        snapshot_msg_ids: Option<HashSet<String>>,
        range_start: Option<i64>,
        range_end: Option<i64>,
        history_revision: String,
        remote_msg_count: i64,
        topic_seq: i64,
    },
    WholeTopics {
        topics: Vec<WholeTopicBatch>,
        cas_map: HashMap<String, ResolvedCasAttachment>,
    },
}

enum BulkTxOutcome {
    StaleEpoch,
    Committed(Vec<(TopicKey, bool)>),
}

struct RusqliteWorkerCommand {
    batch: BulkRusqliteBatch,
    expected_destructive_epoch: Option<u64>,
    reply: oneshot::Sender<Result<BulkTxOutcome, String>>,
}

struct PersistentBulkRusqliteWorker {
    cmd_tx: Option<std::sync::mpsc::SyncSender<RusqliteWorkerCommand>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl PersistentBulkRusqliteWorker {
    fn spawn(db_path: PathBuf) -> Result<Self, String> {
        db_health::ensure_writable()?;
        let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<RusqliteWorkerCommand>(1);
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let join = tokio::task::spawn_blocking(move || {
            let mut conn = match open_bulk_rusqlite_connection(&db_path) {
                Ok(c) => {
                    let _ = init_tx.send(Ok(()));
                    c
                }
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                    return;
                }
            };
            while let Ok(cmd) = cmd_rx.recv() {
                let res = execute_bulk_rusqlite_tx(
                    &mut conn,
                    cmd.batch,
                    cmd.expected_destructive_epoch,
                );
                let _ = cmd.reply.send(res);
            }
        });

        init_rx
            .recv()
            .map_err(|_| "初始化 Bulk rusqlite 连接线程失败".to_string())??;

        Ok(Self {
            cmd_tx: Some(cmd_tx),
            join: Some(join),
        })
    }

    async fn execute(
        &self,
        db: &DbState,
        batch: BulkRusqliteBatch,
        expected_destructive_epoch: Option<u64>,
    ) -> Result<BulkTxOutcome, String> {
        db_health::ensure_writable()?;
        let Some(tx_chan) = self.cmd_tx.as_ref() else {
            return Err("Bulk rusqlite 写线程已关闭".to_string());
        };
        let mut lease = db.write_coordinator().acquire_lease("hub.bulk").await;
        let started = Instant::now();
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx_chan
            .send(RusqliteWorkerCommand {
                batch,
                expected_destructive_epoch,
                reply: reply_tx,
            })
            .is_err()
        {
            lease.mark_outcome("channel_closed");
            return Err("Bulk rusqlite 写线程已退出".to_string());
        }
        let result = reply_rx
            .await
            .map_err(|_| "Bulk rusqlite 写事务未返回结果".to_string())?;
        let elapsed = started.elapsed();
        match &result {
            Ok(BulkTxOutcome::Committed(_)) => lease.finish("committed", elapsed),
            Ok(BulkTxOutcome::StaleEpoch) => lease.finish("stale_epoch", elapsed),
            Err(_) => lease.finish("failed", elapsed),
        }
        result
    }

    async fn shutdown(mut self) {
        self.cmd_tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

fn open_bulk_rusqlite_connection(db_path: &Path) -> Result<Connection, String> {
    let _scope = db_health::MainRusqliteScope::enter();
    db_health::ensure_writable()?;
    let conn = Connection::open(db_path)
        .map_err(|e| format!("打开 Bulk rusqlite 连接失败: {e}"))?;
    db_health::protect_rusqlite(&conn)
        .map_err(|e| format!("配置 Bulk rusqlite 健康保护失败: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("设置 busy_timeout 失败: {e}"))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = 1;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16384;",
    )
    .map_err(|e| format!("配置 Bulk rusqlite PRAGMA 失败: {e}"))?;
    Ok(conn)
}

fn execute_bulk_rusqlite_tx(
    conn: &mut Connection,
    batch: BulkRusqliteBatch,
    expected_destructive_epoch: Option<u64>,
) -> Result<BulkTxOutcome, String> {
    let _scope = db_health::MainRusqliteScope::enter();
    db_health::ensure_writable()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("启动 Bulk rusqlite 事务失败: {e}"))?;

    // MOB-G4: if a destructive Outbox op was enqueued or completed while this bulk
    // stream was in flight, skip writing stale batches so deleted rows cannot resurrect.
    if let Some(expected) = expected_destructive_epoch {
        if current_destructive_outbox_epoch() != expected {
            tx.commit()
                .map_err(|e| format!("提交 Bulk rusqlite 事务失败: {e}"))?;
            return Ok(BulkTxOutcome::StaleEpoch);
        }
    }

    let mut committed_topics: Vec<(TopicKey, bool)> = Vec::new();
    match batch {
        BulkRusqliteBatch::Messages {
            key,
            messages,
            cas_map,
        } => {
            if rusqlite_topic_live(&tx, &key)? {
                rusqlite_upsert_hub_messages(&tx, &key, &messages, &cas_map)?;
            }
        }
        BulkRusqliteBatch::TopicEnd {
            key,
            messages,
            cas_map,
            incremental,
            deleted_ids,
            snapshot_msg_ids,
            range_start,
            range_end,
            history_revision,
            remote_msg_count,
            topic_seq,
        } => {
            if let Some(history_reset) = rusqlite_finish_topic(
                &tx,
                &key,
                &messages,
                &cas_map,
                incremental,
                &deleted_ids,
                snapshot_msg_ids.as_ref(),
                range_start,
                range_end,
                &history_revision,
                remote_msg_count,
                topic_seq,
            )? {
                committed_topics.push((key, history_reset));
            }
        }
        BulkRusqliteBatch::WholeTopics { topics, cas_map } => {
            for topic in &topics {
                if let Some(history_reset) = rusqlite_finish_topic(
                    &tx,
                    &topic.key,
                    &topic.messages,
                    &cas_map,
                    topic.incremental,
                    &topic.deleted_ids,
                    None,
                    topic.range_start,
                    topic.range_end,
                    &topic.history_revision,
                    topic.remote_msg_count,
                    topic.topic_seq,
                )? {
                    committed_topics.push((topic.key.clone(), history_reset));
                }
            }
        }
    }

    tx.commit()
        .map_err(|e| format!("提交 Bulk rusqlite 事务失败: {e}"))?;
    Ok(BulkTxOutcome::Committed(committed_topics))
}

fn rusqlite_topic_live(tx: &Transaction<'_>, key: &TopicKey) -> Result<bool, String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM topics
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND deleted_at IS NULL
             )",
        )
        .map_err(|e| e.to_string())?;
    let live: i64 = stmt
        .query_row(
            rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(live != 0)
}

fn rusqlite_has_pending_destructive_outbox(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<bool, String> {
    let scope = format!("topic:{}:{}:{}", key.owner_type, key.owner_id, key.topic_id);
    let mut stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM offline_outbox
                 WHERE scope_key = ?1
                   AND op_type IN ('messages.truncate_after', 'topic.delete', 'topic.branch')
                   AND status IN ('pending', 'inflight', 'retry_wait')
             )",
        )
        .map_err(|e| e.to_string())?;
    let exists: i64 = stmt
        .query_row([&scope], |row| row.get(0))
        .map_err(|e| e.to_string())?;
    Ok(exists != 0)
}

fn rusqlite_pending_outbox_message_ids(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<HashSet<String>, String> {
    rusqlite_collect_pending_outbox_message_ids(tx, key, true)
}

fn rusqlite_pending_outbox_non_delete_message_ids(
    tx: &Transaction<'_>,
    key: &TopicKey,
) -> Result<HashSet<String>, String> {
    rusqlite_collect_pending_outbox_message_ids(tx, key, false)
}

fn rusqlite_collect_pending_outbox_message_ids(
    tx: &Transaction<'_>,
    key: &TopicKey,
    include_delete: bool,
) -> Result<HashSet<String>, String> {
    let scope = format!("topic:{}:{}:{}", key.owner_type, key.owner_id, key.topic_id);
    let sql = if include_delete {
        "SELECT op_type, target_id, payload_json FROM offline_outbox
         WHERE scope_key = ?1
           AND op_type IN ('message.patch', 'message.delete', 'attachment.set_hidden', 'attachment.delete', 'turn.append')
           AND status IN ('pending', 'inflight', 'retry_wait')"
    } else {
        "SELECT op_type, target_id, payload_json FROM offline_outbox
         WHERE scope_key = ?1
           AND op_type IN ('message.patch', 'attachment.set_hidden', 'attachment.delete', 'turn.append')
           AND status IN ('pending', 'inflight', 'retry_wait')"
    };
    let mut stmt = tx.prepare_cached(sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([&scope]).map_err(|e| e.to_string())?;
    let mut ids = HashSet::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let op_type: String = row.get(0).map_err(|e| e.to_string())?;
        let target_id: String = row.get(1).map_err(|e| e.to_string())?;
        if !target_id.is_empty() {
            ids.insert(target_id);
        }
        if op_type == "message.delete" || op_type == "turn.append" {
            let raw: String = row.get(2).map_err(|e| e.to_string())?;
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(arr) = val.get("msgIds").and_then(serde_json::Value::as_array) {
                    for id in arr.iter().filter_map(serde_json::Value::as_str) {
                        if !id.is_empty() {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(ids)
}

fn rusqlite_purge_remote_messages(tx: &Transaction<'_>, key: &TopicKey) -> Result<(), String> {
    let where_clause = "owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
         AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
         AND NOT EXISTS (
             SELECT 1 FROM active_generations ag
             WHERE ag.owner_type = messages.owner_type
               AND ag.owner_id = messages.owner_id
               AND ag.topic_id = messages.topic_id
               AND ag.msg_id = messages.msg_id
         )";

    for table in ["render_cache", "message_attachments", "message_live_references"] {
        let sql = format!(
            "DELETE FROM {table}
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND msg_id IN (SELECT msg_id FROM messages WHERE {where_clause})"
        );
        tx.prepare_cached(&sql)
            .map_err(|e| e.to_string())?
            .execute(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
            .map_err(|e| e.to_string())?;
    }

    let del_sql = format!("DELETE FROM messages WHERE {where_clause}");
    tx.prepare_cached(&del_sql)
        .map_err(|e| e.to_string())?
        .execute(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn rusqlite_delete_hub_messages_by_ids(
    tx: &Transaction<'_>,
    key: &TopicKey,
    msg_ids: &[String],
) -> Result<(), String> {
    if msg_ids.is_empty() {
        return Ok(());
    }
    let non_delete_shield = rusqlite_pending_outbox_non_delete_message_ids(tx, key)?;
    let filtered: Vec<&str> = msg_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !id.is_empty() && !non_delete_shield.contains(*id))
        .collect();
    if filtered.is_empty() {
        return Ok(());
    }

    for chunk in filtered.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "DELETE FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND msg_id IN ({placeholders})
               AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
               AND NOT EXISTS (
                   SELECT 1 FROM active_generations ag
                   WHERE ag.owner_type = messages.owner_type
                     AND ag.owner_id = messages.owner_id
                     AND ag.topic_id = messages.topic_id
                     AND ag.msg_id = messages.msg_id
               )"
        );
        let mut params: Vec<&str> = Vec::with_capacity(chunk.len() + 3);
        params.push(key.owner_type.as_str());
        params.push(key.owner_id.as_str());
        params.push(key.topic_id.as_str());
        params.extend_from_slice(chunk);
        tx.prepare_cached(&sql)
            .map_err(|e| e.to_string())?
            .execute(params_from_iter(params))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn rusqlite_prune_remote_messages_past_count(
    tx: &Transaction<'_>,
    key: &TopicKey,
    remote_count: i64,
) -> Result<(), String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT msg_id FROM messages
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)
               AND remote_ordinal >= ?4",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params![
            &key.owner_type,
            &key.owner_id,
            &key.topic_id,
            remote_count.max(0)
        ])
        .map_err(|e| e.to_string())?;
    let mut stale_ids = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        stale_ids.push(row.get::<_, String>(0).map_err(|e| e.to_string())?);
    }
    drop(rows);
    drop(stmt);
    rusqlite_delete_hub_messages_by_ids(tx, key, &stale_ids)
}

fn rusqlite_prune_remote_messages_not_in(
    tx: &Transaction<'_>,
    key: &TopicKey,
    keep_ids: &HashSet<&str>,
) -> Result<(), String> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT msg_id FROM messages
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3
               AND NOT (sync_origin = 'local' AND remote_ordinal IS NULL)",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
        .map_err(|e| e.to_string())?;
    let mut stale_ids = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        if !keep_ids.contains(id.as_str()) {
            stale_ids.push(id);
        }
    }
    drop(rows);
    drop(stmt);
    rusqlite_delete_hub_messages_by_ids(tx, key, &stale_ids)
}

#[allow(clippy::too_many_arguments)]
fn rusqlite_finish_topic(
    tx: &Transaction<'_>,
    key: &TopicKey,
    messages: &[HubMessageDto],
    cas_map: &HashMap<String, ResolvedCasAttachment>,
    incremental: bool,
    deleted_ids: &[String],
    snapshot_msg_ids: Option<&HashSet<String>>,
    range_start: Option<i64>,
    range_end: Option<i64>,
    history_revision: &str,
    remote_msg_count: i64,
    topic_seq: i64,
) -> Result<Option<bool>, String> {
    let mut topic_stmt = tx
        .prepare_cached(
            "SELECT loaded_ranges_json, last_synced_seq, COALESCE(remote_revision, '')
             FROM topics
             WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND deleted_at IS NULL",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = topic_stmt
        .query(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
        .map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let prev_ranges_json: String = row.get(0).map_err(|e| e.to_string())?;
    let prev_synced_seq: i64 = row.get(1).map_err(|e| e.to_string())?;
    let prev_revision: String = row.get(2).map_err(|e| e.to_string())?;
    drop(rows);
    drop(topic_stmt);

    let destructive_shielded = rusqlite_has_pending_destructive_outbox(tx, key)?;
    if destructive_shielded {
        // Never advance ranges or last_synced_seq while a local truncate/delete/branch is pending.
        return Ok(None);
    }

    // Monotonic freshness guard: ignore stale in-flight bulk frames (older revision or
    // older topic_seq under the same revision) so pre-delete streams cannot resurrect rows.
    let forward_rev_reset = is_forward_revision_reset(Some(&prev_revision), history_revision);
    let stale_rev = is_stale_revision(Some(&prev_revision), history_revision);
    let stale_seq = !forward_rev_reset
        && prev_synced_seq > 0
        && topic_seq > 0
        && topic_seq < prev_synced_seq;
    if stale_rev || stale_seq {
        return Ok(None);
    }

    let remote_count = remote_msg_count.max(0);

    // Zero-flicker atomic reconciliation:
    // - Upsert incoming messages in-place (preserves hot `render_cache` for unchanged rows).
    // - Incremental mode: delete `deleted_ids` and enforce `remote_ordinal < remote_count`.
    // - Full snapshot mode (0 -> N or historyReset): prune only stale remote rows absent from
    //   the snapshot inside this same commit transaction (never blanking the topic at TopicStart).
    if !messages.is_empty() {
        rusqlite_upsert_hub_messages(tx, key, messages, cas_map)?;
    }
    if remote_count == 0 {
        rusqlite_purge_remote_messages(tx, key)?;
    } else if incremental {
        if !deleted_ids.is_empty() {
            rusqlite_delete_hub_messages_by_ids(tx, key, deleted_ids)?;
        }
        rusqlite_prune_remote_messages_past_count(tx, key, remote_count)?;
    } else if let Some(ids) = snapshot_msg_ids {
        let keep: HashSet<&str> = ids.iter().map(String::as_str).collect();
        rusqlite_prune_remote_messages_not_in(tx, key, &keep)?;
    } else {
        let keep: HashSet<&str> = messages
            .iter()
            .filter(|m| !m.id.is_empty())
            .map(|m| m.id.as_str())
            .collect();
        rusqlite_prune_remote_messages_not_in(tx, key, &keep)?;
    }

    let next_ranges = if remote_count == 0 {
        Vec::new()
    } else if incremental {
        // Pure watermark invariant: `incremental == true` only runs when `last_synced_seq > 0`
        // (complete coverage up to prior watermark) and `history_reset_seq <= since_seq`, so
        // applying all `change_seq > since_seq` changes yields complete `[0..remote_count - 1]`.
        let prev = parse_loaded_ranges(&prev_ranges_json);
        let merged = merge_loaded_ranges(prev, Some(LoadedRange(0, remote_count - 1)));
        clamp_loaded_ranges(merged, remote_count)
    } else {
        let added = match (range_start, range_end) {
            (Some(lo), Some(hi)) => Some(LoadedRange(lo.min(0), hi.max(remote_count - 1))),
            _ => Some(LoadedRange(0, remote_count - 1)),
        };
        clamp_loaded_ranges(merge_loaded_ranges(Vec::new(), added), remote_count)
    };
    let next_ranges_json = serialize_loaded_ranges(&next_ranges);
    let next_synced_seq = if incremental {
        prev_synced_seq.max(topic_seq.max(0))
    } else {
        topic_seq.max(0)
    };

    tx.prepare_cached(
        "UPDATE topics
         SET loaded_ranges_json = ?1,
             remote_msg_count = ?2,
             remote_revision = CASE WHEN ?3 <> '' THEN ?3 ELSE remote_revision END,
             remote_change_seq = MAX(remote_change_seq, ?4),
             last_synced_seq = ?5
         WHERE owner_type = ?6 AND owner_id = ?7 AND topic_id = ?8",
    )
    .map_err(|e| e.to_string())?
    .execute(rusqlite::params![
        &next_ranges_json,
        remote_count,
        history_revision,
        topic_seq.max(0),
        next_synced_seq,
        &key.owner_type,
        &key.owner_id,
        &key.topic_id
    ])
    .map_err(|e| e.to_string())?;

    rusqlite_recompute_topic_activity(tx, key)?;
    let history_reset = !incremental && forward_rev_reset;
    Ok(Some(history_reset))
}

fn rusqlite_recompute_topic_activity(tx: &Transaction<'_>, key: &TopicKey) -> Result<(), String> {
    tx.prepare_cached(
        "UPDATE topics
         SET
             msg_count = CASE
                 WHEN remote_msg_count IS NOT NULL THEN MAX(
                     0,
                     remote_msg_count
                     + COALESCE((
                         SELECT SUM(CASE WHEN m.sync_origin = 'local' AND m.remote_ordinal IS NULL AND m.deleted_at IS NULL THEN 1 ELSE 0 END)
                         FROM messages m
                         WHERE m.owner_type = topics.owner_type
                           AND m.owner_id = topics.owner_id
                           AND m.topic_id = topics.topic_id
                     ), 0)
                     - COALESCE((
                         SELECT SUM(CASE WHEN m.remote_ordinal IS NOT NULL AND m.deleted_at IS NOT NULL THEN 1 ELSE 0 END)
                         FROM messages m
                         WHERE m.owner_type = topics.owner_type
                           AND m.owner_id = topics.owner_id
                           AND m.topic_id = topics.topic_id
                     ), 0)
                 )
                 ELSE COALESCE((
                     SELECT COUNT(*)
                     FROM messages m
                     WHERE m.owner_type = topics.owner_type
                       AND m.owner_id = topics.owner_id
                       AND m.topic_id = topics.topic_id
                       AND m.deleted_at IS NULL
                 ), 0)
             END,
             last_message_updated_at = MAX(
                 COALESCE((
                     SELECT MAX(m.updated_at)
                     FROM messages m
                     WHERE m.owner_type = topics.owner_type
                       AND m.owner_id = topics.owner_id
                       AND m.topic_id = topics.topic_id
                       AND m.deleted_at IS NULL
                 ), 0),
                 remote_last_message_at
             )
         WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3",
    )
    .map_err(|e| e.to_string())?
    .execute(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
    .map_err(|e| format!("重算话题计数失败 ({}): {e}", key.topic_id))?;
    Ok(())
}

struct BulkExistingMsg {
    rowid: i64,
    content: String,
    content_hash: String,
    updated_at: i64,
    finish_reason: Option<String>,
    remote_ordinal: Option<i64>,
    deleted_at: Option<i64>,
}

#[derive(PartialEq, Eq)]
struct BulkAttTuple {
    order: i32,
    hash: String,
    display_name: String,
    src: String,
    status: String,
    hidden_in_context: bool,
}

#[derive(PartialEq, Eq)]
struct BulkRefTuple {
    order: i32,
    display_name: String,
    source_path: String,
    live_source: String,
    hidden_in_context: bool,
}

fn rusqlite_upsert_hub_messages(
    tx: &Transaction<'_>,
    key: &TopicKey,
    messages: &[HubMessageDto],
    cas_map: &HashMap<String, ResolvedCasAttachment>,
) -> Result<usize, String> {
    if messages.is_empty() {
        return Ok(0);
    }
    if rusqlite_has_pending_destructive_outbox(tx, key)? {
        return Ok(0);
    }
    let pending_msg_ids = rusqlite_pending_outbox_message_ids(tx, key)?;

    // 1. Active generations guard
    let mut active_gens = HashSet::new();
    {
        let mut stmt = tx
            .prepare_cached(
                "SELECT msg_id FROM active_generations
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params![&key.owner_type, &key.owner_id, &key.topic_id])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            active_gens.insert(row.get::<_, String>(0).map_err(|e| e.to_string())?);
        }
    }

    // 2. Prefetch existing rows (and skip child-table queries when existing_msgs is empty)
    let mut existing_msgs: HashMap<String, BulkExistingMsg> = HashMap::new();
    let msg_ids: Vec<&str> = messages
        .iter()
        .filter(|m| !m.id.is_empty())
        .map(|m| m.id.as_str())
        .collect();

    for chunk in msg_ids.chunks(400) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT msg_id, rowid, content, content_hash, updated_at, finish_reason, remote_ordinal, deleted_at
             FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id IN ({placeholders})"
        );
        let mut stmt = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
        let mut params: Vec<&str> = Vec::with_capacity(chunk.len() + 3);
        params.push(key.owner_type.as_str());
        params.push(key.owner_id.as_str());
        params.push(key.topic_id.as_str());
        params.extend_from_slice(chunk);
        let mut rows = stmt
            .query(params_from_iter(params))
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            existing_msgs.insert(
                id,
                BulkExistingMsg {
                    rowid: row.get(1).map_err(|e| e.to_string())?,
                    content: row.get(2).map_err(|e| e.to_string())?,
                    content_hash: row.get(3).map_err(|e| e.to_string())?,
                    updated_at: row.get(4).map_err(|e| e.to_string())?,
                    finish_reason: row.get(5).map_err(|e| e.to_string())?,
                    remote_ordinal: row.get(6).map_err(|e| e.to_string())?,
                    deleted_at: row.get(7).map_err(|e| e.to_string())?,
                },
            );
        }
    }

    let mut existing_atts: HashMap<String, Vec<BulkAttTuple>> = HashMap::new();
    let mut existing_refs: HashMap<String, Vec<BulkRefTuple>> = HashMap::new();
    if !existing_msgs.is_empty() {
        let existing_ids: Vec<&str> = existing_msgs.keys().map(String::as_str).collect();
        for chunk in existing_ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let mut params: Vec<&str> = Vec::with_capacity(chunk.len() + 3);
            params.push(key.owner_type.as_str());
            params.push(key.owner_id.as_str());
            params.push(key.topic_id.as_str());
            params.extend_from_slice(chunk);

            let asql = format!(
                "SELECT msg_id, attachment_order, hash, display_name, COALESCE(src, ''), COALESCE(status, ''), hidden_in_context
                 FROM message_attachments
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id IN ({placeholders})
                 ORDER BY msg_id, attachment_order ASC"
            );
            let mut astmt = tx.prepare_cached(&asql).map_err(|e| e.to_string())?;
            let mut arows = astmt
                .query(params_from_iter(params.iter().copied()))
                .map_err(|e| e.to_string())?;
            while let Some(row) = arows.next().map_err(|e| e.to_string())? {
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                existing_atts.entry(id).or_default().push(BulkAttTuple {
                    order: row.get(1).map_err(|e| e.to_string())?,
                    hash: row.get(2).map_err(|e| e.to_string())?,
                    display_name: row.get(3).map_err(|e| e.to_string())?,
                    src: row.get(4).map_err(|e| e.to_string())?,
                    status: row.get(5).map_err(|e| e.to_string())?,
                    hidden_in_context: row.get::<_, i64>(6).map_err(|e| e.to_string())? != 0,
                });
            }

            let rsql = format!(
                "SELECT msg_id, ref_order, display_name, source_path, live_source, hidden_in_context
                 FROM message_live_references
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id IN ({placeholders})
                 ORDER BY msg_id, ref_order ASC"
            );
            let mut rstmt = tx.prepare_cached(&rsql).map_err(|e| e.to_string())?;
            let mut rrows = rstmt
                .query(params_from_iter(params.iter().copied()))
                .map_err(|e| e.to_string())?;
            while let Some(row) = rrows.next().map_err(|e| e.to_string())? {
                let id: String = row.get(0).map_err(|e| e.to_string())?;
                existing_refs.entry(id).or_default().push(BulkRefTuple {
                    order: row.get(1).map_err(|e| e.to_string())?,
                    display_name: row.get(2).map_err(|e| e.to_string())?,
                    source_path: row.get(3).map_err(|e| e.to_string())?,
                    live_source: row.get(4).map_err(|e| e.to_string())?,
                    hidden_in_context: row.get::<_, i64>(5).map_err(|e| e.to_string())? != 0,
                });
            }
        }
    }

    let now = now_millis();
    let is_group = key.owner_type == "group";
    let group_id_val: Option<&str> = is_group.then_some(key.owner_id.as_str());

    struct MsgUpsertItem<'a> {
        msg: &'a HubMessageDto,
        content_hash: String,
        effective_updated_at: i64,
        speaker_agent_id: Option<&'a str>,
    }
    struct AttUpsertItem<'a> {
        msg_id: &'a str,
        order: i32,
        hash: String,
        display_name: &'a str,
        src: &'a str,
        status: &'a str,
        created_at: i64,
        hidden: i64,
    }
    struct RefUpsertItem<'a> {
        msg_id: &'a str,
        order: i32,
        display_name: &'a str,
        source_path: &'a str,
        live_source: &'a str,
        hidden: i64,
    }

    let mut msg_upserts: Vec<MsgUpsertItem<'_>> = Vec::with_capacity(messages.len());
    let mut render_cache_deletes: Vec<&str> = Vec::new();
    let mut fts_delete_rowids: Vec<i64> = Vec::new();
    let mut fts_upserts: Vec<(&str, &str)> = Vec::new();
    let mut att_catalog: HashMap<String, (&HubAttachmentDto, &str, i64)> = HashMap::new();
    let mut att_upserts: Vec<AttUpsertItem<'_>> = Vec::new();
    let mut att_trims: Vec<(&str, i32)> = Vec::new();
    let mut ref_upserts: Vec<RefUpsertItem<'_>> = Vec::new();
    let mut ref_trims: Vec<(&str, i32)> = Vec::new();

    for msg in messages {
        if msg.id.is_empty()
            || msg.remote_ordinal < 0
            || active_gens.contains(&msg.id)
            || pending_msg_ids.contains(&msg.id)
        {
            continue;
        }
        let content_hash = normalized_message_hash(msg);
        let existing = existing_msgs.get(&msg.id);
        let is_new = existing.is_none();
        let was_deleted = existing.is_some_and(|e| e.deleted_at.is_some());
        let content_changed = existing.map_or(true, |e| e.content != msg.content || was_deleted);
        let hash_changed =
            existing.map_or(true, |e| e.content_hash != content_hash || was_deleted);

        let valid_atts: Vec<(&HubAttachmentDto, String, &str, &str, &str)> = msg
            .attachments
            .iter()
            .filter_map(|att| {
                let hash = att.hash.to_ascii_lowercase();
                if !is_valid_cas_hash(&hash) {
                    return None;
                }
                let (status, src, internal_path) = cas_map
                    .get(&hash)
                    .map(|r| (r.status, r.src.as_str(), r.internal_path.as_str()))
                    .unwrap_or(("desktop_only", "", ""));
                Some((att, hash, status, src, internal_path))
            })
            .collect();

        let prev_atts = existing_atts.get(&msg.id).map(Vec::as_slice).unwrap_or(&[]);
        let attachments_changed = if is_new {
            !valid_atts.is_empty()
        } else {
            let desired: Vec<BulkAttTuple> = valid_atts
                .iter()
                .enumerate()
                .map(|(idx, (att, hash, status, src, _))| BulkAttTuple {
                    order: idx as i32,
                    hash: hash.clone(),
                    display_name: att.name.clone(),
                    src: (*src).to_string(),
                    status: (*status).to_string(),
                    hidden_in_context: att.hidden_in_context,
                })
                .collect();
            desired != prev_atts
        };

        let prev_refs = existing_refs.get(&msg.id).map(Vec::as_slice).unwrap_or(&[]);
        let live_refs_changed = if is_new {
            !msg.live_references.is_empty()
        } else {
            let desired: Vec<BulkRefTuple> = msg
                .live_references
                .iter()
                .enumerate()
                .map(|(idx, lr): (usize, &HubLiveReferenceDto)| BulkRefTuple {
                    order: idx as i32,
                    display_name: lr.name.clone(),
                    source_path: lr.source_path.clone(),
                    live_source: if lr.live_source.is_empty() {
                        "note".to_string()
                    } else {
                        lr.live_source.clone()
                    },
                    hidden_in_context: lr.hidden_in_context,
                })
                .collect();
            desired != prev_refs
        };

        let ordinal_or_finish_changed = existing.is_some_and(|e| {
            e.remote_ordinal != Some(msg.remote_ordinal) || e.finish_reason != msg.finish_reason
        });

        let effective_updated_at = match existing {
            None => msg.updated_at.max(msg.timestamp),
            Some(prev) if hash_changed || attachments_changed || live_refs_changed => {
                now.max(prev.updated_at.saturating_add(1)).max(msg.updated_at)
            }
            Some(prev) => prev.updated_at.max(msg.updated_at),
        };

        let speaker_agent_id = if is_group {
            msg.speaker_agent_id.as_deref()
        } else {
            None
        };

        if is_new
            || content_changed
            || hash_changed
            || attachments_changed
            || live_refs_changed
            || ordinal_or_finish_changed
        {
            msg_upserts.push(MsgUpsertItem {
                msg,
                content_hash,
                effective_updated_at,
                speaker_agent_id,
            });
        }

        if !is_new && (content_changed || hash_changed) {
            render_cache_deletes.push(msg.id.as_str());
        }

        if is_new || content_changed {
            if let Some(prev) = existing {
                fts_delete_rowids.push(prev.rowid);
            }
            fts_upserts.push((msg.id.as_str(), msg.content.as_str()));
        }

        if attachments_changed {
            for (idx, (att, hash, status, src, internal_path)) in valid_atts.iter().enumerate() {
                let att_created = att.created_at.unwrap_or(msg.timestamp);
                att_catalog
                    .entry(hash.clone())
                    .or_insert((att, *internal_path, att_created));
                att_upserts.push(AttUpsertItem {
                    msg_id: msg.id.as_str(),
                    order: idx as i32,
                    hash: hash.clone(),
                    display_name: att.name.as_str(),
                    src,
                    status,
                    created_at: att_created,
                    hidden: if att.hidden_in_context { 1 } else { 0 },
                });
            }
            if !is_new && prev_atts.len() > valid_atts.len() {
                att_trims.push((msg.id.as_str(), valid_atts.len() as i32));
            }
        }

        if live_refs_changed {
            for (idx, lr) in msg.live_references.iter().enumerate() {
                let src = if lr.live_source.is_empty() {
                    "note"
                } else {
                    lr.live_source.as_str()
                };
                ref_upserts.push(RefUpsertItem {
                    msg_id: msg.id.as_str(),
                    order: idx as i32,
                    display_name: lr.name.as_str(),
                    source_path: lr.source_path.as_str(),
                    live_source: src,
                    hidden: if lr.hidden_in_context { 1 } else { 0 },
                });
            }
            if !is_new && prev_refs.len() > msg.live_references.len() {
                ref_trims.push((msg.id.as_str(), msg.live_references.len() as i32));
            }
        }
    }

    // 3. Multi-row chunked `INSERT INTO messages ... RETURNING msg_id, rowid`
    let mut rowids_by_msg_id: HashMap<String, i64> = HashMap::with_capacity(msg_upserts.len());
    const MSG_PARAMS_PER_ROW: usize = 16;
    let msg_chunk_size = SQLITE_MAX_PARAMS / MSG_PARAMS_PER_ROW;
    let is_group_i32 = if is_group { 1_i32 } else { 0_i32 };

    for chunk in msg_upserts.chunks(msg_chunk_size) {
        let mut sql = String::from(
            "INSERT INTO messages (
                owner_type, owner_id, topic_id, msg_id, role, name, agent_id, content,
                timestamp, is_group_message, group_id, finish_reason, content_hash,
                created_at, updated_at, deleted_at, sync_origin, remote_ordinal
             ) VALUES ",
        );
        for i in 0..chunk.len() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, 'hub', ?)");
        }
        sql.push_str(
            " ON CONFLICT(owner_type, owner_id, topic_id, msg_id) DO UPDATE SET
                role = excluded.role,
                name = excluded.name,
                agent_id = excluded.agent_id,
                content = excluded.content,
                timestamp = excluded.timestamp,
                is_group_message = excluded.is_group_message,
                group_id = excluded.group_id,
                finish_reason = excluded.finish_reason,
                content_hash = excluded.content_hash,
                updated_at = excluded.updated_at,
                deleted_at = NULL,
                sync_origin = 'hub',
                remote_ordinal = excluded.remote_ordinal
             RETURNING msg_id, rowid",
        );

        let mut stmt = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * MSG_PARAMS_PER_ROW);
        for item in chunk {
            params.push(&key.owner_type);
            params.push(&key.owner_id);
            params.push(&key.topic_id);
            params.push(&item.msg.id);
            params.push(&item.msg.role);
            params.push(&item.msg.name);
            params.push(&item.speaker_agent_id);
            params.push(&item.msg.content);
            params.push(&item.msg.timestamp);
            params.push(&is_group_i32);
            params.push(&group_id_val);
            params.push(&item.msg.finish_reason);
            params.push(&item.content_hash);
            params.push(&item.msg.timestamp);
            params.push(&item.effective_updated_at);
            params.push(&item.msg.remote_ordinal);
        }
        let mut rows = stmt
            .query(params.as_slice())
            .map_err(|e| format!("批量写入 Hub 消息失败: {e}"))?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            let rid: i64 = row.get(1).map_err(|e| e.to_string())?;
            rowids_by_msg_id.insert(id, rid);
        }
    }

    // 4. Invalidate stale render_cache ONLY for changed existing messages
    for chunk in render_cache_deletes.chunks(900) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "DELETE FROM render_cache
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id IN ({placeholders})"
        );
        let mut params: Vec<&str> = Vec::with_capacity(chunk.len() + 3);
        params.push(key.owner_type.as_str());
        params.push(key.owner_id.as_str());
        params.push(key.topic_id.as_str());
        params.extend_from_slice(chunk);
        tx.prepare_cached(&sql)
            .map_err(|e| e.to_string())?
            .execute(params_from_iter(params))
            .map_err(|e| e.to_string())?;
    }

    // 5. FTS5 sync anchored on `rowid = messages.rowid`
    for chunk in fts_delete_rowids.chunks(900) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("DELETE FROM messages_fts WHERE rowid IN ({placeholders})");
        tx.prepare_cached(&sql)
            .map_err(|e| e.to_string())?
            .execute(params_from_iter(chunk.iter().copied()))
            .map_err(|e| e.to_string())?;
    }

    const FTS_PARAMS_PER_ROW: usize = 6;
    let fts_chunk_size = SQLITE_MAX_PARAMS / FTS_PARAMS_PER_ROW;
    let fts_with_rowids: Vec<(i64, &str, &str)> = fts_upserts
        .into_iter()
        .filter_map(|(id, content)| {
            rowids_by_msg_id
                .get(id)
                .copied()
                .or_else(|| existing_msgs.get(id).map(|e| e.rowid))
                .map(|rid| (rid, id, content))
        })
        .collect();
    for chunk in fts_with_rowids.chunks(fts_chunk_size) {
        let mut sql = String::from(
            "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id) VALUES ",
        );
        for i in 0..chunk.len() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str("(?, ?, ?, ?, ?, ?)");
        }
        let mut stmt = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * FTS_PARAMS_PER_ROW);
        for (rid, id, content) in chunk {
            params.push(rid);
            params.push(id);
            params.push(&key.topic_id);
            params.push(content);
            params.push(&key.owner_type);
            params.push(&key.owner_id);
        }
        stmt.execute(params.as_slice())
            .map_err(|e| format!("批量写入 Hub FTS 失败: {e}"))?;
    }

    // 6. Chunked attachments catalog + message_attachments
    if !att_catalog.is_empty() {
        let catalog_items: Vec<(&String, &HubAttachmentDto, &str, i64, i64)> = att_catalog
            .iter()
            .map(|(hash, (att, path, created))| {
                (
                    hash,
                    *att,
                    *path,
                    *created,
                    i64::try_from(att.size).unwrap_or(i64::MAX),
                )
            })
            .collect();
        const ATT_CAT_PARAMS: usize = 6;
        let cat_chunk = SQLITE_MAX_PARAMS / ATT_CAT_PARAMS;
        for chunk in catalog_items.chunks(cat_chunk) {
            let mut sql = String::from(
                "INSERT INTO attachments (hash, mime_type, size, internal_path, created_at, updated_at) VALUES ",
            );
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push_str("(?, ?, ?, ?, ?, ?)");
            }
            sql.push_str(
                " ON CONFLICT(hash) DO UPDATE SET
                    mime_type = CASE
                        WHEN attachments.internal_path <> '' AND attachments.mime_type <> '' THEN attachments.mime_type
                        WHEN excluded.mime_type <> '' THEN excluded.mime_type
                        ELSE attachments.mime_type
                    END,
                    size = CASE
                        WHEN attachments.internal_path <> '' AND attachments.size > 0 THEN attachments.size
                        WHEN excluded.size > 0 THEN excluded.size
                        ELSE attachments.size
                    END,
                    internal_path = CASE WHEN attachments.internal_path <> '' THEN attachments.internal_path ELSE excluded.internal_path END,
                    updated_at = MAX(attachments.updated_at, excluded.updated_at)",
            );
            let mut stmt = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * ATT_CAT_PARAMS);
            for (hash, att, path, created, size_i64) in chunk {
                params.push(*hash);
                params.push(&att.mime_type);
                params.push(size_i64);
                params.push(path);
                params.push(created);
                params.push(&now);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入附件索引失败: {e}"))?;
        }
    }

    if !att_upserts.is_empty() {
        const MA_PARAMS: usize = 11;
        let ma_chunk = SQLITE_MAX_PARAMS / MA_PARAMS;
        for chunk in att_upserts.chunks(ma_chunk) {
            let mut sql = String::from(
                "INSERT INTO message_attachments (
                    owner_type, owner_id, topic_id, msg_id, hash, attachment_order,
                    display_name, src, status, created_at, hidden_in_context
                 ) VALUES ",
            );
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push_str("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
            }
            sql.push_str(
                " ON CONFLICT(owner_type, owner_id, topic_id, msg_id, attachment_order) DO UPDATE SET
                    hash = excluded.hash,
                    display_name = excluded.display_name,
                    src = excluded.src,
                    status = excluded.status,
                    created_at = excluded.created_at,
                    hidden_in_context = excluded.hidden_in_context",
            );
            let mut stmt = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * MA_PARAMS);
            for item in chunk {
                params.push(&key.owner_type);
                params.push(&key.owner_id);
                params.push(&key.topic_id);
                params.push(&item.msg_id);
                params.push(&item.hash);
                params.push(&item.order);
                params.push(&item.display_name);
                params.push(&item.src);
                params.push(&item.status);
                params.push(&item.created_at);
                params.push(&item.hidden);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入消息附件关联失败: {e}"))?;
        }
    }

    if !att_trims.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "DELETE FROM message_attachments
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND msg_id = ?4
                   AND attachment_order >= ?5",
            )
            .map_err(|e| e.to_string())?;
        for (msg_id, len) in att_trims {
            stmt.execute(rusqlite::params![
                &key.owner_type,
                &key.owner_id,
                &key.topic_id,
                msg_id,
                len
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    // 7. Chunked message_live_references
    if !ref_upserts.is_empty() {
        const LR_PARAMS: usize = 9;
        let lr_chunk = SQLITE_MAX_PARAMS / LR_PARAMS;
        for chunk in ref_upserts.chunks(lr_chunk) {
            let mut sql = String::from(
                "INSERT INTO message_live_references (
                    owner_type, owner_id, topic_id, msg_id, ref_order,
                    display_name, source_path, live_source, hidden_in_context
                 ) VALUES ",
            );
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push_str("(?, ?, ?, ?, ?, ?, ?, ?, ?)");
            }
            sql.push_str(
                " ON CONFLICT(owner_type, owner_id, topic_id, msg_id, ref_order) DO UPDATE SET
                    display_name = excluded.display_name,
                    source_path = excluded.source_path,
                    live_source = excluded.live_source,
                    hidden_in_context = excluded.hidden_in_context",
            );
            let mut stmt = tx.prepare_cached(&sql).map_err(|e| e.to_string())?;
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * LR_PARAMS);
            for item in chunk {
                params.push(&key.owner_type);
                params.push(&key.owner_id);
                params.push(&key.topic_id);
                params.push(&item.msg_id);
                params.push(&item.order);
                params.push(&item.display_name);
                params.push(&item.source_path);
                params.push(&item.live_source);
                params.push(&item.hidden);
            }
            stmt.execute(params.as_slice())
                .map_err(|e| format!("批量写入实时引用失败: {e}"))?;
        }
    }

    if !ref_trims.is_empty() {
        let mut stmt = tx
            .prepare_cached(
                "DELETE FROM message_live_references
                 WHERE owner_type = ?1 AND owner_id = ?2 AND topic_id = ?3 AND msg_id = ?4
                   AND ref_order >= ?5",
            )
            .map_err(|e| e.to_string())?;
        for (msg_id, len) in ref_trims {
            stmt.execute(rusqlite::params![
                &key.owner_type,
                &key.owner_id,
                &key.topic_id,
                msg_id,
                len
            ])
            .map_err(|e| e.to_string())?;
        }
    }

    Ok(msg_upserts.len())
}

#[allow(clippy::too_many_arguments)]
async fn bulk_writer_loop<F, C>(
    db: DbState,
    attachments_root: Option<&Path>,
    mut rx: mpsc::Receiver<BulkWriteItem>,
    batch_size: usize,
    expected_destructive_epoch: Option<u64>,
    cancel: CancellationToken,
    stale_abort: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: Arc<F>,
    on_topic_committed: Arc<C>,
) -> Result<bool, String>
where
    F: Fn(&HubBulkProgress) + Send + Sync,
    C: Fn(&TopicKey, bool) + Send + Sync,
{
    if db.path.as_os_str().is_empty() {
        return Err("Bulk 写入需要持久 SQLite 数据库路径".to_string());
    }
    let rusqlite_worker = PersistentBulkRusqliteWorker::spawn(db.path.clone())?;

    let row_budget = batch_size.max(DEFAULT_BULK_BATCH_SIZE);
    let mut peeked: Option<BulkWriteItem> = None;
    let mut last_emit = Instant::now()
        .checked_sub(PROGRESS_EMIT_INTERVAL)
        .unwrap_or_else(Instant::now);

    let loop_res: Result<bool, String> = async {
        loop {
            let item = match peeked.take() {
                Some(it) => it,
                None => match tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    item = rx.recv() => item,
                } {
                    Some(it) => it,
                    None => break,
                },
            };

            match item {
                BulkWriteItem::WholeTopic(first) => {
                    let mut coalesced = vec![first];
                    let mut total_rows = coalesced[0].messages.len();
                    while coalesced.len() < MAX_COALESCED_TOPICS && total_rows < row_budget {
                        match rx.try_recv() {
                            Ok(BulkWriteItem::WholeTopic(next)) => {
                                if !coalesced.is_empty()
                                    && total_rows + next.messages.len() > row_budget
                                {
                                    peeked = Some(BulkWriteItem::WholeTopic(next));
                                    break;
                                }
                                total_rows += next.messages.len();
                                coalesced.push(next);
                            }
                            Ok(other) => {
                                peeked = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }

                    let last_topic_id = coalesced
                        .last()
                        .map(|t| t.key.topic_id.clone());
                    let completed_delta = coalesced.len();
                    let all_msg_refs: Vec<&HubMessageDto> = coalesced
                        .iter()
                        .flat_map(|t| t.messages.iter())
                        .collect();
                    let cas_map = if !all_msg_refs.is_empty() {
                        resolve_cas_attachments_for_batch(&db.pool, attachments_root, &all_msg_refs)
                            .await?
                    } else {
                        HashMap::new()
                    };

                    match rusqlite_worker
                        .execute(
                            &db,
                            BulkRusqliteBatch::WholeTopics {
                                topics: coalesced,
                                cas_map,
                            },
                            expected_destructive_epoch,
                        )
                        .await?
                    {
                        BulkTxOutcome::StaleEpoch => {
                            stale_abort.cancel();
                            return Ok(true);
                        }
                        BulkTxOutcome::Committed(committed) => {
                            for (key, history_reset) in &committed {
                                on_topic_committed(key, *history_reset);
                            }
                        }
                    }

                    let mut p = progress_state.write().await;
                    p.synced_messages = p.synced_messages.saturating_add(total_rows as u64);
                    p.completed_topics = p.completed_topics.saturating_add(completed_delta);
                    p.current_topic_id = last_topic_id;
                    if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                        last_emit = Instant::now();
                        on_progress(&p);
                    }
                }
                BulkWriteItem::TopicStart { key } => {
                    let mut p = progress_state.write().await;
                    p.current_topic_id = Some(key.topic_id);
                }
                BulkWriteItem::Messages { key, messages } => {
                    let batch_len = messages.len() as u64;
                    let topic_id = key.topic_id.clone();
                    let cas_map =
                        resolve_cas_attachments_for_batch(&db.pool, attachments_root, &messages)
                            .await?;
                    match rusqlite_worker
                        .execute(
                            &db,
                            BulkRusqliteBatch::Messages {
                                key,
                                messages,
                                cas_map,
                            },
                            expected_destructive_epoch,
                        )
                        .await?
                    {
                        BulkTxOutcome::StaleEpoch => {
                            stale_abort.cancel();
                            return Ok(true);
                        }
                        BulkTxOutcome::Committed(_) => {}
                    }

                    let mut p = progress_state.write().await;
                    p.synced_messages = p.synced_messages.saturating_add(batch_len);
                    p.current_topic_id = Some(topic_id);
                    if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                        last_emit = Instant::now();
                        on_progress(&p);
                    }
                }
                BulkWriteItem::TopicEnd {
                    key,
                    messages,
                    incremental,
                    deleted_ids,
                    snapshot_msg_ids,
                    range_start,
                    range_end,
                    history_revision,
                    remote_msg_count,
                    topic_seq,
                } => {
                    let batch_len = messages.len() as u64;
                    let topic_id = key.topic_id.clone();
                    let cas_map = if !messages.is_empty() {
                        resolve_cas_attachments_for_batch(&db.pool, attachments_root, &messages)
                            .await?
                    } else {
                        HashMap::new()
                    };
                    match rusqlite_worker
                        .execute(
                            &db,
                            BulkRusqliteBatch::TopicEnd {
                                key,
                                messages,
                                cas_map,
                                incremental,
                                deleted_ids,
                                snapshot_msg_ids,
                                range_start,
                                range_end,
                                history_revision,
                                remote_msg_count,
                                topic_seq,
                            },
                            expected_destructive_epoch,
                        )
                        .await?
                    {
                        BulkTxOutcome::StaleEpoch => {
                            stale_abort.cancel();
                            return Ok(true);
                        }
                        BulkTxOutcome::Committed(committed) => {
                            for (k, history_reset) in &committed {
                                on_topic_committed(k, *history_reset);
                            }
                        }
                    }

                    let mut p = progress_state.write().await;
                    p.synced_messages = p.synced_messages.saturating_add(batch_len);
                    p.completed_topics = p.completed_topics.saturating_add(1);
                    p.current_topic_id = Some(topic_id);
                    if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                        last_emit = Instant::now();
                        on_progress(&p);
                    }
                }
            }
        }
        Ok(false)
    }
    .await;

    rusqlite_worker.shutdown().await;
    loop_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::hub::apply::apply_bootstrap;
    use crate::vcp_modules::hub::types::{
        HubAttachmentDto, HubBootstrapResponse, HubLiveReferenceDto, HubOwnerDto, HubTopicDto,
    };
    use serde_json::json;
    use std::io::Write;

    async fn create_test_db() -> (tempfile::TempDir, DbState) {
        let dir = tempfile::tempdir().expect("create bulk test tempdir");
        let db_path = dir.path().join("bulk_test.db");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                    .pragma("foreign_keys", "1"),
            )
            .await
            .unwrap();
        sqlx::raw_sql(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .execute(&pool)
            .await
            .unwrap();
        (dir, DbState::new(pool, db_path))
    }

    fn zstd_compress_ndjson(frames: &[HubBulkFrame]) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        for frame in frames {
            let line = serde_json::to_string(frame).unwrap();
            encoder.write_all(line.as_bytes()).unwrap();
            encoder.write_all(b"\n").unwrap();
        }
        encoder.finish().unwrap()
    }

    fn make_msg(id: &str, ord: i64, content: &str) -> HubMessageDto {
        HubMessageDto {
            id: id.into(),
            role: "user".into(),
            name: Some("User".into()),
            speaker_agent_id: None,
            is_group_message: false,
            group_id: None,
            content: content.into(),
            timestamp: 1000 + ord,
            updated_at: 1000 + ord,
            finish_reason: None,
            remote_ordinal: ord,
            content_hash: format!("{ord:064x}"),
            attachments: vec![HubAttachmentDto {
                hash: format!("{:064x}", ord + 100),
                name: format!("file_{ord}.txt"),
                mime_type: "text/plain".into(),
                size: 42,
                created_at: Some(1000 + ord),
                hidden_in_context: ord % 2 == 1,
            }],
            live_references: vec![HubLiveReferenceDto {
                name: "readme.md".into(),
                source_path: "repo:readme.md".into(),
                live_source: "workspace".into(),
                hidden_in_context: false,
            }],
        }
    }

    #[tokio::test]
    async fn streaming_zstd_bulk_ingestion_commits_tables_without_render_cache_and_resumes() {
        let (_dir, db) = create_test_db().await;
        apply_bootstrap(
            &db,
            "fp",
            &HubBootstrapResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 50,
                owners: vec![HubOwnerDto {
                    owner_type: "agent".into(),
                    owner_id: "a1".into(),
                    display_name: "Bot".into(),
                    owner_mode: String::new(),
                    metadata: json!({"model": "gpt-4o"}),
                    updated_at: 1000,
                    deleted_at: None,
                    change_seq: 1,
                }],
                topics: vec![
                    HubTopicDto {
                        owner_type: "agent".into(),
                        owner_id: "a1".into(),
                        topic_id: "t1".into(),
                        display_name: Some("T1".into()),
                        created_at: Some(1000),
                        metadata: json!({}),
                        unread: Some(false),
                        msg_count: 3,
                        last_message_at: 2000,
                        change_seq: 40,
                        message_change_seq: 40,
                        history_reset_seq: 0,
                        history_revision: "ep1:0".into(),
                        is_archived: false,
                        updated_at: 2000,
                        deleted_at: None,
                    },
                    HubTopicDto {
                        owner_type: "agent".into(),
                        owner_id: "a1".into(),
                        topic_id: "t2".into(),
                        display_name: Some("T2".into()),
                        created_at: Some(1001),
                        metadata: json!({}),
                        unread: Some(false),
                        msg_count: 2,
                        last_message_at: 1900,
                        change_seq: 50,
                        message_change_seq: 50,
                        history_reset_seq: 0,
                        history_revision: "ep1:0".into(),
                        is_archived: false,
                        updated_at: 1900,
                        deleted_at: None,
                    },
                ],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        // Initially both t1 and t2 are pending
        let pending_before = find_pending_bulk_topics(&db.pool, None).await.unwrap();
        assert_eq!(pending_before.len(), 2);

        // Stream ONLY t1 first (simulating interruption/cancellation before t2 completes)
        let t1_frames = vec![
            HubBulkFrame::TopicStart {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                incremental: false,
            },
            HubBulkFrame::Message(make_msg("m0", 0, "alpha bulk text")),
            HubBulkFrame::Message(make_msg("m1", 1, "beta bulk text")),
            HubBulkFrame::Message(make_msg("m2", 2, "gamma bulk text")),
            HubBulkFrame::TopicEnd {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                incremental: false,
                range_start: Some(0),
                range_end: Some(2),
                history_revision: "ep1:0".into(),
                remote_msg_count: 3,
                topic_seq: 40,
                deleted_ids: Vec::new(),
            },
        ];
        let compressed = zstd_compress_ndjson(&t1_frames);
        // Split compressed stream into tiny 7-byte network chunks to stress incremental zstd decoding!
        let chunks: Vec<Result<Bytes, String>> = compressed
            .chunks(7)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        let stream = futures_util::stream::iter(chunks);

        let progress = Arc::new(RwLock::new(HubBulkProgress {
            status: HubBulkStatus::Running,
            total_topics: 2,
            ..Default::default()
        }));
        let res = run_bulk_from_byte_stream(
            db.clone(),
            None,
            stream,
            2, // force multi-batch transaction flushing inside a single topic
            None,
            CancellationToken::new(),
            progress,
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(res.status, HubBulkStatus::Completed);
        assert_eq!(res.completed_topics, 1);
        assert_eq!(res.synced_messages, 3);

        // Verify ZERO render_cache pre-compilation, messages_fts indexed, attachments + live_refs written!
        let render_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM render_cache")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(render_count, 0, "bulk must never pre-compile render_cache");

        let fts_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages_fts WHERE content MATCH '\"gamma\"'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(fts_hits, 1);

        let att_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_attachments")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(att_count, 3);

        let lr_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_live_references")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(lr_count, 3);

        let (ranges_json, synced_seq): (String, i64) = sqlx::query_as(
            "SELECT loaded_ranges_json, last_synced_seq FROM topics WHERE topic_id = 't1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(ranges_json, "[[0,2]]");
        assert_eq!(synced_seq, 40);

        // Resumability: next find_pending_bulk_topics MUST skip t1 and return ONLY t2 with since_seq=0!
        let pending_after = find_pending_bulk_topics(&db.pool, None).await.unwrap();
        assert_eq!(pending_after.len(), 1);
        assert_eq!(pending_after[0].topic_id, "t2");
        assert_eq!(pending_after[0].since_seq, Some(0));

        // Incremental watermark delta (since_seq > 0): upserts m3 + deletes m2 while keeping m0, m1!
        let inc_frames = vec![
            HubBulkFrame::TopicStart {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                incremental: true,
            },
            HubBulkFrame::Message(make_msg("m3", 2, "delta appended")),
            HubBulkFrame::TopicEnd {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                incremental: true,
                range_start: Some(2),
                range_end: Some(2),
                history_revision: "ep1:0".into(),
                remote_msg_count: 3,
                topic_seq: 42,
                deleted_ids: vec!["m2".into()],
            },
        ];
        run_bulk_from_byte_stream(
            db.clone(),
            None,
            futures_util::stream::iter(vec![Ok(Bytes::from(zstd_compress_ndjson(&inc_frames)))]),
            2,
            None,
            CancellationToken::new(),
            Arc::new(RwLock::new(HubBulkProgress::default())),
            |_| {},
        )
        .await
        .unwrap();
        let after_inc_ids: Vec<String> = sqlx::query_scalar(
            "SELECT msg_id FROM messages WHERE topic_id = 't1' ORDER BY msg_id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(after_inc_ids, vec!["m0", "m1", "m3"]);

        // Re-mirroring t1 after a desktop historyReset must prune ghost 'hub' rows in-place while preserving 'local' unsynced row!
        sqlx::query(
            "INSERT INTO messages (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, sync_origin, remote_ordinal)
             VALUES ('agent', 'a1', 't1', 'local-keep', 'user', 'offline draft', 9999, 9999, 9999, 'local', NULL)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let remirror_frames = vec![
            HubBulkFrame::TopicStart {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                incremental: false,
            },
            HubBulkFrame::Message(make_msg("m0", 0, "alpha survives")),
            HubBulkFrame::TopicEnd {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                incremental: false,
                range_start: Some(0),
                range_end: Some(0),
                history_revision: "ep1:45".into(),
                remote_msg_count: 1,
                topic_seq: 45,
                deleted_ids: Vec::new(),
            },
        ];
        let remirror_bytes = zstd_compress_ndjson(&remirror_frames);
        run_bulk_from_byte_stream(
            db.clone(),
            None,
            futures_util::stream::iter(vec![Ok(Bytes::from(remirror_bytes))]),
            2,
            None,
            CancellationToken::new(),
            Arc::new(RwLock::new(HubBulkProgress::default())),
            |_| {},
        )
        .await
        .unwrap();

        let remaining_ids: Vec<String> = sqlx::query_scalar(
            "SELECT msg_id FROM messages WHERE topic_id = 't1' ORDER BY msg_id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            remaining_ids,
            vec!["local-keep", "m0"],
            "bulk re-mirror must purge deleted remote ghosts (m1, m2) while keeping local unsynced rows"
        );

        // Truncated zstd stream must fail closed (never silently complete)
        let truncated = &compressed[..compressed.len() / 2];
        let trunc_stream = futures_util::stream::iter(vec![Ok(Bytes::copy_from_slice(truncated))]);
        let trunc_prog = Arc::new(RwLock::new(HubBulkProgress::default()));
        let err = run_bulk_from_byte_stream(
            db,
            None,
            trunc_stream,
            2,
            None,
            CancellationToken::new(),
            trunc_prog,
            |_| {},
        )
        .await
        .expect_err("truncated zstd stream must fail");
        assert!(err.contains("截断") || err.contains("topic_end"), "{err}");
    }
}
