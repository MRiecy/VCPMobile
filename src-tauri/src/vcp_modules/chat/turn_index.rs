use crate::vcp_modules::chat::context_sanitizer::strip_thought_chains;
use crate::vcp_modules::db_manager::DbState;
use lazy_static::lazy_static;
use regex::Regex;
use serde::Serialize;
use sqlx::FromRow;
use tauri::State;

const MAX_TURN_INDEX_ITEMS: usize = 2000;
const SLICE_LIMIT_CHARS: i64 = 2048;
const USER_PREVIEW_MAX_CHARS: usize = 80;
const REPLY_PREVIEW_MAX_CHARS: usize = 100;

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

pub(crate) async fn query_topic_turn_index(
    pool: &sqlx::SqlitePool,
    owner_type: &str,
    owner_id: &str,
    topic_id: &str,
) -> Result<TopicTurnIndex, String> {
    let topic_meta: Option<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT remote_msg_count, last_synced_seq
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(topic_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;

    let Some((remote_msg_count, last_synced_seq)) = topic_meta else {
        return Ok(TopicTurnIndex {
            total_turns: 0,
            truncated: false,
            fully_synced: true,
            items: Vec::new(),
        });
    };

    let fully_synced =
        remote_msg_count.is_none() || remote_msg_count == Some(0) || last_synced_seq > 0;

    let rows: Vec<TurnQueryRow> = sqlx::query_as(
        "SELECT
            m.msg_id,
            m.role,
            m.timestamp,
            m.remote_ordinal,
            CASE
                WHEN m.role = 'assistant'
                    AND lower(substr(ltrim(m.content, char(9, 10, 13, 32)), 1, 7)) = '<think>'
                    AND instr(m.content, '</think>') > 0
                    THEN substr(m.content, instr(m.content, '</think>') + 8, ?)
                WHEN m.role = 'assistant'
                    AND lower(substr(ltrim(m.content, char(9, 10, 13, 32)), 1, 10)) = '<thinking>'
                    AND instr(m.content, '</thinking>') > 0
                    THEN substr(m.content, instr(m.content, '</thinking>') + 11, ?)
                WHEN m.role = 'assistant'
                    AND substr(ltrim(m.content, char(9, 10, 13, 32)), 1, 13) = '[--- VCP元思考链'
                    AND instr(m.content, '[--- 元思考链结束 ---]') > 0
                    THEN substr(m.content, instr(m.content, '[--- 元思考链结束 ---]') + length('[--- 元思考链结束 ---]'), ?)
                ELSE substr(m.content, 1, ?)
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
        WHERE m.owner_type = ?
          AND m.owner_id = ?
          AND m.topic_id = ?
          AND m.deleted_at IS NULL
          AND m.role IN ('user', 'assistant')
        ORDER BY COALESCE(m.remote_ordinal, 9223372036854775807) ASC, m.timestamp ASC, m.msg_id ASC",
    )
    .bind(SLICE_LIMIT_CHARS)
    .bind(SLICE_LIMIT_CHARS)
    .bind(SLICE_LIMIT_CHARS)
    .bind(SLICE_LIMIT_CHARS)
    .bind(owner_type)
    .bind(owner_id)
    .bind(topic_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    let mut items: Vec<TopicTurnIndexItem> = Vec::new();
    for row in rows {
        if row.role == "user" {
            let mut user_preview = extract_turn_preview(&row.preview_slice, USER_PREVIEW_MAX_CHARS);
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
        } else if row.role == "assistant" {
            if let Some(last) = items.last_mut() {
                if last.reply_preview.is_empty() {
                    let reply = extract_turn_preview(&row.preview_slice, REPLY_PREVIEW_MAX_CHARS);
                    if !reply.is_empty() {
                        last.reply_preview = reply;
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

    Ok(TopicTurnIndex {
        total_turns,
        truncated,
        fully_synced,
        items,
    })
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
