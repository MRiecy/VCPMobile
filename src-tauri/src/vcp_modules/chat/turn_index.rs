use crate::vcp_modules::chat::context_sanitizer::strip_thought_chains;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::ports::{OrdinalRange, TopicCacheState};
use crate::vcp_modules::topic_types::TopicKey;
use lazy_static::lazy_static;
use lru::LruCache;
use regex::Regex;
use serde::Serialize;
use sqlx::{FromRow, QueryBuilder, Row, Sqlite};
use std::num::NonZeroUsize;
use std::sync::{Mutex as StdMutex, OnceLock};
use tauri::State;

const MAX_TURN_INDEX_ITEMS: usize = 2000;
const SLICE_LIMIT_CHARS: i64 = 2048;
const USER_PREVIEW_MAX_CHARS: usize = 80;
const REPLY_PREVIEW_MAX_CHARS: usize = 100;
const TURN_INDEX_CACHE_CAPACITY: usize = 64;

#[derive(Clone, PartialEq, Eq)]
struct TurnIndexCacheStamp {
    last_message_updated_at: i64,
    msg_count: i64,
    cache_state: Option<TopicCacheState>,
}

type TurnIndexCache = LruCache<TopicKey, (TurnIndexCacheStamp, TopicTurnIndex)>;

fn turn_index_cache() -> &'static StdMutex<TurnIndexCache> {
    static CACHE: OnceLock<StdMutex<TurnIndexCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let cap = NonZeroUsize::new(TURN_INDEX_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN);
        StdMutex::new(LruCache::new(cap))
    })
}

