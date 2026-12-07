//! Isomorphic Local VCP Text Protocol + `vcptools` Single-Envelope Native FC Loop.
//!
//! Activated **only** when VCPMobile talks directly to an upstream LLM endpoint
//! (`ChatEndpointMode::Standard` | `ChatEndpointMode::Raw`) with active `attached_plugins`
//! on interactive agent chat (`reply_policy.is_none()`).
//!
//! Mirrors `VCPToolBox`'s `nativeToolDebug.js`, `nativeToolLoop.js`, `toolCallParser.js`,
//! and `toolResultBatch.js`:
//! 1. Injects the single-envelope `vcptools` function declaration (unless caller supplied `tools`).
//! 2. Streams SSE (or reads non-streaming JSON) into a single continuous `AuroraBuffer`,
//!    preserving live 33ms UI rendering across all tool rounds.
//! 3. Extracts tool calls via Dual Path:
//!    - Path 1 (VCP Text Protocol): `<<<[TOOL_REQUEST]>>> ... <<<[END_TOOL_REQUEST]>>>`
//!      (`key:「始」value「末」`), ignoring `<think>`, `<thought>`, `[--- VCP元思考链 ---]`,
//!      Markdown code fences/inline code, and `[[VCP调用结果信息汇总:...]]` regions.
//!    - Path 2 (Native FC): `delta.tool_calls` / `message.tool_calls` accepting either
//!      `function.name == "vcptools"` (with `tool_name` in `arguments`) or `function.name`
//!      directly matching an allowed attached plugin.
//! 4. Executes matched local plugins via `PluginHostState::execute_plugin` (with cancellation),
//!    appends canonical `<<<[VCP_TOOL_BATCH_START:{ts}]>>> ... <<<[VCP_TOOL_BATCH_END:{ts}]>>>`
//!    cards to the visible assistant stream, and feeds structured results into the next round.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use futures_util::{StreamExt, TryStreamExt};
use lazy_static::lazy_static;
use regex::Regex;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Map, Value};
use tauri::{ipc::Channel, AppHandle, Manager};
use tokio_util::codec::{Decoder, FramedRead};
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;

use crate::vcp_modules::aurora_pipeline::AuroraBuffer;
use crate::vcp_modules::chat::content_parser::{
    find_tool_batch_end, find_tool_result_end, TOOL_BATCH_START,
};
use crate::vcp_modules::infra::http_clients::{client, HttpProfile};
use crate::vcp_modules::plugin_host::PluginExecutionContext;
use crate::vcp_modules::topic_types::MessageKey;
use crate::vcp_modules::vcp_client::{
    deliver_request_event, StreamEvent, VcpRequestFailure, VcpRequestPayload, VcpResponse,
};

pub const MAX_LOCAL_TOOL_ROUNDS: usize = 5;
pub const VCPTOOLS_FUNCTION_NAME: &str = "vcptools";
pub const VCPTOOLS_DESCRIPTION: &str = "VCP tools support native function calling in addition to the <<<[TOOL_REQUEST]>>> text protocol. Submit one VCP tool request per call with tool_name, optional command, and tool parameters as top-level keys. Do not repeat the same request as a text tool block.";

const AURORA_RENDER_INTERVAL: Duration = Duration::from_millis(33);
const TOOL_REQUEST_OPEN: &str = "<<<[TOOL_REQUEST]>>>";
const TOOL_REQUEST_CLOSE: &str = "<<<[END_TOOL_REQUEST]>>>";
const TOOL_RESULT_OPEN: &str = "[[VCP调用结果信息汇总:";
const TOOL_RESULT_CLOSE: &str = "VCP调用结果结束]]";

static LAST_BATCH_TIMESTAMP_MS: AtomicI64 = AtomicI64::new(0);

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedLocalToolCall {
    pub call_id: Option<String>,
    pub tool_name: String,
    pub args: Value,
    pub native_wire_call: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutedLocalToolOutcome {
    pub call_id: Option<String>,
    pub tool_name: String,
    pub is_success: bool,
    pub formatted_result: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchPath {
    NativeFc,
    VcpText,
}

// ============================================================================
// 1. Single-Envelope `vcptools` Declaration (mirroring `nativeToolDebug.js`)
// ============================================================================

pub fn vcptools_tool_definition() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": VCPTOOLS_FUNCTION_NAME,
            "description": VCPTOOLS_DESCRIPTION,
            "strict": false,
            "parameters": {
                "type": "object",
                "additionalProperties": true
            }
        }
    }])
}

/// Injects the single-envelope `vcptools` declaration into `model_config` unless the caller
/// already provided `tools`, `tool_choice`, `functions`, or `function_call`.
pub fn inject_vcptools_declaration(model_config: &mut Value) {
    let Some(obj) = model_config.as_object_mut() else {
        return;
    };
    let has_existing = ["tools", "tool_choice", "functions", "function_call"]
        .iter()
        .any(|key| obj.contains_key(*key));
    if has_existing {
        return;
    }
    obj.insert("tools".to_string(), vcptools_tool_definition());
    obj.insert("tool_choice".to_string(), json!("auto"));
}

// ============================================================================
// 2. Path 1: VCP Text Protocol Extraction (mirroring `toolCallParser.js`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: usize,
    end: usize,
}

