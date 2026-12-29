//! Wire-speed streaming `POST /hub/bulk/messages` consumer.
//!
//! Architecture:
//!   reqwest `bytes_stream()`
//!     -> incremental `zstd::stream::raw::Decoder` (no full buffering)
//!     -> NDJSON line splitter (`topic_start` / `message` / `topic_end`)
//!     -> bounded `tokio::sync::mpsc::channel` (backpressure)
//!     -> batched SQLite writer (`2,000–5,000` rows/tx via `DbState::write_transaction("hub.bulk")`,
//!        ZERO `render_cache` pre-compilation, updating `loaded_ranges_json` & `last_synced_seq`
//!        on every `topic_end` for native topic-level resumability & cancellation).

use super::apply::{
    purge_remote_messages_in_topic, recompute_topic_activity, resolve_cas_attachments_for_batch,
    upsert_hub_messages_in_tx,
};
use super::client::HubClient;
use super::types::{
    clamp_loaded_ranges, is_fully_loaded, merge_loaded_ranges, parse_loaded_ranges,
    serialize_loaded_ranges, HubBulkFrame, HubBulkProgress, HubBulkRequest, HubBulkStatus,
    HubBulkTopicTarget, HubMessageDto, LoadedRange,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::topic_types::TopicKey;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const DECOMPRESS_BUF_SIZE: usize = 64 * 1024;
const MAX_NDJSON_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Commit 2,500 rows per SQLite transaction (within the 2,000–5,000 target window).
const DEFAULT_BULK_BATCH_SIZE: usize = 2_500;
const BULK_CHANNEL_CAPACITY: usize = 8;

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
        range_start: Option<i64>,
        range_end: Option<i64>,
        history_revision: String,
        remote_msg_count: i64,
        topic_seq: i64,
    },
}

