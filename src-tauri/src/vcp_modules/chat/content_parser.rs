use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};

use crate::vcp_modules::pre_renderer::MarkdownNode;

/// 消息解析产出的结构化语义块。
///
/// 联动约定：`topic_export`（`clean_md.rs` / `html.rs`）对本枚举执行无 `_ =>` 的穷尽匹配，
/// 新增或修改任一变体时，编译器会直接定位导出链路联动更新。
#[derive(Debug, Clone, Serialize, Deserialize, Hash)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "markdown")]
    Markdown {
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<MarkdownNode>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "tool-use")]
    ToolUse {
        tool_name: String,
        content: String,
        is_complete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "jev-tool-use")]
    JevToolUse {
        // 展示名可以是工具名、能力名或空字符串，不参与执行协议。
        tool_name: String,
        content: String,
        is_complete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "tool-result")]
    ToolResult {
        tool_name: String,
        status: String,
        details: Vec<ToolResultDetail>,
        footer: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "diary")]
    Diary {
        maid: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        valet: String,
        date: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        file_name: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        folder: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<MarkdownNode>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "diary-update")]
    DiaryUpdate {
        maid: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        valet: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        folder: String,
        target: String,
        replace: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        target_nodes: Option<Vec<MarkdownNode>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        replace_nodes: Option<Vec<MarkdownNode>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "thought")]
    Thought {
        theme: String,
        content: String,
        is_complete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<MarkdownNode>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "button-click")]
    ButtonClick {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "html-preview")]
    HtmlPreview {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        highlighted_content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "role-divider")]
    RoleDivider {
        role: String,
        is_end: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "style")]
    Style {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "tool-call-summary")]
    ToolCallSummary {
        items: Vec<ToolCallSummaryItem>,
        raw_content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "voice-guidance")]
    VoiceGuidance {
        content: String,
        is_complete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
    #[serde(rename = "desktop-fold")]
    DesktopFold {
        /// "desktop-push" | "flowlock" | "vcp-chart" | "topic-river"
        kind: String,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        summary: String,
        content: String,
        is_complete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash)]
pub struct ToolCallSummaryItem {
    pub tool_name: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash)]
pub struct ToolResultDetail {
    pub key: String,
    pub value: String,
}

impl ContentBlock {
    pub fn markdown(content: Option<String>, nodes: Option<Vec<MarkdownNode>>) -> Self {
        Self::Markdown {
            content,
            nodes,
            hash: None,
        }
    }

    pub fn tool_use(tool_name: String, content: String, is_complete: bool) -> Self {
        Self::ToolUse {
            tool_name,
            content,
            is_complete,
            hash: None,
        }
    }

    pub fn tool_result(
        tool_name: String,
        status: String,
        details: Vec<ToolResultDetail>,
        footer: String,
    ) -> Self {
        Self::ToolResult {
            tool_name,
            status,
            details,
            footer,
            hash: None,
        }
    }

    pub fn diary(
        maid: String,
        valet: String,
        date: String,
        file_name: String,
        folder: String,
        content: String,
        nodes: Option<Vec<MarkdownNode>>,
    ) -> Self {
        Self::Diary {
            maid,
            valet,
            date,
            file_name,
            folder,
            content,
            nodes,
            hash: None,
        }
    }

    pub fn diary_update(
        maid: String,
        valet: String,
        folder: String,
        target: String,
        replace: String,
        target_nodes: Option<Vec<MarkdownNode>>,
        replace_nodes: Option<Vec<MarkdownNode>>,
    ) -> Self {
        Self::DiaryUpdate {
            maid,
            valet,
            folder,
            target,
            replace,
            target_nodes,
            replace_nodes,
            hash: None,
        }
    }

    pub fn thought(
        theme: String,
        content: String,
        is_complete: bool,
        nodes: Option<Vec<MarkdownNode>>,
    ) -> Self {
        Self::Thought {
            theme,
            content,
            is_complete,
            nodes,
            hash: None,
        }
    }

    #[allow(dead_code)]
    pub fn button_click(content: String) -> Self {
        Self::ButtonClick {
            content,
            hash: None,
        }
    }

    pub fn html_preview(content: String) -> Self {
        // 在流结束后沉淀或全量重新编译时，做终态 classed 高亮预渲染（HTML 外壳），生成不含 style 的 DOM
        let highlighted_content =
            crate::vcp_modules::chat::pre_renderer::code_highlighter::highlight_code_block(
                &content,
                "html",
                crate::vcp_modules::chat::pre_renderer::code_highlighter::CodeBlockShell::Html,
            );
        Self::HtmlPreview {
            content,
            highlighted_content,
            hash: None,
        }
    }

    pub fn role_divider(role: String, is_end: bool) -> Self {
        Self::RoleDivider {
            role,
            is_end,
            hash: None,
        }
    }

    pub fn style(content: String) -> Self {
        Self::Style {
            content,
            hash: None,
        }
    }

    pub fn tool_call_summary(items: Vec<ToolCallSummaryItem>, raw_content: String) -> Self {
        Self::ToolCallSummary {
            items,
            raw_content,
            hash: None,
        }
    }

    pub fn desktop_fold(
        kind: impl Into<String>,
        title: impl Into<String>,
        summary: impl Into<String>,
        content: impl Into<String>,
        is_complete: bool,
    ) -> Self {
        Self::DesktopFold {
            kind: kind.into(),
            title: title.into(),
            summary: summary.into(),
            content: content.into(),
            is_complete,
            hash: None,
        }
    }

    pub fn compute_hash(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }

    pub fn set_hash(&mut self, h: u64) {
        match self {
            ContentBlock::Markdown { hash, .. } => *hash = Some(h),
            ContentBlock::ToolUse { hash, .. } => *hash = Some(h),
            ContentBlock::JevToolUse { hash, .. } => *hash = Some(h),
            ContentBlock::ToolResult { hash, .. } => *hash = Some(h),
            ContentBlock::Diary { hash, .. } => *hash = Some(h),
            ContentBlock::DiaryUpdate { hash, .. } => *hash = Some(h),
            ContentBlock::Thought { hash, .. } => *hash = Some(h),
            ContentBlock::ButtonClick { hash, .. } => *hash = Some(h),
            ContentBlock::HtmlPreview { hash, .. } => *hash = Some(h),
            ContentBlock::RoleDivider { hash, .. } => *hash = Some(h),
            ContentBlock::Style { hash, .. } => *hash = Some(h),
            ContentBlock::ToolCallSummary { hash, .. } => *hash = Some(h),
            ContentBlock::VoiceGuidance { hash, .. } => *hash = Some(h),
            ContentBlock::DesktopFold { hash, .. } => *hash = Some(h),
        }
    }

