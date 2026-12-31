//! Pure zstd + NDJSON streaming consumer for `POST /hub/bulk/messages`,
//! backed by [`HubWriteExecutor`] and [`message_repo`].
//!
//! Fixes over legacy `hub/bulk.rs`:
//! - Deserializes `(hub_epoch, history_reset_seq, topic_seq, remote_msg_count)` on `TopicStart`
//!   and enforces `TopicWriteGuard` BEFORE every intermediate batch of large topics (fixes P0-6);
//! - Uses per-topic [`TopicDestructiveGen`] tokens so deleting a message in Topic B NEVER
//!   aborts unrelated topics in the same stream;
//! - Cleanly retries ONLY specific stale/fallback topics (up to `MAX_BULK_STALE_RESTARTS`) and
//!   explicitly finalizes `HubBulkProgress.status` (`Completed` / `Cancelled` / `Error`) so
//!   bulk progress can NEVER freeze in `Running` (fixes P1-4);
//! - Carries `hub_epoch` on `HubBulkRequest` per slimmed wire protocol (#79).

use crate::vcp_modules::hub::shield::{
    global_destructive_gen, DestructiveGenToken, TopicDestructiveGen,
};
use crate::vcp_modules::hub::state::WatermarkVersion;
use crate::vcp_modules::hub::storage::{
    apply_bulk_finish_topic, apply_bulk_messages_batch, apply_bulk_whole_topics,
    resolve_cas_attachments_for_batch, BulkBatchApplyOutcome, BulkTopicApplyOutcome,
    BulkTopicCommitInput, HubWriteExecutor,
};
use crate::vcp_modules::hub::transport::HubClient;
use crate::vcp_modules::hub::types::{
    HubBulkFrame, HubBulkProgress, HubBulkRequest, HubBulkStatus, HubBulkTopicTarget,
    HubMessageDto,
};
use crate::vcp_modules::topic_types::TopicKey;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const DECOMPRESS_BUF_SIZE: usize = 128 * 1024;
const MAX_NDJSON_LINE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_BULK_BATCH_SIZE: usize = 2_500;
const MAX_COALESCED_TOPICS: usize = 100;
const RAW_CHUNK_CHANNEL_CAPACITY: usize = 16;
const BULK_CHANNEL_CAPACITY: usize = 8;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const MAX_BULK_STALE_RESTARTS: usize = 2;

/// Explicit terminal outcome of [`run_bulk_stream`].
#[derive(Debug, Clone)]
pub enum BulkRunOutcome {
    Completed,
    Cancelled {
        committed_topics: Vec<TopicKey>,
    },
    /// Some topics kept hitting per-topic `StaleGen` after bounded retries; progress is
    /// finalized as `HubBulkStatus::Error` (NEVER left stuck in `Running`).
    StaleRetriesExhausted,
}

#[derive(Debug, Clone)]
struct TopicStartHeader {
    key: TopicKey,
    incremental: bool,
    version: WatermarkVersion,
    topic_seq: i64,
    remote_msg_count: i64,
}

#[derive(Debug)]
struct WholeTopicFrameData {
    key: TopicKey,
    messages: Vec<HubMessageDto>,
    incremental: bool,
    deleted_ids: Vec<String>,
    version: WatermarkVersion,
    remote_msg_count: i64,
    topic_seq: i64,
    range_start: Option<i64>,
    range_end: Option<i64>,
}

#[derive(Debug)]
enum BulkWriteItem {
    TopicStart {
        header: TopicStartHeader,
    },
    Messages {
        key: TopicKey,
        messages: Vec<HubMessageDto>,
        start_version: WatermarkVersion,
        start_topic_seq: i64,
    },
    TopicEnd {
        key: TopicKey,
        messages: Vec<HubMessageDto>,
        incremental: bool,
        deleted_ids: Vec<String>,
        snapshot_msg_ids: Option<HashSet<String>>,
        version: WatermarkVersion,
        remote_msg_count: i64,
        topic_seq: i64,
        range_start: Option<i64>,
        range_end: Option<i64>,
    },
    WholeTopic(WholeTopicFrameData),
}

/// Query SQLite (`<1ms`) for live synced topics behind their causal watermark
/// (`last_synced_seq < remote_change_seq`, or non-empty topics with `last_synced_seq == 0`).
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

    let filter_set: Option<HashSet<&TopicKey>> = filter_keys.map(|keys| keys.iter().collect());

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