lazy_static! {
    static ref META_THOUGHT_OPEN_RE: Regex =
        Regex::new(r#"(?im)^[ \t]*\[--- VCP元思考链(?::\s*[^\]]*?)?\s*---\][ \t]*(?:\r?\n|$)"#)
            .unwrap();
    static ref META_THOUGHT_CLOSE_RE: Regex =
        Regex::new(r"(?im)^[ \t]*\[--- 元思考链结束 ---\][ \t]*(?:\r?\n|$)").unwrap();
    static ref REASONING_TAG_RE: Regex = Regex::new(
        r"(?i)<[ \t]*(/?)[ \t]*(think(?:ing)?|thought(?:s)?|antthinking)\b(?:[ \t]+[^>\r\n<]*?)?[ \t]*>"
    )
    .unwrap();
    static ref LINE_TOOL_OPEN_RE: Regex =
        Regex::new(r"(?im)^[ \t]*<<<\[TOOL_REQUEST\]>>>").unwrap();
    static ref FIELD_START_RE: Regex =
        Regex::new(r"(?i)^[「{]始(escape|exp)?[」}]").unwrap();
    static ref ANY_FIELD_START_RE: Regex =
        Regex::new(r"(?i)[「{]始(escape|exp)?[」}]").unwrap();
    static ref ANY_FIELD_END_RE: Regex =
        Regex::new(r"(?i)[「{]末(escape|exp)?[」}]").unwrap();
    static ref XML_TOOL_NAME_RE: Regex =
        Regex::new(r"(?is)<tool_name>(.*?)</tool_name>").unwrap();
    static ref BLANK_LINE_RE: Regex = Regex::new(r"\r?\n[ \t]*\r?\n").unwrap();
}

fn count_byte_run(bytes: &[u8], from: usize, target: u8) -> usize {
    let mut idx = from;
    while idx < bytes.len() && bytes[idx] == target {
        idx += 1;
    }
    idx - from
}

fn find_line_end(text: &str, from: usize) -> usize {
    text[from..]
        .find('\n')
        .map(|rel| from + rel)
        .unwrap_or(text.len())
}

fn line_start_at(text: &str, idx: usize) -> usize {
    if idx == 0 {
        0
    } else {
        text[..idx].rfind('\n').map(|pos| pos + 1).unwrap_or(0)
    }
}

fn is_at_line_start(text: &str, idx: usize) -> bool {
    let start = line_start_at(text, idx);
    text[start..idx].bytes().all(|b| b == b' ' || b == b'\t')
}

fn is_at_line_end_or_standalone(text: &str, tag_start: usize, tag_end: usize) -> bool {
    if is_at_line_start(text, tag_start) {
        return true;
    }
    let line_end = find_line_end(text, tag_end);
    text[tag_end..line_end]
        .bytes()
        .all(|b| b == b' ' || b == b'\t' || b == b'\r')
}

/// Collects literal protected ranges where reasoning tags and `<<<[TOOL_REQUEST]>>>` markers
/// must never be interpreted:
/// 1. `<<<[VCP_TOOL_BATCH_START:...]>>> ... <<<[VCP_TOOL_BATCH_END:...]>>>`
/// 2. `[[VCP调用结果信息汇总: ... VCP调用结果结束]]` (nesting-aware)
/// 3. Markdown fenced code blocks (```` ``` ```` / `~~~` with 0-3 indent spaces/tabs)
/// 4. Markdown inline code spans (`` `...` `` within a single paragraph)
fn collect_protected_literal_ranges(content: &str) -> Vec<ByteRange> {
    let mut ranges = Vec::new();
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;

    while cursor < len {
        if !content.is_char_boundary(cursor) {
            cursor += 1;
            continue;
        }
        let rest = &content[cursor..];

        // 1. Atomic VCP tool batch wrapper
        if is_at_line_start(content, cursor) && rest.starts_with("<<<[VCP_TOOL_BATCH_START:") {
            if let Some(m) = TOOL_BATCH_START.find(rest) {
                if m.start() == 0 {
                    let marker_text = m.as_str();
                    let body_start = cursor + m.end();
                    let region_end = find_tool_batch_end(&content[body_start..], marker_text, 0)
                        .map(|(_, end_rel)| body_start + end_rel)
                        .unwrap_or(len);
                    ranges.push(ByteRange {
                        start: cursor,
                        end: region_end,
                    });
                    cursor = region_end;
                    continue;
                }
            }
        }

        // 2. Nesting-aware VCP tool result summary block
        if rest.starts_with(TOOL_RESULT_OPEN) {
            let body_start = cursor + TOOL_RESULT_OPEN.len();
            let region_end = find_tool_result_end(&content[body_start..])
                .map(|(_, end_rel)| body_start + end_rel)
                .unwrap_or(len);
            ranges.push(ByteRange {
                start: cursor,
                end: region_end,
            });
            cursor = region_end;
            continue;
        }

        let b = bytes[cursor];
        if b == b'`' || b == b'~' {
            let run_len = count_byte_run(bytes, cursor, b);
            let line_start = line_start_at(content, cursor);
            let prefix = &content[line_start..cursor];
            let line_end = find_line_end(content, cursor + run_len);
            let info_str = &content[cursor + run_len..line_end];

            let valid_indent =
                prefix.len() <= 3 && prefix.bytes().all(|ch| ch == b' ' || ch == b'\t');
            let valid_info = b != b'`' || !info_str.contains('`');

            // 3. Markdown fenced code block
            if run_len >= 3 && valid_indent && valid_info {
                let mut scan_line_start = if line_end < len { line_end + 1 } else { len };
                let mut fence_end = len;

                while scan_line_start <= len {
                    let scan_line_end = find_line_end(content, scan_line_start);
                    let mut m_start = scan_line_start;
                    let mut indent = 0usize;
                    while m_start < scan_line_end
                        && indent < 3
                        && (bytes[m_start] == b' ' || bytes[m_start] == b'\t')
                    {
                        m_start += 1;
                        indent += 1;
                    }
                    if m_start < scan_line_end && bytes[m_start] == b {
                        let close_len = count_byte_run(bytes, m_start, b);
                        let trailing = &content[m_start + close_len..scan_line_end];
                        if close_len >= run_len
                            && trailing
                                .bytes()
                                .all(|ch| ch == b' ' || ch == b'\t' || ch == b'\r')
                        {
                            fence_end = if scan_line_end < len {
                                scan_line_end + 1
                            } else {
                                scan_line_end
                            };
                            break;
                        }
                    }
                    if scan_line_end >= len {
                        break;
                    }
                    scan_line_start = scan_line_end + 1;
                }

                ranges.push(ByteRange {
                    start: cursor,
                    end: fence_end,
                });
                cursor = fence_end;
                continue;
            }

            // 4. Inline backtick code span (within a single paragraph)
            if b == b'`' {
                let content_start = cursor + run_len;
                let remainder = &content[content_start..];
                let limit = BLANK_LINE_RE
                    .find(remainder)
                    .map(|m| content_start + m.start())
                    .unwrap_or(len);

                let mut scan = content_start;
                let mut inline_end = None;
                while scan < limit {
                    let Some(rel_bt) = content[scan..limit].find('`') else {
                        break;
                    };
                    let next_bt = scan + rel_bt;
                    let close_len = count_byte_run(bytes, next_bt, b'`');
                    if close_len == run_len {
                        inline_end = Some(next_bt + close_len);
                        break;
                    }
                    scan = next_bt + close_len;
                }

                if let Some(end_pos) = inline_end {
                    ranges.push(ByteRange {
                        start: cursor,
                        end: end_pos,
                    });
                    cursor = end_pos;
                    continue;
                }

                cursor += run_len;
                continue;
            }
        }

        cursor += content[cursor..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
    }

    ranges
}

fn is_inside_ranges(ranges: &[ByteRange], idx: usize) -> bool {
    for r in ranges {
        if idx < r.start {
            return false;
        }
        if idx < r.end {
            return true;
        }
    }
    false
}

fn strip_vcp_meta_thought_blocks(content: &str) -> String {
    if !content.contains("[--- VCP元思考链") {
        return content.to_string();
    }
    let protected = collect_protected_literal_ranges(content);
    let mut out = String::with_capacity(content.len());
    let mut cursor = 0usize;

    for start_match in META_THOUGHT_OPEN_RE.find_iter(content) {
        if start_match.start() < cursor || is_inside_ranges(&protected, start_match.start()) {
            continue;
        }
        out.push_str(&content[cursor..start_match.start()]);

        let search_from = start_match.end();
        let mut found_end = None;
        for end_match in META_THOUGHT_CLOSE_RE.find_iter(&content[search_from..]) {
            let abs_start = search_from + end_match.start();
            let abs_end = search_from + end_match.end();
            if !is_inside_ranges(&protected, abs_start) {
                found_end = Some(abs_end);
                break;
            }
        }

        match found_end {
            Some(abs_end) => {
                cursor = abs_end;
            }
            None => {
                // Unclosed top-level meta-thought: conservatively drop trailing draft content.
                return out;
            }
        }
    }

    out.push_str(&content[cursor..]);
    out
}

/// Strips `<think>...</think>`, `<thinking>...</thinking>`, `<thought>...</thought>`,
/// and `[--- VCP元思考链 ---]...[--- 元思考链结束 ---]` outside literal code/result regions.
pub fn strip_reasoning_blocks(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let pre_cleaned = strip_vcp_meta_thought_blocks(content);
    if !pre_cleaned.contains('<') {
        return pre_cleaned;
    }

    let protected = collect_protected_literal_ranges(&pre_cleaned);
    let mut out = String::with_capacity(pre_cleaned.len());
    let mut cursor = 0usize;
    let mut depth = 0usize;
    let mut has_closed_any_block = false;

    let has_matching_close_ahead = |open_end: usize| -> bool {
        let mut probe_depth = 1usize;
        for caps in REASONING_TAG_RE.captures_iter(&pre_cleaned[open_end..]) {
            let Some(m) = caps.get(0) else { continue };
            let abs_idx = open_end + m.start();
            if is_inside_ranges(&protected, abs_idx) {
                continue;
            }
            let is_close = caps.get(1).map(|g| g.as_str()) == Some("/");
            if is_close {
                probe_depth -= 1;
                if probe_depth == 0 {
                    return true;
                }
            } else {
                probe_depth += 1;
            }
        }
        false
    };

    for caps in REASONING_TAG_RE.captures_iter(&pre_cleaned) {
        let Some(m) = caps.get(0) else { continue };
        let match_start = m.start();
        let match_end = m.end();
        let is_closing = caps.get(1).map(|g| g.as_str()) == Some("/");

        if depth == 0 && is_inside_ranges(&protected, match_start) {
            continue;
        }

        if depth == 0 {
            if is_closing {
                if !has_closed_any_block
                    && is_at_line_end_or_standalone(&pre_cleaned, match_start, match_end)
                {
                    // Headless reasoning leak before first `</think>`
                    out.clear();
                    has_closed_any_block = true;
                    cursor = match_end;
                    continue;
                }
                out.push_str(&pre_cleaned[cursor..match_start]);
                cursor = match_end;
                continue;
            }

            if !is_at_line_start(&pre_cleaned, match_start) && !has_matching_close_ahead(match_end)
            {
                continue;
            }

            out.push_str(&pre_cleaned[cursor..match_start]);
            depth = 1;
            cursor = match_end;
            continue;
        }

        if is_closing {
            depth -= 1;
            if depth == 0 {
                has_closed_any_block = true;
            }
        } else {
            depth += 1;
        }
        cursor = match_end;
    }

    // Only keep trailing content if no top-level reasoning tag remained unclosed.
    if depth == 0 {
        out.push_str(&pre_cleaned[cursor..]);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldMode {
    Normal,
    Escape,
}

fn field_mode_of(marker: &str) -> FieldMode {
    if marker.to_ascii_lowercase().contains("escape") {
        FieldMode::Escape
    } else {
        FieldMode::Normal
    }
}

fn find_matching_field_end(text: &str, from: usize, expected: FieldMode) -> Option<(usize, usize)> {
    for m in ANY_FIELD_END_RE.find_iter(&text[from..]) {
        let start = from + m.start();
        let end = from + m.end();
        let actual = field_mode_of(&text[start..end]);
        if actual == expected {
            return Some((start, end));
        }
    }
    None
}

/// Finds the outer `<<<[END_TOOL_REQUEST]>>>` for a `TOOL_REQUEST` body starting at `from`,
/// skipping any `<<<[END_TOOL_REQUEST]>>>` inside `「始...」...「末...」` fields or inline backticks.
fn find_outer_tool_request_end(text: &str, from: usize) -> Option<(usize, usize)> {
    let mut cursor = from;
    while cursor <= text.len() {
        let close_pos = text[cursor..]
            .find(TOOL_REQUEST_CLOSE)
            .map(|rel| cursor + rel);
        let field_start = ANY_FIELD_START_RE.find_at(text, cursor);

        if let Some(fs) = field_start {
            if close_pos.is_none_or(|cp| fs.start() < cp) {
                let mode = field_mode_of(fs.as_str());
                let (_, field_end) = find_matching_field_end(text, fs.end(), mode)?;
                cursor = field_end;
                continue;
            }
        }

        let start = close_pos?;
        let end = start + TOOL_REQUEST_CLOSE.len();
        if text[..start].ends_with('`') || text[end..].starts_with('`') {
            cursor = end;
            continue;
        }
        return Some((start, end));
    }
    None
}

fn restore_escaped_vcp_literals(raw: &str) -> String {
    raw.replace("<<<[TOOL_REQUEST_ESCAPE]>>>", TOOL_REQUEST_OPEN)
        .replace("<<<[END_TOOL_REQUEST_ESCAPE]>>>", TOOL_REQUEST_CLOSE)
        .replace("「始ESCAPE」", "「始」")
        .replace("「末ESCAPE」", "「末」")
        .replace("{始ESCAPE}", "「始」")
        .replace("{末ESCAPE}", "「末」")
}

/// Preserves leading indentation of multiline code/text parameters while stripping the
/// single newline immediately after `「始」` and trailing whitespace/newline before `「末」`.
fn normalize_vcp_field_value(raw: &str) -> String {
    let without_leading_nl = raw
        .strip_prefix("\r\n")
        .or_else(|| raw.strip_prefix('\n'))
        .unwrap_or(raw);
    let trimmed_trailing_spaces = without_leading_nl.trim_end_matches([' ', '\t']);
    trimmed_trailing_spaces
        .strip_suffix("\r\n")
        .or_else(|| trimmed_trailing_spaces.strip_suffix('\n'))
        .unwrap_or(trimmed_trailing_spaces)
        .to_string()
}

fn parse_vcp_tool_block_fields(block_body: &str) -> Option<(String, Map<String, Value>)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    let bytes = block_body.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;

    while cursor < len {
        while cursor < len && (bytes[cursor].is_ascii_whitespace() || bytes[cursor] == b',') {
            cursor += 1;
        }
        if cursor >= len {
            break;
        }
        if !block_body.is_char_boundary(cursor) {
            cursor += 1;
            continue;
        }

        let key_start = cursor;
        while cursor < len
            && (bytes[cursor].is_ascii_alphanumeric()
                || bytes[cursor] == b'_'
                || bytes[cursor] == b'-'
                || bytes[cursor] == b'.')
        {
            cursor += 1;
        }
        if cursor == key_start {
            cursor += block_body[cursor..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            continue;
        }
        let key = block_body[key_start..cursor].to_string();

        while cursor < len && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= len || bytes[cursor] != b':' {
            continue;
        }
        cursor += 1;
        while cursor < len && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= len || !block_body.is_char_boundary(cursor) {
            break;
        }

        let Some(start_match) = FIELD_START_RE.find(&block_body[cursor..]) else {
            continue;
        };
        let mode = field_mode_of(start_match.as_str());
        let val_start = cursor + start_match.end();
        let Some((val_end, after_end)) = find_matching_field_end(block_body, val_start, mode)
        else {
            break;
        };

        let raw_val = &block_body[val_start..val_end];
        let restored = if mode == FieldMode::Escape {
            restore_escaped_vcp_literals(raw_val)
        } else {
            raw_val.to_string()
        };
        fields.push((key, restored));
        cursor = after_end;
    }

    let mut tool_name: Option<String> = None;
    let mut args = Map::new();

    for (key, raw_value) in fields {
        if key.eq_ignore_ascii_case("tool_name") {
            let mut cleaned = raw_value.trim().to_string();
            if cleaned.ends_with(',') {
                cleaned.pop();
            }
            let cleaned = cleaned.trim().to_string();
            if !cleaned.is_empty() {
                tool_name = Some(cleaned);
            }
        } else if matches!(
            key.to_ascii_lowercase().as_str(),
            "archery" | "ink" | "river" | "vref"
        ) {
            // VCP loop envelope modifiers are consumed by the loop, not forwarded as plugin parameters.
            continue;
        } else {
            args.insert(key, Value::String(normalize_vcp_field_value(&raw_value)));
        }
    }

    if tool_name.is_none() {
        if let Some(caps) = XML_TOOL_NAME_RE.captures(block_body) {
            if let Some(m) = caps.get(1) {
                let candidate = m.as_str().trim();
                if !candidate.is_empty() {
                    tool_name = Some(candidate.to_string());
                }
            }
        }
    }

    if let Some(valet) = args.get("valet").cloned() {
        if !args.contains_key("maid") {
            args.insert("maid".to_string(), valet);
        }
    }

    tool_name.map(|name| (name, args))
}

/// Path 1: Extracts valid VCP text tool requests (`<<<[TOOL_REQUEST]>>> ... <<<[END_TOOL_REQUEST]>>>`)
/// outside reasoning blocks, Markdown code fences/inline code, and `[[VCP调用结果信息汇总:...]]` regions,
/// filtered strictly to `active_attached_plugins`.
pub fn extract_vcp_text_tool_calls(
    raw_content: &str,
    active_attached_plugins: &[String],
) -> Vec<NormalizedLocalToolCall> {
    if raw_content.is_empty() || active_attached_plugins.is_empty() {
        return Vec::new();
    }

    let stripped = strip_reasoning_blocks(raw_content);
    if !stripped.contains(TOOL_REQUEST_OPEN) {
        return Vec::new();
    }

    let protected = collect_protected_literal_ranges(&stripped);
    let mut calls = Vec::new();
    let mut cursor = 0usize;

    while cursor < stripped.len() {
        let Some(open_match) = LINE_TOOL_OPEN_RE.find_at(&stripped, cursor) else {
            break;
        };
        let marker_pos = open_match.end().saturating_sub(TOOL_REQUEST_OPEN.len());
        if is_inside_ranges(&protected, open_match.start())
            || is_inside_ranges(&protected, marker_pos)
            || stripped[..marker_pos].ends_with('`')
        {
            cursor = open_match.end();
            continue;
        }

        let body_start = open_match.end();
        let Some((body_end, block_end)) = find_outer_tool_request_end(&stripped, body_start) else {
            // Unclosed tool request at stream end: do not execute partial block.
            break;
        };

        let block_body = &stripped[body_start..body_end];
        if let Some((tool_name, args)) = parse_vcp_tool_block_fields(block_body) {
            if active_attached_plugins
                .iter()
                .any(|allowed| allowed == &tool_name)
            {
                calls.push(NormalizedLocalToolCall {
                    call_id: None,
                    tool_name,
                    args: Value::Object(args),
                    native_wire_call: None,
                });
            }
        }

        cursor = block_end;
    }

    calls
}

// ============================================================================
// 3. Path 2: Native FC `tool_calls` Collection & Normalization (`nativeToolLoop.js`)
// ============================================================================

#[derive(Debug, Default)]
enum RawArgumentBuffer {
    #[default]
    Empty,
    Text(String),
    Object(Map<String, Value>),
    Conflict,
}

#[derive(Debug, Default)]
struct RawToolCallSlot {
    id: Option<String>,
    call_type: Option<String>,
    name: Option<String>,
    arguments: RawArgumentBuffer,
    extra_content: Option<Value>,
    has_error: bool,
}

#[derive(Debug, Default)]
pub struct StreamToolCallCollector {
    slots: BTreeMap<usize, RawToolCallSlot>,
    detached_errors: usize,
}

impl StreamToolCallCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Absorbs `tool_calls` or legacy `function_call` from an OpenAI `choice` (`delta` or `message`).
    pub fn absorb_choice(&mut self, choice: &Value) {
        let is_message = choice.get("message").is_some();
        let Some(payload) = choice.get("message").or_else(|| choice.get("delta")) else {
            return;
        };
        if payload.get("tool_calls").is_some_and(|v| !v.is_null())
            && payload.get("function_call").is_some_and(|v| !v.is_null())
        {
            self.detached_errors += 1;
            return;
        }

        if let Some(fc) = payload.get("function_call").filter(|v| !v.is_null()) {
            let synthetic = json!({
                "index": 0,
                "type": "function",
                "function": fc
            });
            self.absorb_part(0, &synthetic, true);
            return;
        }

        let Some(tc_val) = payload.get("tool_calls").filter(|v| !v.is_null()) else {
            return;
        };
        match tc_val {
            Value::Array(items) => {
                for (pos, part) in items.iter().enumerate() {
                    self.absorb_part(pos, part, is_message);
                }
            }
            other => {
                self.absorb_part(0, other, is_message);
            }
        }
    }

    fn absorb_part(&mut self, position: usize, part: &Value, allow_positional_index: bool) {
        let Some(part_obj) = part.as_object() else {
            self.detached_errors += 1;
            return;
        };
        let index = match part_obj.get("index") {
            Some(Value::Number(n)) => match n.as_u64().and_then(|v| usize::try_from(v).ok()) {
                Some(idx) => idx,
                None => {
                    self.detached_errors += 1;
                    return;
                }
            },
            None if allow_positional_index => position,
            _ => {
                self.detached_errors += 1;
                return;
            }
        };

        let slot = self.slots.entry(index).or_default();
        if let Some(t) = part_obj.get("type").filter(|v| !v.is_null()) {
            if let Some(t_str) = t.as_str() {
                if let Some(existing) = &slot.call_type {
                    if existing != t_str {
                        slot.has_error = true;
                    }
                } else {
                    slot.call_type = Some(t_str.to_string());
                }
            } else {
                slot.has_error = true;
            }
        }

        if let Some(id_val) = part_obj.get("id").filter(|v| !v.is_null()) {
            if let Some(id_str) = id_val.as_str() {
                if !id_str.is_empty() {
                    if let Some(existing) = &slot.id {
                        if existing != id_str {
                            slot.has_error = true;
                        }
                    } else {
                        slot.id = Some(id_str.to_string());
                    }
                }
            } else {
                slot.has_error = true;
            }
        }

        if let Some(extra) = part_obj.get("extra_content").filter(|v| !v.is_null()) {
            if slot.extra_content.is_none() {
                slot.extra_content = Some(extra.clone());
            }
        }

        let fn_val = part_obj
            .get("function")
            .or_else(|| part_obj.get("functionCall"));
        if let Some(fn_val) = fn_val.filter(|v| !v.is_null()) {
            let Some(fn_obj) = fn_val.as_object() else {
                slot.has_error = true;
                return;
            };
            if let Some(name_val) = fn_obj.get("name").filter(|v| !v.is_null()) {
                if let Some(name_chunk) = name_val.as_str() {
                    slot.name
                        .get_or_insert_with(String::new)
                        .push_str(name_chunk);
                } else {
                    slot.has_error = true;
                }
            }
            let arg_val = fn_obj.get("arguments").or_else(|| fn_obj.get("args"));
            if let Some(arg_val) = arg_val.filter(|v| !v.is_null()) {
                match (&mut slot.arguments, arg_val) {
                    (RawArgumentBuffer::Empty, Value::String(s)) => {
                        slot.arguments = RawArgumentBuffer::Text(s.clone());
                    }
                    (RawArgumentBuffer::Text(buf), Value::String(s)) => {
                        buf.push_str(s);
                    }
                    (RawArgumentBuffer::Empty, Value::Object(map)) => {
                        slot.arguments = RawArgumentBuffer::Object(map.clone());
                    }
                    _ => {
                        slot.arguments = RawArgumentBuffer::Conflict;
                        slot.has_error = true;
                    }
                }
            }
        }
    }

    pub fn into_raw_calls(self) -> Vec<Value> {
        let mut out = Vec::with_capacity(self.slots.len());
        for (_, slot) in self.slots {
            if slot.has_error {
                continue;
            }
            let args_value = match slot.arguments {
                RawArgumentBuffer::Empty => Value::String("{}".to_string()),
                RawArgumentBuffer::Text(s) => Value::String(s),
                RawArgumentBuffer::Object(map) => Value::Object(map),
                RawArgumentBuffer::Conflict => continue,
            };
            let mut obj = Map::new();
            if let Some(id) = slot.id {
                obj.insert("id".to_string(), Value::String(id));
            }
            obj.insert(
                "type".to_string(),
                Value::String(slot.call_type.unwrap_or_else(|| "function".to_string())),
            );
            obj.insert(
                "function".to_string(),
                json!({
                    "name": slot.name.unwrap_or_default(),
                    "arguments": args_value
                }),
            );
            if let Some(extra) = slot.extra_content {
                obj.insert("extra_content".to_string(), extra);
            }
            out.push(Value::Object(obj));
        }
        out
    }
}

fn sanitize_envelope_args(mut params: Map<String, Value>) -> Map<String, Value> {
    for meta_key in ["tool_name", "archery", "ink", "river", "vref"] {
        params.remove(meta_key);
    }
    if let Some(valet) = params.get("valet").cloned() {
        if !params.contains_key("maid") {
            params.insert("maid".to_string(), valet);
        }
    }
    if let Some(Value::Number(num)) = params.get("tool_password") {
        if let Some(f) = num.as_f64() {
            if f.is_finite() {
                params.insert("tool_password".to_string(), Value::String(num.to_string()));
            }
        }
    }
    params
}

/// Path 2: Normalizes assembled OpenAI `tool_calls` entries into `NormalizedLocalToolCall`,
/// accepting either `function.name == "vcptools"` (with `tool_name` inside JSON arguments)
/// or `function.name` directly matching one of `active_attached_plugins`.
pub fn normalize_native_tool_calls(
    raw_calls: &[Value],
    active_attached_plugins: &[String],
) -> Vec<NormalizedLocalToolCall> {
    if raw_calls.is_empty() || active_attached_plugins.is_empty() {
        return Vec::new();
    }

    let reserved_ids: HashSet<String> = raw_calls
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut normalized = Vec::new();

    for call in raw_calls {
        let Some(call_obj) = call.as_object() else {
            continue;
        };
        if call_obj.get("error").is_some() {
            continue;
        }
        if let Some(call_type) = call_obj.get("type").and_then(Value::as_str) {
            if call_type != "function" {
                continue;
            }
        }

        let Some(fn_obj) = call_obj
            .get("function")
            .or_else(|| call_obj.get("functionCall"))
            .and_then(Value::as_object)
        else {
            continue;
        };

        let Some(fn_name) = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let raw_args = fn_obj.get("arguments").or_else(|| fn_obj.get("args"));
        let (parsed_map, wire_args_str) = match raw_args {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                let json_str = if trimmed.is_empty() { "{}" } else { trimmed };
                let Ok(Value::Object(map)) = serde_json::from_str::<Value>(json_str) else {
                    continue;
                };
                (map, json_str.to_string())
            }
            Some(Value::Object(map)) => {
                let Ok(serialized) = serde_json::to_string(map) else {
                    continue;
                };
                (map.clone(), serialized)
            }
            None => (Map::new(), "{}".to_string()),
            _ => continue,
        };

        let resolved_tool_name = if fn_name == VCPTOOLS_FUNCTION_NAME {
            let Some(inner_name) = parsed_map
                .get("tool_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !active_attached_plugins
                .iter()
                .any(|allowed| allowed == inner_name)
            {
                continue;
            }
            inner_name.to_string()
        } else if active_attached_plugins
            .iter()
            .any(|allowed| allowed == fn_name)
        {
            // Direct function name call: reject conflicting inner tool_name or JEV virtual field.
            if let Some(inner) = parsed_map.get("tool_name") {
                if inner.as_str().map(str::trim) != Some(fn_name) {
                    continue;
                }
            }
            if parsed_map.keys().any(|k| k.eq_ignore_ascii_case("jev")) {
                continue;
            }
            fn_name.to_string()
        } else {
            continue;
        };

        let mut call_id = call_obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_default();
        if call_id.is_empty() || used_ids.contains(&call_id) {
            loop {
                let candidate = format!("call_{}", uuid::Uuid::new_v4());
                if !reserved_ids.contains(&candidate) && !used_ids.contains(&candidate) {
                    call_id = candidate;
                    break;
                }
            }
        }
        used_ids.insert(call_id.clone());

        let clean_args = sanitize_envelope_args(parsed_map);
        let mut wire_call = Map::new();
        wire_call.insert("id".to_string(), Value::String(call_id.clone()));
        wire_call.insert("type".to_string(), Value::String("function".to_string()));
        wire_call.insert(
            "function".to_string(),
            json!({
                "name": fn_name,
                "arguments": wire_args_str
            }),
        );
        if let Some(extra) = call_obj.get("extra_content") {
            wire_call.insert("extra_content".to_string(), extra.clone());
        }

        normalized.push(NormalizedLocalToolCall {
            call_id: Some(call_id),
            tool_name: resolved_tool_name,
            args: Value::Object(clean_args),
            native_wire_call: Some(Value::Object(wire_call)),
        });
    }

    normalized
}

// ============================================================================
// 4. Plugin Result Interpretation & VCP Batch Formatting (`toolResultBatch.js`)
// ============================================================================

fn extract_readable_error(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_prefix("执行错误:")
        .map(str::trim)
        .unwrap_or(raw.trim());
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(err) = obj
                .get("plugin_error")
                .or_else(|| obj.get("error"))
                .or_else(|| obj.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return err.to_string();
            }
        }
    }
    raw.to_string()
}

pub fn interpret_plugin_execution_result(result: Result<Value, String>) -> (bool, String) {
    let value = match result {
        Ok(val) => val,
        Err(err) => return (false, format!("[错误] {}", extract_readable_error(&err))),
    };

    if let Some(obj) = value.as_object() {
        let is_error_status = obj.get("status").and_then(Value::as_str) == Some("error")
            || obj.get("success").and_then(Value::as_bool) == Some(false);
        if is_error_status {
            let msg = obj
                .get("plugin_error")
                .or_else(|| obj.get("error"))
                .or_else(|| obj.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                });
            return (false, format!("[错误] {msg}"));
        }
    }

    // Unwrap stdio-style `{ status: "success", result: ... }` envelope if present.
    let unwrapped = match value.as_object() {
        Some(obj)
            if obj.get("status").and_then(Value::as_str) == Some("success")
                && obj.contains_key("result") =>
        {
            obj.get("result").cloned().unwrap_or(Value::Null)
        }
        _ => value,
    };

    match unwrapped {
        Value::Null => (true, "(无返回内容)".to_string()),
        Value::String(s) => (
            true,
            if s.is_empty() {
                "(无返回内容)".to_string()
            } else {
                s
            },
        ),
        Value::Bool(b) => (true, b.to_string()),
        Value::Number(n) => (true, n.to_string()),
        Value::Object(ref map) => {
            if let Some(scalar) = map
                .get("original_plugin_output")
                .and_then(Value::as_str)
                .filter(|_| {
                    map.keys().all(|k| {
                        matches!(
                            k.as_str(),
                            "original_plugin_output"
                                | "MaidName"
                                | "timestamp"
                                | "tool_call_record_id"
                        )
                    })
                })
            {
                return (true, scalar.to_string());
            }

            let rich_content = map.get("content").and_then(Value::as_array).or_else(|| {
                map.get("data")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("content"))
                    .and_then(Value::as_array)
            });
            if let Some(parts) = rich_content {
                let texts: Vec<&str> = parts
                    .iter()
                    .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect();
                if !texts.is_empty() {
                    return (true, texts.join("\n\n"));
                }
            }

            let pretty =
                serde_json::to_string_pretty(&unwrapped).unwrap_or_else(|_| unwrapped.to_string());
            (true, pretty)
        }
        other => {
            let pretty = serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string());
            (true, pretty)
        }
    }
}