    pub fn compute_hashes_recursively(&mut self) {
        let h = self.compute_hash();
        self.set_hash(h);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum BlockType {
    Tool,
    ToolBatch,
    Thought,
    Think,
    VoiceGuidance,
    ToolResult,
    Diary,
    HtmlDoc,
    HtmlContainer,
    Style,
    RoleDivider,
    CodeFence,
    ToolCallSummary,
    DesktopPush,
    TopicRiver,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ParsedDailyNote {
    Create {
        maid: String,
        valet: String,
        date: String,
        file_name: String,
        folder: String,
        content: String,
    },
    Update {
        maid: String,
        valet: String,
        folder: String,
        target: String,
        replace: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkedFieldMode {
    Normal,
    Escape,
    Exp,
}

lazy_static! {
    // 核心修复：为所有 VCP 块的起始标记强制增加行首锚定符 `(?im)^[ \t]*`
    // 这将彻底消除因正文提及 `<<<[TOOL_REQUEST]>>>` 等内联代码而引发的 AST 错误截断
    pub(crate) static ref TOOL_START: Regex = Regex::new(r"(?im)^[ \t]*<<<\[TOOL_REQUEST\]>>>").unwrap();
    pub(crate) static ref TOOL_END: Regex = Regex::new(r"(?im)^[ \t]*<<<\[END_TOOL_REQUEST\]>>>").unwrap();
    pub(crate) static ref TOOL_BATCH_START: Regex = Regex::new(r"(?im)^[ \t]*<<<\[VCP_TOOL_BATCH_START:([^\]\r\n]+)\]>>>").unwrap();
    pub(crate) static ref TOOL_NAME_XML: Regex = Regex::new(r"(?is)<tool_name>(.*?)</tool_name>").unwrap();
    static ref MARKED_FIELD_START: Regex = Regex::new(r"(?i)[「{]始(?:escape|exp)?[」}]").unwrap();
    static ref MARKED_FIELD_END: Regex = Regex::new(r"(?i)[「{]末(?:escape|exp)?[」}]").unwrap();
    static ref JEV_FIELD_LABEL: Regex = Regex::new(r"(?i)(?:^|[^a-z0-9_])JEV:\s*$").unwrap();
    static ref JEV_QUOTE_ENTITY: Regex = Regex::new(r"&#0*39;").unwrap();
    static ref JEV_TOOL_NAMES: [Regex; 4] = [
        r"'([^'\r\n]+)'",
        r"`([^`\r\n]+)`",
        r"‘([^’\r\n]+)’",
        r"“([^”\r\n]+)”",
    ].map(|pattern| Regex::new(pattern).unwrap());
    static ref JEV_CAPABILITY: Regex = Regex::new(r"\{([^{}\r\n]+)\}").unwrap();

    pub(crate) static ref THOUGHT_START: Regex = Regex::new(r"(?im)^[ \t]*\[--- VCP元思考链(?::\s*([^\]]*?))?\s*---\]").unwrap();
    pub(crate) static ref THOUGHT_END: Regex = Regex::new(r"(?im)^[ \t]*\[--- 元思考链结束 ---\]").unwrap();

    pub(crate) static ref THINK_START: Regex = Regex::new(r"(?im)^[ \t]*<think(?:ing)?>").unwrap();
    pub(crate) static ref THINK_END: Regex = Regex::new(r"(?i)</think(?:ing)?>").unwrap();

    pub(crate) static ref VOICE_GUIDANCE_START: Regex = Regex::new(r"(?i)\A[ \t]*<voice_guidance>").unwrap();
    pub(crate) static ref VOICE_GUIDANCE_END: Regex = Regex::new(r"(?i)</voice_guidance>").unwrap();

    pub(crate) static ref TOOL_RESULT_START: Regex = Regex::new(r"(?im)^[ \t]*\[\[VCP调用结果信息汇总:").unwrap();
    pub(crate) static ref TOOL_RESULT_END: Regex = Regex::new(r"(?im)^[ \t]*VCP调用结果结束\]\]").unwrap();

    pub(crate) static ref DIARY_START: Regex = Regex::new(r"(?im)^[ \t]*<<<DailyNoteStart>>>").unwrap();
    pub(crate) static ref DIARY_END: Regex = Regex::new(r"(?im)^[ \t]*<<<DailyNoteEnd>>>").unwrap();

    pub(crate) static ref DESKTOP_PUSH_START: Regex = Regex::new(r"(?im)^[ \t]*<<<\[DESKTOP_PUSH\]>>>").unwrap();
    pub(crate) static ref DESKTOP_PUSH_END: Regex = Regex::new(r"(?im)^[ \t]*<<<\[DESKTOP_PUSH_END\]>>>").unwrap();

    pub(crate) static ref TOPIC_RIVER_START: Regex = Regex::new(r"(?im)^[ \t]*\[VCP_TOPIC_RIVER_V2\]").unwrap();
    pub(crate) static ref TOPIC_RIVER_END: Regex = Regex::new(r"(?im)^[ \t]*\[/VCP_TOPIC_RIVER_V2\]").unwrap();

    pub(crate) static ref BUTTON_CLICK: Regex = Regex::new(r"\[\[点击按钮:(.*?)\]\]").unwrap();
    pub(crate) static ref FLOWLOCK_DIRECTIVE: Regex = Regex::new(r"(?i)\[\[Flowlock::([^\r\n\]]+)\]\]").unwrap();

    pub(crate) static ref KV_REGEX: Regex = Regex::new(r"^-\s*([^:]+):\s*(.*)").unwrap();

    // 修复：强行增加行首锚定符 ^，防止正文中的内联 `<!DOCTYPE html>` 触发解析截断
    pub(crate) static ref HTML_DOC_START: Regex = Regex::new(r"(?im)^[ \t]*(?:<!doctype html>|<html[\s>])").unwrap();
    pub(crate) static ref HTML_DOC_END: Regex = Regex::new(r"(?i)</html>").unwrap();

    pub(crate) static ref HTML_CONTAINER_OPEN_RE: Regex =
        Regex::new(r"(?im)^[ \t]*<(div|section|article|header|footer|main|aside|figure|figcaption)\b[^>]*>").unwrap();

    pub(crate) static ref ROLE_DIVIDER: Regex = Regex::new(r"(?im)^[ \t]*<<<\[(END_)?ROLE_DIVIDE_(SYSTEM|ASSISTANT|USER)\]>>>").unwrap();
    pub(crate) static ref STYLE_TAG_START: Regex = Regex::new(r"(?im)^[ \t]*<style\b[^>]*>?").unwrap();
    pub(crate) static ref STYLE_TAG_END: Regex = Regex::new(r"(?i)</style>").unwrap();
    pub(crate) static ref TOOL_CALL_SUMMARY_START: Regex = Regex::new(r"(?im)^[ \t]*\[本轮工具调用摘要:\]").unwrap();
    pub(crate) static ref TOOL_CALL_SUMMARY_END: Regex = Regex::new(r"(?im)^[ \t]*\[本轮工具调用摘要结束\]").unwrap();

    // 起始标记支持 ≥3 个反引号或波浪号；结束配对必须同字符且 ≥ 开围栏数，
    // 由 find_matching_fence_end 按起始标记动态计数，不再使用固定三反引号的结束正则。
    pub(crate) static ref GENERIC_CODE_FENCE_START: Regex = Regex::new(r"(?im)^ {0,3}(?:`{3,}|~{3,})[a-zA-Z0-9-]*[ \t]*\r?$").unwrap();


    static ref LIST_REGEX: Regex = Regex::new(r"^[ \t]*([-*]|\d+\.)[ \t]+").unwrap();
    static ref HTML_TAG_REGEX: Regex = Regex::new(r"(?i)^[ \t]*</?[a-zA-Z][a-zA-Z0-9]*[\s>/]").unwrap();
}

/// 检测字符是否为自然语言的起始字符（CJK / 日文 / 韩文 / 标点）。
///
/// 覆盖以下 Unicode 区块：
///   U+2E80..U+9FFF  CJK Radicals → Unified Ideographs（大部分东亚文字）
///   U+AC00..U+D7AF  Hangul Syllables（韩文）
///   U+F900..U+FAFF  CJK Compatibility Ideographs
///   U+FE30..U+FE4F  CJK Compatibility Forms
///   U+FF01..U+FF60  Fullwidth Forms（全角标点+字母）
///   U+FFE0..U+FFE6  Fullwidth Signs
///   若干常用 Curly Quotes / Em-Dash / Ellipsis
#[inline]
fn is_natural_language_line_start(c: char) -> bool {
    ('\u{2E80}'..='\u{9FFF}').contains(&c)
        || ('\u{AC00}'..='\u{D7AF}').contains(&c)
        || ('\u{F900}'..='\u{FAFF}').contains(&c)
        || ('\u{FE30}'..='\u{FE4F}').contains(&c)
        || ('\u{FF00}'..='\u{FFEF}').contains(&c)
        || ('\u{FFE0}'..='\u{FFE6}').contains(&c)
        || ('\u{2000}'..='\u{206F}').contains(&c)
        || ('\u{25A0}'..='\u{25FF}').contains(&c)
        || c == '\u{00B7}'
}

#[inline]
fn is_vcp_marker(s: &str) -> bool {
    s.starts_with("<<<")
        || s.starts_with("[---")
        || (s.len() >= 5 && s.is_char_boundary(5) && s[..5].eq_ignore_ascii_case("[[vcp"))
        || (s.len() >= 12
            && s.is_char_boundary(12)
            && s[..12].eq_ignore_ascii_case("[[flowlock::"))
        || (s.len() >= 19
            && s.is_char_boundary(19)
            && s[..19].eq_ignore_ascii_case("[vcp_topic_river_v2"))
        || (s.len() >= 20
            && s.is_char_boundary(20)
            && s[..20].eq_ignore_ascii_case("[/vcp_topic_river_v2"))
        || (s.len() >= 6 && s.is_char_boundary(6) && s[..6].eq_ignore_ascii_case("<think"))
        || (s.len() >= 7 && s.is_char_boundary(7) && s[..7].eq_ignore_ascii_case("</think"))
}

pub fn de_indent_misinterpreted_code_blocks(text: &str) -> String {
    let mut result = String::with_capacity(text.len());

    // 预先检测所有代码围栏与原子工具批次的行索引范围
    let lines: Vec<&str> = text.lines().collect();
    let num_lines = lines.len();
    let mut is_protected_line = vec![false; num_lines];
    let mut open_fence: Option<(char, usize)> = None;
    let mut open_batch_end: Option<String> = None;

    for i in 0..num_lines {
        if let Some(ref end_token) = open_batch_end {
            is_protected_line[i] = true;
            if lines[i].contains(end_token.as_str()) {
                open_batch_end = None;
            }
        } else if let Some(marker) = open_fence {
            is_protected_line[i] = true; // 围栏行本身也算作围栏内
            if is_matching_fence_close(lines[i], marker) {
                open_fence = None;
            }
        } else if let Some(caps) = TOOL_BATCH_START.captures(lines[i]) {
            if let Some(batch_id) = caps.get(1) {
                let end_token = format!("<<<[VCP_TOOL_BATCH_END:{}]>>>", batch_id.as_str());
                is_protected_line[i] = true;
                if !lines[i][caps.get(0).unwrap().end()..].contains(end_token.as_str()) {
                    open_batch_end = Some(end_token);
                }
            }
        } else if GENERIC_CODE_FENCE_START.is_match(lines[i]) {
            open_fence = fence_marker(lines[i].trim_start_matches(' '));
            is_protected_line[i] = true;
        }
    }

    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            result.push('\n');
        }

        // 如果是代码围栏或工具批次内部的行，绝对不进行任何去缩进清洗，原样保留
        if is_protected_line[i] {
            result.push_str(line);
            continue;
        }

        let trimmed = line.trim_start();

        let has_indentation = line.len() > trimmed.len();
        if has_indentation {
            if LIST_REGEX.is_match(line) {
                result.push_str(line);
            } else if (trimmed.starts_with('<') && HTML_TAG_REGEX.is_match(trimmed))
                || trimmed
                    .chars()
                    .next()
                    .is_some_and(is_natural_language_line_start)
                || is_vcp_marker(trimmed)
                || trimmed.starts_with("<!--")
            {
                result.push_str(trimmed);
            } else {
                result.push_str(line);
            }
        } else {
            result.push_str(line);
        }
    }

    result
}

fn fence_marker(text: &str) -> Option<(char, usize)> {
    let fence_char = text.chars().next()?;
    if !matches!(fence_char, '`' | '~') {
        return None;
    }
    let count = text.chars().take_while(|&ch| ch == fence_char).count();
    (count >= 3).then_some((fence_char, count))
}

fn is_matching_fence_close(line: &str, (fence_char, count): (char, usize)) -> bool {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return false;
    }
    let closing_count = trimmed
        .bytes()
        .take_while(|&ch| ch == fence_char as u8)
        .count();
    closing_count >= count
        && trimmed[closing_count..]
            .strip_suffix('\r')
            .unwrap_or(&trimmed[closing_count..])
            .bytes()
            .all(|ch| ch == b' ' || ch == b'\t')
}

pub(crate) fn find_matching_fence_end(
    search_area: &str,
    start_marker_text: &str,
    from: usize,
) -> (Option<usize>, Option<usize>, bool) {
    let trimmed = start_marker_text.trim_start();
    let Some((fence_char, count)) = fence_marker(trimmed) else {
        return (None, None, false);
    };

    // 结束围栏 = 行首至多 3 个空格 + 不少于开围栏数的同字符 + 仅水平空白收尾。
    // 原实现每次调用都现编译一个新 Regex，而本函数处于流式热路径（未闭合代码块的每一帧
    // 都会调一次），正则编译开销远超扫描本身。
    // `from` 为游标续扫起点：其所在行的行首之前的行已由调用方确认无匹配，跳过。
    let mut from = from.min(search_area.len());
    while from > 0 && !search_area.is_char_boundary(from) {
        from -= 1;
    }
    let from = match search_area[..from].rfind('\n') {
        Some(nl) => nl + 1,
        None => 0,
    };
    let mut line_start = from;
    for line in search_area[from..].split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        if is_matching_fence_close(content, (fence_char, count)) {
            return (Some(line_start), Some(line_start + content.len()), true);
        }

        line_start += line.len();
    }

    (None, None, false)
}

/// 带原文切片的内容块，供话题导出（清洗后 Markdown）在零重复正则的前提下
/// 精确保留或按需过滤 VCP 协议块与普通 Markdown 区间。
#[derive(Debug, Clone)]
pub struct ContentSegment {
    pub block: ContentBlock,
    /// 该块在去缩进文本中的精确原始切片（保留原始 VCP 起止标记）。
    /// 对同一 `ToolBatch` 展开的多条子块，首块持有完整批次原文，后续同批子块为空串以避免重复输出。
    pub raw: String,
    /// 是否来自平衡 HTML 容器（`<div>` / `<section>` 等），供导出清洗器整块走 DOM 清洗。
    pub is_html_container: bool,
}

fn push_segment(
    segments: &mut Vec<ContentSegment>,
    block: ContentBlock,
    raw: impl FnOnce() -> String,
    is_html_container: bool,
    capture_raw: bool,
) {
    segments.push(ContentSegment {
        block,
        raw: if capture_raw { raw() } else { String::new() },
        is_html_container,
    });
}

/// 核心解析函数：将原始 Markdown 文本解析为 AST 块数组
pub fn parse_content(raw_text: &str) -> Vec<ContentBlock> {
    parse_content_internal(raw_text, false)
        .into_iter()
        .map(|segment| segment.block)
        .collect()
}

/// 带原文切片的解析入口：复用 `parse_content` 同一状态机与正则，供 `topic_export` 消费。
pub fn parse_content_segments(raw_text: &str) -> Vec<ContentSegment> {
    parse_content_internal(raw_text, true)
}

fn parse_content_internal(raw_text: &str, capture_raw: bool) -> Vec<ContentSegment> {
    // 首行资格来自原文，不能由去缩进或后续 remaining 切片重新授予。
    let starts_with_guidance = VOICE_GUIDANCE_START.is_match(raw_text);
    let deindented_text = de_indent_misinterpreted_code_blocks(raw_text);
    let text = deindented_text.as_str();

    let mut segments = Vec::new();
    let mut current_pos = 0;

    // 预编译主匹配正则（包含所有特种块起始标记，利用捕获组编号识别类型）
    // html / vcp-chart 围栏与普通代码围栏共用组 9 命中，由 CodeFence 分支统一走 pulldown 识别
    // 1: TOOL, 2: THOUGHT, 3: THINK, 4: TOOL_RESULT, 5: DIARY, 6: HTML_DOC, 7: ROLE_DIVIDER, 8: STYLE, 9: CODE_FENCE, 10: HTML_CONTAINER, 12: TOOL_CALL_SUMMARY, 13: VOICE_GUIDANCE, 14: TOOL_BATCH, 15: DESKTOP_PUSH, 16: TOPIC_RIVER
    lazy_static! {
        static ref MASTER_START: Regex = Regex::new(concat!(
            r"(?im)",
            r"(^[ \t]*<<<\[TOOL_REQUEST\]>>>)|",                       // 1
            r"(^[ \t]*\[--- VCP元思考链(?::\s*[^\]]*?)?\s*---\])|",    // 2
            r"(^[ \t]*<think(?:ing)?>)|",                               // 3
            r"(^[ \t]*\[\[VCP调用结果信息汇总:)|",                     // 4
            r"(^[ \t]*<<<DailyNoteStart>>>)|",                         // 5
            r"(^[ \t]*(?:<!doctype html>|<html[\s>]))|",               // 6
            r"(^[ \t]*<<<\[(?:END_)?ROLE_DIVIDE_(?:SYSTEM|ASSISTANT|USER)\]>>>)|", // 7
            r"(^[ \t]*<style\b[^>]*>)|",                                      // 8
            r"(^ {0,3}(?:`{3,}|~{3,})[a-zA-Z0-9-]*[ \t]*\r?$)|",    // 9
            r"(^[ \t]*<(div|section|article|header|footer|main|aside|figure|figcaption)\b[^>]*>)|", // 10
            r"(^[ \t]*\[本轮工具调用摘要:\])|",                         // 12
            r"(\A[ \t]*<voice_guidance>)|",                             // 13
            r"(^[ \t]*<<<\[VCP_TOOL_BATCH_START:[^\]\r\n]+\]>>>)|",   // 14
            r"(^[ \t]*<<<\[DESKTOP_PUSH\]>>>)|",                       // 15
            r"(^[ \t]*\[VCP_TOPIC_RIVER_V2\])"                         // 16
        )).unwrap();
    }

    while current_pos < text.len() {
        let remaining = &text[current_pos..];

        if let Some(caps) = MASTER_START
            .captures_iter(remaining)
            .find(|caps| caps.get(13).is_none() || (current_pos == 0 && starts_with_guidance))
        {
            let m = caps.get(0).unwrap();
            let start_idx = m.start();
            let end_idx = m.end();

            // 1. 将起始标记之前的文本作为 Markdown 块推入（含内联按钮/Flowlock 折叠与 emo/persona 注释剥离）
            if start_idx > 0 {
                let md_text = &remaining[..start_idx];
                push_markdown_or_inline_segments(&mut segments, md_text, capture_raw);
            }

            // 识别匹配到的块类型
            let mut container_tag = String::new();
            let block_type = if caps.get(1).is_some() {
                BlockType::Tool
            } else if caps.get(2).is_some() {
                BlockType::Thought
            } else if caps.get(3).is_some() {
                BlockType::Think
            } else if caps.get(4).is_some() {
                BlockType::ToolResult
            } else if caps.get(5).is_some() {
                BlockType::Diary
            } else if caps.get(6).is_some() {
                BlockType::HtmlDoc
            } else if caps.get(7).is_some() {
                BlockType::RoleDivider
            } else if caps.get(8).is_some() {
                BlockType::Style
            } else if caps.get(9).is_some() {
                BlockType::CodeFence
            } else if caps.get(12).is_some() {
                BlockType::ToolCallSummary
            } else if caps.get(13).is_some() {
                BlockType::VoiceGuidance
            } else if caps.get(14).is_some() {
                BlockType::ToolBatch
            } else if caps.get(15).is_some() {
                BlockType::DesktopPush
            } else if caps.get(16).is_some() {
                BlockType::TopicRiver
            } else {
                container_tag = caps.get(11).unwrap().as_str().to_lowercase();
                BlockType::HtmlContainer
            };

            // 代码围栏（含 html / vcp-chart 围栏）不进入正则定界流程：定界与内容提取统一交给
            // pulldown（CommonMark 语义，嵌套围栏按反引号数配对，天然无换行工件）。
            if matches!(block_type, BlockType::CodeFence) {
                let fence_region = &remaining[start_idx..];
                if let Some((lang, code, block_len)) =
                    crate::vcp_modules::chat::pre_renderer::markdown_parser::parse_fenced_code_block(
                        fence_region,
                    )
                {
                    let block = if lang.eq_ignore_ascii_case("html") {
                        ContentBlock::html_preview(code)
                    } else if lang.eq_ignore_ascii_case("vcp-chart") {
                        let summary = summarize_vcp_chart(&code);
                        ContentBlock::desktop_fold(
                            "vcp-chart",
                            "桌面 V图表",
                            summary,
                            code,
                            true,
                        )
                    } else {
                        let mut node =
                            crate::vcp_modules::chat::pre_renderer::markdown_parser::finalized_code_block_node(
                                Some(lang),
                                code,
                            );
                        node.compute_hashes_recursively();
                        ContentBlock::markdown(None, Some(vec![node]))
                    };
                    push_segment(
                        &mut segments,
                        block,
                        || remaining[start_idx..start_idx + block_len].to_string(),
                        false,
                        capture_raw,
                    );
                    current_pos += start_idx + block_len;
                    continue;
                }
                // 若 pulldown 未产生围栏节点，继续由下方标准块定界处理。
            }

            // 2. 寻找对应的结束标记
            let content_start = end_idx;
            let search_area = &remaining[content_start..];

            let start_marker_text = &remaining[start_idx..end_idx];
            let (end_marker_start, end_marker_end, is_complete) = match block_type {
                BlockType::Tool => find_tool_request_end(search_area)
                    .map_or((None, None, false), |(start, end)| {
                        (Some(start), Some(end), true)
                    }),
                BlockType::ToolBatch => find_tool_batch_end(search_area, start_marker_text, 0)
                    .map_or((None, None, false), |(start, end)| {
                        (Some(start), Some(end), true)
                    }),
                BlockType::Thought => THOUGHT_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::Think => THINK_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::VoiceGuidance => VOICE_GUIDANCE_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::ToolResult => find_tool_result_end(search_area)
                    .map_or((None, None, false), |(start, end)| {
                        (Some(start), Some(end), true)
                    }),
                BlockType::Diary => DIARY_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::ToolCallSummary => TOOL_CALL_SUMMARY_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::HtmlDoc => HTML_DOC_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::HtmlContainer => crate::vcp_modules::chat::pre_renderer::markdown_parser::find_matching_close_tag(remaining, content_start, &container_tag)
                    .map_or((None, None, false), |(s, e)| {
                        (Some(s - content_start), Some(e - content_start), true)
                    }),
                BlockType::RoleDivider => (Some(0), Some(0), true),
                BlockType::Style => STYLE_TAG_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::DesktopPush => DESKTOP_PUSH_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::TopicRiver => TOPIC_RIVER_END
                    .find(search_area)
                    .map_or((None, None, false), |m| {
                        (Some(m.start()), Some(m.end()), true)
                    }),
                BlockType::CodeFence => find_matching_fence_end(search_area, start_marker_text, 0),
            };

            // 容错处理：未闭合的块（流式中断）降级为普通 Markdown；
            // ToolBatch / DesktopPush / TopicRiver 保持折叠隔离，防止大段桌面源码裸露。
            if !is_complete
                && !matches!(
                    block_type,
                    BlockType::ToolBatch
                        | BlockType::HtmlDoc
                        | BlockType::HtmlContainer
                        | BlockType::CodeFence
                        | BlockType::RoleDivider
                        | BlockType::DesktopPush
                        | BlockType::TopicRiver
                )
            {
                let marker_text = &remaining[start_idx..end_idx];
                push_segment(
                    &mut segments,
                    ContentBlock::markdown(
                        None,
                        Some(crate::vcp_modules::pre_renderer::parse_markdown_to_ast(
                            marker_text,
                        )),
                    ),
                    || marker_text.to_string(),
                    false,
                    capture_raw,
                );
                current_pos += end_idx;
                continue;
            }

            let inner_content = if let Some(end_start) = end_marker_start {
                &search_area[..end_start]
            } else {
                search_area
            };

            if matches!(block_type, BlockType::ToolBatch) {
                let batch_end = end_marker_end
                    .map(|end_end| content_start + end_end)
                    .unwrap_or(remaining.len());
                let batch_blocks = parse_tool_batch_content_blocks(inner_content, is_complete);
                for (index, block) in batch_blocks.into_iter().enumerate() {
                    push_segment(
                        &mut segments,
                        block,
                        || {
                            if index == 0 {
                                remaining[start_idx..batch_end].to_string()
                            } else {
                                String::new()
                            }
                        },
                        false,
                        capture_raw,
                    );
                }
                if let Some(end_end) = end_marker_end {
                    current_pos += content_start + end_end;
                } else {
                    break;
                }
                continue;
            }

            let block_end = end_marker_end
                .map(|end_end| content_start + end_end)
                .unwrap_or(remaining.len());

            // 3. 解析具体的块内容
            let block = match block_type {
                BlockType::ToolBatch => unreachable!(),
                BlockType::Tool => {
                    let trimmed_content = inner_content.trim_matches(&['\r', '\n'][..]);
                    if let Some(note) = parse_daily_note_tool_request(trimmed_content) {
                        content_block_from_daily_note(note)
                    } else if let Some(tool_name) = parse_jev_tool_request(trimmed_content) {
                        ContentBlock::JevToolUse {
                            tool_name,
                            content: trimmed_content.to_string(),
                            is_complete,
                            hash: None,
                        }
                    } else {
                        ContentBlock::tool_use(
                            extract_tool_name(trimmed_content),
                            trimmed_content.to_string(),
                            is_complete,
                        )
                    }
                }
                BlockType::Thought => {
                    let start_marker_text = &remaining[start_idx..end_idx];
                    let theme = THOUGHT_START
                        .captures(start_marker_text)
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().trim().replace("\"", ""))
                        .unwrap_or_else(|| "元思考链".to_string());

                    let nodes =
                        crate::vcp_modules::pre_renderer::parse_markdown_to_ast(inner_content);
                    ContentBlock::thought(
                        theme,
                        inner_content.to_string(),
                        is_complete,
                        Some(nodes),
                    )
                }
                BlockType::Think => {
                    let nodes =
                        crate::vcp_modules::pre_renderer::parse_markdown_to_ast(inner_content);
                    ContentBlock::thought(
                        "思维链".to_string(),
                        inner_content.to_string(),
                        is_complete,
                        Some(nodes),
                    )
                }
                BlockType::VoiceGuidance => ContentBlock::VoiceGuidance {
                    content: inner_content.trim().to_string(),
                    is_complete: true,
                    hash: None,
                },
                BlockType::ToolResult => {
                    let (tool_name, status, details, footer) = parse_tool_result(inner_content);
                    ContentBlock::tool_result(tool_name, status, details, footer)
                }
                BlockType::Diary => {
                    content_block_from_daily_note(parse_legacy_daily_note(inner_content))
                }
                BlockType::ToolCallSummary => {
                    let items = parse_tool_call_summary(inner_content);
                    ContentBlock::tool_call_summary(items, inner_content.to_string())
                }
                BlockType::HtmlDoc => {
                    let mut full_html = String::new();
                    full_html.push_str(&remaining[start_idx..end_idx]);
                    full_html.push_str(inner_content);
                    if is_complete {
                        if let (Some(s), Some(e)) = (end_marker_start, end_marker_end) {
                            full_html.push_str(&search_area[s..e]);
                        }
                    }
                    ContentBlock::html_preview(full_html)
                }
                BlockType::HtmlContainer => {
                    let open_tag = &remaining[start_idx..end_idx];
                    let deindented_inner = crate::vcp_modules::chat::pre_renderer::markdown_parser::trim_common_leading_indent(inner_content);
                    let mut nodes = vec![crate::vcp_modules::pre_renderer::MarkdownNode::raw_html(
                        open_tag.to_string(),
                    )];
                    nodes.extend(crate::vcp_modules::pre_renderer::parse_markdown_to_ast(
                        &deindented_inner,
                    ));
                    if is_complete {
                        if let (Some(s), Some(e)) = (end_marker_start, end_marker_end) {
                            let close_tag = &search_area[s..e];
                            nodes.push(crate::vcp_modules::pre_renderer::MarkdownNode::raw_html(
                                close_tag.to_string(),
                            ));
                        }
                    }
                    ContentBlock::markdown(None, Some(nodes))
                }
                BlockType::RoleDivider => {
                    let marker_text = &remaining[start_idx..end_idx];
                    if let Some(caps) = ROLE_DIVIDER.captures(marker_text) {
                        let is_end = caps.get(1).is_some();
                        let role = caps
                            .get(2)
                            .map(|m| m.as_str().to_lowercase())
                            .unwrap_or_default();
                        ContentBlock::role_divider(role, is_end)
                    } else {
                        ContentBlock::markdown(
                            None,
                            Some(crate::vcp_modules::pre_renderer::parse_markdown_to_ast(
                                marker_text,
                            )),
                        )
                    }
                }
                BlockType::Style => ContentBlock::style(inner_content.to_string()),
                BlockType::DesktopPush => {
                    let trimmed = inner_content.trim();
                    ContentBlock::desktop_fold(
                        "desktop-push",
                        "V桌面挂件推送",
                        summarize_desktop_push(trimmed),
                        trimmed.to_string(),
                        is_complete,
                    )
                }
                BlockType::TopicRiver => {
                    let trimmed = inner_content.trim();
                    ContentBlock::desktop_fold(
                        "topic-river",
                        "跨话题引文",
                        summarize_topic_river(trimmed),
                        trimmed.to_string(),
                        is_complete,
                    )
                }
                BlockType::CodeFence => {
                    let mut full_fence = String::new();
                    full_fence.push_str(&remaining[start_idx..end_idx]);
                    full_fence.push_str(inner_content);
                    if is_complete {
                        if let (Some(s), Some(e)) = (end_marker_start, end_marker_end) {
                            full_fence.push_str(&search_area[s..e]);
                        }
                    }
                    ContentBlock::markdown(
                        None,
                        Some(crate::vcp_modules::pre_renderer::parse_markdown_to_ast(
                            &full_fence,
                        )),
                    )
                }
            };

            push_segment(
                &mut segments,
                block,
                || remaining[start_idx..block_end].to_string(),
                matches!(block_type, BlockType::HtmlContainer),
                capture_raw,
            );

            // 4. 更新游标
            if let Some(end_end) = end_marker_end {
                current_pos += content_start + end_end;
            } else {
                break;
            }
        } else {
            // 没有找到任何特种块，剩余部分全部作为 Markdown 处理（含内联按钮/Flowlock 与 emo/persona 剥离）
            push_markdown_or_inline_segments(&mut segments, remaining, capture_raw);
            break;
        }
    }