/// Run a streaming bulk cache pass over `filter_keys` (or all pending topics if `None`).
#[allow(clippy::too_many_arguments)]
pub async fn run_bulk_stream<F, C>(
    executor: HubWriteExecutor,
    pool: SqlitePool,
    client: HubClient,
    hub_epoch: String,
    attachments_root: Option<PathBuf>,
    filter_keys: Option<Vec<TopicKey>>,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: F,
    on_topic_committed: C,
) -> Result<BulkRunOutcome, String>
where
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
    C: Fn(&TopicKey, usize, bool) + Send + Sync + 'static,
{
    let on_progress = Arc::new(on_progress);
    let on_topic_committed = Arc::new(on_topic_committed);
    let gen_registry = global_destructive_gen();

    let mut current_filter = filter_keys;
    let mut all_committed: Vec<TopicKey> = Vec::new();

    for attempt in 0..=MAX_BULK_STALE_RESTARTS {
        let targets = find_pending_bulk_topics(&pool, current_filter.as_deref()).await?;
        let total_topics = targets.len();
        if attempt == 0 {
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
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Completed;
            p.current_topic_id = None;
            p.last_error = None;
            on_progress(&p);
            return Ok(BulkRunOutcome::Completed);
        }

        // Snapshot per-topic destructive generation tokens BEFORE sending HTTP.
        let mut expected_gens: HashMap<TopicKey, DestructiveGenToken> =
            HashMap::with_capacity(targets.len());
        for t in &targets {
            let key = TopicKey::new(&t.owner_type, &t.owner_id, &t.topic_id);
            expected_gens.insert(key.clone(), gen_registry.snapshot(&key));
        }

        let request = HubBulkRequest {
            mode: "topics".to_string(),
            hub_epoch: (!hub_epoch.trim().is_empty()).then(|| hub_epoch.clone()),
            topics: Some(targets),
        };

        let response = match tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let mut p = progress_state.write().await;
                p.status = HubBulkStatus::Cancelled;
                p.current_topic_id = None;
                on_progress(&p);
                return Ok(BulkRunOutcome::Cancelled {
                    committed_topics: all_committed,
                });
            }
            res = client.bulk_messages_stream(&request) => res,
        } {
            Ok(resp) => resp,
            Err(error) => {
                let msg = error.to_string();
                let mut p = progress_state.write().await;
                p.status = HubBulkStatus::Error;
                p.current_topic_id = None;
                p.last_error = Some(msg.clone());
                on_progress(&p);
                return Err(msg);
            }
        };

        let byte_stream = response
            .bytes_stream()
            .map(|res| res.map_err(|e| format!("读取 bulk 响应流失败: {e}")));

        let pass = run_bulk_from_byte_stream_inner(
            executor.clone(),
            pool.clone(),
            attachments_root.clone(),
            byte_stream,
            DEFAULT_BULK_BATCH_SIZE,
            expected_gens,
            gen_registry,
            cancel.clone(),
            progress_state.clone(),
            on_progress.clone(),
            on_topic_committed.clone(),
        )
        .await?;

        all_committed.extend(pass.committed_topics);

        if cancel.is_cancelled() {
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Cancelled;
            p.current_topic_id = None;
            on_progress(&p);
            return Ok(BulkRunOutcome::Cancelled {
                committed_topics: all_committed,
            });
        }

        let mut retry_topics: Vec<TopicKey> = pass.stale_topics;
        for key in pass.fallback_full_topics {
            if !retry_topics.contains(&key) {
                retry_topics.push(key);
            }
        }

        if retry_topics.is_empty() {
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Completed;
            p.current_topic_id = None;
            p.last_error = None;
            on_progress(&p);
            return Ok(BulkRunOutcome::Completed);
        }

        if attempt == MAX_BULK_STALE_RESTARTS {
            let msg = format!(
                "{} 个话题在同步期间持续发生本地删除冲突，已暂停重试",
                retry_topics.len()
            );
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Error;
            p.current_topic_id = None;
            p.last_error = Some(msg);
            on_progress(&p);
            return Ok(BulkRunOutcome::StaleRetriesExhausted);
        }

        log::info!(
            "[HubBulk] Retrying {} stale/fallback topic(s) cleanly (attempt {})",
            retry_topics.len(),
            attempt + 1
        );
        current_filter = Some(retry_topics);
    }

    Ok(BulkRunOutcome::Completed)
}

struct StreamPassResult {
    committed_topics: Vec<TopicKey>,
    stale_topics: Vec<TopicKey>,
    fallback_full_topics: Vec<TopicKey>,
}