fn guard_unbalanced_result_close(text: &str) -> String {
    if !text.contains(TOOL_RESULT_CLOSE) {
        return text.to_string();
    }
    let open_count = text.matches(TOOL_RESULT_OPEN).count();
    let close_count = text.matches(TOOL_RESULT_CLOSE).count();
    if close_count > open_count {
        text.replace(TOOL_RESULT_CLOSE, "VCP调用结果结束］］")
    } else {
        text.to_string()
    }
}

fn next_collision_free_batch_timestamp(body: &str) -> String {
    use chrono::TimeZone;
    loop {
        let now_ms = chrono::Local::now().timestamp_millis();
        let prev = LAST_BATCH_TIMESTAMP_MS.load(Ordering::Relaxed);
        let candidate_ms = now_ms.max(prev.saturating_add(1));
        if LAST_BATCH_TIMESTAMP_MS
            .compare_exchange(prev, candidate_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            continue;
        }
        let ts = chrono::Local
            .timestamp_millis_opt(candidate_ms)
            .single()
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, false))
            .unwrap_or_else(|| {
                chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
            });
        let start = format!("<<<[VCP_TOOL_BATCH_START:{ts}]>>>");
        let end = format!("<<<[VCP_TOOL_BATCH_END:{ts}]>>>");
        if !body.contains(&start) && !body.contains(&end) {
            return ts;
        }
    }
}