    // 计算全量块的稳定哈希指纹
    for segment in &mut segments {
        segment.block.compute_hashes_recursively();
    }

    segments
}

fn truncate_summary(input: &str, max_chars: usize) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub(crate) fn summarize_desktop_push(inner: &str) -> String {
    for line in inner.lines().take(12) {
        let trimmed = line.trim();
        for prefix in ["title:", "name:", "id:", "widget:", "widgetId:"] {
            if let Some(rest) = trimmed
                .get(..prefix.len())
                .filter(|head| head.eq_ignore_ascii_case(prefix))
                .map(|_| &trimmed[prefix.len()..])
            {
                let value = rest.trim().trim_matches(|c| c == '"' || c == '\'' || c == ',');
                if !value.is_empty() {
                    return truncate_summary(value, 48);
                }
            }
        }
    }
    String::new()
}

pub(crate) fn summarize_vcp_chart(code: &str) -> String {
    let mut fallback_id = String::new();
    for line in code.lines().take(16) {
        let trimmed = line.trim();
        for prefix in ["title:", "\"title\":"] {
            if let Some(rest) = trimmed
                .get(..prefix.len())
                .filter(|head| head.eq_ignore_ascii_case(prefix))
                .map(|_| &trimmed[prefix.len()..])
            {
                let value = rest.trim().trim_matches(|c| c == '"' || c == '\'' || c == ',');
                if !value.is_empty() {
                    return truncate_summary(value, 48);
                }
            }
        }
        if fallback_id.is_empty() {
            for prefix in ["id:", "\"id\":"] {
                if let Some(rest) = trimmed
                    .get(..prefix.len())
                    .filter(|head| head.eq_ignore_ascii_case(prefix))
                    .map(|_| &trimmed[prefix.len()..])
                {
                    let value = rest.trim().trim_matches(|c| c == '"' || c == '\'' || c == ',');
                    if !value.is_empty() {
                        fallback_id = truncate_summary(value, 48);
                    }
                }
            }
        }
    }
    fallback_id
}