lazy_static! {
    static ref CLOSED_THINK_TAG_RE: Regex =
        Regex::new(r"(?is)<think(?:ing)?>[\s\S]*?</think(?:ing)?>").unwrap();
    static ref CLOSED_VCP_THOUGHT_RE: Regex =
        Regex::new(r#"\[--- VCP元思考链(?::\s*"[^"]*")?\s*---\][\s\S]*?\[--- 元思考链结束 ---\]"#)
            .unwrap();
    static ref UNCLOSED_THINK_TAG_RE: Regex = Regex::new(r"(?is)<think(?:ing)?>[\s\S]*$").unwrap();
    static ref UNCLOSED_VCP_THOUGHT_RE: Regex = Regex::new(r"\[--- VCP元思考链[\s\S]*$").unwrap();
    static ref CLOSED_TOOL_REQUEST_RE: Regex =
        Regex::new(r"(?s)<<<\[TOOL_REQUEST\]>>>[\s\S]*?<<<\[END_TOOL_REQUEST\]>>>").unwrap();
    static ref UNCLOSED_TOOL_REQUEST_RE: Regex =
        Regex::new(r"(?s)<<<\[TOOL_REQUEST\]>>>[\s\S]*$").unwrap();
    static ref CLOSED_TOOL_RESULT_RE: Regex =
        Regex::new(r"(?s)\[\[VCP调用结果信息汇总:[\s\S]*?VCP调用结果结束\]\]").unwrap();
    static ref UNCLOSED_TOOL_RESULT_RE: Regex =
        Regex::new(r"(?s)\[\[VCP调用结果信息汇总:[\s\S]*$").unwrap();
    static ref CLOSED_DAILY_NOTE_RE: Regex =
        Regex::new(r"(?s)<<<DailyNoteStart>>>[\s\S]*?<<<DailyNoteEnd>>>").unwrap();
    static ref UNCLOSED_DAILY_NOTE_RE: Regex =
        Regex::new(r"(?s)<<<DailyNoteStart>>>[\s\S]*$").unwrap();
    static ref ROLE_DIVIDE_RE: Regex =
        Regex::new(r"<<<\[END_ROLE_DIVIDE_USER\]>>>|<!--brk-->").unwrap();
    static ref HTML_TAG_RE: Regex = Regex::new(r"<[^>]+>").unwrap();
    static ref CODE_FENCE_RE: Regex = Regex::new(r"(?m)^[ \t]*```[^\n]*").unwrap();
    static ref MD_IMAGE_RE: Regex = Regex::new(r"!\[([^\]]*)\]\([^)]*\)").unwrap();
    static ref MD_LINK_RE: Regex = Regex::new(r"\[([^\]]+)\]\([^)]*\)").unwrap();
    static ref MD_LINE_PREFIX_RE: Regex =
        Regex::new(r"(?m)^[ \t]*(?:#{1,6}\s+|>\s+|[-*+]\s+)").unwrap();
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TopicTurnIndexItem {
    pub msg_id: String,
    pub turn_index: usize,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_ordinal: Option<i64>,
    pub user_preview: String,
    pub reply_preview: String,
    pub attachment_count: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TopicTurnIndex {
    pub total_turns: usize,
    pub truncated: bool,
    pub fully_synced: bool,
    pub items: Vec<TopicTurnIndexItem>,
}

#[derive(FromRow)]
struct TurnQueryRow {
    msg_id: String,
    role: String,
    timestamp: i64,
    remote_ordinal: Option<i64>,
    preview_slice: String,
    attachment_count: i64,
}

fn strip_protocol_and_markdown(raw: &str) -> String {
    let s = strip_thought_chains(raw);
    let s = CLOSED_THINK_TAG_RE.replace_all(&s, " ");
    let s = CLOSED_VCP_THOUGHT_RE.replace_all(&s, " ");
    let s = UNCLOSED_THINK_TAG_RE.replace_all(&s, " ");
    let s = UNCLOSED_VCP_THOUGHT_RE.replace_all(&s, " ");
    let s = CLOSED_TOOL_REQUEST_RE.replace_all(&s, " ");
    let s = UNCLOSED_TOOL_REQUEST_RE.replace_all(&s, " ");
    let s = CLOSED_TOOL_RESULT_RE.replace_all(&s, " ");
    let s = UNCLOSED_TOOL_RESULT_RE.replace_all(&s, " ");
    let s = CLOSED_DAILY_NOTE_RE.replace_all(&s, " ");
    let s = UNCLOSED_DAILY_NOTE_RE.replace_all(&s, " ");
    let s = ROLE_DIVIDE_RE.replace_all(&s, " ");
    let s = HTML_TAG_RE.replace_all(&s, " ");
    let s = CODE_FENCE_RE.replace_all(&s, " ");
    let s = MD_IMAGE_RE.replace_all(&s, |caps: &regex::Captures| {
        let alt = caps[1].trim();
        if alt.is_empty() {
            "[图片]".to_string()
        } else {
            alt.to_string()
        }
    });
    let s = MD_LINK_RE.replace_all(&s, "$1");
    let s = MD_LINE_PREFIX_RE.replace_all(&s, "");
    s.replace(['*', '_', '~', '`'], "")
}

pub(crate) fn extract_turn_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 || raw.trim().is_empty() {
        return String::new();
    }
    let cleaned = strip_protocol_and_markdown(raw);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn format_user_fallback(attachment_count: i64) -> String {
    if attachment_count <= 0 {
        String::new()
    } else if attachment_count == 1 {
        "[附件]".to_string()
    } else {
        format!("[{attachment_count} 个附件]")
    }
}

#[derive(Clone, Copy)]
enum TurnSegment {
    All,
    RemoteRange(OrdinalRange),
    RemoteRangeAndLocal(OrdinalRange),
    LocalOnly,
}

async fn fetch_turn_segment_rows(
    pool: &sqlx::SqlitePool,
    owner_type: &str,
    owner_id: &str,
    topic_id: &str,
    segment: TurnSegment,
) -> Result<Vec<TurnQueryRow>, String> {
    let mut q = QueryBuilder::<Sqlite>::new(
        "SELECT
            m.msg_id,
            m.role,
            m.timestamp,
            m.remote_ordinal,
            CASE
                WHEN m.role = 'assistant'
                    AND lower(substr(ltrim(m.content, char(9, 10, 13, 32)), 1, 7)) = '<think>'
                    AND instr(m.content, '</think>') > 0
                    THEN substr(m.content, instr(m.content, '</think>') + 8, ",
    );
    q.push_bind(SLICE_LIMIT_CHARS)
        .push(
            ")
                WHEN m.role = 'assistant'
                    AND lower(substr(ltrim(m.content, char(9, 10, 13, 32)), 1, 10)) = '<thinking>'
                    AND instr(m.content, '</thinking>') > 0
                    THEN substr(m.content, instr(m.content, '</thinking>') + 11, ",
        )
        .push_bind(SLICE_LIMIT_CHARS)
        .push(
            ")
                WHEN m.role = 'assistant'
                    AND substr(ltrim(m.content, char(9, 10, 13, 32)), 1, 13) = '[--- VCP元思考链'
                    AND instr(m.content, '[--- 元思考链结束 ---]') > 0
                    THEN substr(m.content, instr(m.content, '[--- 元思考链结束 ---]') + length('[--- 元思考链结束 ---]'), ",
        )
        .push_bind(SLICE_LIMIT_CHARS)
        .push(
            ")
                ELSE substr(m.content, 1, ",
        )
        .push_bind(SLICE_LIMIT_CHARS)
        .push(
            ")
            END AS preview_slice,
            CASE
                WHEN m.role = 'user' THEN (
                    SELECT COUNT(*)
                    FROM message_attachments ma
                    WHERE ma.owner_type = m.owner_type
                      AND ma.owner_id = m.owner_id
                      AND ma.topic_id = m.topic_id
                      AND ma.msg_id = m.msg_id
                )
                ELSE 0
            END AS attachment_count
        FROM messages m
        WHERE m.owner_type = ",
        )
        .push_bind(owner_type)
        .push(" AND m.owner_id = ")
        .push_bind(owner_id)
        .push(" AND m.topic_id = ")
        .push_bind(topic_id)
        .push(" AND m.deleted_at IS NULL AND m.role IN ('user', 'assistant')");

    match segment {
        TurnSegment::All => {}
        TurnSegment::RemoteRange(range) => {
            q.push(" AND COALESCE(m.remote_ordinal, 9223372036854775807) BETWEEN ")
                .push_bind(range.lo)
                .push(" AND ")
                .push_bind(range.hi);
        }
        TurnSegment::RemoteRangeAndLocal(range) => {
            q.push(" AND COALESCE(m.remote_ordinal, 9223372036854775807) >= ")
                .push_bind(range.lo)
                .push(" AND (COALESCE(m.remote_ordinal, 9223372036854775807) <= ")
                .push_bind(range.hi)
                .push(" OR COALESCE(m.remote_ordinal, 9223372036854775807) = 9223372036854775807)");
        }
        TurnSegment::LocalOnly => {
            q.push(" AND COALESCE(m.remote_ordinal, 9223372036854775807) = 9223372036854775807");
        }
    }

    q.push(" ORDER BY COALESCE(m.remote_ordinal, 9223372036854775807) ASC, m.timestamp ASC, m.msg_id ASC");
    q.build_query_as::<TurnQueryRow>()
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())
}

fn build_turn_index_from_segments(
    segment_rows: Vec<Vec<TurnQueryRow>>,
    fully_synced: bool,
) -> TopicTurnIndex {
    let mut items: Vec<TopicTurnIndexItem> = Vec::new();
    for rows in segment_rows {
        let segment_start = items.len();
        for row in rows {
            if row.role == "user" {
                let mut user_preview =
                    extract_turn_preview(&row.preview_slice, USER_PREVIEW_MAX_CHARS);
                if user_preview.is_empty() {
                    user_preview = format_user_fallback(row.attachment_count);
                }
                let turn_index = items.len() + 1;
                items.push(TopicTurnIndexItem {
                    msg_id: row.msg_id,
                    turn_index,
                    timestamp: row.timestamp,
                    remote_ordinal: row.remote_ordinal,
                    user_preview,
                    reply_preview: String::new(),
                    attachment_count: row.attachment_count,
                });
            } else if row.role == "assistant" && items.len() > segment_start {
                if let Some(last) = items.last_mut() {
                    if last.reply_preview.is_empty() {
                        let reply =
                            extract_turn_preview(&row.preview_slice, REPLY_PREVIEW_MAX_CHARS);
                        if !reply.is_empty() {
                            last.reply_preview = reply;
                        }
                    }
                }
            }
        }
    }

    let total_turns = items.len();
    let truncated = total_turns > MAX_TURN_INDEX_ITEMS;
    if truncated {
        let excess = total_turns - MAX_TURN_INDEX_ITEMS;
        items.drain(..excess);
    }

    TopicTurnIndex {
        total_turns,
        truncated,
        fully_synced,
        items,
    }
}

pub(crate) async fn query_topic_turn_index(
    pool: &sqlx::SqlitePool,
    owner_type: &str,
    owner_id: &str,
    topic_id: &str,
) -> Result<TopicTurnIndex, String> {
    let topic_key = TopicKey::new(owner_type, owner_id, topic_id);
    let topic_row = sqlx::query(
        "SELECT msg_count, last_message_updated_at,
                remote_msg_count, remote_epoch, remote_reset_seq, last_synced_seq,
                tail_lo, tail_seq, around_lo, around_hi
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL AND is_archived = 0",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(topic_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;

    let Some(topic_row) = topic_row else {
        turn_index_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop(&topic_key);
        return Ok(TopicTurnIndex {
            total_turns: 0,
            truncated: false,
            fully_synced: true,
            items: Vec::new(),
        });
    };

    let msg_count: i64 = topic_row.try_get("msg_count").unwrap_or(0);
    let last_message_updated_at: i64 = topic_row.try_get("last_message_updated_at").unwrap_or(0);
    let cache_state: Option<TopicCacheState> = TopicCacheState::from_optional_db_columns(
        topic_row.try_get("remote_msg_count").ok().flatten(),
        topic_row
            .try_get::<String, _>("remote_epoch")
            .unwrap_or_default(),
        topic_row.try_get("remote_reset_seq").unwrap_or(0),
        topic_row.try_get("last_synced_seq").unwrap_or(0),
        topic_row.try_get("tail_lo").ok().flatten(),
        topic_row.try_get("tail_seq").unwrap_or(0),
        topic_row.try_get("around_lo").ok().flatten(),
        topic_row.try_get("around_hi").ok().flatten(),
    );

    let stamp = TurnIndexCacheStamp {
        last_message_updated_at,
        msg_count,
        cache_state: cache_state.clone(),
    };
    {
        let mut cache = turn_index_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, cached_index)) = cache.get(&topic_key) {
            if cached_stamp == &stamp {
                return Ok(cached_index.clone());
            }
        }
    }

    let fully_synced = cache_state
        .as_ref()
        .is_none_or(TopicCacheState::is_fully_loaded);

    // Read contiguous segments independently so mid-history `around` search islands
    // never splice an assistant reply across an uncached hole onto an earlier user turn.
    let mut segments: Vec<TurnSegment> = Vec::with_capacity(2);
    match cache_state.as_ref() {
        None => segments.push(TurnSegment::All),
        Some(state) => {
            if let Some(around) = state.around_range() {
                segments.push(TurnSegment::RemoteRange(around));
            }
            if let Some(tail) = state.tail_range() {
                segments.push(TurnSegment::RemoteRangeAndLocal(tail));
            } else {
                segments.push(TurnSegment::LocalOnly);
            }
        }
    }

    let mut segment_rows: Vec<Vec<TurnQueryRow>> = Vec::with_capacity(segments.len());
    for segment in segments {
        segment_rows
            .push(fetch_turn_segment_rows(pool, owner_type, owner_id, topic_id, segment).await?);
    }

    // Offload heavy 16-regex protocol/Markdown stripping onto Tokio's blocking pool (Rust R3).
    let index =
        tokio::task::spawn_blocking(move || build_turn_index_from_segments(segment_rows, fully_synced))
            .await
            .map_err(|e| format!("轮次目录构建任务异常: {e}"))?;

    turn_index_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(topic_key, (stamp, index.clone()));

    Ok(index)
}

#[tauri::command]
pub async fn get_topic_turn_index(
    db: State<'_, DbState>,
    owner_type: String,
    owner_id: String,
    topic_id: String,
) -> Result<TopicTurnIndex, String> {
    query_topic_turn_index(&db.pool, &owner_type, &owner_id, &topic_id).await
}