/// Formats executed local plugin outcomes into the canonical VCP batch block that
/// `stream_block_parser.rs` and `content_parser.rs` natively render as `ToolResult`
/// and `ToolCallSummary` UI cards.
pub fn format_vcp_tool_result_batch(
    outcomes: &[ExecutedLocalToolOutcome],
    timestamp_override: Option<&str>,
) -> String {
    if outcomes.is_empty() {
        return String::new();
    }

    let mut sections = Vec::with_capacity(outcomes.len() + 1);
    let mut summary_items = Vec::with_capacity(outcomes.len());

    for item in outcomes {
        let status = if item.is_success { "success" } else { "error" };
        let safe_body = guard_unbalanced_result_close(&item.formatted_result);
        sections.push(format!(
            "[[VCP调用结果信息汇总:\n- 工具名称: {}\n- 执行状态: {}\n- 返回内容: {}\nVCP调用结果结束]]",
            item.tool_name, status, safe_body
        ));
        if item.is_success {
            summary_items.push(format!("{} 调用成功", item.tool_name));
        } else {
            summary_items.push(format!("{} 调用失败", item.tool_name));
        }
    }

    sections.push(format!(
        "[本轮工具调用摘要:]\n{}。\n[本轮工具调用摘要结束]",
        summary_items.join("；")
    ));

    let body = sections.join("\n");
    let ts = match timestamp_override {
        Some(explicit) => explicit.to_string(),
        None => next_collision_free_batch_timestamp(&body),
    };

    format!("<<<[VCP_TOOL_BATCH_START:{ts}]>>>\n{body}\n<<<[VCP_TOOL_BATCH_END:{ts}]>>>")
}