pub(crate) fn summarize_flowlock(directive: &str) -> String {
    truncate_summary(directive, 48)
}

pub(crate) fn summarize_topic_river(inner: &str) -> String {
    for line in inner.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return truncate_summary(trimmed, 48);
        }
    }
    String::new()
}

/// 收集普通 Markdown 文本中的行内反引号代码区间（用于保护 `` `...` `` 内的注释与标签不被误剥离/折叠）。
pub(crate) fn collect_inline_code_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let tick_len = i - start;
        let mut j = i;
        let mut closed = None;
        while j < bytes.len() {
            if bytes[j] != b'`' {
                j += 1;
                continue;
            }
            let close_start = j;
            while j < bytes.len() && bytes[j] == b'`' {
                j += 1;
            }
            if j - close_start == tick_len {
                closed = Some(j);
                break;
            }
        }
        if let Some(end) = closed {
            spans.push((start, end));
            i = end;
        }
    }
    spans
}

fn find_json_object_end(text: &str, open_brace: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in text[open_brace..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open_brace + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_ephemeral_comments_plain(segment: &str) -> String {
    if !segment.contains("<!--") {
        return segment.to_string();
    }
    let mut out = String::with_capacity(segment.len());
    let mut cursor = 0usize;
    while cursor < segment.len() {
        let Some(rel) = segment[cursor..].find("<!--") else {
            out.push_str(&segment[cursor..]);
            break;
        };
        let start = cursor + rel;
        let after_open = start + 4;
        let trimmed = segment[after_open..].trim_start_matches([' ', '\t', '\r', '\n']);

        let is_emo = trimmed
            .get(..4)
            .is_some_and(|head| head.eq_ignore_ascii_case("emo:"))
            || (trimmed
                .get(..3)
                .is_some_and(|head| head.eq_ignore_ascii_case("emo"))
                && trimmed[3..].trim_start_matches([' ', '\t']).starts_with(':'));
        let is_persona = trimmed
            .get(..13)
            .is_some_and(|head| head.eq_ignore_ascii_case("persona_delta"))
            && trimmed[13..].trim_start_matches([' ', '\t']).starts_with(':')
            || trimmed
                .get(..18)
                .is_some_and(|head| head.eq_ignore_ascii_case("persona_expression"))
                && trimmed[18..].trim_start_matches([' ', '\t']).starts_with(':');

        if is_emo {
            if let Some(close_rel) = segment[after_open..].find("-->") {
                out.push_str(&segment[cursor..start]);
                cursor = after_open + close_rel + 3;
                continue;
            }
            // 未闭合注释保留原文，不误吞正文
            out.push_str(&segment[cursor..after_open]);
            cursor = after_open;
            continue;
        }

        if is_persona {
            out.push_str(&segment[cursor..start]);
            if let Some(brace_rel) = segment[after_open..].find('{') {
                let json_start = after_open + brace_rel;
                if let Some(json_end) = find_json_object_end(segment, json_start) {
                    let mut end = json_end;
                    if let Some(close_rel) = segment[json_end..].find("-->") {
                        if segment[json_end..json_end + close_rel].trim().is_empty() {
                            end = json_end + close_rel + 3;
                        }
                    }
                    cursor = end;
                    continue;
                }
            }
            // 半截未闭合 persona 回填剥到当前文本段尾
            break;
        }

        out.push_str(&segment[cursor..after_open]);
        cursor = after_open;
    }
    out
}

/// 在普通 Markdown 片段中剥离 `<!--emo:...-->`、`<!--persona_delta:{...}-->`、
/// `<!--persona_expression:{...}-->`（自动避开行内反引号代码区间）。
pub(crate) fn strip_desktop_ephemeral_comments(text: &str) -> String {
    if !text.contains("<!--") {
        return text.to_string();
    }
    let code_spans = collect_inline_code_spans(text);
    if code_spans.is_empty() {
        return strip_ephemeral_comments_plain(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end) in code_spans {
        if start > cursor {
            out.push_str(&strip_ephemeral_comments_plain(&text[cursor..start]));
        }
        out.push_str(&text[start..end]);
        cursor = end;
    }
    if cursor < text.len() {
        out.push_str(&strip_ephemeral_comments_plain(&text[cursor..]));
    }
    out
}

fn push_cleaned_markdown_segment(
    segments: &mut Vec<ContentSegment>,
    slice: &str,
    capture_raw: bool,
) {
    let cleaned = strip_desktop_ephemeral_comments(slice);
    if cleaned.trim().is_empty() && slice.contains("<!--") {
        return;
    }
    let nodes = crate::vcp_modules::pre_renderer::parse_markdown_to_ast(&cleaned);
    push_segment(
        segments,
        ContentBlock::markdown(None, Some(nodes)),
        || slice.to_string(),
        false,
        capture_raw,
    );
}

fn push_markdown_or_inline_segments(
    segments: &mut Vec<ContentSegment>,
    text: &str,
    capture_raw: bool,
) {
    let has_button = text.contains("[[点击按钮:");
    let has_flowlock = text.len() >= 14 && FLOWLOCK_DIRECTIVE.is_match(text);
    if !has_button && !has_flowlock {
        push_cleaned_markdown_segment(segments, text, capture_raw);
        return;
    }

    let code_spans = collect_inline_code_spans(text);
    let in_code_span = |pos: usize| code_spans.iter().any(|&(s, e)| pos >= s && pos < e);

    enum InlineHit<'a> {
        Button(usize, usize, &'a str, &'a str),
        Flowlock(usize, usize, &'a str, &'a str),
    }

    let mut hits: Vec<InlineHit<'_>> = Vec::new();
    if has_button {
        for cap in BUTTON_CLICK.captures_iter(text) {
            if let (Some(m), Some(inner)) = (cap.get(0), cap.get(1)) {
                if !in_code_span(m.start()) {
                    hits.push(InlineHit::Button(
                        m.start(),
                        m.end(),
                        inner.as_str().trim(),
                        m.as_str(),
                    ));
                }
            }
        }
    }
    if has_flowlock {
        for cap in FLOWLOCK_DIRECTIVE.captures_iter(text) {
            if let (Some(m), Some(inner)) = (cap.get(0), cap.get(1)) {
                if !in_code_span(m.start()) {
                    hits.push(InlineHit::Flowlock(
                        m.start(),
                        m.end(),
                        inner.as_str().trim(),
                        m.as_str(),
                    ));
                }
            }
        }
    }
    hits.sort_by_key(|hit| match hit {
        InlineHit::Button(s, _, _, _) | InlineHit::Flowlock(s, _, _, _) => *s,
    });

    let mut last_end = 0usize;
    for hit in hits {
        let (start, end, block, raw_slice) = match hit {
            InlineHit::Button(s, e, inner, raw) => {
                (s, e, ContentBlock::button_click(inner.to_string()), raw)
            }
            InlineHit::Flowlock(s, e, inner, raw) => (
                s,
                e,
                ContentBlock::desktop_fold(
                    "flowlock",
                    "心流指令",
                    summarize_flowlock(inner),
                    inner.to_string(),
                    true,
                ),
                raw,
            ),
        };
        if start < last_end {
            continue;
        }
        if start > last_end {
            push_cleaned_markdown_segment(segments, &text[last_end..start], capture_raw);
        }
        push_segment(segments, block, || raw_slice.to_string(), false, capture_raw);
        last_end = end;
    }

    if last_end < text.len() {
        push_cleaned_markdown_segment(segments, &text[last_end..], capture_raw);
    }
}

/// 解析内联块（保留供测试/内部复用）
#[allow(dead_code)]
fn parse_inline_blocks_with_slices(text: &str) -> Vec<(ContentBlock, &str)> {
    let mut blocks = Vec::new();
    let mut last_end = 0;

    for cap in BUTTON_CLICK.captures_iter(text) {
        let Some(m) = cap.get(0) else { continue };
        let Some(button_content) = cap.get(1) else {
            continue;
        };
        if m.start() > last_end {
            let slice = &text[last_end..m.start()];
            blocks.push((
                ContentBlock::markdown(
                    None,
                    Some(crate::vcp_modules::pre_renderer::parse_markdown_to_ast(
                        slice,
                    )),
                ),
                slice,
            ));
        }
        blocks.push((
            ContentBlock::button_click(button_content.as_str().trim().to_string()),
            m.as_str(),
        ));
        last_end = m.end();
    }

    if last_end < text.len() {
        let slice = &text[last_end..];
        blocks.push((
            ContentBlock::markdown(
                None,
                Some(crate::vcp_modules::pre_renderer::parse_markdown_to_ast(
                    slice,
                )),
            ),
            slice,
        ));
    }

    blocks
}

fn marked_field_mode(marker: &str) -> MarkedFieldMode {
    let normalized = marker.to_ascii_lowercase();
    if normalized.contains("escape") {
        MarkedFieldMode::Escape
    } else if normalized.contains("exp") {
        MarkedFieldMode::Exp
    } else {
        MarkedFieldMode::Normal
    }
}

fn find_marked_field_end(
    source: &str,
    content_start: usize,
    expected_mode: MarkedFieldMode,
) -> Option<(usize, usize)> {
    for end_match in MARKED_FIELD_END.find_iter(&source[content_start..]) {
        let start = content_start + end_match.start();
        let end = content_start + end_match.end();
        let actual_mode = marked_field_mode(&source[start..end]);
        let mode_matches = match expected_mode {
            MarkedFieldMode::Escape => actual_mode == MarkedFieldMode::Escape,
            MarkedFieldMode::Normal | MarkedFieldMode::Exp => {
                matches!(actual_mode, MarkedFieldMode::Normal | MarkedFieldMode::Exp)
            }
        };
        if mode_matches {
            return Some((start, end));
        }
    }
    None
}

fn find_label_colon(source: &str, labels: &[&str], from: usize) -> Option<usize> {
    for (relative_colon, _) in source[from..].match_indices(':') {
        let colon = from + relative_colon;
        for label in labels {
            if colon < label.len() {
                continue;
            }
            let start = colon - label.len();
            if !source.is_char_boundary(start) {
                continue;
            }
            let candidate = &source[start..colon];
            let has_left_boundary = source[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_');
            if has_left_boundary && candidate.eq_ignore_ascii_case(label) {
                return Some(colon);
            }
        }
    }
    None
}

pub(crate) fn extract_marked_field(source: &str, labels: &[&str]) -> Option<String> {
    let mut search_from = 0;

    while let Some(colon) = find_label_colon(source, labels, search_from) {
        let mut marker_start = colon + 1;
        while let Some(ch) = source[marker_start..].chars().next() {
            if !ch.is_whitespace() {
                break;
            }
            marker_start += ch.len_utf8();
        }

        if let Some(start_match) = MARKED_FIELD_START.find_at(source, marker_start) {
            if start_match.start() == marker_start {
                let mode = marked_field_mode(start_match.as_str());
                let content_start = start_match.end();
                let content_end = find_marked_field_end(source, content_start, mode)
                    .map(|(start, _)| start)
                    .unwrap_or(source.len());
                return Some(source[content_start..content_end].trim().to_string());
            }
        }

        search_from = colon + 1;
    }

    None
}

/// 在 ToolRequest 正文中寻找真正的外层结束标记。
/// 标记字段内部出现的 END_TOOL_REQUEST 只是正文，必须跳过对应的字段结束标记后再继续扫描。
pub(crate) fn find_tool_request_end(source: &str) -> Option<(usize, usize)> {
    const TOOL_END_MARKER_LEN: usize = "<<<[END_TOOL_REQUEST]>>>".len();
    let mut cursor = 0;

    loop {
        let tool_end = TOOL_END.find_at(source, cursor);
        let field_start = MARKED_FIELD_START.find_at(source, cursor);

        if let Some(start_match) = field_start {
            if tool_end
                .as_ref()
                .is_none_or(|end_match| start_match.start() < end_match.start())
            {
                let mode = marked_field_mode(start_match.as_str());
                let (_, field_end) = find_marked_field_end(source, start_match.end(), mode)?;
                cursor = field_end;
                continue;
            }
        }

        let end_match = tool_end?;
        let marker_start = end_match.end().saturating_sub(TOOL_END_MARKER_LEN);
        let wrapped_before = source[..marker_start].ends_with('`');
        let wrapped_after = source[end_match.end()..].starts_with('`');
        if wrapped_before || wrapped_after {
            cursor = end_match.end();
            continue;
        }
        return Some((end_match.start(), end_match.end()));
    }
}

/// 只分类 ToolRequest 自身的 JEV 字段；其他字段中的协议示例必须跳过。
/// None 表示没有非空 JEV，Some("") 表示无展示名的自然语言请求。
pub(crate) fn parse_jev_tool_request(source: &str) -> Option<String> {
    let mut cursor = 0;
    while let Some(start) = MARKED_FIELD_START.find_at(source, cursor) {
        let is_jev = JEV_FIELD_LABEL.is_match(&source[cursor..start.start()]);
        let (content_end, field_end) =
            find_marked_field_end(source, start.end(), marked_field_mode(start.as_str()))?;
        if is_jev {
            let raw = source[start.end()..content_end].trim();
            if raw.is_empty() {
                return None;
            }
            // 仅为名称识别规范化单引号实体，返回的块正文仍是原始请求体。
            let parse_source = JEV_QUOTE_ENTITY.replace_all(raw, "'");
            let explicit_name = JEV_TOOL_NAMES
                .iter()
                .find_map(|pattern| {
                    pattern
                        .captures(&parse_source)
                        .and_then(|captures| captures.get(1))
                        .map(|matched| matched.as_str().trim())
                })
                .unwrap_or_default();
            let display_name = if explicit_name.is_empty() {
                JEV_CAPABILITY
                    .captures(&parse_source)
                    .and_then(|captures| captures.get(1))
                    .map(|matched| matched.as_str().trim())
                    .unwrap_or_default()
            } else {
                explicit_name
            };
            return Some(display_name.to_string());
        }
        cursor = field_end;
    }
    None
}

fn extract_tool_name_value(content: &str) -> Option<String> {
    let mut name = extract_marked_field(content, &["tool_name"]).or_else(|| {
        TOOL_NAME_XML
            .captures(content)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str().trim().to_string())
    })?;
    if name.ends_with(',') {
        name.pop();
    }
    let name = name.trim().to_string();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn extract_tool_name(content: &str) -> String {
    extract_tool_name_value(content).unwrap_or_else(|| "Processing...".to_string())
}

pub(crate) fn parse_daily_note_tool_request(content: &str) -> Option<ParsedDailyNote> {
    let tool_name = extract_tool_name_value(content)?;
    if !tool_name.eq_ignore_ascii_case("DailyNote") {
        return None;
    }

    let command = extract_marked_field(content, &["command"])
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let daily_content = extract_marked_field(content, &["Content"]).unwrap_or_default();
    let target = extract_marked_field(content, &["target"]).unwrap_or_default();
    let replace = extract_marked_field(content, &["replace"]).unwrap_or_default();

    let is_update = command == "update"
        || (command.is_empty() && !target.trim().is_empty() && !replace.trim().is_empty());
    let is_create = !is_update
        && (command == "create" || (command.is_empty() && !daily_content.trim().is_empty()));

    if !is_update && !is_create {
        return None;
    }

    let maid = extract_marked_field(content, &["maid", "maidName"]).unwrap_or_default();
    let valet = extract_marked_field(content, &["valet", "valetName"]).unwrap_or_default();
    let folder = extract_marked_field(content, &["folder"]).unwrap_or_default();

    if is_update {
        return Some(ParsedDailyNote::Update {
            maid,
            valet,
            folder,
            target,
            replace,
        });
    }

    let date = extract_marked_field(content, &["Date"]).unwrap_or_default();
    let file_name = extract_marked_field(content, &["fileName"]).unwrap_or_default();
    let mut rendered_content = if daily_content.trim().is_empty() {
        "[日记内容解析失败]".to_string()
    } else {
        daily_content
    };
    if let Some(tag) = extract_marked_field(content, &["Tag"]).filter(|tag| !tag.trim().is_empty())
    {
        rendered_content.push_str("\n\nTag:");
        rendered_content.push_str(&tag);
    }

    Some(ParsedDailyNote::Create {
        maid,
        valet,
        date,
        file_name,
        folder,
        content: rendered_content,
    })
}

fn extract_legacy_line_field(content: &str, label: &str) -> String {
    content
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix(label)
                .and_then(|rest| rest.strip_prefix(':'))
                .map(|value| value.trim().to_string())
        })
        .unwrap_or_default()
}

pub(crate) fn parse_legacy_daily_note(content: &str) -> ParsedDailyNote {
    let diary_content = content
        .match_indices("Content:")
        .find_map(|(start, marker)| {
            let has_left_boundary = content[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| ch == '\n' || ch == '\r' || ch.is_whitespace());
            has_left_boundary.then(|| content[start + marker.len()..].trim().to_string())
        })
        .unwrap_or_else(|| content.trim().to_string());

    ParsedDailyNote::Create {
        maid: extract_legacy_line_field(content, "Maid"),
        valet: String::new(),
        date: extract_legacy_line_field(content, "Date"),
        file_name: String::new(),
        folder: String::new(),
        content: diary_content,
    }
}

fn content_block_from_daily_note(note: ParsedDailyNote) -> ContentBlock {
    match note {
        ParsedDailyNote::Create {
            maid,
            valet,
            date,
            file_name,
            folder,
            content,
        } => {
            let nodes = crate::vcp_modules::pre_renderer::parse_markdown_to_ast(&content);
            ContentBlock::diary(maid, valet, date, file_name, folder, content, Some(nodes))
        }
        ParsedDailyNote::Update {
            maid,
            valet,
            folder,
            target,
            replace,
        } => {
            let target_nodes = crate::vcp_modules::pre_renderer::parse_markdown_to_ast(&target);
            let replace_nodes = crate::vcp_modules::pre_renderer::parse_markdown_to_ast(&replace);
            ContentBlock::diary_update(
                maid,
                valet,
                folder,
                target,
                replace,
                Some(target_nodes),
                Some(replace_nodes),
            )
        }
    }
}

const TOOL_RESULT_START_MARKER: &str = "[[VCP调用结果信息汇总:";
const TOOL_RESULT_END_MARKER: &str = "VCP调用结果结束]]";
const TOOL_BATCH_END_PREFIX: &str = "<<<[VCP_TOOL_BATCH_END:";

fn is_tool_result_line_leading_blank(text: &str, index: usize) -> bool {
    let line_start = text[..index].rfind('\n').map_or(0, |nl| nl + 1);
    let mut rest = &text[line_start..index];
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r']);
        if rest.is_empty() {
            return true;
        }
        if let Some(m) = ROLE_DIVIDER.find(rest) {
            if m.start() == 0 {
                rest = &rest[m.end()..];
                continue;
            }
        }
        if rest.starts_with("<!--VCP_THOUGHT_CHAIN_") {
            if let Some(close) = rest.find("-->") {
                rest = &rest[close + 3..];
                continue;
            }
        }
        return false;
    }
}