#[allow(clippy::too_many_arguments)]
async fn run_bulk_from_byte_stream_inner<S, F, C>(
    executor: HubWriteExecutor,
    pool: SqlitePool,
    attachments_root: Option<PathBuf>,
    byte_stream: S,
    batch_size: usize,
    expected_gens: HashMap<TopicKey, DestructiveGenToken>,
    gen_registry: &'static TopicDestructiveGen,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: Arc<F>,
    on_topic_committed: Arc<C>,
) -> Result<StreamPassResult, String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin + Send + 'static,
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
    C: Fn(&TopicKey, usize, bool) + Send + Sync + 'static,
{
    let batch_size = batch_size.clamp(1, 5_000);
    let (raw_tx, raw_rx) = mpsc::channel::<Bytes>(RAW_CHUNK_CHANNEL_CAPACITY);
    let (tx, rx) = mpsc::channel::<BulkWriteItem>(BULK_CHANNEL_CAPACITY);

    // Stage 3: Coalesced writer driving `HubWriteExecutor` + `message_repo`
    let writer_cancel = cancel.clone();
    let writer_progress = progress_state.clone();
    let writer_cb = on_progress.clone();
    let writer_commit_cb = on_topic_committed.clone();
    let writer_handle = tokio::spawn(async move {
        bulk_writer_loop(
            executor,
            pool,
            attachments_root.as_deref(),
            rx,
            batch_size,
            expected_gens,
            gen_registry,
            writer_cancel,
            writer_progress,
            writer_cb,
            writer_commit_cb,
        )
        .await
    });

    // Stage 2: Off-runtime zstd decode + NDJSON parse
    let decode_cancel = cancel.clone();
    let decode_handle = tokio::task::spawn_blocking(move || {
        bulk_decode_blocking_loop(raw_rx, tx, batch_size, decode_cancel)
    });

    // Stage 1: Async network chunk feeder
    let feed_res = bulk_feed_raw_chunks(byte_stream, raw_tx, &cancel).await;
    let decode_res = decode_handle
        .await
        .map_err(|e| format!("Bulk 解码任务崩溃: {e}"))?;
    let writer_res = writer_handle
        .await
        .map_err(|e| format!("Bulk SQLite 写任务崩溃: {e}"))?;

    if cancel.is_cancelled() {
        return Ok(writer_res.unwrap_or(StreamPassResult {
            committed_topics: Vec::new(),
            stale_topics: Vec::new(),
            fallback_full_topics: Vec::new(),
        }));
    }

    match (feed_res, decode_res, writer_res) {
        (Ok(()), Ok(()), Ok(pass)) => Ok(pass),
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
) -> Result<(), String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin,
{
    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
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
            send_res = raw_tx.send(chunk) => {
                if send_res.is_err() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// Stage 2: Streaming Zstd + NDJSON Decoder (off Tokio runtime)
// ============================================================================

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

struct DecoderTopicState {
    current: Option<TopicStartHeader>,
    had_intermediate_batches: bool,
    streamed_msg_ids: HashSet<String>,
    pending_msgs: Vec<HubMessageDto>,
    batch_size: usize,
}

impl DecoderTopicState {
    fn new(batch_size: usize) -> Self {
        Self {
            current: None,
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
) -> Result<(), String> {
    let mut decoder = StreamingNdjsonDecoder::new();
    let mut state = DecoderTopicState::new(batch_size);
    let mut outgoing: Vec<BulkWriteItem> = Vec::with_capacity(8);

    while let Some(chunk) = raw_rx.blocking_recv() {
        if cancel.is_cancelled() {
            return Ok(());
        }
        decoder.push_chunk(&chunk, &mut |line| {
            handle_bulk_frame_line(line, &mut state, &mut outgoing)
        })?;
        for item in outgoing.drain(..) {
            if cancel.is_cancelled() {
                return Ok(());
            }
            if tx.blocking_send(item).is_err() {
                return Err("Bulk SQLite 写通道已提前关闭".to_string());
            }
        }
    }

    if cancel.is_cancelled() {
        return Ok(());
    }

    decoder.finish(&mut |line| handle_bulk_frame_line(line, &mut state, &mut outgoing))?;
    for item in outgoing.drain(..) {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if tx.blocking_send(item).is_err() {
            return Err("Bulk SQLite 写通道已提前关闭".to_string());
        }
    }

    if let Some(unfinished) = state.current {
        return Err(format!(
            "Bulk 流提前结束：话题 {} 缺少 topic_end 帧",
            unfinished.key.topic_id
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
            hub_epoch,
            history_reset_seq,
            topic_seq,
            remote_msg_count,
        } => {
            state.pending_msgs.clear();
            state.streamed_msg_ids.clear();
            state.had_intermediate_batches = false;
            state.current = Some(TopicStartHeader {
                key: TopicKey::new(owner_type, owner_id, topic_id),
                incremental,
                version: WatermarkVersion::new(hub_epoch, history_reset_seq),
                topic_seq: topic_seq.max(0),
                remote_msg_count: remote_msg_count.max(0),
            });
        }
        HubBulkFrame::Message(msg) => {
            if let Some(header) = state.current.clone() {
                state.pending_msgs.push(msg);
                if state.pending_msgs.len() >= state.batch_size {
                    if !state.had_intermediate_batches {
                        state.had_intermediate_batches = true;
                        outgoing.push(BulkWriteItem::TopicStart {
                            header: header.clone(),
                        });
                    }
                    let batch = state.take_pending_keeping_capacity();
                    if !header.incremental {
                        for m in &batch {
                            if !m.id.is_empty() {
                                state.streamed_msg_ids.insert(m.id.clone());
                            }
                        }
                    }
                    outgoing.push(BulkWriteItem::Messages {
                        key: header.key,
                        messages: batch,
                        start_version: header.version,
                        start_topic_seq: header.topic_seq,
                    });
                }
            }
        }
        HubBulkFrame::TopicEnd {
            owner_type,
            owner_id,
            topic_id,
            incremental,
            hub_epoch,
            history_reset_seq,
            range_start,
            range_end,
            remote_msg_count,
            topic_seq,
            deleted_ids,
        } => {
            let start_header = state.current.take();
            let key = TopicKey::new(owner_type, owner_id, topic_id);
            let tail_batch = state.take_pending_keeping_capacity();
            let was_streamed = state.had_intermediate_batches;
            let effective_incremental =
                incremental || start_header.as_ref().is_some_and(|h| h.incremental);
            let effective_epoch = if !hub_epoch.trim().is_empty() {
                hub_epoch
            } else {
                start_header
                    .as_ref()
                    .map(|h| h.version.epoch.clone())
                    .unwrap_or_default()
            };
            let effective_reset_seq = if history_reset_seq > 0 {
                history_reset_seq
            } else {
                start_header.as_ref().map_or(0, |h| h.version.reset_seq)
            };
            let effective_topic_seq = if topic_seq > 0 {
                topic_seq
            } else {
                start_header.as_ref().map_or(0, |h| h.topic_seq)
            };
            let effective_count = if remote_msg_count > 0 {
                remote_msg_count
            } else {
                start_header.as_ref().map_or(0, |h| h.remote_msg_count)
            };
            let version = WatermarkVersion::new(effective_epoch, effective_reset_seq);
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
                    version,
                    remote_msg_count: effective_count,
                    topic_seq: effective_topic_seq,
                    range_start,
                    range_end,
                });
            } else {
                state.streamed_msg_ids.clear();
                outgoing.push(BulkWriteItem::WholeTopic(WholeTopicFrameData {
                    key,
                    messages: tail_batch,
                    incremental: effective_incremental,
                    deleted_ids,
                    version,
                    remote_msg_count: effective_count,
                    topic_seq: effective_topic_seq,
                    range_start,
                    range_end,
                }));
            }
        }
    }
    Ok(())
}

// ============================================================================
// Stage 3: Coalesced Writer Driving `HubWriteExecutor` + `message_repo`
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn bulk_writer_loop<F, C>(
    executor: HubWriteExecutor,
    pool: SqlitePool,
    attachments_root: Option<&Path>,
    mut rx: mpsc::Receiver<BulkWriteItem>,
    batch_size: usize,
    expected_gens: HashMap<TopicKey, DestructiveGenToken>,
    gen_registry: &'static TopicDestructiveGen,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: Arc<F>,
    on_topic_committed: Arc<C>,
) -> Result<StreamPassResult, String>
where
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
    C: Fn(&TopicKey, usize, bool) + Send + Sync + 'static,
{
    let mut pending_whole: Vec<WholeTopicFrameData> = Vec::with_capacity(MAX_COALESCED_TOPICS);
    let mut pending_whole_msgs: usize = 0;
    let mut skipped_streamed: HashSet<TopicKey> = HashSet::new();
    let mut stale_set: HashSet<TopicKey> = HashSet::new();
    let mut fallback_full_set: HashSet<TopicKey> = HashSet::new();
    let mut committed_topics: Vec<TopicKey> = Vec::new();
    let mut last_emit = Instant::now()
        .checked_sub(PROGRESS_EMIT_INTERVAL)
        .unwrap_or_else(Instant::now);

    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            maybe = rx.recv() => match maybe {
                Some(it) => it,
                None => break,
            },
        };

        match item {
            BulkWriteItem::WholeTopic(topic) => {
                pending_whole_msgs += topic.messages.len();
                pending_whole.push(topic);
                if pending_whole.len() >= MAX_COALESCED_TOPICS || pending_whole_msgs >= batch_size {
                    flush_whole_topics(
                        &executor,
                        &pool,
                        attachments_root,
                        &mut pending_whole,
                        &expected_gens,
                        gen_registry,
                        &progress_state,
                        &on_progress,
                        &on_topic_committed,
                        &mut last_emit,
                        &mut committed_topics,
                        &mut stale_set,
                        &mut fallback_full_set,
                    )
                    .await?;
                    pending_whole_msgs = 0;
                }
            }
            BulkWriteItem::TopicStart { header } => {
                if !pending_whole.is_empty() {
                    flush_whole_topics(
                        &executor,
                        &pool,
                        attachments_root,
                        &mut pending_whole,
                        &expected_gens,
                        gen_registry,
                        &progress_state,
                        &on_progress,
                        &on_topic_committed,
                        &mut last_emit,
                        &mut committed_topics,
                        &mut stale_set,
                        &mut fallback_full_set,
                    )
                    .await?;
                    pending_whole_msgs = 0;
                }
                skipped_streamed.remove(&header.key);
                let mut p = progress_state.write().await;
                p.current_topic_id = Some(header.key.topic_id);
                maybe_emit_progress(&p, &on_progress, &mut last_emit);
            }
            BulkWriteItem::Messages {
                key,
                messages,
                start_version,
                start_topic_seq,
            } => {
                if skipped_streamed.contains(&key) || stale_set.contains(&key) {
                    continue;
                }
                let expected_gen = expected_gens.get(&key).copied();
                let cas_map =
                    resolve_cas_attachments_for_batch(&pool, attachments_root, &messages).await?;
                match apply_bulk_messages_batch(
                    &executor,
                    key.clone(),
                    messages,
                    cas_map,
                    start_version,
                    start_topic_seq,
                    expected_gen,
                    gen_registry,
                )
                .await?
                {
                    BulkBatchApplyOutcome::Written(written) => {
                        let mut p = progress_state.write().await;
                        p.synced_messages = p.synced_messages.saturating_add(written as u64);
                        p.current_topic_id = Some(key.topic_id);
                        maybe_emit_progress(&p, &on_progress, &mut last_emit);
                    }
                    BulkBatchApplyOutcome::SkippedStaleOrShielded => {
                        // Guard rejected stale version/seq or destructive shield BEFORE any write:
                        // skip all subsequent batches and TopicEnd for this topic cleanly.
                        skipped_streamed.insert(key);
                    }
                    BulkBatchApplyOutcome::StaleGen => {
                        stale_set.insert(key);
                    }
                }
            }
            BulkWriteItem::TopicEnd {
                key,
                messages,
                incremental,
                deleted_ids,
                snapshot_msg_ids,
                version,
                remote_msg_count,
                topic_seq,
                range_start,
                range_end,
            } => {
                if skipped_streamed.remove(&key) || stale_set.contains(&key) {
                    continue;
                }
                let expected_gen = expected_gens.get(&key).copied();
                let cas_map =
                    resolve_cas_attachments_for_batch(&pool, attachments_root, &messages).await?;
                let input = BulkTopicCommitInput {
                    key: key.clone(),
                    messages,
                    incremental,
                    deleted_ids,
                    snapshot_msg_ids,
                    version,
                    remote_msg_count,
                    topic_seq,
                    range_start,
                    range_end,
                    expected_gen,
                };
                match apply_bulk_finish_topic(&executor, input, cas_map, gen_registry).await? {
                    BulkTopicApplyOutcome::Committed {
                        written_messages,
                        history_reset,
                    } => {
                        committed_topics.push(key.clone());
                        on_topic_committed(&key, written_messages, history_reset);
                        let mut p = progress_state.write().await;
                        p.completed_topics = p.completed_topics.saturating_add(1);
                        p.synced_messages =
                            p.synced_messages.saturating_add(written_messages as u64);
                        p.current_topic_id = Some(key.topic_id);
                        maybe_emit_progress(&p, &on_progress, &mut last_emit);
                    }
                    BulkTopicApplyOutcome::FallbackFullNeeded { .. } => {
                        fallback_full_set.insert(key);
                    }
                    BulkTopicApplyOutcome::StaleGen => {
                        stale_set.insert(key);
                    }
                    BulkTopicApplyOutcome::SkippedStaleOrShielded => {}
                }
            }
        }
    }

    if !cancel.is_cancelled() && !pending_whole.is_empty() {
        flush_whole_topics(
            &executor,
            &pool,
            attachments_root,
            &mut pending_whole,
            &expected_gens,
            gen_registry,
            &progress_state,
            &on_progress,
            &on_topic_committed,
            &mut last_emit,
            &mut committed_topics,
            &mut stale_set,
            &mut fallback_full_set,
        )
        .await?;
    }

    Ok(StreamPassResult {
        committed_topics,
        stale_topics: stale_set.into_iter().collect(),
        fallback_full_topics: fallback_full_set.into_iter().collect(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn flush_whole_topics<F, C>(
    executor: &HubWriteExecutor,
    pool: &SqlitePool,
    attachments_root: Option<&Path>,
    pending_whole: &mut Vec<WholeTopicFrameData>,
    expected_gens: &HashMap<TopicKey, DestructiveGenToken>,
    gen_registry: &'static TopicDestructiveGen,
    progress_state: &Arc<RwLock<HubBulkProgress>>,
    on_progress: &Arc<F>,
    on_topic_committed: &Arc<C>,
    last_emit: &mut Instant,
    committed_topics: &mut Vec<TopicKey>,
    stale_set: &mut HashSet<TopicKey>,
    fallback_full_set: &mut HashSet<TopicKey>,
) -> Result<(), String>
where
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
    C: Fn(&TopicKey, usize, bool) + Send + Sync + 'static,
{
    if pending_whole.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(pending_whole);
    let all_msg_refs: Vec<&HubMessageDto> = batch.iter().flat_map(|t| t.messages.iter()).collect();
    let cas_map =
        resolve_cas_attachments_for_batch(pool, attachments_root, &all_msg_refs).await?;

    let inputs: Vec<BulkTopicCommitInput> = batch
        .into_iter()
        .map(|t| {
            let expected_gen = expected_gens.get(&t.key).copied();
            BulkTopicCommitInput {
                key: t.key,
                messages: t.messages,
                incremental: t.incremental,
                deleted_ids: t.deleted_ids,
                snapshot_msg_ids: None,
                version: t.version,
                remote_msg_count: t.remote_msg_count,
                topic_seq: t.topic_seq,
                range_start: t.range_start,
                range_end: t.range_end,
                expected_gen,
            }
        })
        .collect();

    let outcomes = apply_bulk_whole_topics(executor, inputs, cas_map, gen_registry).await?;
    let mut completed_delta = 0usize;
    let mut written_delta = 0u64;
    let mut last_topic_id: Option<String> = None;

    for (key, outcome) in outcomes {
        match outcome {
            BulkTopicApplyOutcome::Committed {
                written_messages,
                history_reset,
            } => {
                completed_delta += 1;
                written_delta = written_delta.saturating_add(written_messages as u64);
                last_topic_id = Some(key.topic_id.clone());
                committed_topics.push(key.clone());
                on_topic_committed(&key, written_messages, history_reset);
            }
            BulkTopicApplyOutcome::FallbackFullNeeded { .. } => {
                fallback_full_set.insert(key);
            }
            BulkTopicApplyOutcome::StaleGen => {
                stale_set.insert(key);
            }
            BulkTopicApplyOutcome::SkippedStaleOrShielded => {}
        }
    }

    if completed_delta > 0 {
        let mut p = progress_state.write().await;
        p.completed_topics = p.completed_topics.saturating_add(completed_delta);
        p.synced_messages = p.synced_messages.saturating_add(written_delta);
        if last_topic_id.is_some() {
            p.current_topic_id = last_topic_id;
        }
        maybe_emit_progress(&p, on_progress, last_emit);
    }

    Ok(())
}

fn maybe_emit_progress<F>(
    progress: &HubBulkProgress,
    on_progress: &Arc<F>,
    last_emit: &mut Instant,
) where
    F: Fn(&HubBulkProgress),
{
    let now = Instant::now();
    if now.duration_since(*last_emit) >= PROGRESS_EMIT_INTERVAL {
        *last_emit = now;
        on_progress(progress);
    }
}