/// Builds follow-up messages for the next upstream LLM iteration when triggered via Native FC:
/// `assistant { content, tool_calls }` followed immediately by `role: "tool", tool_call_id, content`.
pub fn build_native_fc_followup_messages(
    round_text: &str,
    calls: &[NormalizedLocalToolCall],
    outcomes: &[ExecutedLocalToolOutcome],
) -> Vec<Value> {
    let wire_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(idx, call)| {
            call.native_wire_call.clone().unwrap_or_else(|| {
                let fallback_id = call
                    .call_id
                    .clone()
                    .unwrap_or_else(|| format!("call_local_{idx}"));
                let mut payload = call.args.as_object().cloned().unwrap_or_default();
                payload.insert(
                    "tool_name".to_string(),
                    Value::String(call.tool_name.clone()),
                );
                json!({
                    "id": fallback_id,
                    "type": "function",
                    "function": {
                        "name": VCPTOOLS_FUNCTION_NAME,
                        "arguments": Value::Object(payload).to_string()
                    }
                })
            })
        })
        .collect();

    let mut out = Vec::with_capacity(1 + outcomes.len());
    out.push(json!({
        "role": "assistant",
        "content": round_text,
        "tool_calls": wire_calls
    }));

    for (idx, outcome) in outcomes.iter().enumerate() {
        let tool_call_id = outcome
            .call_id
            .clone()
            .or_else(|| calls.get(idx).and_then(|c| c.call_id.clone()))
            .unwrap_or_else(|| format!("call_local_{idx}"));
        let content = if outcome.formatted_result.trim().is_empty() {
            "[No model-visible tool result.]".to_string()
        } else {
            outcome.formatted_result.clone()
        };
        out.push(json!({
            "role": "tool",
            "tool_call_id": tool_call_id,
            "content": content
        }));
    }

    out
}

/// Builds follow-up messages for the next upstream LLM iteration when triggered via VCP Text Protocol:
/// `assistant { content }` followed by `user { content: "<!-- VCP_TOOL_PAYLOAD -->\nResults: ...\n<!-- VCP_TOOL_PAYLOAD_END -->" }`.
pub fn build_vcp_text_followup_messages(
    round_text: &str,
    outcomes: &[ExecutedLocalToolOutcome],
) -> Vec<Value> {
    let payload_body = if outcomes.len() <= 1 {
        let single = outcomes
            .first()
            .map(|o| o.formatted_result.as_str())
            .unwrap_or("");
        if single.is_empty() {
            "<!-- VCP_TOOL_PAYLOAD -->\nResults:\n<!-- VCP_TOOL_PAYLOAD_END -->".to_string()
        } else {
            format!("<!-- VCP_TOOL_PAYLOAD -->\nResults: {single}\n<!-- VCP_TOOL_PAYLOAD_END -->")
        }
    } else {
        let sections: Vec<String> = outcomes
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let clean_name = item.tool_name.replace(['\r', '\n'], " ");
                format!("[{}] {}\n{}", idx + 1, clean_name, item.formatted_result)
            })
            .collect();
        format!(
            "<!-- VCP_TOOL_PAYLOAD -->\nResults:\n{}\n<!-- VCP_TOOL_PAYLOAD_END -->",
            sections.join("\n\n")
        )
    };

    vec![
        json!({
            "role": "assistant",
            "content": round_text
        }),
        json!({
            "role": "user",
            "content": payload_body
        }),
    ]
}

// ============================================================================
// 5. Direct Upstream Transport, Multimodal Preparation & Multi-Round Execution
// ============================================================================

#[derive(Default)]
struct LocalSseDecoder {
    scanned: usize,
    skip_lf: bool,
    first_line_seen: bool,
    data: Option<String>,
}

impl Decoder for LocalSseDecoder {
    type Item = String;
    type Error = std::io::Error;

    fn decode(&mut self, source: &mut bytes::BytesMut) -> Result<Option<String>, Self::Error> {
        loop {
            if self.skip_lf {
                if source.is_empty() {
                    return Ok(None);
                }
                if source[0] == b'\n' {
                    let _ = source.split_to(1);
                }
                self.skip_lf = false;
            }
            let Some(end) = source[self.scanned..]
                .iter()
                .position(|byte| matches!(byte, b'\n' | b'\r'))
                .map(|offset| self.scanned + offset)
            else {
                self.scanned = source.len();
                return Ok(None);
            };
            let line = source.split_to(end + 1);
            self.scanned = 0;
            self.skip_lf = line[end] == b'\r';
            let line = String::from_utf8_lossy(&line[..end]);
            let line = if self.first_line_seen {
                line.as_ref()
            } else {
                self.first_line_seen = true;
                line.strip_prefix('\u{feff}').unwrap_or(&line)
            };
            if line.is_empty() {
                if let Some(mut data) = self.data.take() {
                    data.pop();
                    return Ok(Some(data));
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            if field == "data" {
                let data = self.data.get_or_insert_with(String::new);
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
                data.push('\n');
            }
        }
    }

    fn decode_eof(&mut self, source: &mut bytes::BytesMut) -> Result<Option<String>, Self::Error> {
        if let Some(event) = self.decode(source)? {
            return Ok(Some(event));
        }
        source.clear();
        self.scanned = 0;
        self.data = None;
        Ok(None)
    }
}

struct RoundModelOutput {
    round_text: String,
    raw_tool_calls: Vec<Value>,
    finish_reason: Option<String>,
    cancelled: bool,
}

fn flush_aurora_delta(
    app: &AppHandle,
    request_key: &MessageKey,
    stream_channel: &Option<Channel<StreamEvent>>,
    context: &Option<Value>,
    aurora_buffer: &mut AuroraBuffer,
    pending_chunk: &mut String,
) {
    if !pending_chunk.is_empty() {
        aurora_buffer.append_chunk(pending_chunk);
        pending_chunk.clear();
        aurora_buffer.process_queue();
    }
    if let Some((update, commit)) = aurora_buffer.prepare_delta_update() {
        deliver_request_event(
            app,
            request_key,
            stream_channel.clone(),
            StreamEvent::aurora(request_key.msg_id.clone(), update, context.clone()),
        );
        aurora_buffer.commit_delivery(commit);
    }
}

fn finalize_and_flush_aurora(
    app: &AppHandle,
    request_key: &MessageKey,
    stream_channel: &Option<Channel<StreamEvent>>,
    context: &Option<Value>,
    aurora_buffer: &mut AuroraBuffer,
    pending_chunk: &mut String,
) {
    if !pending_chunk.is_empty() {
        aurora_buffer.append_chunk(pending_chunk);
        pending_chunk.clear();
        aurora_buffer.process_queue();
    }
    aurora_buffer.finalize();
    if let Some((update, commit)) = aurora_buffer.prepare_delta_update() {
        deliver_request_event(
            app,
            request_key,
            stream_channel.clone(),
            StreamEvent::aurora(request_key.msg_id.clone(), update, context.clone()),
        );
        aurora_buffer.commit_delivery(commit);
    }
}

async fn prepare_direct_upstream_messages(
    app: &AppHandle,
    raw_messages: Vec<Value>,
    cancellation: &CancellationToken,
) -> Result<Vec<Value>, String> {
    use crate::vcp_modules::media_processor::image_extractor::MODEL_REQUEST_IMAGE_DATA_MAX_BYTES;
    use crate::vcp_modules::media_processor::{
        convert_local_image_for_multimodal, prepare_pdf_for_multimodal,
        process_audio_for_multimodal, process_video_for_multimodal, PdfRenderSelection,
    };
    use crate::vcp_modules::settings_manager::PdfProcessingMode;

    const AUDIO_BUDGET_BYTES: usize = 24 * 1024 * 1024;

    let pdf_mode = match (
        app.try_state::<crate::vcp_modules::settings_manager::SettingsState>(),
        app.try_state::<crate::vcp_modules::db_manager::DbState>(),
    ) {
        (Some(settings_state), Some(db_state)) => settings_state
            .read_config(db_state.inner())
            .await
            .map(|cfg| cfg.conversation.pdf_processing_mode)
            .unwrap_or_default(),
        _ => PdfProcessingMode::default(),
    };

    let mut image_used = 0usize;
    let mut audio_used = 0usize;
    let mut prepared = Vec::with_capacity(raw_messages.len());

    let has_system = raw_messages
        .iter()
        .any(|m| m.get("role").and_then(Value::as_str) == Some("system"));
    if !has_system {
        prepared.push(json!({ "role": "system", "content": "" }));
    }

    for mut msg in raw_messages {
        if cancellation.is_cancelled() {
            return Err("模型请求准备已取消".to_string());
        }
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        obj.remove("__vcpchatTimestampMeta");
        obj.remove("__vcpLocalAttachments");
        obj.remove("__tavernInjected");

        // Strip display `name` on system/developer/user/assistant roles so non-ASCII display names
        // (e.g. "用户") or null values never trigger 400 schema errors on strict OpenAI endpoints.
        if matches!(
            obj.get("role").and_then(Value::as_str),
            Some("system" | "developer" | "user" | "assistant")
        ) {
            obj.remove("name");
        }

        if let Some(Value::Array(parts)) = obj.get("content").cloned() {
            let mut out_parts: Vec<Value> = Vec::with_capacity(parts.len());
            for part in parts {
                if cancellation.is_cancelled() {
                    return Err("模型请求准备已取消".to_string());
                }
                if part.get("type").and_then(Value::as_str) != Some("local_file") {
                    out_parts.push(part);
                    continue;
                }
                let hash = part.get("hash").and_then(Value::as_str).unwrap_or_default();
                let label = part
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("附件")
                    .to_string();
                let declared_mime = part
                    .get("mime")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                let fallback_text = part
                    .get("fallback_text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string);

                let resolved = match app.try_state::<crate::vcp_modules::db_manager::DbState>() {
                    Some(db) => crate::vcp_modules::file_manager::resolve_attachment_cas_file(
                        app, &db.pool, hash,
                    )
                    .await
                    .ok(),
                    None => None,
                };

                let mut converted = false;
                if let Some(record) = resolved {
                    let mime = record.mime_type.as_str();
                    let is_pdf = mime.eq_ignore_ascii_case("application/pdf")
                        || declared_mime.eq_ignore_ascii_case("application/pdf");
                    if is_pdf {
                        let selection = match pdf_mode {
                            PdfProcessingMode::TextOnly => PdfRenderSelection::TextOnly,
                            PdfProcessingMode::Smart => PdfRenderSelection::Smart,
                            PdfProcessingMode::AllImages => PdfRenderSelection::AllPages,
                        };
                        let remaining =
                            MODEL_REQUEST_IMAGE_DATA_MAX_BYTES.saturating_sub(image_used);
                        if let Ok(doc) = prepare_pdf_for_multimodal(
                            app,
                            &record.path,
                            selection,
                            remaining,
                            cancellation,
                        )
                        .await
                        {
                            for page in &doc.analysis.pages {
                                if let Some(md) =
                                    page.markdown.as_deref().filter(|m| !m.trim().is_empty())
                                {
                                    out_parts.push(json!({
                                        "type": "text",
                                        "text": format!("--- [{label} · 第 {}/{} 页] ---\n{md}", page.page_number, doc.analysis.page_count)
                                    }));
                                }
                                if let Some(data_url) = doc.rendered_pages.get(&page.page_index) {
                                    if image_used + data_url.len()
                                        <= MODEL_REQUEST_IMAGE_DATA_MAX_BYTES
                                    {
                                        image_used += data_url.len();
                                        out_parts.push(json!({
                                            "type": "image_url",
                                            "image_url": { "url": data_url }
                                        }));
                                    }
                                }
                            }
                            converted = true;
                        }
                    } else if mime.starts_with("image/") {
                        let app_clone = app.clone();
                        let path_clone = record.path.clone();
                        if let Ok(Ok(data_url)) = tokio::task::spawn_blocking(move || {
                            convert_local_image_for_multimodal(&app_clone, &path_clone)
                        })
                        .await
                        {
                            if image_used + data_url.len() <= MODEL_REQUEST_IMAGE_DATA_MAX_BYTES {
                                image_used += data_url.len();
                                out_parts.push(json!({
                                    "type": "text",
                                    "text": format!("[附加图片] {label}")
                                }));
                                out_parts.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": data_url }
                                }));
                                converted = true;
                            }
                        }
                    } else if mime.starts_with("audio/") {
                        let audio_url =
                            process_audio_for_multimodal(app, &record.path, cancellation)
                                .await
                                .map_err(|e| format!("音频附件 {label} 处理失败：{e}"))?;
                        if audio_used + audio_url.len() <= AUDIO_BUDGET_BYTES {
                            audio_used += audio_url.len();
                            out_parts.push(json!({
                                "type": "text",
                                "text": format!("[音频附件] {label}")
                            }));
                            out_parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": audio_url }
                            }));
                            converted = true;
                        }
                    } else if mime.starts_with("video/") {
                        let frames = process_video_for_multimodal(app, &record.path, cancellation)
                            .await
                            .map_err(|e| format!("视频附件 {label} 处理失败：{e}"))?;
                        let total = frames.len();
                        for (idx, frame_url) in frames.into_iter().enumerate() {
                            if image_used + frame_url.len() <= MODEL_REQUEST_IMAGE_DATA_MAX_BYTES {
                                image_used += frame_url.len();
                                out_parts.push(json!({
                                    "type": "text",
                                    "text": format!("[视频帧] {label}#frame-{}/{total}", idx + 1)
                                }));
                                out_parts.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": frame_url }
                                }));
                            } else {
                                break;
                            }
                        }
                        converted = true;
                    }
                }

                if !converted {
                    if let Some(text) = fallback_text {
                        out_parts.push(json!({
                            "type": "text",
                            "text": format!("[附加文件] (文件名: {label})\n{text}\n[/附加文件结束: {label}]")
                        }));
                    } else {
                        out_parts.push(json!({
                            "type": "text",
                            "text": format!("[附件文件: {label}]")
                        }));
                    }
                }
            }

            if out_parts.is_empty() {
                obj.insert("content".to_string(), Value::String(String::new()));
            } else if out_parts.len() == 1
                && out_parts[0].get("type").and_then(Value::as_str) == Some("text")
            {
                let single_text = out_parts[0]
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                obj.insert("content".to_string(), Value::String(single_text));
            } else {
                obj.insert("content".to_string(), Value::Array(out_parts));
            }
        }

        prepared.push(msg);
    }

    Ok(prepared)
}