fn is_tool_result_line_trailing_blank(text: &str, after_index: usize) -> bool {
    for byte in text[after_index..].bytes() {
        match byte {
            b'\n' | b'\r' => return true,
            b' ' | b'\t' => {}
            _ => return false,
        }
    }
    true
}

fn find_next_protocol_tool_result_start(text: &str, from: usize) -> Option<usize> {
    let mut cursor = from.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor += 1;
    }
    while let Some(rel) = text[cursor..].find(TOOL_RESULT_START_MARKER) {
        let idx = cursor + rel;
        if is_tool_result_line_leading_blank(text, idx) {
            return Some(idx);
        }
        cursor = idx + TOOL_RESULT_START_MARKER.len();
    }
    None
}

fn find_next_protocol_tool_result_end(text: &str, from: usize) -> Option<usize> {
    let mut cursor = from.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor += 1;
    }
    while let Some(rel) = text[cursor..].find(TOOL_RESULT_END_MARKER) {
        let idx = cursor + rel;
        let after = idx + TOOL_RESULT_END_MARKER.len();
        if is_tool_result_line_trailing_blank(text, after) {
            return Some(idx);
        }
        cursor = after;
    }
    None
}

/// 嵌套感知地查找工具结果结束标记（相对于已消费外层起始标记后的 search_area）。
pub(crate) fn find_tool_result_end(search_area: &str) -> Option<(usize, usize)> {
    let mut depth = 1usize;
    let mut cursor = 0usize;
    let mut next_start = find_next_protocol_tool_result_start(search_area, cursor);

    while cursor <= search_area.len() && depth > 0 {
        let next_end = find_next_protocol_tool_result_end(search_area, cursor)?;
        if let Some(start_idx) = next_start {
            if start_idx < next_end {
                depth += 1;
                cursor = start_idx + TOOL_RESULT_START_MARKER.len();
                next_start = find_next_protocol_tool_result_start(search_area, cursor);
                continue;
            }
        }
        depth -= 1;
        let end_after = next_end + TOOL_RESULT_END_MARKER.len();
        if depth == 0 {
            return Some((next_end, end_after));
        }
        cursor = end_after;
        if next_start.is_some_and(|start_idx| start_idx < cursor) {
            next_start = find_next_protocol_tool_result_start(search_area, cursor);
        }
    }
    None
}