/// Query SQLite (`<1ms`) for live synced topics that are either not completely cached
/// (`loaded_ranges_json != [[0, remote_msg_count - 1]]`) or behind `remote_change_seq`.
pub async fn find_pending_bulk_topics(
    pool: &SqlitePool,
    filter_keys: Option<&[TopicKey]>,
) -> Result<Vec<HubBulkTopicTarget>, String> {
    let rows = sqlx::query(
        "SELECT owner_type, owner_id, topic_id, remote_msg_count, loaded_ranges_json,
                remote_change_seq, last_synced_seq
         FROM topics
         WHERE deleted_at IS NULL AND remote_msg_count IS NOT NULL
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
        let remote_msg_count: i64 = row.try_get("remote_msg_count").map_err(|e| e.to_string())?;
        let ranges_json: String = row.try_get("loaded_ranges_json").map_err(|e| e.to_string())?;
        let remote_change_seq: i64 =
            row.try_get("remote_change_seq").map_err(|e| e.to_string())?;
        let last_synced_seq: i64 = row.try_get("last_synced_seq").map_err(|e| e.to_string())?;

        let ranges = parse_loaded_ranges(&ranges_json);
        let fully_loaded = is_fully_loaded(&ranges, remote_msg_count);
        let needs_sync = !fully_loaded || last_synced_seq < remote_change_seq;
        if needs_sync {
            pending.push(HubBulkTopicTarget {
                owner_type,
                owner_id,
                topic_id,
                // Always pull complete topic snapshot when ranges are incomplete or dirty
                // so topic_end guarantees contiguous [[0, N-1]] without orphan deletions.
                since_seq: None,
            });
        }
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
pub async fn run_bulk_cache<F>(
    db: DbState,
    client: HubClient,
    attachments_root: Option<PathBuf>,
    filter_keys: Option<Vec<TopicKey>>,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: F,
) -> Result<HubBulkProgress, String>
where
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
{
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

    run_bulk_from_byte_stream(
        db,
        attachments_root,
        byte_stream,
        DEFAULT_BULK_BATCH_SIZE,
        cancel,
        progress_state,
        on_progress,
    )
    .await
}

/// Core reusable streaming ingestion pipeline (tested directly with synthetic zstd streams).
pub(crate) async fn run_bulk_from_byte_stream<S, F>(
    db: DbState,
    attachments_root: Option<PathBuf>,
    byte_stream: S,
    batch_size: usize,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: F,
) -> Result<HubBulkProgress, String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin + Send + 'static,
    F: Fn(&HubBulkProgress) + Send + Sync + 'static,
{
    let batch_size = batch_size.clamp(1, 5_000);
    let (tx, rx) = mpsc::channel::<BulkWriteItem>(BULK_CHANNEL_CAPACITY);
    let on_progress = Arc::new(on_progress);

    // Stage 2: Batched SQLite writer task
    let writer_db = db.clone();
    let writer_cancel = cancel.clone();
    let writer_progress = progress_state.clone();
    let writer_cb = on_progress.clone();
    let writer_handle = tokio::spawn(async move {
        bulk_writer_loop(
            writer_db,
            attachments_root.as_deref(),
            rx,
            writer_cancel,
            writer_progress,
            writer_cb,
        )
        .await
    });

    // Stage 1: Streaming network + zstd decode + NDJSON framing task
    let reader_cancel = cancel.clone();
    let reader_res = bulk_reader_loop(byte_stream, tx, batch_size, reader_cancel).await;
    let writer_res = writer_handle
        .await
        .map_err(|e| format!("Bulk SQLite 写任务崩溃: {e}"))?;

    if cancel.is_cancelled() {
        let mut p = progress_state.write().await;
        p.status = HubBulkStatus::Cancelled;
        p.current_topic_id = None;
        on_progress(&p);
        return Ok(p.clone());
    }

    match (reader_res, writer_res) {
        (Ok(()), Ok(())) => {
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Completed;
            p.current_topic_id = None;
            p.last_error = None;
            on_progress(&p);
            Ok(p.clone())
        }
        (Err(err), _) | (_, Err(err)) => {
            let mut p = progress_state.write().await;
            p.status = HubBulkStatus::Error;
            p.current_topic_id = None;
            p.last_error = Some(err.clone());
            on_progress(&p);
            Err(err)
        }
    }
}

async fn bulk_reader_loop<S>(
    mut stream: S,
    tx: mpsc::Sender<BulkWriteItem>,
    batch_size: usize,
    cancel: CancellationToken,
) -> Result<(), String>
where
    S: Stream<Item = Result<Bytes, String>> + Unpin,
{
    let mut decoder = StreamingNdjsonDecoder::new();
    let mut current_topic: Option<TopicKey> = None;
    let mut pending_msgs: Vec<HubMessageDto> = Vec::with_capacity(batch_size.min(4096));
    let mut outgoing: Vec<BulkWriteItem> = Vec::new();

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

        decoder.push_chunk(&chunk, &mut |line| {
            handle_bulk_frame_line(line, &mut current_topic, &mut pending_msgs, batch_size, &mut outgoing)
        })?;

        for item in outgoing.drain(..) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(()),
                send_res = tx.send(item) => {
                    if send_res.is_err() {
                        return Err("Bulk SQLite 写通道已提前关闭".to_string());
                    }
                }
            }
        }
    }

    decoder.finish(&mut |line| {
        handle_bulk_frame_line(line, &mut current_topic, &mut pending_msgs, batch_size, &mut outgoing)
    })?;

    for item in outgoing.drain(..) {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            send_res = tx.send(item) => {
                if send_res.is_err() {
                    return Err("Bulk SQLite 写通道已提前关闭".to_string());
                }
            }
        }
    }

    if let Some(unfinished) = current_topic {
        return Err(format!(
            "Bulk 流提前结束：话题 {} 缺少 topic_end 帧",
            unfinished.topic_id
        ));
    }

    Ok(())
}

fn handle_bulk_frame_line(
    line: &[u8],
    current_topic: &mut Option<TopicKey>,
    pending_msgs: &mut Vec<HubMessageDto>,
    batch_size: usize,
    outgoing: &mut Vec<BulkWriteItem>,
) -> Result<(), String> {
    let frame: HubBulkFrame = serde_json::from_slice(line)
        .map_err(|e| format!("解析 Bulk NDJSON 帧失败: {e}"))?;
    match frame {
        HubBulkFrame::TopicStart {
            owner_type,
            owner_id,
            topic_id,
            ..
        } => {
            // Discard any unfinished messages from an aborted prior topic and reset
            // this topic's remote cache before inserting fresh batches so deletions don't leave ghosts.
            pending_msgs.clear();
            let key = TopicKey::new(owner_type, owner_id, topic_id);
            *current_topic = Some(key.clone());
            outgoing.push(BulkWriteItem::TopicStart { key });
        }
        HubBulkFrame::Message(msg) => {
            if let Some(key) = current_topic.as_ref() {
                pending_msgs.push(msg);
                if pending_msgs.len() >= batch_size {
                    let batch = std::mem::replace(
                        pending_msgs,
                        Vec::with_capacity(batch_size.min(4096)),
                    );
                    outgoing.push(BulkWriteItem::Messages {
                        key: key.clone(),
                        messages: batch,
                    });
                }
            }
        }
        HubBulkFrame::TopicEnd {
            owner_type,
            owner_id,
            topic_id,
            range_start,
            range_end,
            history_revision,
            remote_msg_count,
            topic_seq,
            ..
        } => {
            let key = TopicKey::new(owner_type, owner_id, topic_id);
            let tail_batch = std::mem::take(pending_msgs);
            *current_topic = None;
            outgoing.push(BulkWriteItem::TopicEnd {
                key,
                messages: tail_batch,
                range_start,
                range_end,
                history_revision,
                remote_msg_count,
                topic_seq,
            });
        }
    }
    Ok(())
}