pub fn build_direct_upstream_request_body(
    base_model_config: &Value,
    messages: &[Value],
    allow_tools: bool,
) -> Value {
    let mut body = base_model_config.clone();
    if allow_tools {
        inject_vcptools_declaration(&mut body);
    } else if let Some(obj) = body.as_object_mut() {
        obj.remove("tools");
        obj.remove("tool_choice");
    }

    if let Some(obj) = body.as_object_mut() {
        // Strip VCPToolBox-internal field and zero max_tokens for strict OpenAI compatibility.
        obj.remove("contextTokenLimit");
        if obj
            .get("max_tokens")
            .and_then(Value::as_i64)
            .is_some_and(|v| v <= 0)
        {
            obj.remove("max_tokens");
        }
        let is_stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
        obj.insert("stream".to_string(), Value::Bool(is_stream));
        obj.insert("messages".to_string(), Value::Array(messages.to_vec()));
    }
    body
}

fn absorb_sse_frame(
    data: &str,
    round_text: &mut String,
    pending_aurora_chunk: &mut String,
    tool_collector: &mut StreamToolCallCollector,
    last_finish_reason: &mut Option<String>,
) -> Result<bool, String> {
    let trimmed = data.trim();
    if trimmed == "[DONE]" {
        return Ok(true);
    }
    if trimmed.is_empty() {
        return Ok(false);
    }
    let value: Value =
        serde_json::from_str(trimmed).map_err(|err| format!("Invalid SSE JSON: {err}"))?;
    if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
        let message = error
            .as_str()
            .or_else(|| error.get("message").and_then(Value::as_str))
            .unwrap_or("Upstream SSE request failed");
        return Err(message.to_string());
    }

    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        let primary = choices
            .iter()
            .find(|c| c.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
            .or_else(|| choices.first());
        if let Some(choice) = primary {
            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                *last_finish_reason = Some(if reason == "stop" {
                    "completed".to_string()
                } else {
                    reason.to_string()
                });
            }
            if let Some(content) = choice
                .get("delta")
                .and_then(|d| d.get("content"))
                .and_then(Value::as_str)
                .or_else(|| {
                    choice
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_str)
                })
            {
                if !content.is_empty() {
                    round_text.push_str(content);
                    pending_aurora_chunk.push_str(content);
                }
            }
            tool_collector.absorb_choice(choice);
        }
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn perform_upstream_round(
    app: &AppHandle,
    request_key: &MessageKey,
    endpoint_url: &str,
    api_key: &str,
    request_body: Value,
    is_stream: bool,
    stream_channel: &Option<Channel<StreamEvent>>,
    context: &Option<Value>,
    aurora_buffer: &mut AuroraBuffer,
    pending_chunk: &mut String,
    cancellation_token: &CancellationToken,
) -> Result<RoundModelOutput, VcpRequestFailure> {
    if cancellation_token.is_cancelled() {
        return Ok(RoundModelOutput {
            round_text: String::new(),
            raw_tool_calls: Vec::new(),
            finish_reason: Some("cancelled_by_user".to_string()),
            cancelled: true,
        });
    }

    let http_client = client(HttpProfile::ChatStream);
    let serialized_body = serde_json::to_vec(&request_body)
        .map_err(|e| VcpRequestFailure::from(format!("序列化模型请求失败: {e}")))?;

    let mut req = http_client
        .post(endpoint_url)
        .header(CONTENT_TYPE, "application/json")
        .body(serialized_body);
    if !api_key.trim().is_empty() {
        req = req.header(AUTHORIZATION, format!("Bearer {api_key}"));
    }

    let response = tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => {
            return Ok(RoundModelOutput {
                round_text: String::new(),
                raw_tool_calls: Vec::new(),
                finish_reason: Some("cancelled_by_user".to_string()),
                cancelled: true,
            });
        }
        res = req.send() => res.map_err(|e| {
            let err_msg = format!("VCP请求失败: {e}");
            if aurora_buffer.full_text.is_empty() {
                VcpRequestFailure::from(err_msg)
            } else {
                VcpRequestFailure::streaming(err_msg, aurora_buffer.full_text.clone())
            }
        })?,
    };

    if !response.status().is_success() {
        let status = response.status();
        let err_body = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return Ok(RoundModelOutput {
                    round_text: String::new(),
                    raw_tool_calls: Vec::new(),
                    finish_reason: Some("cancelled_by_user".to_string()),
                    cancelled: true,
                });
            }
            text = response.text() => text.unwrap_or_default(),
        };
        let err_msg = format!("VCP服务器错误: {status} - {err_body}");
        return if aurora_buffer.full_text.is_empty() {
            Err(VcpRequestFailure::from(err_msg))
        } else {
            Err(VcpRequestFailure::streaming(
                err_msg,
                aurora_buffer.full_text.clone(),
            ))
        };
    }

    let content_type_is_json = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|ct| {
            ct.to_ascii_lowercase().contains("application/json")
                && !ct.to_ascii_lowercase().contains("text/event-stream")
        });

    if !is_stream || content_type_is_json {
        let payload_json: Value = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return Ok(RoundModelOutput {
                    round_text: String::new(),
                    raw_tool_calls: Vec::new(),
                    finish_reason: Some("cancelled_by_user".to_string()),
                    cancelled: true,
                });
            }
            val = response.json::<Value>() => val.map_err(|e| {
                let err_msg = format!("JSON解析失败: {e}");
                if aurora_buffer.full_text.is_empty() {
                    VcpRequestFailure::from(err_msg)
                } else {
                    VcpRequestFailure::streaming(err_msg, aurora_buffer.full_text.clone())
                }
            })?,
        };

        if let Some(error) = payload_json.get("error").filter(|e| !e.is_null()) {
            let msg = error
                .as_str()
                .or_else(|| error.get("message").and_then(Value::as_str))
                .unwrap_or("Upstream request failed")
                .to_string();
            return if aurora_buffer.full_text.is_empty() {
                Err(VcpRequestFailure::from(msg))
            } else {
                Err(VcpRequestFailure::streaming(
                    msg,
                    aurora_buffer.full_text.clone(),
                ))
            };
        }

        let mut round_text = String::new();
        let mut finish_reason = None;
        let mut collector = StreamToolCallCollector::new();

        if let Some(choices) = payload_json.get("choices").and_then(Value::as_array) {
            if let Some(choice) = choices.first() {
                if let Some(content) = choice
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                {
                    round_text.push_str(content);
                    pending_chunk.push_str(content);
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    finish_reason = Some(if reason == "stop" {
                        "completed".to_string()
                    } else {
                        reason.to_string()
                    });
                }
                collector.absorb_choice(choice);
            }
        }

        flush_aurora_delta(
            app,
            request_key,
            stream_channel,
            context,
            aurora_buffer,
            pending_chunk,
        );

        return Ok(RoundModelOutput {
            round_text,
            raw_tool_calls: collector.into_raw_calls(),
            finish_reason,
            cancelled: false,
        });
    }

    // Streaming SSE reader
    let byte_stream = response.bytes_stream().map_err(std::io::Error::other);
    let mut reader = FramedRead::new(StreamReader::new(byte_stream), LocalSseDecoder::default());
    let mut render_clock = tokio::time::interval_at(
        tokio::time::Instant::now() + AURORA_RENDER_INTERVAL,
        AURORA_RENDER_INTERVAL,
    );
    render_clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut round_text = String::new();
    let mut finish_reason = None;
    let mut collector = StreamToolCallCollector::new();

    loop {
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                flush_aurora_delta(
                    app,
                    request_key,
                    stream_channel,
                    context,
                    aurora_buffer,
                    pending_chunk,
                );
                return Ok(RoundModelOutput {
                    round_text,
                    raw_tool_calls: Vec::new(),
                    finish_reason: Some("cancelled_by_user".to_string()),
                    cancelled: true,
                });
            }
            _ = render_clock.tick() => {
                if !pending_chunk.is_empty() {
                    flush_aurora_delta(
                        app,
                        request_key,
                        stream_channel,
                        context,
                        aurora_buffer,
                        pending_chunk,
                    );
                }
            }
            next = reader.next() => {
                match next {
                    Some(Ok(data)) => {
                        match absorb_sse_frame(
                            &data,
                            &mut round_text,
                            pending_chunk,
                            &mut collector,
                            &mut finish_reason,
                        ) {
                            Ok(true) => break,
                            Ok(false) => {}
                            Err(err) => {
                                flush_aurora_delta(
                                    app,
                                    request_key,
                                    stream_channel,
                                    context,
                                    aurora_buffer,
                                    pending_chunk,
                                );
                                return Err(VcpRequestFailure::streaming(
                                    err,
                                    aurora_buffer.full_text.clone(),
                                ));
                            }
                        }
                    }
                    Some(Err(err)) => {
                        flush_aurora_delta(
                            app,
                            request_key,
                            stream_channel,
                            context,
                            aurora_buffer,
                            pending_chunk,
                        );
                        return Err(VcpRequestFailure::streaming(
                            format!("SSE stream read failed: {err}"),
                            aurora_buffer.full_text.clone(),
                        ));
                    }
                    None => break,
                }
            }
        }
    }

    flush_aurora_delta(
        app,
        request_key,
        stream_channel,
        context,
        aurora_buffer,
        pending_chunk,
    );

    Ok(RoundModelOutput {
        round_text,
        raw_tool_calls: collector.into_raw_calls(),
        finish_reason,
        cancelled: false,
    })
}