/// 精确配对原子批次结束标记 `<<<[VCP_TOOL_BATCH_END:<id>]>>>`；不递归解析嵌套批次。
pub(crate) fn find_tool_batch_end(
    search_area: &str,
    start_marker_text: &str,
    from: usize,
) -> Option<(usize, usize)> {
    let batch_id = TOOL_BATCH_START
        .captures(start_marker_text)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())?;
    let end_token = format!("{TOOL_BATCH_END_PREFIX}{batch_id}]>>>");
    let mut from = from.min(search_area.len());
    while from > 0 && !search_area.is_char_boundary(from) {
        from -= 1;
    }
    search_area[from..]
        .find(&end_token)
        .map(|rel| (from + rel, from + rel + end_token.len()))
}

pub(crate) enum BatchInnerSegment<'a> {
    ToolResult(&'a str),
    ToolCallSummary(&'a str),
    PlainText(&'a str),
}

/// 在批次载荷内部扫描权威工具结果与本轮工具调用摘要，屏蔽一切其他协议语法。
pub(crate) fn scan_tool_batch_segments(body: &str, closed: bool) -> Vec<BatchInnerSegment<'_>> {
    let mut segments = Vec::new();
    let mut cursor = 0usize;

    while cursor < body.len() {
        let rest = &body[cursor..];
        let next_result = TOOL_RESULT_START.find(rest).map(|m| (m.start(), m.end()));
        let next_summary = TOOL_CALL_SUMMARY_START
            .find(rest)
            .map(|m| (m.start(), m.end()));

        let next = match (next_result, next_summary) {
            (Some(r), Some(s)) => {
                if r.0 <= s.0 {
                    Some((true, r.0, r.1))
                } else {
                    Some((false, s.0, s.1))
                }
            }
            (Some(r), None) => Some((true, r.0, r.1)),
            (None, Some(s)) => Some((false, s.0, s.1)),
            (None, None) => None,
        };

        let Some((is_result, rel_start, rel_marker_end)) = next else {
            let tail = rest.trim();
            if !tail.is_empty() {
                segments.push(BatchInnerSegment::PlainText(tail));
            }
            break;
        };

        let prefix = rest[..rel_start].trim();
        if !prefix.is_empty() {
            segments.push(BatchInnerSegment::PlainText(prefix));
        }

        let content_start = cursor + rel_marker_end;
        let search_area = &body[content_start..];
        if is_result {
            if let Some((end_start, end_end)) = find_tool_result_end(search_area) {
                segments.push(BatchInnerSegment::ToolResult(&search_area[..end_start]));
                cursor = content_start + end_end;
            } else if closed {
                // 已闭合批次内部若出现未闭合旧结果，按最后结束符回收边界，避免吞掉同批后续内容。
                if let Some(last_end) = find_last_protocol_tool_result_end(search_area) {
                    segments.push(BatchInnerSegment::ToolResult(&search_area[..last_end]));
                    cursor = content_start + last_end + TOOL_RESULT_END_MARKER.len();
                } else {
                    segments.push(BatchInnerSegment::ToolResult(search_area));
                    break;
                }
            } else {
                segments.push(BatchInnerSegment::ToolResult(search_area));
                break;
            }
        } else if let Some(end_match) = TOOL_CALL_SUMMARY_END.find(search_area) {
            segments.push(BatchInnerSegment::ToolCallSummary(
                &search_area[..end_match.start()],
            ));
            cursor = content_start + end_match.end();
        } else {
            segments.push(BatchInnerSegment::ToolCallSummary(search_area));
            break;
        }
    }

    segments
}

fn find_last_protocol_tool_result_end(text: &str) -> Option<usize> {
    let mut cursor = 0usize;
    let mut last = None;
    while let Some(idx) = find_next_protocol_tool_result_end(text, cursor) {
        last = Some(idx);
        cursor = idx + TOOL_RESULT_END_MARKER.len();
    }
    last
}

pub(crate) fn parse_tool_batch_content_blocks(
    inner_content: &str,
    closed: bool,
) -> Vec<ContentBlock> {
    scan_tool_batch_segments(inner_content, closed)
        .into_iter()
        .map(|segment| match segment {
            BatchInnerSegment::ToolResult(content) => {
                let (tool_name, status, details, footer) = parse_tool_result(content);
                ContentBlock::tool_result(tool_name, status, details, footer)
            }
            BatchInnerSegment::ToolCallSummary(content) => {
                let items = parse_tool_call_summary(content);
                ContentBlock::tool_call_summary(items, content.to_string())
            }
            BatchInnerSegment::PlainText(text) => {
                let mut node =
                    crate::vcp_modules::chat::pre_renderer::markdown_parser::finalized_code_block_node(
                        Some("plaintext".to_string()),
                        text.to_string(),
                    );
                node.compute_hashes_recursively();
                ContentBlock::markdown(None, Some(vec![node]))
            }
        })
        .collect()
}

pub(crate) fn parse_tool_result(content: &str) -> (String, String, Vec<ToolResultDetail>, String) {
    let mut tool_name = "Unknown Tool".to_string();
    let mut status = "Unknown Status".to_string();
    let mut details = Vec::new();
    let mut footer = String::new();

    let mut current_key: Option<String> = None;
    let mut current_value = String::new();
    let mut nested_depth = 0usize;

    for line in content.lines() {
        let trimmed = line.trim();
        let captures = if nested_depth == 0 && trimmed.starts_with('-') {
            KV_REGEX.captures(trimmed)
        } else {
            None
        };

        if let Some(captures) = captures {
            if let Some(key) = current_key.take() {
                let val = current_value.trim().to_string();
                if key == "工具名称" {
                    tool_name = val;
                } else if key == "执行状态" {
                    status = val;
                } else {
                    details.push(ToolResultDetail { key, value: val });
                }
            }
            if let (Some(key_match), Some(val_match)) = (captures.get(1), captures.get(2)) {
                current_key = Some(key_match.as_str().trim().to_string());
                current_value = val_match.as_str().trim().to_string();
            } else {
                current_value = String::new();
            }
        } else if current_key.is_some() {
            if trimmed.starts_with(TOOL_RESULT_START_MARKER) {
                nested_depth += 1;
            } else if nested_depth > 0 && trimmed.ends_with(TOOL_RESULT_END_MARKER) {
                nested_depth -= 1;
            }
            if !current_value.is_empty() {
                current_value.push('\n');
            }
            current_value.push_str(line);
        } else if !trimmed.is_empty() {
            if !footer.is_empty() {
                footer.push('\n');
            }
            footer.push_str(line);
        }
    }

    if let Some(key) = current_key {
        let val = current_value.trim().to_string();
        if key == "工具名称" {
            tool_name = val;
        } else if key == "执行状态" {
            status = val;
        } else {
            details.push(ToolResultDetail { key, value: val });
        }
    }

    (tool_name, status, details, footer)
}

pub(crate) fn parse_tool_call_summary(content: &str) -> Vec<ToolCallSummaryItem> {
    let mut items = Vec::new();
    for entry in content.split(['；', ';', '。']) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }

        let status = if entry.contains("拒绝")
            || entry.contains("被拒")
            || entry.contains("denied")
            || entry.contains("rejected")
            || entry.contains("refused")
        {
            "rejected"
        } else if entry.contains("失败")
            || entry.contains("错误")
            || entry.contains("异常")
            || entry.contains("error")
            || entry.contains("failed")
        {
            "failure"
        } else if entry.contains("超时") || entry.contains("timeout") {
            "timeout"
        } else if entry.contains("成功")
            || entry.contains("完成")
            || entry.contains("success")
            || entry.contains("succeeded")
            || entry.contains("ok")
        {
            "success"
        } else if entry.contains("取消") || entry.contains("中止") || entry.contains("cancel") {
            "cancelled"
        } else if entry.contains("跳过") || entry.contains("skip") {
            "skipped"
        } else {
            "unknown"
        };

        let tool_name = if let Some(idx) = entry.find("调用") {
            entry[..idx].trim().to_string()
        } else {
            entry.to_string()
        };

        items.push(ToolCallSummaryItem {
            tool_name,
            status: status.to_string(),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_request(inner: &str) -> String {
        format!("<<<[TOOL_REQUEST]>>>\n{inner}\n<<<[END_TOOL_REQUEST]>>>")
    }

    fn first_non_markdown(blocks: &[ContentBlock]) -> &ContentBlock {
        blocks
            .iter()
            .find(|block| !matches!(block, ContentBlock::Markdown { .. }))
            .expect("expected a semantic content block")
    }

    #[test]
    fn jev_display_names_classification_boundaries_and_unclosed_fallback() {
        for (value, name) in [
            ("使用 'B站获取'", "B站获取"),
            ("使用 &#039;B站获取&#039;", "B站获取"),
            ("使用 &#39;B站获取&#00039;", "B站获取"),
            ("使用 `GPT生图`", "GPT生图"),
            ("使用 ‘联网搜索’", "联网搜索"),
            ("使用 “图片生成”", "图片生成"),
            ("用 {联网搜索} 查天气", "联网搜索"),
            ("{能力} “双引号” ‘单引号’ `代码` '显式工具'", "显式工具"),
            ("{能力} “双引号” ‘单引号’ `代码`", "代码"),
            ("{能力} “双引号” ‘单引号’", "单引号"),
            ("我要睡10分钟", ""),
            ("使用 &apos;不支持的实体&apos;", ""),
            ("使用 \"不支持的引号\"", ""),
            ("{跨\n行} '跨\n行'", ""),
        ] {
            let inner = format!("JEV:「始」{value}「末」");
            let blocks = parse_content(&tool_request(&inner));
            let ContentBlock::JevToolUse {
                tool_name,
                content,
                is_complete,
                ..
            } = first_non_markdown(&blocks)
            else {
                panic!("expected JEV for {value}");
            };
            assert_eq!(tool_name, name, "{value}");
            assert_eq!(content, &inner);
            assert!(is_complete);
        }

        let quoted_example = "tool_name:「始」Example「末」\n\
            content:「始ESCAPE」示例 JEV:「始」'错误工具'「末」\n\
            <<<[END_TOOL_REQUEST]>>>\n正文「末ESCAPE」";
        for inner in [
            quoted_example.to_string(),
            "tool_name:「始」Example「末」\nJEV:「始」  「末」".to_string(),
            "<tool_name>Example</tool_name>\nother_JEV:「始」'错误工具'「末」".to_string(),
        ] {
            assert!(
                matches!(first_non_markdown(&parse_content(&tool_request(&inner))),
                ContentBlock::ToolUse { tool_name, .. } if tool_name == "Example")
            );
        }
        let inner = format!("{quoted_example}\nJEV:「始」{{联网搜索}}「末」");
        assert!(
            matches!(first_non_markdown(&parse_content(&tool_request(&inner))),
            ContentBlock::JevToolUse { tool_name, .. } if tool_name == "联网搜索")
        );

        for (fields, update) in [
            (
                "command:「始」create「末」\nContent:「始」日记「末」",
                false,
            ),
            (
                "command:「始」update「末」\ntarget:「始」旧「末」\nreplace:「始」新「末」",
                true,
            ),
        ] {
            let inner =
                format!("tool_name:「始」DailyNote「末」\n{fields}\nJEV:「始」'工具'「末」");
            let blocks = parse_content(&tool_request(&inner));
            assert!(if update {
                matches!(
                    first_non_markdown(&blocks),
                    ContentBlock::DiaryUpdate { .. }
                )
            } else {
                matches!(first_non_markdown(&blocks), ContentBlock::Diary { .. })
            });
        }

        // Plain examples, fenced examples, and unclosed requests stay Markdown.
        let field = "JEV:「始」'B站获取'「末」";
        for raw in [
            field.to_string(),
            format!("```text\n{}\n```", tool_request(field)),
            format!("<<<[TOOL_REQUEST]>>>\n{field}"),
            "<<<[TOOL_REQUEST]>>>\nJEV:「始」未闭合\n<<<[END_TOOL_REQUEST]>>>".to_string(),
        ] {
            assert!(
                parse_content(&raw)
                    .iter()
                    .all(|block| matches!(block, ContentBlock::Markdown { .. })),
                "{raw}"
            );
        }
    }

    #[test]
    fn html_preview_fence_and_style_block_parsing() {
        let blocks = parse_content("前文\n\n```html\n<div class=\"card\">hi</div>\n```\n\n后文");
        let preview = blocks
            .iter()
            .find(|b| matches!(b, ContentBlock::HtmlPreview { .. }))
            .expect("html fence should become HtmlPreview");
        let ContentBlock::HtmlPreview {
            content,
            highlighted_content,
            ..
        } = preview
        else {
            unreachable!()
        };
        // pulldown 提取的内容不带正则切片的首尾换行工件
        assert_eq!(content, "<div class=\"card\">hi</div>\n");
        assert!(highlighted_content.is_some());
        // 前后文 markdown 块仍然健在
        assert!(blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Markdown { .. })));

        // 1. 正常的独立行 <style> 应该被正确解析为 Style 块
        let raw_style = "<style>\nbody { color: red; }\n</style>";
        let blocks = parse_content(raw_style);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::Style { content, .. } => {
                assert_eq!(content.trim(), "body { color: red; }");
            }
            _ => panic!("Expected Style block, got {:?}", blocks[0]),
        }

        // 2. 行内代码包裹的 `<style>` 应该被保留在 Markdown 中，而不是被提取为 Style 块
        let raw_inline = "在 HTML 中，`<style>body {}</style>` 用于定义样式。";
        let blocks = parse_content(raw_inline);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::Markdown { .. } => {}
            _ => panic!("Expected Markdown block, got {:?}", blocks[0]),
        }
    }

    #[test]
    fn unclosed_thought_markers_remain_markdown_in_the_durable_render() {
        for raw in [
            "<think>unfinished **reasoning**",
            "[--- VCP元思考链: 规划 ---]\nunfinished **reasoning**",
        ] {
            let blocks = parse_content(raw);
            assert!(!blocks.is_empty());
            assert!(blocks
                .iter()
                .all(|block| matches!(block, ContentBlock::Markdown { .. })));
            let serialized = serde_json::to_string(&blocks).expect("serialize markdown fallback");
            assert!(serialized.contains("unfinished"));
        }
    }

    #[test]
    fn test_pre_txt_16_parsing() {
        let text = "### 16. 代码块内包含围栏\n\n````markdown\n```python\n# This is code inside markdown inside code\nprint(\"nested\")\n```\n````";
        let blocks = parse_content(text);
        assert_eq!(blocks.len(), 2);

        // 第一个块应该是 Heading
        if let ContentBlock::Markdown { nodes, .. } = &blocks[0] {
            let nodes = nodes.as_ref().unwrap();
            assert_eq!(nodes.len(), 1);
            assert!(matches!(
                nodes[0],
                crate::vcp_modules::pre_renderer::MarkdownNode::Heading { .. }
            ));
        } else {
            panic!("Expected Heading block");
        }

        // 第二个块应该是 CodeBlock
        if let ContentBlock::Markdown { nodes, .. } = &blocks[1] {
            let nodes = nodes.as_ref().unwrap();
            assert_eq!(nodes.len(), 1);
            let has_nested_code = nodes.iter().any(|node| {
                if let crate::vcp_modules::pre_renderer::MarkdownNode::CodeBlock {
                    lang,
                    code,
                    ..
                } = node
                {
                    lang.as_deref() == Some("markdown") && code.contains("```python")
                } else {
                    false
                }
            });
            assert!(
                has_nested_code,
                "Expected to find a nested CodeBlock with lang=markdown and containing inner code"
            );
        } else {
            panic!(
                "Expected Markdown block with nested code, got {:?}",
                blocks[1]
            );
        }
    }

    #[test]
    fn daily_note_classification_escape_boundaries_and_legacy_fallback() {
        let create =
            tool_request("tool_name:{始}dAiLyNoTe{末}\nContent:{始}commandless create{末}");
        assert!(matches!(
            first_non_markdown(&parse_content(&create)),
            ContentBlock::Diary { content, .. } if content == "commandless create"
        ));

        let update = tool_request(
            "tool_name:「始」DailyNote「末」\n\
             target:「始」old「末」\n\
             replace:「始」new「末」\n\
             Content:「始」must not win「末」",
        );
        assert!(matches!(
            first_non_markdown(&parse_content(&update)),
            ContentBlock::DiaryUpdate { target, replace, .. }
                if target == "old" && replace == "new"
        ));

        // Unknown DailyNote commands and other tools remain ToolUse.
        let unknown = tool_request(
            "tool_name:「始」DailyNote「末」\n\
             command:「始」delete「末」\n\
             Content:「始」do not specialize「末」",
        );
        assert!(matches!(
            first_non_markdown(&parse_content(&unknown)),
            ContentBlock::ToolUse { tool_name, .. } if tool_name == "DailyNote"
        ));

        let other = tool_request(
            "tool_name:「始」OtherTool「末」\n\
             command:「始」create「末」\n\
             Content:「始」mentions DailyNote create「末」",
        );
        assert!(matches!(
            first_non_markdown(&parse_content(&other)),
            ContentBlock::ToolUse { tool_name, .. } if tool_name == "OtherTool"
        ));

        let raw = tool_request(
            "TOOL_NAME:{始}DailyNote{末}\n\
             COMMAND:{始}create{末}\n\
             Maid:{始EXP}Sakura{末}\n\
             Content:{始EsCaPe}first {末}\n\
             <<<[END_TOOL_REQUEST]>>>\n\
             still content{末EsCaPe}",
        );

        match first_non_markdown(&parse_content(&raw)) {
            ContentBlock::Diary { maid, content, .. } => {
                assert_eq!(maid, "Sakura");
                assert!(content.contains("first {末}"));
                assert!(content.contains("<<<[END_TOOL_REQUEST]>>>"));
                assert!(content.ends_with("still content"));
            }
            block => panic!("expected diary, got {block:?}"),
        }

        // Unclosed escape request must not become Diary/DiaryUpdate.
        let unclosed = "<<<[TOOL_REQUEST]>>>\n\
                        tool_name:「始」DailyNote「末」\n\
                        command:「始」create「末」\n\
                        Content:{始ESCAPE}body\n\
                        <<<[END_TOOL_REQUEST]>>>";
        assert!(!parse_content(unclosed).iter().any(|block| matches!(
            block,
            ContentBlock::Diary { .. } | ContentBlock::DiaryUpdate { .. }
        )));

        let raw =
            "<<<DailyNoteStart>>>\nMaid: Sakura\nDate: 2026-08-10\nlegacy body\n<<<DailyNoteEnd>>>";
        match first_non_markdown(&parse_content(raw)) {
            ContentBlock::Diary {
                maid,
                date,
                content,
                valet,
                ..
            } => {
                assert_eq!(maid, "Sakura");
                assert_eq!(date, "2026-08-10");
                assert!(content.contains("Maid: Sakura"));
                assert!(content.contains("legacy body"));
                assert!(valet.is_empty());
            }
            block => panic!("expected legacy diary, got {block:?}"),
        }
    }

    #[test]
    fn fence_end_scanner_commonmark_and_cursor_resume() {
        assert_eq!(
            find_matching_fence_end("let x = 1;\n```\n", "```rust", 0),
            (Some(11), Some(14), true)
        );
        assert_eq!(
            find_matching_fence_end("```\nx\n````\n", "````rust", 0),
            (Some(6), Some(10), true)
        );
        assert_eq!(
            find_matching_fence_end("```\n", "````rust", 0),
            (None, None, false),
            "反引号不足不得闭合"
        );
        assert_eq!(
            find_matching_fence_end("  ```  \nrest", "```rust", 0),
            (Some(0), Some(7), true)
        );
        assert_eq!(
            find_matching_fence_end("    ```\n", "```rust", 0),
            (None, None, false)
        );
        assert_eq!(
            find_matching_fence_end("```\r\n", "```rust", 0),
            (Some(0), Some(4), true)
        );
        assert_eq!(
            find_matching_fence_end("let ``` x\n```\n", "```rust", 0),
            (Some(10), Some(13), true)
        );
        assert_eq!(
            find_matching_fence_end("```\n", "``", 0),
            (None, None, false)
        );
        assert_eq!(
            find_matching_fence_end("```\n", "~~~", 0),
            (None, None, false)
        );

        // Cursor resume rescans the frontier line.
        let text = "let x = 1;\n```\n";
        assert_eq!(
            find_matching_fence_end(text, "```rust", 11),
            (Some(11), Some(14), true)
        );
        assert_eq!(
            find_matching_fence_end(text, "```rust", 12),
            (Some(11), Some(14), true)
        );
        assert_eq!(
            find_matching_fence_end("let x = 1;\nlet y = 2;\n", "```rust", 11),
            (None, None, false)
        );
    }

    #[test]
    fn guidance_block_first_line_and_projection_rules() {
        let raw = " \t<VOICE_GUIDANCE>\n清亮、自然的声音。\n</voice_guidance>\n[轻笑]你好。";
        let blocks = parse_content(raw);
        assert!(matches!(blocks.first(), Some(ContentBlock::VoiceGuidance {
            content, is_complete: true, hash: Some(_),
        }) if content == "清亮、自然的声音。"));
        let rendered = serde_json::to_string(&blocks).unwrap();
        assert!(rendered.contains("[轻笑]你好。"));
        assert!(!rendered.contains("voice_guidance"));

        let block = "<voice_guidance>\n示例\n</voice_guidance>";
        for example in [
            format!("\n{block}"),
            format!("正文\n{block}"),
            format!("正文\n\n{block}"),
            format!("<think>思考</think>{block}"),
            format!("<think>思考</think>\n{block}"),
            format!("\u{3000}{block}"),
            format!("~~~text\n{block}\n~~~"),
            block.lines().map(|line| format!("> {line}\n")).collect(),
            format!("<think>\n{block}\n</think>"),
            format!("<<<[TOOL_REQUEST]>>>\n{block}\n<<<[END_TOOL_REQUEST]>>>"),
            "<<<[VOICE_GUIDANCE]>>>\n旧协议\n<<<[END_VOICE_GUIDANCE]>>>".to_string(),
        ] {
            assert!(
                !parse_content(&example)
                    .iter()
                    .any(|block| matches!(block, ContentBlock::VoiceGuidance { .. })),
                "{example}"
            );
        }
        assert!(matches!(
            parse_content(&format!("    {block}")).first(),
            Some(ContentBlock::VoiceGuidance {
                is_complete: true,
                ..
            })
        ));
        assert!(parse_content("<voice_guidance>\n尚未完成")
            .iter()
            .all(|block| matches!(block, ContentBlock::Markdown { .. })));
    }

    #[test]
    fn tilde_fences_share_character_length_and_indentation_pairing() {
        let raw = "  ~~~~text\r\n    中文保留缩进\r\n```\r\n~~~\r\n    ~~~~\r\n  ~~~~~\r\n正文";
        let blocks = parse_content(raw);
        assert_eq!(blocks.len(), 2);
        let wire = serde_json::to_string(&blocks[0]).unwrap();
        assert!(wire.contains("中文保留缩进"));
        assert!(wire.contains("```"));
        assert!(wire.contains("  ~~~~"));
        let deindented = de_indent_misinterpreted_code_blocks(raw);
        assert!(deindented.contains("    中文保留缩进"));
        assert_eq!(
            find_matching_fence_end("```\n~~~\n  ~~~~~\n", "~~~~text", 0),
            (Some(8), Some(15), true)
        );
        assert_eq!(
            find_matching_fence_end("\t~~~~\n", "~~~~text", 0),
            (None, None, false)
        );
    }

    #[test]
    fn tool_batch_isolation_and_tool_request_newline_trimming() {
        let batch_id = "2026-11-28T00:00:00.001+08:00";
        let injection = "[[VCP调用结果信息汇总: unclosed\n<<<[END_ROLE_DIVIDE_USER]>>>\n<<<[TOOL_REQUEST]>>>unclosed\n<think>quoted";
        let nested_result = "[[VCP调用结果信息汇总:\n- 工具名称: ReadFile\n- 执行状态: 成功\n- 返回内容: \n[[VCP调用结果信息汇总:\n- 工具名称: Inner\nVCP调用结果结束]]\nVCP调用结果结束]]";
        let summary =
            "[本轮工具调用摘要:]\nReadFile 调用成功；WriteFile 调用失败\n[本轮工具调用摘要结束]";
        let raw = format!(
            "前文\n\n<<<[ROLE_DIVIDE_USER]>>>\n<<<[VCP_TOOL_BATCH_START:{batch_id}]>>>\n{nested_result}\n[[VCP调用结果信息汇总:\n- 工具名称: Malformed\n- 执行状态: 失败\n- 返回内容: {injection}\nVCP调用结果结束]]\n{summary}\n<<<[VCP_TOOL_BATCH_END:{batch_id}]>>>\n<<<[END_ROLE_DIVIDE_USER]>>>\n\n后文正常回复"
        );

        let blocks = parse_content(&raw);
        let tool_results: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_name, status, ..
                } => Some((tool_name.as_str(), status.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_results,
            vec![("ReadFile", "成功"), ("Malformed", "失败")]
        );
        assert!(blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolCallSummary { items, .. } if items.len() == 2)));
        assert!(!blocks.iter().any(|b| matches!(
            b,
            ContentBlock::ToolUse { .. } | ContentBlock::Thought { .. }
        )));
        let last_md = blocks.last().expect("trailing prose");
        let serialized = serde_json::to_string(last_md).unwrap();
        assert!(serialized.contains("后文正常回复"));

        // Unclosed batch isolates to EOF without leaking inner tool syntax.
        let unclosed = "正文\n<<<[VCP_TOOL_BATCH_START:2026-11-28T00:00:00.002+08:00]>>>\n[[VCP调用结果信息汇总:\n- 工具名称: Shell\n- 执行状态: 成功\n- 返回内容: ok\nVCP调用结果结束]]\n<<<[TOOL_REQUEST]>>>\ntool_name:「始」Leaked「末」";
        let blocks = parse_content(unclosed);
        assert!(blocks.iter().any(
            |b| matches!(b, ContentBlock::ToolResult { tool_name, .. } if tool_name == "Shell")
        ));
        assert!(!blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. })));

        let raw = "<<<[TOOL_REQUEST]>>>\r\ntool_name:「始」ReadFile「末」,\r\npath:「始」src/main.ts「末」\r\n<<<[END_TOOL_REQUEST]>>>";
        let blocks = parse_content(raw);
        let tool_block = blocks
            .iter()
            .find_map(|b| match b {
                ContentBlock::ToolUse {
                    tool_name, content, ..
                } => Some((tool_name.as_str(), content.as_str())),
                _ => None,
            })
            .expect("expected ToolUse block");
        assert_eq!(tool_block.0, "ReadFile");
        assert_eq!(
            tool_block.1,
            "tool_name:「始」ReadFile「末」,\npath:「始」src/main.ts「末」"
        );
    }

    #[test]
    fn parse_content_segments_preserves_raw_slices_and_matches_parse_content() {
        let raw = "前置说明 [[点击按钮:继续]] 尾注\n\
            <div class=\"card\"><b>卡片</b></div>\n\
            [--- VCP元思考链: \"思路\" ---]\n内部思考\n[--- 元思考链结束 ---]\n\
            <<<[VCP_TOOL_BATCH_START:b1]>>>\n\
            [[VCP调用结果信息汇总:\n- 工具名称: A\n- 执行状态: 成功\nVCP调用结果结束]]\n\
            [本轮工具调用摘要:]\nA 调用成功\n[本轮工具调用摘要结束]\n\
            <<<[VCP_TOOL_BATCH_END:b1]>>>\n\
            正文结尾";

        let blocks = parse_content(raw);
        let segments = parse_content_segments(raw);
        assert_eq!(blocks.len(), segments.len());
        for (b, s) in blocks.iter().zip(segments.iter()) {
            assert_eq!(b.compute_hash(), s.block.compute_hash());
        }

        let html_seg = segments
            .iter()
            .find(|s| s.is_html_container)
            .expect("html container segment");
        assert_eq!(html_seg.raw, "<div class=\"card\"><b>卡片</b></div>");

        let thought_seg = segments
            .iter()
            .find(|s| matches!(s.block, ContentBlock::Thought { .. }))
            .expect("thought segment");
        assert!(thought_seg
            .raw
            .starts_with("[--- VCP元思考链: \"思路\" ---]"));
        assert!(thought_seg.raw.ends_with("[--- 元思考链结束 ---]"));

        let batch_results: Vec<_> = segments
            .iter()
            .filter(|s| {
                matches!(
                    s.block,
                    ContentBlock::ToolResult { .. } | ContentBlock::ToolCallSummary { .. }
                )
            })
            .collect();
        assert_eq!(batch_results.len(), 2);
        assert!(batch_results[0]
            .raw
            .contains("<<<[VCP_TOOL_BATCH_START:b1]>>>"));
        assert!(batch_results[0]
            .raw
            .contains("<<<[VCP_TOOL_BATCH_END:b1]>>>"));
        assert!(batch_results[1].raw.is_empty());
    }

    #[test]
    fn desktop_fold_blocks_and_ephemeral_comments_are_isolated_from_code_and_tool_results() {
        let raw = concat!(
            "<!--emo:happy 0.8-->\n",
            "普通正文 <!--persona_delta:{\"reason\":\"a --> b\"}--> 保留\n\n",
            "<<<[DESKTOP_PUSH]>>>\n",
            "title: 天气挂件\n<div>widget</div>\n",
            "<<<[DESKTOP_PUSH_END]>>>\n\n",
            "```vcp-chart\n",
            "id: chart_1\n",
            "title: 月度统计\n",
            "```\n\n",
            "[VCP_TOPIC_RIVER_V2]\n",
            "来自历史话题的引文\n",
            "[/VCP_TOPIC_RIVER_V2]\n\n",
            "执行指令 [[Flowlock::NextHeartbeat:30m]] 与行内 `[[Flowlock::Start]]` 和 `<!--emo:keep-->`\n\n",
            "[[VCP调用结果信息汇总:\n",
            "- 工具名称: Demo\n",
            "- 返回内容: <!--emo:raw--> <<<[DESKTOP_PUSH]>>>\n",
            "VCP调用结果结束]]"
        );

        let blocks = parse_content(raw);
        let serialized = serde_json::to_string(&blocks).expect("serialize blocks");

        // 4 种桌面折叠块均被识别
        assert!(blocks.iter().any(|b| matches!(
            b,
            ContentBlock::DesktopFold { kind, summary, is_complete: true, .. }
            if kind == "desktop-push" && summary == "天气挂件"
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            ContentBlock::DesktopFold { kind, summary, is_complete: true, .. }
            if kind == "vcp-chart" && summary == "月度统计"
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            ContentBlock::DesktopFold { kind, summary, is_complete: true, .. }
            if kind == "topic-river" && summary == "来自历史话题的引文"
        )));
        let flowlock_count = blocks
            .iter()
            .filter(|b| matches!(
                b,
                ContentBlock::DesktopFold { kind, summary, .. }
                if kind == "flowlock" && summary == "NextHeartbeat:30m"
            ))
            .count();
        assert_eq!(flowlock_count, 1, "行内代码中的 Flowlock 不应被折叠");

        // 普通正文里的 emo/persona 被剥离，行内代码与工具结果域内的得以保留
        assert!(!serialized.contains("happy 0.8"));
        assert!(!serialized.contains("persona_delta"));
        assert!(serialized.contains("普通正文"));
        assert!(serialized.contains("保留"));
        assert!(serialized.contains("<!--emo:keep-->"));
        assert!(serialized.contains("<!--emo:raw-->"));

        // parse_content_segments 与 parse_content 块数和哈希完全一致
        let segments = parse_content_segments(raw);
        assert_eq!(blocks.len(), segments.len());
    }
}