async fn bulk_writer_loop<F>(
    db: DbState,
    attachments_root: Option<&Path>,
    mut rx: mpsc::Receiver<BulkWriteItem>,
    cancel: CancellationToken,
    progress_state: Arc<RwLock<HubBulkProgress>>,
    on_progress: Arc<F>,
) -> Result<(), String>
where
    F: Fn(&HubBulkProgress) + Send + Sync,
{
    while let Some(item) = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        item = rx.recv() => item,
    } {
        match item {
            BulkWriteItem::TopicStart { key } => {
                {
                    let mut p = progress_state.write().await;
                    p.current_topic_id = Some(key.topic_id.clone());
                }
                let mut tx = db.write_transaction("hub.bulk").await?;
                let topic_live: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                         SELECT 1 FROM topics
                         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
                     )",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                if topic_live {
                    // Purge stale remote messages before re-streaming full topic (preserves 'local' & active_generations).
                    // Resetting loaded_ranges_json & last_synced_seq also guarantees clean resumability on cancellation.
                    purge_remote_messages_in_topic(&mut tx, &key, false, false).await?;
                    sqlx::query(
                        "UPDATE topics
                         SET loaded_ranges_json = '[]',
                             last_synced_seq = 0
                         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
                    )
                    .bind(&key.owner_type)
                    .bind(&key.owner_id)
                    .bind(&key.topic_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                tx.commit().await?;
            }
            BulkWriteItem::Messages { key, messages } => {
                let batch_len = messages.len() as u64;
                {
                    let mut p = progress_state.write().await;
                    p.current_topic_id = Some(key.topic_id.clone());
                }
                let cas_map =
                    resolve_cas_attachments_for_batch(&db.pool, attachments_root, &messages)
                        .await?;
                let mut tx = db.write_transaction("hub.bulk").await?;
                let topic_live: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                         SELECT 1 FROM topics
                         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL
                     )",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
                if topic_live {
                    upsert_hub_messages_in_tx(&mut tx, &key, &messages, &cas_map).await?;
                }
                tx.commit().await?;

                let mut p = progress_state.write().await;
                p.synced_messages = p.synced_messages.saturating_add(batch_len);
                on_progress(&p);
            }
            BulkWriteItem::TopicEnd {
                key,
                messages,
                range_start,
                range_end,
                history_revision,
                remote_msg_count,
                topic_seq,
            } => {
                let batch_len = messages.len() as u64;
                let cas_map = if !messages.is_empty() {
                    resolve_cas_attachments_for_batch(&db.pool, attachments_root, &messages).await?
                } else {
                    std::collections::HashMap::new()
                };

                let mut tx = db.write_transaction("hub.bulk").await?;
                let topic_row = sqlx::query(
                    "SELECT loaded_ranges_json, last_synced_seq
                     FROM topics
                     WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
                )
                .bind(&key.owner_type)
                .bind(&key.owner_id)
                .bind(&key.topic_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;

                if let Some(row) = topic_row {
                    let prev_ranges_json: String =
                        row.try_get("loaded_ranges_json").map_err(|e| e.to_string())?;
                    let prev_synced_seq: i64 =
                        row.try_get("last_synced_seq").map_err(|e| e.to_string())?;

                    if !messages.is_empty() {
                        upsert_hub_messages_in_tx(&mut tx, &key, &messages, &cas_map).await?;
                    }

                    let remote_count = remote_msg_count.max(0);
                    let next_ranges = if remote_count == 0 {
                        purge_remote_messages_in_topic(&mut tx, &key, false, false).await?;
                        Vec::new()
                    } else {
                        // Purge any residual `'legacy'` rows once full bulk mirror completes.
                        purge_remote_messages_in_topic(&mut tx, &key, true, false).await?;
                        let added = match (range_start, range_end) {
                            (Some(lo), Some(hi)) => Some(LoadedRange(lo, hi)),
                            _ => Some(LoadedRange(0, remote_count - 1)),
                        };
                        let prev = parse_loaded_ranges(&prev_ranges_json);
                        clamp_loaded_ranges(merge_loaded_ranges(prev, added), remote_count)
                    };
                    let next_ranges_json = serialize_loaded_ranges(&next_ranges);
                    let next_synced_seq = prev_synced_seq.max(topic_seq.max(0));

                    sqlx::query(
                        "UPDATE topics
                         SET loaded_ranges_json = ?,
                             remote_msg_count = ?,
                             remote_revision = CASE WHEN ? <> '' THEN ? ELSE remote_revision END,
                             remote_change_seq = MAX(remote_change_seq, ?),
                             last_synced_seq = ?
                         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
                    )
                    .bind(&next_ranges_json)
                    .bind(remote_count)
                    .bind(&history_revision)
                    .bind(&history_revision)
                    .bind(topic_seq.max(0))
                    .bind(next_synced_seq)
                    .bind(&key.owner_type)
                    .bind(&key.owner_id)
                    .bind(&key.topic_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;

                    recompute_topic_activity(&mut tx, &key).await?;
                }
                tx.commit().await?;

                let mut p = progress_state.write().await;
                p.synced_messages = p.synced_messages.saturating_add(batch_len);
                p.completed_topics = p.completed_topics.saturating_add(1);
                p.current_topic_id = Some(key.topic_id.clone());
                on_progress(&p);
            }
        }
    }
    Ok(())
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
    use std::path::PathBuf;

    async fn create_test_db() -> DbState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(":memory:")
                    .pragma("foreign_keys", "1"),
            )
            .await
            .unwrap();
        for sql in [
            include_str!("../../../migrations/0100_baseline_v2.sql"),
            include_str!("../../../migrations/0104_group_local_settings.sql"),
            include_str!("../../../migrations/0105_agent_voice_config.sql"),
            include_str!("../../../migrations/0106_attachment_extraction_version.sql"),
            include_str!("../../../migrations/0108_attachment_hidden_in_context.sql"),
            include_str!("../../../migrations/0109_hub_foundation.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        }
        DbState::new(pool, PathBuf::new())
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
        let db = create_test_db().await;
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
                    config_hash: "h".into(),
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
                        topic_ordinal: Some(0),
                        config_hash: "c1".into(),
                        content_revision: 1,
                        metadata: json!({}),
                        locked: Some(true),
                        unread: Some(false),
                        msg_count: 3,
                        last_message_at: 2000,
                        change_seq: 40,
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
                        topic_ordinal: Some(1),
                        config_hash: "c2".into(),
                        content_revision: 2,
                        metadata: json!({}),
                        locked: Some(true),
                        unread: Some(false),
                        msg_count: 2,
                        last_message_at: 1900,
                        change_seq: 50,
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
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 3,
                topic_seq: 40,
            },
            HubBulkFrame::Message(make_msg("m0", 0, "alpha bulk text")),
            HubBulkFrame::Message(make_msg("m1", 1, "beta bulk text")),
            HubBulkFrame::Message(make_msg("m2", 2, "gamma bulk text")),
            HubBulkFrame::TopicEnd {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                count: 3,
                range_start: Some(0),
                range_end: Some(2),
                history_reset_seq: 0,
                history_revision: "ep1:0".into(),
                remote_msg_count: 3,
                topic_seq: 40,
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

        // Resumability: next find_pending_bulk_topics MUST skip t1 and return ONLY t2!
        let pending_after = find_pending_bulk_topics(&db.pool, None).await.unwrap();
        assert_eq!(pending_after.len(), 1);
        assert_eq!(pending_after[0].topic_id, "t2");

        // Re-mirroring t1 after a desktop deletion must purge ghost 'hub' row while preserving 'local' unsynced row!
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
                history_reset_seq: 45,
                history_revision: "ep1:45".into(),
                remote_msg_count: 1,
                topic_seq: 45,
            },
            HubBulkFrame::Message(make_msg("m0", 0, "alpha survives")),
            HubBulkFrame::TopicEnd {
                owner_type: "agent".into(),
                owner_id: "a1".into(),
                topic_id: "t1".into(),
                count: 1,
                range_start: Some(0),
                range_end: Some(0),
                history_reset_seq: 45,
                history_revision: "ep1:45".into(),
                remote_msg_count: 1,
                topic_seq: 45,
            },
        ];
        let remirror_bytes = zstd_compress_ndjson(&remirror_frames);
        run_bulk_from_byte_stream(
            db.clone(),
            None,
            futures_util::stream::iter(vec![Ok(Bytes::from(remirror_bytes))]),
            2,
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
            CancellationToken::new(),
            trunc_prog,
            |_| {},
        )
        .await
        .expect_err("truncated zstd stream must fail");
        assert!(err.contains("截断") || err.contains("topic_end"), "{err}");
    }
}