/// Executes the isomorphic multi-round local VCP + `vcptools` Native FC loop.
pub(crate) async fn execute_local_tool_loop(
    app: &AppHandle,
    request_key: &MessageKey,
    payload: VcpRequestPayload,
    active_attached_plugins: &[String],
    stream_channel: Option<Channel<StreamEvent>>,
    cancellation_token: CancellationToken,
) -> Result<VcpResponse, VcpRequestFailure> {
    if cancellation_token.is_cancelled() {
        return Ok(VcpResponse::cancelled());
    }

    let mut conversation_messages =
        prepare_direct_upstream_messages(app, payload.messages, &cancellation_token)
            .await
            .map_err(VcpRequestFailure::from)?;
    if cancellation_token.is_cancelled() {
        return Ok(VcpResponse::cancelled());
    }

    let is_stream = payload
        .model_config
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let context = payload.context;
    let endpoint_url = payload.vcp_url;
    let api_key = payload.vcp_api_key;
    let base_request_id = payload
        .transport_request_id
        .unwrap_or_else(|| payload.message_id.clone());

    let mut aurora_buffer = AuroraBuffer::new();
    let mut pending_chunk = String::new();
    let mut last_finish_reason: Option<String> = None;

    for round in 0..=MAX_LOCAL_TOOL_ROUNDS {
        let can_execute_more_tools = round < MAX_LOCAL_TOOL_ROUNDS;
        let request_body = build_direct_upstream_request_body(
            &payload.model_config,
            &conversation_messages,
            can_execute_more_tools,
        );

        let round_output = perform_upstream_round(
            app,
            request_key,
            &endpoint_url,
            &api_key,
            request_body,
            is_stream,
            &stream_channel,
            &context,
            &mut aurora_buffer,
            &mut pending_chunk,
            &cancellation_token,
        )
        .await?;

        if round_output.cancelled || cancellation_token.is_cancelled() {
            finalize_and_flush_aurora(
                app,
                request_key,
                &stream_channel,
                &context,
                &mut aurora_buffer,
                &mut pending_chunk,
            );
            return Ok(VcpResponse {
                full_content: aurora_buffer.full_text,
                finish_reason: Some("cancelled_by_user".to_string()),
                is_aborted: true,
            });
        }

        last_finish_reason = round_output.finish_reason;

        if !can_execute_more_tools {
            break;
        }

        // Dual-Path Extraction: Native FC (`vcptools` or direct allowed plugin) takes precedence
        // over VCP Text Protocol (`<<<[TOOL_REQUEST]>>>`) to avoid double-executing a call.
        let native_calls =
            normalize_native_tool_calls(&round_output.raw_tool_calls, active_attached_plugins);
        let (dispatch_path, matched_calls) = if !native_calls.is_empty() {
            (DispatchPath::NativeFc, native_calls)
        } else {
            let text_calls =
                extract_vcp_text_tool_calls(&round_output.round_text, active_attached_plugins);
            (DispatchPath::VcpText, text_calls)
        };

        if matched_calls.is_empty() {
            break;
        }

        let Some(plugin_host) = app.try_state::<crate::vcp_modules::plugin_host::PluginHostState>()
        else {
            break;
        };

        let mut outcomes = Vec::with_capacity(matched_calls.len());
        for (idx, call) in matched_calls.iter().enumerate() {
            let exec_ctx = PluginExecutionContext {
                request_id: format!("{base_request_id}:r{round}:c{idx}"),
                remote_identity: "local-chat".into(),
                connection_epoch: 1,
                server_id: "local".into(),
                client_id: "local".into(),
                vcp_context: None,
                is_local_chat: true,
            };

            let plugin_res = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => {
                    finalize_and_flush_aurora(
                        app,
                        request_key,
                        &stream_channel,
                        &context,
                        &mut aurora_buffer,
                        &mut pending_chunk,
                    );
                    return Ok(VcpResponse {
                        full_content: aurora_buffer.full_text,
                        finish_reason: Some("cancelled_by_user".to_string()),
                        is_aborted: true,
                    });
                }
                res = plugin_host.execute_plugin(
                    app,
                    &call.tool_name,
                    call.args.clone(),
                    Some(exec_ctx),
                ) => res,
            };

            let (is_success, formatted_result) = interpret_plugin_execution_result(plugin_res);
            outcomes.push(ExecutedLocalToolOutcome {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                is_success,
                formatted_result,
            });
        }

        let batch_block = format_vcp_tool_result_batch(&outcomes, None);
        if !batch_block.is_empty() {
            if !aurora_buffer.full_text.is_empty() && !aurora_buffer.full_text.ends_with('\n') {
                pending_chunk.push('\n');
            }
            pending_chunk.push_str(&batch_block);
            pending_chunk.push_str("\n\n");
            flush_aurora_delta(
                app,
                request_key,
                &stream_channel,
                &context,
                &mut aurora_buffer,
                &mut pending_chunk,
            );
        }

        let followup = match dispatch_path {
            DispatchPath::NativeFc => build_native_fc_followup_messages(
                &round_output.round_text,
                &matched_calls,
                &outcomes,
            ),
            DispatchPath::VcpText => {
                build_vcp_text_followup_messages(&round_output.round_text, &outcomes)
            }
        };
        conversation_messages.extend(followup);
    }

    finalize_and_flush_aurora(
        app,
        request_key,
        &stream_channel,
        &context,
        &mut aurora_buffer,
        &mut pending_chunk,
    );

    Ok(VcpResponse {
        full_content: aurora_buffer.full_text,
        finish_reason: Some(last_finish_reason.unwrap_or_else(|| "completed".to_string())),
        is_aborted: false,
    })
}

// ============================================================================
// 6. Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::chat::content_parser::{parse_content, ContentBlock};

    #[test]
    fn vcptools_declaration_injects_only_when_no_caller_tools_exist() {
        let mut cfg = json!({
            "model": "gpt-4.1",
            "stream": true
        });
        inject_vcptools_declaration(&mut cfg);
        assert_eq!(cfg["tool_choice"], "auto");
        assert_eq!(cfg["tools"][0]["function"]["name"], "vcptools");
        assert_eq!(cfg["tools"][0]["function"]["strict"], false);
        assert_eq!(
            cfg["tools"][0]["function"]["parameters"],
            json!({ "type": "object", "additionalProperties": true })
        );

        // Caller-supplied tools must remain untouched
        let custom_tools = json!([{ "type": "function", "function": { "name": "custom_fn" } }]);
        let mut explicit = json!({
            "model": "gpt-4.1",
            "tools": custom_tools
        });
        inject_vcptools_declaration(&mut explicit);
        assert_eq!(explicit["tools"][0]["function"]["name"], "custom_fn");
        assert!(explicit.get("tool_choice").is_none());
    }

    #[test]
    fn vcp_text_parser_strips_thoughts_ignores_code_fences_and_results_and_filters_allowlist() {
        let allowed = vec!["MyPhoneHelper".to_string(), "CodeRunner".to_string()];

        let complex_output = concat!(
            "<think>\n",
            "Let me rehearse a tool call inside think:\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」MyPhoneHelper「末」,\n",
            "command:「始」rehearsal_inside_think「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "</think>\n",
            "<thought>Another draft:\n<<<[TOOL_REQUEST]>>>\ntool_name:「始」MyPhoneHelper「末」\n<<<[END_TOOL_REQUEST]>>></thought>\n",
            "[--- VCP元思考链: \"规划\" ---]\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」MyPhoneHelper「末」,\n",
            "command:「始」rehearsal_inside_meta_thought「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "[--- 元思考链结束 ---]\n",
            "Here is a Markdown example fence that MUST NOT execute:\n",
            "```text\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」MyPhoneHelper「末」,\n",
            "command:「始」inside_backtick_fence「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "```\n",
            "~~~markdown\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」MyPhoneHelper「末」,\n",
            "command:「始」inside_tilde_fence「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "~~~\n",
            "[[VCP调用结果信息汇总:\n",
            "- 工具名称: OldTool\n",
            "- 执行状态: success\n",
            "- 返回内容: \n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」MyPhoneHelper「末」,\n",
            "command:「始」inside_tool_result_region「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "VCP调用结果结束]]\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」UnattachedTool「末」,\n",
            "command:「始」must_be_filtered_out「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」MyPhoneHelper「末」,\n",
            "command:「始」get_battery「末」,\n",
            "detail:「始」full「末」\n",
            "<<<[END_TOOL_REQUEST]>>>\n",
            "<<<[TOOL_REQUEST]>>>\n",
            "tool_name:「始」CodeRunner「末」,\n",
            "snippet:「始ESCAPE」\n",
            "    if a < b {\n",
            "        println!(\"<<<[END_TOOL_REQUEST_ESCAPE]>>>\");\n",
            "    }\n",
            "「末ESCAPE」\n",
            "<<<[END_TOOL_REQUEST]>>>"
        );

        let extracted = extract_vcp_text_tool_calls(complex_output, &allowed);
        assert_eq!(extracted.len(), 2);

        assert_eq!(extracted[0].tool_name, "MyPhoneHelper");
        assert_eq!(extracted[0].call_id, None);
        assert_eq!(
            extracted[0].args,
            json!({
                "command": "get_battery",
                "detail": "full"
            })
        );

        assert_eq!(extracted[1].tool_name, "CodeRunner");
        let snippet = extracted[1].args["snippet"].as_str().unwrap();
        // Leading 4-space indentation preserved; escaped end marker restored!
        assert!(snippet.starts_with("    if a < b {"));
        assert!(snippet.contains("<<<[END_TOOL_REQUEST]>>>"));
    }

    #[test]
    fn unclosed_think_block_never_leaks_pseudo_tool_calls() {
        let allowed = vec!["MyPhoneHelper".to_string()];
        let truncated = "<think>\nI might call:\n<<<[TOOL_REQUEST]>>>\ntool_name:「始」MyPhoneHelper「末」\n<<<[END_TOOL_REQUEST]>>>";
        assert!(extract_vcp_text_tool_calls(truncated, &allowed).is_empty());
    }

    #[test]
    fn native_fc_stream_collection_and_vcptools_normalization() {
        let allowed = vec!["MyPhoneHelper".to_string(), "AlarmTool".to_string()];
        let mut collector = StreamToolCallCollector::new();

        // Simulate streamed SSE deltas across 3 chunks:
        // Index 0: `vcptools` single-envelope call
        // Index 1: direct plugin name `AlarmTool`
        // Index 2: disallowed plugin `ForbiddenTool`
        let frames = [
            json!({
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_001",
                            "type": "function",
                            "function": { "name": "vcptools", "arguments": "{\"tool_name\":\"MyPhone" }
                        },
                        {
                            "index": 1,
                            "id": "call_002",
                            "type": "function",
                            "function": { "name": "AlarmTool", "arguments": "{\"hour\":7," }
                        },
                        {
                            "index": 2,
                            "id": "call_003",
                            "type": "function",
                            "function": { "name": "vcptools", "arguments": "{\"tool_name\":\"ForbiddenTool\"}" }
                        }
                    ]
                }
            }),
            json!({
                "delta": {
                    "tool_calls": [
                        {
                            "index": 0,
                            "function": { "arguments": "Helper\",\"command\":\"vibrate\",\"durationMs\":250,\"archery\":false}" }
                        },
                        {
                            "index": 1,
                            "function": { "arguments": "\"label\":\"起床\"}" }
                        }
                    ]
                }
            }),
        ];

        for frame in &frames {
            collector.absorb_choice(frame);
        }

        let raw_calls = collector.into_raw_calls();
        assert_eq!(raw_calls.len(), 3);

        let normalized = normalize_native_tool_calls(&raw_calls, &allowed);
        assert_eq!(normalized.len(), 2);

        assert_eq!(normalized[0].call_id.as_deref(), Some("call_001"));
        assert_eq!(normalized[0].tool_name, "MyPhoneHelper");
        assert_eq!(
            normalized[0].args,
            json!({
                "command": "vibrate",
                "durationMs": 250
            })
        );

        assert_eq!(normalized[1].call_id.as_deref(), Some("call_002"));
        assert_eq!(normalized[1].tool_name, "AlarmTool");
        assert_eq!(
            normalized[1].args,
            json!({
                "hour": 7,
                "label": "起床"
            })
        );

        // Verify native follow-up messages keep exact tool_call_id bijection
        let outcomes = vec![
            ExecutedLocalToolOutcome {
                call_id: Some("call_001".into()),
                tool_name: "MyPhoneHelper".into(),
                is_success: true,
                formatted_result: "震动已触发".into(),
            },
            ExecutedLocalToolOutcome {
                call_id: Some("call_002".into()),
                tool_name: "AlarmTool".into(),
                is_success: false,
                formatted_result: "[错误] 权限不足".into(),
            },
        ];
        let followup = build_native_fc_followup_messages("正在操作", &normalized, &outcomes);
        assert_eq!(followup.len(), 3);
        assert_eq!(followup[0]["role"], "assistant");
        assert_eq!(followup[0]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(followup[1]["role"], "tool");
        assert_eq!(followup[1]["tool_call_id"], "call_001");
        assert_eq!(followup[1]["content"], "震动已触发");
        assert_eq!(followup[2]["role"], "tool");
        assert_eq!(followup[2]["tool_call_id"], "call_002");
        assert_eq!(followup[2]["content"], "[错误] 权限不足");
    }

    #[test]
    fn vcp_tool_batch_formatting_renders_natively_into_content_parser_ui_cards() {
        let outcomes = vec![
            ExecutedLocalToolOutcome {
                call_id: Some("call_1".into()),
                tool_name: "MyPhoneHelper".into(),
                is_success: true,
                formatted_result: "电量: 92% (充电中)".into(),
            },
            ExecutedLocalToolOutcome {
                call_id: Some("call_2".into()),
                tool_name: "ClipboardReader".into(),
                is_success: false,
                formatted_result: "[错误] 剪贴板为空".into(),
            },
        ];

        let batch = format_vcp_tool_result_batch(&outcomes, Some("2026-12-07T18:40:00.123+08:00"));
        let full_turn = format!("我来帮你检查手机状态。\n{batch}\n\n当前手机电量为 92%。");

        let blocks = parse_content(&full_turn);
        let result_cards: Vec<(&str, &str, &str)> = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_name,
                    status,
                    details,
                    ..
                } => Some((
                    tool_name.as_str(),
                    status.as_str(),
                    details
                        .first()
                        .map(|d| d.value.as_str())
                        .unwrap_or_default(),
                )),
                _ => None,
            })
            .collect();

        assert_eq!(
            result_cards,
            vec![
                ("MyPhoneHelper", "success", "电量: 92% (充电中)"),
                ("ClipboardReader", "error", "[错误] 剪贴板为空"),
            ]
        );

        let summary = blocks
            .iter()
            .find_map(|b| match b {
                ContentBlock::ToolCallSummary { items, .. } => Some(items),
                _ => None,
            })
            .expect("ToolCallSummary card must be parsed");
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].tool_name, "MyPhoneHelper");
        assert_eq!(summary[0].status, "success");
        assert_eq!(summary[1].tool_name, "ClipboardReader");
        assert_eq!(summary[1].status, "failure");

        // Verify VCP text follow-up payload format
        let text_followup = build_vcp_text_followup_messages("我来帮你检查", &outcomes);
        assert_eq!(text_followup.len(), 2);
        assert_eq!(text_followup[0]["role"], "assistant");
        let user_payload = text_followup[1]["content"].as_str().unwrap();
        assert!(user_payload.starts_with("<!-- VCP_TOOL_PAYLOAD -->\nResults:\n[1] MyPhoneHelper"));
        assert!(user_payload.ends_with("<!-- VCP_TOOL_PAYLOAD_END -->"));
    }
}
