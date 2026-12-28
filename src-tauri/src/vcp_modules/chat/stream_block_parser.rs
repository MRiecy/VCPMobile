use serde::{Deserialize, Serialize};

use crate::vcp_modules::content_parser::{
    collect_inline_code_spans, extract_tool_name, find_tool_batch_end, find_tool_request_end,
    find_tool_result_end, parse_daily_note_tool_request, parse_jev_tool_request,
    parse_legacy_daily_note, scan_tool_batch_segments, strip_desktop_ephemeral_comments,
    summarize_desktop_push, summarize_flowlock, summarize_topic_river, summarize_vcp_chart,
    BatchInnerSegment, BlockType, ParsedDailyNote, ToolCallSummaryItem, ToolResultDetail,
    BUTTON_CLICK, DESKTOP_PUSH_END, DESKTOP_PUSH_START, DIARY_END, DIARY_START,
    FLOWLOCK_DIRECTIVE, GENERIC_CODE_FENCE_START, HTML_DOC_END, HTML_DOC_START, ROLE_DIVIDER,
    STYLE_TAG_END, STYLE_TAG_START, THINK_END, THINK_START, THOUGHT_END, THOUGHT_START,
    TOOL_BATCH_START, TOOL_RESULT_START, TOOL_START, TOPIC_RIVER_END, TOPIC_RIVER_START,
    VOICE_GUIDANCE_END, VOICE_GUIDANCE_START,
};
use crate::vcp_modules::pre_renderer::MarkdownNode;
use crate::vcp_modules::sync_hash::HashAggregator;

/// 流式模式下轻量解析的块类型，前端增量渲染
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StreamBlock {
    #[serde(rename = "markdown")]
    Markdown {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<MarkdownNode>>,
        hash: String,
    },
    #[serde(rename = "thought")]
    Thought {
        theme: String,
        content: String,
        is_complete: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<MarkdownNode>>,
        hash: String,
    },
    #[serde(rename = "tool-use")]
    Tool {
        tool_name: String,
        content: String,
        hash: String,
    },
    #[serde(rename = "jev-tool-use")]
    JevToolUse {
        tool_name: String,
        content: String,
        hash: String,
    },
    #[serde(rename = "tool-result")]
    ToolResult {
        tool_name: String,
        status: String,
        details: Vec<ToolResultDetail>,
        footer: String,
        hash: String,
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
        hash: String,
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
        hash: String,
    },
    #[serde(rename = "html-preview")]
    HtmlPreview {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        highlighted_content: Option<String>,
        hash: String,
    },
    #[serde(rename = "role-divider")]
    RoleDivider {
        role: String,
        is_end: bool,
        hash: String,
    },
    #[serde(rename = "style")]
    Style { content: String, hash: String },
    #[serde(rename = "button-click")]
    ButtonClick { content: String, hash: String },
    #[serde(rename = "tool-call-summary")]
    ToolCallSummary {
        items: Vec<ToolCallSummaryItem>,
        raw_content: String,
        hash: String,
    },
    #[serde(rename = "voice-guidance")]
    VoiceGuidance {
        content: String,
        is_complete: bool,
        hash: String,
    },
    #[serde(rename = "desktop-fold")]
    DesktopFold {
        kind: String,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        summary: String,
        content: String,
        is_complete: bool,
        hash: String,
    },
}

impl StreamBlock {
    pub fn markdown(content: String, nodes: Option<Vec<MarkdownNode>>, hash: String) -> Self {
        Self::Markdown {
            content,
            nodes,
            hash,
        }
    }

    pub fn thought(
        theme: String,
        content: String,
        is_complete: bool,
        nodes: Option<Vec<MarkdownNode>>,
        hash: String,
    ) -> Self {
        Self::Thought {
            theme,
            content,
            is_complete,
            nodes,
            hash,
        }
    }

    pub fn tool(tool_name: String, content: String, hash: String) -> Self {
        Self::Tool {
            tool_name,
            content,
            hash,
        }
    }

    pub fn tool_result(
        tool_name: String,
        status: String,
        details: Vec<ToolResultDetail>,
        footer: String,
        hash: String,
    ) -> Self {
        Self::ToolResult {
            tool_name,
            status,
            details,
            footer,
            hash,
        }
    }

    pub fn html_preview(content: String, hash: String) -> Self {
        // 未闭合围栏由 Aurora tail 按行增量高亮；闭合后组件类型切换为 HtmlPreview，
        // 此处只做一次终态 classed 高亮（HTML 外壳），避免交接后退回无样式代码。
        let highlighted_content =
            crate::vcp_modules::chat::pre_renderer::code_highlighter::highlight_code_block(
                &content,
                "html",
                crate::vcp_modules::chat::pre_renderer::code_highlighter::CodeBlockShell::Html,
            );
        Self::HtmlPreview {
            content,
            highlighted_content,
            hash,
        }
    }

    pub fn role_divider(role: String, is_end: bool, hash: String) -> Self {
        Self::RoleDivider { role, is_end, hash }
    }

    pub fn style(content: String, hash: String) -> Self {
        Self::Style { content, hash }
    }

    pub fn tool_call_summary(
        items: Vec<ToolCallSummaryItem>,
        raw_content: String,
        hash: String,
    ) -> Self {
        Self::ToolCallSummary {
            items,
            raw_content,
            hash,
        }
    }

    #[allow(dead_code)]
    pub fn button_click(content: String, hash: String) -> Self {
        Self::ButtonClick { content, hash }
    }
}

/// 流式块解析器
/// 增量扫描 full_text，识别已闭合的语义块和未闭合的尾部
pub struct StreamBlockParser {
    processed_len: usize,
    /// 上一帧遗留的未闭合特种块书签：流式期间未闭合块（典型：增长中的代码围栏）会让
    /// `processed_len` 停在块首，下一帧起始标记的类型与长度都已知，无需再用起始
    /// 正则全扫 tail，直接续跑该块的结束匹配即可。
    pending_block: Option<PendingBlock>,
    /// 起始标记扫描游标（full_text 绝对偏移）：不变量——[tail 起点, marker_scan_end) 内
    /// 不存在未被消费的起始标记匹配起点。流式 full_text 严格只增不减，已完结行的匹配
    /// 状态终定，下一帧只需从 frontier 行/有限回看窗口续扫，不再对 tail 全文跑全部
    /// 起始正则（每帧 O(tail) → O(Δ)）。
    marker_scan_end: usize,
    /// `\n\n` 段落断点扫描游标（full_text 绝对偏移）：不变量——[tail 起点, break_scan_end)
    /// 内不存在未被消费的 "\n\n"。续扫窗口带 1 字节重叠以覆盖跨帧拼接的断点。
    break_scan_end: usize,
    /// 当前特种 tail 已识别的起始封装长度；即使起始行尚在增长也保留本帧范围，
    /// 仅供生成终态解除外层封装，不能据此向进行中的语音投影输入 tail。
    tail_marker_len: Option<usize>,
}

/// 生成终态才交付给消息朗读 owner 的剩余内容，与显示 finalize 的原文降级独立。
pub(crate) struct TerminalSpeechText {
    pub content: String,
    pub unclosed_block: Option<BlockType>,
}

#[derive(Clone, Copy)]
struct PendingBlock {
    block_type: BlockType,
    /// 块起始标记在累积全文中的字节偏移（== 当时的 processed_len）。
    start: usize,
    /// 起始标记的字节长度（remaining 视图下恒为 end - start，其中 start 为 0）。
    marker_len: usize,
    /// 结束标记续扫游标（相对块首 remaining 视图，即绝对偏移 - start）：
    /// 不变量——[marker_len, end_scan) 内不存在结束标记匹配起点。
    end_scan: usize,
}

/// 内部含无界重复（`[^>]*` / `[^\]]*?` / `[\s>]`）的起始标记（THOUGHT_START /
/// STYLE_TAG_START / HTML_CONTAINER_OPEN_RE / HTML_DOC_START）理论上匹配可跨行。
/// 实务中标记都在单行内；给它们一个有限回看窗口，超过窗口的畸形跨行标记不再增量识别。
const MULTILINE_MARKER_LOOKBEHIND: usize = 4096;
/// 各 literal 结束标记的回看字节数（模式最长匹配 - 1）。
const THINK_END_LOOKBEHIND: usize = 9; // `</thinking>`
const VOICE_GUIDANCE_END_LOOKBEHIND: usize = "</voice_guidance>".len() - 1;
const HTML_DOC_END_LOOKBEHIND: usize = 6; // `</html>`
const STYLE_TAG_END_LOOKBEHIND: usize = 7; // `</style>`

/// text 中包含偏移 `at` 的那一行的行首（at 越界时按末尾处理；非 char boundary 先向下对齐）。
fn line_start_of(text: &str, at: usize) -> usize {
    let at = floor_char_boundary(text, at.min(text.len()));
    match text[..at].rfind('\n') {
        Some(nl) => nl + 1,
        None => 0,
    }
}

/// 将偏移向前对齐到 char boundary（回看窗口只许扩大不许缩小）。
fn floor_char_boundary(text: &str, mut at: usize) -> usize {
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// 未闭合思维链 tail 的可撤销显示投影。
///
/// `content` 只用于活跃流中的 UI；只要尚未闭合且流仍在继续，就始终保持 Thought tail。
/// 解析器另外保留包含起始标记的原始 tail，仅供流终止后的严格 finalize 在仍未闭合时
/// 按完整原文降级为 Markdown。
pub(crate) struct SpeculativeThoughtTail<'a> {
    pub content: &'a str,
    pub content_offset: usize,
    pub theme: String,
}

pub(crate) fn speculative_thought_tail<'a>(
    tail: &'a str,
    tail_type: Option<BlockType>,
) -> Option<SpeculativeThoughtTail<'a>> {
    match tail_type {
        Some(BlockType::Thought) => {
            let captures = THOUGHT_START.captures(tail)?;
            let marker = captures.get(0)?;
            if marker.start() != 0 {
                return None;
            }
            let theme = captures
                .get(1)
                .map(|matched| matched.as_str().trim().replace('"', ""))
                .unwrap_or_else(|| "元思考链".to_string());
            Some(SpeculativeThoughtTail {
                content: &tail[marker.end()..],
                content_offset: marker.end(),
                theme,
            })
        }
        Some(BlockType::Think) => {
            let marker = THINK_START.find(tail)?;
            if marker.start() != 0 {
                return None;
            }
            Some(SpeculativeThoughtTail {
                content: &tail[marker.end()..],
                content_offset: marker.end(),
                theme: "思维链".to_string(),
            })
        }
        _ => None,
    }
}

/// 未闭合指导仅投影内部文字；原始 tail 留给终态解析，不改写模型输出。
pub(crate) fn speculative_voice_guidance_tail(
    tail: &str,
    tail_type: Option<BlockType>,
) -> Option<(&str, usize)> {
    if tail_type != Some(BlockType::VoiceGuidance) {
        return None;
    }
    let marker = VOICE_GUIDANCE_START.find(tail)?;
    if marker.start() != 0 {
        return None;
    }
    let mut offset = marker.end();
    if tail[offset..].starts_with("\r\n") {
        offset += 2;
    } else if tail[offset..].starts_with('\n') {
        offset += 1;
    }
    Some((&tail[offset..], offset))
}

impl StreamBlockParser {
    pub fn new() -> Self {
        Self {
            processed_len: 0,
            pending_block: None,
            marker_scan_end: 0,
            break_scan_end: 0,
            tail_marker_len: None,
        }
    }

    /// 当前未闭合 tail 在累积全文中的起始字节位置。
    /// 起点不变即可证明新 tail 只是同一全文后缀的追加，无需再次扫描旧前缀。
    pub(crate) fn tail_start(&self) -> usize {
        self.processed_len
    }

    /// 处理累积的全文，返回 (已完成的块列表, 尾部纯文本, 未闭合特种块类型)。
    /// 已闭合的块从 tail 中移除加入 stable blocks；普通 Markdown tail 的类型为 None。
    pub fn process(&mut self, full_text: &str) -> (Vec<StreamBlock>, String, Option<BlockType>) {
        let (blocks, tail, tail_type) = self.process_borrowed(full_text);
        (blocks, tail.to_owned(), tail_type)
    }

    /// Speech consumes only stable blocks while generation is active. Reuse
    /// the same scanner without allocating its growing, unspoken display tail.
    pub(crate) fn process_stable(&mut self, full_text: &str) -> Vec<StreamBlock> {
        self.process_borrowed(full_text).0
    }

    fn process_borrowed<'a>(
        &mut self,
        full_text: &'a str,
    ) -> (Vec<StreamBlock>, &'a str, Option<BlockType>) {
        let mut blocks = Vec::new();
        let base = self.processed_len.min(full_text.len());
        let mut pos = base;
        // 游标仅在「本帧尚未消费任何块」（pos 仍停在帧首 tail 起点）时生效；
        // 一旦 pos 推进（沉淀/块闭合），后续迭代退回从 pos 全扫，与旧版语义逐字节一致。
        self.marker_scan_end = self.marker_scan_end.clamp(base, full_text.len());
        self.break_scan_end = self.break_scan_end.clamp(base, full_text.len());
        // 取出上一帧的未闭合块书签；本帧各返回路径负责重建（未闭合）或留空（已闭合/普通 tail）
        let mut pending = self.pending_block.take();
        self.tail_marker_len = None;

        while pos < full_text.len() {
            let remaining = &full_text[pos..];
            let cursor_active = pos == base;

            // 1. 寻找最早出现的特种块起始标记。
            //    书签恰好落在当前游标时（流式未闭合块续帧的常见情形），起始标记无需重新
            //    识别——它仍在那里且类型不变，跳过起始正则扫描。
            let start_marker = match pending {
                Some(p) if p.start == pos => Some((0usize, p.marker_len, p.block_type)),
                _ => {
                    // 游标续扫窗口（相对 remaining，全 0 即旧版全扫）：
                    // - 行锚定单行有界模式（含 THINK_START）：frontier 行起扫（已完结行的匹配状态终定）；
                    // - 内部含无界重复、理论可跨行的模式：4KB 回看窗口的行首起扫。
                    // pos 已在帧内推进时游标可能落后于 pos，saturating_sub 归零即全扫。
                    let scan_rel = self.marker_scan_end.saturating_sub(pos);
                    let (bounded_from, multiline_from) = if cursor_active && scan_rel > 0 {
                        (
                            line_start_of(remaining, scan_rel),
                            line_start_of(
                                remaining,
                                scan_rel.saturating_sub(MULTILINE_MARKER_LOOKBEHIND),
                            ),
                        )
                    } else {
                        (0, 0)
                    };
                    find_earliest_start_marker(remaining, bounded_from, multiline_from, pos == 0)
                }
            };

            if let Some((start, end, block_type)) = start_marker {
                #[cfg(test)]
                {
                    let snippet: String = remaining[start..].chars().take(50).collect();
                    println!(
                        "[DIAG] Found marker at pos + {}: {:?}, text snippet: {:?}",
                        pos + start,
                        block_type,
                        snippet
                    );
                }

                // 2. 标记之前的文本 → Markdown 段落
                if start > 0 {
                    let before = &remaining[..start];
                    let (md_blocks, md_tail) = split_markdown_paragraphs(before, 0);
                    blocks.extend(md_blocks);
                    if !md_tail.is_empty() {
                        #[cfg(test)]
                        println!("[DIAG] Precipitating preceding md_tail: {:?}", md_tail);
                        // 因为后面已经紧跟了特种块，说明 before 物理上已全部输出完毕。
                        // 强制将 md_tail 沉淀为 stable 块，绝不阻碍后续特种块的闭合解析！
                        let nodes =
                            crate::vcp_modules::pre_renderer::parse_markdown_to_ast(md_tail);
                        let hash = HashAggregator::compute_content_hash(md_tail);
                        blocks.push(StreamBlock::markdown(md_tail.to_owned(), Some(nodes), hash));
                    }
                }

                // 3. 寻找对应结束标记
                let content_start = end;
                let search_area = &remaining[content_start..];
                // 书签续帧：结束标记游标续扫（相对 search_area；Tool/HtmlContainer 本轮
                // 不游标化，恒为全扫）。行锚定模式 frontier 行起扫，literal 定长回看。
                let end_scan_from = match pending {
                    Some(p) if p.start == pos => {
                        let rel = p.end_scan.min(remaining.len());
                        let from = match p.block_type {
                            BlockType::CodeFence
                            | BlockType::Thought
                            | BlockType::Diary
                            | BlockType::ToolCallSummary
                            | BlockType::DesktopPush
                            | BlockType::TopicRiver => line_start_of(remaining, rel),
                            BlockType::ToolBatch => {
                                floor_char_boundary(remaining, rel.saturating_sub(p.marker_len))
                            }
                            BlockType::Think => floor_char_boundary(
                                remaining,
                                rel.saturating_sub(THINK_END_LOOKBEHIND),
                            ),
                            BlockType::VoiceGuidance => floor_char_boundary(
                                remaining,
                                rel.saturating_sub(VOICE_GUIDANCE_END_LOOKBEHIND),
                            ),
                            BlockType::HtmlDoc => floor_char_boundary(
                                remaining,
                                rel.saturating_sub(HTML_DOC_END_LOOKBEHIND),
                            ),
                            BlockType::Style => floor_char_boundary(
                                remaining,
                                rel.saturating_sub(STYLE_TAG_END_LOOKBEHIND),
                            ),
                            _ => content_start,
                        };
                        from.max(content_start) - content_start
                    }
                    _ => 0,
                };

                if let Some((end_start, end_end)) =
                    find_end_marker(remaining, start, end, &block_type, end_scan_from)
                {
                    #[cfg(test)]
                    println!("[DIAG] Found end marker for {:?} at pos + {}: relative start: {}, relative end: {}", block_type, pos + content_start, end_start, end_end);
                    let inner_content = &search_area[..end_start];
                    if matches!(block_type, BlockType::ToolBatch) {
                        blocks.extend(build_tool_batch_stream_blocks(inner_content, true));
                    } else {
                        let block = build_stream_block(
                            &block_type,
                            inner_content,
                            remaining,
                            start,
                            end,
                            end_end,
                        );
                        blocks.push(block);
                    }
                    pos += content_start + end_end;
                    // 块已闭合，书签失效；后续游标位置必须重新做起始标记识别
                    pending = None;
                } else {
                    #[cfg(test)]
                    println!("[DIAG] FAILED to find end marker for {:?}. Returning remainder from start as tail.", block_type);
                    // 找不到结束标记 → 之前已强制沉淀 md_tail（即 remaining[..start]），
                    // 故此帧游标推进 start 字节，将未闭合块起始作为 tail 返回，消灭重复渲染；
                    // 同时留下书签，下一帧直接续跑该块的结束匹配。
                    // 例外：起始标记顶到输入末尾时（如仍在增长的 "```ru" 围栏行，`$` 可在 EOI
                    // 命中），marker_len 会随追加过期，不留书签，下一帧重新识别起始标记。
                    self.processed_len = pos + start;
                    self.tail_marker_len = Some(end - start);
                    self.pending_block = (end < remaining.len()).then_some(PendingBlock {
                        block_type,
                        start: pos + start,
                        marker_len: end - start,
                        end_scan: remaining.len() - start,
                    });
                    // 起始扫描游标停在 tail 起点：标记行下一帧重扫（覆盖 ``` → ```rust 扩展）
                    self.marker_scan_end = pos + start;
                    return (blocks, &remaining[start..], Some(block_type));
                }
            } else {
                // 4. 无任何特种块标记 → 全部按段落分割
                //    断点续扫：上一帧扫描终点回退 1 字节（覆盖跨帧拼接的 "\n\n"）起扫。
                let break_from = if cursor_active {
                    floor_char_boundary(
                        remaining,
                        self.break_scan_end.saturating_sub(pos).saturating_sub(1),
                    )
                } else {
                    0
                };
                let (md_blocks, md_tail) = split_markdown_paragraphs(remaining, break_from);
                blocks.extend(md_blocks);
                self.marker_scan_end = full_text.len();
                self.break_scan_end = full_text.len();
                if md_tail.is_empty() {
                    self.processed_len = full_text.len();
                    return (blocks, "", None);
                } else {
                    self.processed_len = pos + remaining.len() - md_tail.len();
                    return (blocks, md_tail, None);
                }
            }
        }

        self.processed_len = full_text.len();
        self.marker_scan_end = full_text.len();
        self.break_scan_end = full_text.len();
        (blocks, "", None)
    }

    /// 流结束：强制处理剩余 tail 为最后一个 Markdown 块；
    /// 未闭合的 ToolBatch 仍按原子边界隔离，不降级为 Markdown。
    pub fn finalize(&mut self, full_text: &str) -> Vec<StreamBlock> {
        let (mut blocks, tail, tail_type) = self.process(full_text);
        if tail_type == Some(BlockType::ToolBatch) {
            if let Some(m) = TOOL_BATCH_START.find(&tail) {
                blocks.extend(build_tool_batch_stream_blocks(&tail[m.end()..], false));
                return blocks;
            }
        }
        let trimmed = tail.trim();
        if !trimmed.is_empty() {
            let nodes = if tail_type == Some(BlockType::HtmlContainer) {
                let mut node = MarkdownNode::raw_html(trimmed.to_string());
                node.compute_hashes_recursively();
                vec![node]
            } else {
                crate::vcp_modules::pre_renderer::parse_markdown_to_ast(trimmed)
            };
            let hash = HashAggregator::compute_content_hash(trimmed);
            blocks.push(StreamBlock::markdown(
                trimmed.to_string(),
                Some(nodes),
                hash,
            ));
        }
        blocks
    }

    /// 消息生成结束后一次性消费剩余文本。已闭合块仍走标准 stable 分派；
    /// 未闭合特种块仅去掉已识别的外层起始标记，其内容由语音补读投影接纳。
    /// 调用方区分生成终态与主动取消；取消任务不得调用此入口。
    pub(crate) fn finish_for_speech(
        &mut self,
        full_text: &str,
    ) -> (Vec<StreamBlock>, Option<TerminalSpeechText>) {
        let (blocks, tail, tail_type) = self.process_borrowed(full_text);
        let offset = self.tail_marker_len.unwrap_or(0);
        let terminal = (!tail.is_empty()).then(|| TerminalSpeechText {
            content: tail[offset..].to_string(),
            unclosed_block: tail_type,
        });
        self.processed_len = full_text.len();
        self.pending_block = None;
        self.tail_marker_len = None;
        self.marker_scan_end = full_text.len();
        self.break_scan_end = full_text.len();
        (blocks, terminal)
    }

    /// 重置解析器状态（用于新消息）
    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.processed_len = 0;
        self.pending_block = None;
        self.marker_scan_end = 0;
        self.break_scan_end = 0;
        self.tail_marker_len = None;
    }
}

// ── 内部辅助函数 ──────────────────────────────────────────────────────

/// 在文本中寻找最早出现的特种块起始标记
/// 返回 (start_offset, end_offset, BlockType)
///
/// 两个窗口参数（相对 text 的字节偏移）分别给出两组模式的扫描起点；旧版全扫语义
/// 等价于全传 0。游标续扫时：行锚定组起点为真实行首（`^` 语义与全扫一致），
/// multiline 组为 4KB 窗口行首。
fn find_earliest_start_marker(
    text: &str,
    bounded_from: usize,
    multiline_from: usize,
    at_message_start: bool,
) -> Option<(usize, usize, BlockType)> {
    // 行首锚定、匹配必落在单行内的模式（含 THINK_START）
    let bounded: [(&regex::Regex, BlockType); 10] = [
        (&TOOL_START, BlockType::Tool),
        (&TOOL_BATCH_START, BlockType::ToolBatch),
        (&THINK_START, BlockType::Think),
        (&TOOL_RESULT_START, BlockType::ToolResult),
        (&DIARY_START, BlockType::Diary),
        (&ROLE_DIVIDER, BlockType::RoleDivider),
        (&GENERIC_CODE_FENCE_START, BlockType::CodeFence),
        (
            &crate::vcp_modules::content_parser::TOOL_CALL_SUMMARY_START,
            BlockType::ToolCallSummary,
        ),
        (&DESKTOP_PUSH_START, BlockType::DesktopPush),
        (&TOPIC_RIVER_START, BlockType::TopicRiver),
    ];
    // 内部含无界重复（`[^>]*` / `[^\]]*?` / `[\s>]`）、理论上匹配可跨行的模式
    let multiline: [(&regex::Regex, BlockType); 4] = [
        (&THOUGHT_START, BlockType::Thought),
        (&HTML_DOC_START, BlockType::HtmlDoc),
        (&STYLE_TAG_START, BlockType::Style),
        (
            &crate::vcp_modules::content_parser::HTML_CONTAINER_OPEN_RE,
            BlockType::HtmlContainer,
        ),
    ];

    let mut earliest: Option<(usize, usize, BlockType)> = None;
    let mut consider = |found: Option<regex::Match>, bt: BlockType| {
        if let Some(m) = found {
            if earliest.as_ref().is_none_or(|(s, _, _)| m.start() < *s) {
                earliest = Some((m.start(), m.end(), bt));
            }
        }
    };
    // \A 只对完整原文起点有效，不能让处理完前块后的 remaining 再次获得首行资格。
    if at_message_start {
        consider(VOICE_GUIDANCE_START.find(text), BlockType::VoiceGuidance);
    }
    for (re, bt) in bounded {
        consider(re.find_at(text, bounded_from), bt);
    }
    for (re, bt) in multiline {
        consider(re.find_at(text, multiline_from), bt);
    }
    earliest
}

/// 寻找对应块的结束标记
/// 返回 (end_start_offset, end_end_offset) 在 remaining[content_start..] 内的相对偏移量
///
/// `scan_from`（相对 search_area）为游标续扫起点：调用方保证 [0, scan_from) 内不存在
/// 结束标记匹配起点；全扫语义传 0。Tool / HtmlContainer 本轮不游标化，忽略该参数。
fn find_end_marker(
    remaining: &str,
    start: usize,
    end: usize,
    block_type: &BlockType,
    scan_from: usize,
) -> Option<(usize, usize)> {
    let content_start = end;
    let search_area = &remaining[content_start..];

    if let BlockType::HtmlContainer = block_type {
        let marker_text = &remaining[start..end];
        if let Some(caps) =
            crate::vcp_modules::content_parser::HTML_CONTAINER_OPEN_RE.captures(marker_text)
        {
            let tag_name = caps.get(1).unwrap().as_str().to_lowercase();
            return crate::vcp_modules::chat::pre_renderer::markdown_parser::find_matching_close_tag(remaining, content_start, &tag_name)
                .map(|(s, e)| (s - content_start, e - content_start));
        }
        return None;
    }

    if *block_type == BlockType::Tool {
        return find_tool_request_end(search_area);
    }
    if *block_type == BlockType::ToolBatch {
        return find_tool_batch_end(search_area, &remaining[start..end], scan_from);
    }
    if *block_type == BlockType::ToolResult {
        return find_tool_result_end(search_area);
    }

    let m = match block_type {
        BlockType::Tool | BlockType::ToolBatch | BlockType::ToolResult => unreachable!(),
        BlockType::Thought => THOUGHT_END.find_at(search_area, scan_from),
        BlockType::Think => THINK_END.find_at(search_area, scan_from),
        BlockType::VoiceGuidance => VOICE_GUIDANCE_END.find_at(search_area, scan_from),
        BlockType::Diary => DIARY_END.find_at(search_area, scan_from),
        BlockType::ToolCallSummary => crate::vcp_modules::content_parser::TOOL_CALL_SUMMARY_END
            .find_at(search_area, scan_from),
        // 结束围栏的反引号数必须 ≥ 开围栏（CommonMark）：按起始标记动态计数配对，
        // 嵌套围栏（如 ````html 内含 ```）不会被提前误判闭合。
        BlockType::CodeFence => {
            let (s, e, _) = crate::vcp_modules::content_parser::find_matching_fence_end(
                search_area,
                &remaining[start..end],
                scan_from,
            );
            return s.zip(e);
        }
        BlockType::HtmlDoc => HTML_DOC_END.find_at(search_area, scan_from),
        BlockType::HtmlContainer => unreachable!(),
        BlockType::RoleDivider => {
            // RoleDivider 是单行标记，自闭合
            return Some((0, 0));
        }
        BlockType::Style => STYLE_TAG_END.find_at(search_area, scan_from),
        BlockType::DesktopPush => DESKTOP_PUSH_END.find_at(search_area, scan_from),
        BlockType::TopicRiver => TOPIC_RIVER_END.find_at(search_area, scan_from),
    };
    m.map(|m| (m.start(), m.end()))
}

/// 从匹配的标记构建 StreamBlock
fn build_daily_note_stream_block(note: ParsedDailyNote) -> StreamBlock {
    match note {
        ParsedDailyNote::Create {
            maid,
            valet,
            date,
            file_name,
            folder,
            content,
        } => {
            let nodes = crate::vcp_modules::chat::pre_renderer::parse_markdown_to_ast(&content);
            let hash = HashAggregator::compute_content_hash(&format!(
                "diary:create\u{1f}{maid}\u{1f}{valet}\u{1f}{date}\u{1f}{file_name}\u{1f}{folder}\u{1f}{content}"
            ));
            StreamBlock::Diary {
                maid,
                valet,
                date,
                file_name,
                folder,
                content,
                nodes: Some(nodes),
                hash,
            }
        }
        ParsedDailyNote::Update {
            maid,
            valet,
            folder,
            target,
            replace,
        } => {
            let target_nodes =
                crate::vcp_modules::chat::pre_renderer::parse_markdown_to_ast(&target);
            let replace_nodes =
                crate::vcp_modules::chat::pre_renderer::parse_markdown_to_ast(&replace);
            let hash = HashAggregator::compute_content_hash(&format!(
                "diary:update\u{1f}{maid}\u{1f}{valet}\u{1f}{folder}\u{1f}{target}\u{1f}{replace}"
            ));
            StreamBlock::DiaryUpdate {
                maid,
                valet,
                folder,
                target,
                replace,
                target_nodes: Some(target_nodes),
                replace_nodes: Some(replace_nodes),
                hash,
            }
        }
    }
}

fn build_tool_batch_stream_blocks(inner_content: &str, closed: bool) -> Vec<StreamBlock> {
    scan_tool_batch_segments(inner_content, closed)
        .into_iter()
        .map(|segment| match segment {
            BatchInnerSegment::ToolResult(content) => {
                build_stream_block(&BlockType::ToolResult, content, "", 0, 0, 0)
            }
            BatchInnerSegment::ToolCallSummary(content) => {
                build_stream_block(&BlockType::ToolCallSummary, content, "", 0, 0, 0)
            }
            BatchInnerSegment::PlainText(text) => {
                let mut node =
                    crate::vcp_modules::chat::pre_renderer::markdown_parser::finalized_code_block_node(
                        Some("plaintext".to_string()),
                        text.to_string(),
                    );
                node.compute_hashes_recursively();
                let hash = HashAggregator::compute_content_hash(&format!("tool-batch-text:{text}"));
                // content 置空，避免批次残留纯文本被语音投影朗读
                StreamBlock::markdown(String::new(), Some(vec![node]), hash)
            }
        })
        .collect()
}

fn build_stream_block(
    block_type: &BlockType,
    inner_content: &str,
    remaining: &str,
    start_idx: usize,
    end_idx: usize,
    end_end: usize,
) -> StreamBlock {
    match block_type {
        BlockType::ToolBatch => {
            unreachable!("ToolBatch expands via build_tool_batch_stream_blocks")
        }
        BlockType::Tool => {
            let trimmed_content = inner_content.trim_matches(&['\r', '\n'][..]);
            if let Some(note) = parse_daily_note_tool_request(trimmed_content) {
                build_daily_note_stream_block(note)
            } else if let Some(tool_name) = parse_jev_tool_request(trimmed_content) {
                let hash = HashAggregator::compute_content_hash(&format!(
                    "jev-tool-use:{}:{}",
                    tool_name, trimmed_content
                ));
                StreamBlock::JevToolUse {
                    tool_name,
                    content: trimmed_content.to_string(),
                    hash,
                }
            } else {
                let tool_name = extract_tool_name(trimmed_content);
                let hash = HashAggregator::compute_content_hash(&format!(
                    "{}:{}",
                    tool_name, trimmed_content
                ));
                StreamBlock::tool(tool_name, trimmed_content.to_string(), hash)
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
                crate::vcp_modules::chat::pre_renderer::parse_markdown_to_ast(inner_content);
            let hash =
                HashAggregator::compute_content_hash(&format!("{}:{}", theme, inner_content));
            StreamBlock::thought(theme, inner_content.to_string(), true, Some(nodes), hash)
        }
        BlockType::Think => {
            let nodes =
                crate::vcp_modules::chat::pre_renderer::parse_markdown_to_ast(inner_content);
            let hash = HashAggregator::compute_content_hash(inner_content);
            StreamBlock::thought(
                "思维链".to_string(),
                inner_content.to_string(),
                true,
                Some(nodes),
                hash,
            )
        }
        BlockType::VoiceGuidance => {
            let content = inner_content.trim();
            StreamBlock::VoiceGuidance {
                content: content.to_string(),
                is_complete: true,
                hash: HashAggregator::compute_content_hash(content),
            }
        }
        BlockType::ToolResult => {
            let (tool_name, status, details, footer) = parse_tool_result(inner_content);
            let mut details_str = String::new();
            for d in &details {
                details_str.push_str(&d.key);
                details_str.push_str(&d.value);
            }
            let hash = HashAggregator::compute_content_hash(&format!(
                "{}:{}:{}:{}",
                tool_name, status, details_str, footer
            ));
            StreamBlock::tool_result(tool_name, status, details, footer, hash)
        }
        BlockType::Diary => build_daily_note_stream_block(parse_legacy_daily_note(inner_content)),
        BlockType::ToolCallSummary => {
            let items = crate::vcp_modules::content_parser::parse_tool_call_summary(inner_content);
            let hash = HashAggregator::compute_content_hash(inner_content);
            StreamBlock::tool_call_summary(items, inner_content.to_string(), hash)
        }
        BlockType::HtmlDoc => {
            let hash = HashAggregator::compute_content_hash(inner_content);
            StreamBlock::html_preview(inner_content.to_string(), hash)
        }
        BlockType::HtmlContainer => {
            let open_tag = &remaining[start_idx..end_idx];
            let deindented_inner =
                crate::vcp_modules::chat::pre_renderer::markdown_parser::trim_common_leading_indent(
                    inner_content,
                );
            let mut nodes = vec![crate::vcp_modules::pre_renderer::MarkdownNode::raw_html(
                open_tag.to_string(),
            )];
            nodes.extend(
                crate::vcp_modules::chat::pre_renderer::parse_markdown_to_ast(&deindented_inner),
            );

            let mut full_html = format!("{}{}", open_tag, inner_content);
            if end_end > 0 {
                let search_area = &remaining[end_idx..];
                let end_start = inner_content.len();
                if end_start < end_end && end_end <= search_area.len() {
                    let close_tag = &search_area[end_start..end_end];
                    nodes.push(crate::vcp_modules::pre_renderer::MarkdownNode::raw_html(
                        close_tag.to_string(),
                    ));
                    full_html.push_str(close_tag);
                }
            }

            let hash = HashAggregator::compute_content_hash(&full_html);
            StreamBlock::markdown(full_html, Some(nodes), hash)
        }
        BlockType::CodeFence => {
            // 原文直接切片（含首尾围栏行），定界与提取交给 pulldown：
            // code 不带正则切片的换行工件；lang 为 html 时整块转为全预览卡片。
            let full_text = &remaining[start_idx..end_idx + end_end];
            if let Some((lang, code, _)) =
                crate::vcp_modules::chat::pre_renderer::markdown_parser::parse_fenced_code_block(
                    full_text,
                )
            {
                if lang.eq_ignore_ascii_case("html") {
                    let hash = HashAggregator::compute_content_hash(&code);
                    return StreamBlock::html_preview(code, hash);
                }
                if lang.eq_ignore_ascii_case("vcp-chart") {
                    let summary = summarize_vcp_chart(&code);
                    let hash = HashAggregator::compute_content_hash(&format!("vcp-chart:{code}"));
                    return StreamBlock::DesktopFold {
                        kind: "vcp-chart".to_string(),
                        title: "桌面 V图表".to_string(),
                        summary,
                        content: code,
                        is_complete: true,
                        hash,
                    };
                }
                // 非 html：pulldown 已完成定界与提取，直接构造终态节点，
                // 不再把围栏全文重走一遍完整 Markdown 管线（4 道预处理 + pulldown 重提取）
                let mut node =
                    crate::vcp_modules::chat::pre_renderer::markdown_parser::finalized_code_block_node(
                        Some(lang),
                        code,
                    );
                node.compute_hashes_recursively();
                let hash = HashAggregator::compute_content_hash(full_text);
                return StreamBlock::markdown(full_text.to_string(), Some(vec![node]), hash);
            }
            let nodes = crate::vcp_modules::pre_renderer::parse_markdown_to_ast(full_text);
            let hash = HashAggregator::compute_content_hash(full_text);
            StreamBlock::markdown(full_text.to_string(), Some(nodes), hash)
        }
        BlockType::RoleDivider => {
            let marker_text = &remaining[start_idx..end_idx];
            if let Some(caps) = ROLE_DIVIDER.captures(marker_text) {
                let is_end = caps.get(1).is_some();
                let role = caps
                    .get(2)
                    .map(|m| m.as_str().to_lowercase())
                    .unwrap_or_default();
                let hash = HashAggregator::compute_content_hash(&format!("{}:{}", role, is_end));
                StreamBlock::role_divider(role, is_end, hash)
            } else {
                let hash = HashAggregator::compute_content_hash("unknown:false");
                StreamBlock::role_divider("unknown".to_string(), false, hash)
            }
        }
        BlockType::Style => {
            let hash = HashAggregator::compute_content_hash(inner_content);
            StreamBlock::style(inner_content.to_string(), hash)
        }
        BlockType::DesktopPush => {
            let trimmed = inner_content.trim();
            let summary = summarize_desktop_push(trimmed);
            let hash = HashAggregator::compute_content_hash(&format!("desktop-push:{trimmed}"));
            StreamBlock::DesktopFold {
                kind: "desktop-push".to_string(),
                title: "V桌面挂件推送".to_string(),
                summary,
                content: trimmed.to_string(),
                is_complete: true,
                hash,
            }
        }
        BlockType::TopicRiver => {
            let trimmed = inner_content.trim();
            let summary = summarize_topic_river(trimmed);
            let hash = HashAggregator::compute_content_hash(&format!("topic-river:{trimmed}"));
            StreamBlock::DesktopFold {
                kind: "topic-river".to_string(),
                title: "跨话题引文".to_string(),
                summary,
                content: trimmed.to_string(),
                is_complete: true,
                hash,
            }
        }
    }
}

/// 将纯文本按 \n\n 分割为 Markdown 段落块
/// 返回 (completed_blocks, tail_text)
fn split_markdown_paragraphs(text: &str, break_from: usize) -> (Vec<StreamBlock>, &str) {
    if text.is_empty() {
        return (Vec::new(), "");
    }

    // 断点续扫窗口：[0, break_from) 内由调用方保证不存在 "\n\n"；窗口起点向下对齐
    // char boundary（只会扩大窗口）。全扫语义传 0。
    let break_from = floor_char_boundary(text, break_from.min(text.len()));
    let last_break = text[break_from..].rfind("\n\n").map(|idx| idx + break_from);

    if let Some(last_break) = last_break {
        let stable = &text[..last_break + 2];
        let tail = &text[last_break + 2..];

        let mut blocks = Vec::new();
        for para in stable.split("\n\n") {
            let cleaned = strip_desktop_ephemeral_comments(para);
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                continue;
            }
            // 对已闭合的 Markdown 段落进行 AST 预渲染
            let nodes = crate::vcp_modules::pre_renderer::parse_markdown_to_ast(trimmed);
            let hash = HashAggregator::compute_content_hash(trimmed);
            blocks.push(StreamBlock::markdown(
                trimmed.to_string(),
                Some(nodes),
                hash,
            ));
        }

        let blocks = extract_inline_buttons(blocks);
        (blocks, tail)
    } else {
        // 全程没有 \n\n，直接以 tail 形式返回
        (Vec::new(), text)
    }
}

/// 从 Markdown 块中提取内联按钮点击与 Flowlock 指令折叠
fn extract_inline_buttons(mut blocks: Vec<StreamBlock>) -> Vec<StreamBlock> {
    let mut result = Vec::new();

    for block in blocks.drain(..) {
        match block {
            StreamBlock::Markdown { content, nodes, .. } => {
                let has_button = content.contains("[[点击按钮:");
                let has_flowlock = content.len() >= 14 && FLOWLOCK_DIRECTIVE.is_match(&content);
                if !has_button && !has_flowlock {
                    let hash = HashAggregator::compute_content_hash(&content);
                    result.push(StreamBlock::markdown(content, nodes, hash));
                    continue;
                }

                let code_spans = collect_inline_code_spans(&content);
                let in_code_span = |pos: usize| code_spans.iter().any(|&(s, e)| pos >= s && pos < e);
                let mut hits: Vec<(usize, usize, bool, String)> = Vec::new();
                if has_button {
                    for cap in BUTTON_CLICK.captures_iter(&content) {
                        if let (Some(m), Some(btn)) = (cap.get(0), cap.get(1)) {
                            if !in_code_span(m.start()) {
                                hits.push((
                                    m.start(),
                                    m.end(),
                                    true,
                                    btn.as_str().trim().to_string(),
                                ));
                            }
                        }
                    }
                }
                if has_flowlock {
                    for cap in FLOWLOCK_DIRECTIVE.captures_iter(&content) {
                        if let (Some(m), Some(dir)) = (cap.get(0), cap.get(1)) {
                            if !in_code_span(m.start()) {
                                hits.push((
                                    m.start(),
                                    m.end(),
                                    false,
                                    dir.as_str().trim().to_string(),
                                ));
                            }
                        }
                    }
                }
                if hits.is_empty() {
                    let hash = HashAggregator::compute_content_hash(&content);
                    result.push(StreamBlock::markdown(content, nodes, hash));
                    continue;
                }
                hits.sort_by_key(|h| h.0);

                let mut last_end = 0;
                for (start, end, is_button, inner) in hits {
                    if start < last_end {
                        continue;
                    }
                    if start > last_end {
                        let before = content[last_end..start].trim().to_string();
                        if !before.is_empty() {
                            let before_nodes =
                                crate::vcp_modules::pre_renderer::parse_markdown_to_ast(&before);
                            let hash = HashAggregator::compute_content_hash(&before);
                            result.push(StreamBlock::markdown(before, Some(before_nodes), hash));
                        }
                    }
                    if is_button {
                        let hash = HashAggregator::compute_content_hash(&inner);
                        result.push(StreamBlock::button_click(inner, hash));
                    } else {
                        let summary = summarize_flowlock(&inner);
                        let hash =
                            HashAggregator::compute_content_hash(&format!("flowlock:{inner}"));
                        result.push(StreamBlock::DesktopFold {
                            kind: "flowlock".to_string(),
                            title: "心流指令".to_string(),
                            summary,
                            content: inner,
                            is_complete: true,
                            hash,
                        });
                    }
                    last_end = end;
                }

                if last_end < content.len() {
                    let after = content[last_end..].trim().to_string();
                    if !after.is_empty() {
                        let after_nodes =
                            crate::vcp_modules::pre_renderer::parse_markdown_to_ast(&after);
                        let hash = HashAggregator::compute_content_hash(&after);
                        result.push(StreamBlock::markdown(after, Some(after_nodes), hash));
                    }
                }
            }
            other => result.push(other),
        }
    }

    result
}

fn parse_tool_result(content: &str) -> (String, String, Vec<ToolResultDetail>, String) {
    crate::vcp_modules::content_parser::parse_tool_result(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_speech_and_display_share_the_scanner_without_copying_the_tail() {
        let raw = "首段。\n\n<think>隐私</think>\n正文不断增长。\n\n```text\ncode\n```\n尾部";
        let mut display = StreamBlockParser::new();
        let mut speech = StreamBlockParser::new();
        let mut borrowed = StreamBlockParser::new();
        for (offset, ch) in raw.char_indices() {
            let text = &raw[..offset + ch.len_utf8()];
            let (display_blocks, display_tail, display_type) = display.process(text);
            let speech_blocks = speech.process_stable(text);
            let (borrowed_blocks, borrowed_tail, borrowed_type) = borrowed.process_borrowed(text);
            assert_eq!(
                serde_json::to_value(&speech_blocks).unwrap(),
                serde_json::to_value(&display_blocks).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&borrowed_blocks).unwrap(),
                serde_json::to_value(&display_blocks).unwrap()
            );
            assert_eq!(borrowed_tail, display_tail);
            assert_eq!(borrowed_type, display_type);
            assert_eq!(speech.tail_start(), display.tail_start());
            if !borrowed_tail.is_empty() {
                assert_eq!(
                    borrowed_tail.as_ptr(),
                    text[borrowed.tail_start()..].as_ptr()
                );
            }
        }
        let (blocks, terminal) = speech.finish_for_speech(raw);
        assert!(blocks.is_empty());
        assert_eq!(terminal.unwrap().content.trim(), "尾部");
    }

    fn tool_request(inner: &str) -> String {
        format!("<<<[TOOL_REQUEST]>>>\n{inner}\n<<<[END_TOOL_REQUEST]>>>")
    }

    fn strip_hash(value: &mut serde_json::Value) {
        if let serde_json::Value::Object(map) = value {
            map.remove("hash");
        }
    }

    fn assert_full_and_stream_match(raw: &str) {
        let full_blocks = crate::vcp_modules::content_parser::parse_content(raw);
        let full = full_blocks
            .iter()
            .find(|block| {
                !matches!(
                    block,
                    crate::vcp_modules::content_parser::ContentBlock::Markdown { .. }
                )
            })
            .expect("full parser should produce a semantic block");

        let mut parser = StreamBlockParser::new();
        let stream_blocks = parser.finalize(raw);
        let stream = stream_blocks
            .iter()
            .find(|block| !matches!(block, StreamBlock::Markdown { .. }))
            .expect("stream parser should produce a semantic block");

        let mut full_json = serde_json::to_value(full).expect("serialize full block");
        let mut stream_json = serde_json::to_value(stream).expect("serialize stream block");
        strip_hash(&mut full_json);
        strip_hash(&mut stream_json);
        assert_eq!(full_json, stream_json);
    }

    #[test]
    fn jev_stream_precipitates_once_and_matches_full_content() {
        let inner = "tool_name:「始」Example「末」\n\
            content:「始ESCAPE」JEV:「始」'示例'「末」\n\
            <<<[END_TOOL_REQUEST]>>>\n「末ESCAPE」\n\
            JEV:「始」使用 &#039;B站获取&#039; 查询 {视频}「末」";
        let request = tool_request(inner);
        let raw = format!("{request}\n后文");
        let mut parser = StreamBlockParser::new();
        let mut stable = Vec::new();
        let mut tail = String::new();
        for (index, ch) in raw.char_indices() {
            let end = index + ch.len_utf8();
            let (blocks, remaining, _) = parser.process(&raw[..end]);
            stable.extend(blocks);
            tail = remaining;
            let count = stable
                .iter()
                .filter(|block| matches!(block, StreamBlock::JevToolUse { .. }))
                .count();
            assert_eq!(
                count,
                usize::from(end >= request.len()),
                "prefix length {end}"
            );
        }
        assert!(tail.contains("后文"));
        let full = crate::vcp_modules::content_parser::parse_content(&request);
        let full = full
            .iter()
            .find(|block| {
                matches!(
                    block,
                    crate::vcp_modules::content_parser::ContentBlock::JevToolUse { .. }
                )
            })
            .unwrap();
        let stream = stable
            .iter()
            .find(|block| matches!(block, StreamBlock::JevToolUse { .. }))
            .unwrap();
        let mut full_json = serde_json::to_value(full).unwrap();
        let mut stream_json = serde_json::to_value(stream).unwrap();
        full_json.as_object_mut().unwrap().remove("is_complete");
        strip_hash(&mut full_json);
        strip_hash(&mut stream_json);
        assert_eq!(stream_json, full_json);
        assert_eq!(stream_json["tool_name"], "B站获取");

        let partial = &request[..request
            .find("\n<<<[END_TOOL_REQUEST]>>>\n「末ESCAPE」")
            .unwrap()];
        let stopped = StreamBlockParser::new().finalize(partial);
        assert!(
            matches!(stopped.as_slice(), [StreamBlock::Markdown { content, .. }] if content == partial)
        );
    }

    #[test]
    fn test_streaming_typewriter_incremental_precipitation() {
        let mut parser = StreamBlockParser::new();
        let padding = "这里是一段用来填充文本长度以达到测试新设定之八百字节双换行沉淀阈值物理条件的垫片数据。".repeat(10);

        // 模拟第 1 帧：输出到代码块开头，未闭合
        let frame_1 = format!(
            "{}### 维度二：代码高亮\n\n测试流式传输未闭合时：\n\n```rust",
            padding
        );
        let (blocks_1, tail_1, tail_type_1) = parser.process(&frame_1);
        // 应该成功沉淀出前面的两个 Markdown 块（因 \n\n 物理分段），且 tail 只包含 ```rust
        assert_eq!(blocks_1.len(), 2);
        assert_eq!(tail_1, "```rust");
        assert_eq!(tail_type_1, Some(BlockType::CodeFence));

        // 模拟第 2 帧：代码块流式增量增长，仍未闭合
        let frame_2 = format!(
            "{}### 维度二：代码高亮\n\n测试流式传输未闭合时：\n\n```rust\nuse tokio;\n",
            padding
        );
        let (blocks_2, tail_2, tail_type_2) = parser.process(&frame_2);
        // 应该没有任何新的 blocks（因为前段已经沉淀，后段未闭合），且 tail 应该是增量代码块且去掉了前段
        assert_eq!(blocks_2.len(), 0);
        assert_eq!(tail_2, "```rust\nuse tokio;\n");
        assert_eq!(tail_type_2, Some(BlockType::CodeFence));

        // 模拟第 3 帧：流式代码块闭合
        let frame_3 = format!(
            "{}### 维度二：代码高亮\n\n测试流式传输未闭合时：\n\n```rust\nuse tokio;\n```",
            padding
        );
        let (blocks_3, tail_3, tail_type_3) = parser.process(&frame_3);
        // 应该成功闭合代码块并将其沉淀，且 tail 为空
        assert_eq!(blocks_3.len(), 1);
        assert!(tail_3.is_empty());
        assert_eq!(tail_type_3, None);
    }

    #[test]
    fn nested_inner_fence_does_not_close_html_fence_early() {
        // 外层 4 反引号、内层 3 反引号：内层不闭合外层（结束配对按反引号数动态计数）
        let raw = "````html\n<div>\n```js\nconsole.log(1)\n```\n</div>\n````\n\ndone";
        let mut parser = StreamBlockParser::new();
        let blocks = parser.finalize(raw);
        let preview = blocks
            .iter()
            .find(|b| matches!(b, StreamBlock::HtmlPreview { .. }))
            .expect("nested html fence should precipitate as one HtmlPreview");
        let StreamBlock::HtmlPreview { content, .. } = preview else {
            unreachable!()
        };
        assert_eq!(content, "<div>\n```js\nconsole.log(1)\n```\n</div>\n");
    }

    #[test]
    fn full_and_stream_wires_match_for_html_and_daily_notes() {
        assert_full_and_stream_match("前文\n\n```html\n<div class=\"card\">hi</div>\n```\n\n后文");
        let create = tool_request(
            "tool_name:「始」DailyNote「末」\n\
             command:「始」create「末」\n\
             maid:「始」Sakura「末」\n\
             valet:「始」Sebastian「末」\n\
             Date:「始」2026-08-10「末」\n\
             fileName:「始」Log「末」\n\
             folder:「始」daily「末」\n\
             Content:「始」**done**「末」\n\
             Tag:「始」mobile「末」",
        );
        let update = tool_request(
            "tool_name:「始」DailyNote「末」\n\
             target:「始」old「末」\n\
             replace:「始」new「末」",
        );
        let legacy =
            "<<<DailyNoteStart>>>\nMaid: Sakura\nDate: 2026-08-10\nContent: legacy\n<<<DailyNoteEnd>>>";

        assert_full_and_stream_match(&create);
        assert_full_and_stream_match(&update);
        assert_full_and_stream_match(legacy);
    }

    #[test]
    fn unclosed_html_container_keeps_its_type_through_finalize() {
        let raw = "<div class=\"card\">\n\n<section>one";
        let mut parser = StreamBlockParser::new();
        let (blocks, tail, tail_type) = parser.process(raw);
        assert!(blocks.is_empty());
        assert_eq!(tail, raw);
        assert_eq!(tail_type, Some(BlockType::HtmlContainer));

        let mut final_parser = StreamBlockParser::new();
        let final_blocks = final_parser.finalize(raw);
        assert!(matches!(
            final_blocks.as_slice(),
            [StreamBlock::Markdown {
                content,
                nodes: Some(nodes),
                ..
            }] if content == raw
                && matches!(
                    nodes.as_slice(),
                    [MarkdownNode::RawHtml {
                        content: raw_content,
                        hash: Some(_),
                    }] if raw_content == raw
                )
        ));
    }

    #[test]
    fn daily_note_escape_streaming_and_unclosed_finalize() {
        let frame_1 = "<<<[TOOL_REQUEST]>>>\ntool_name:「始」DailyNote「末」";
        let frame_2 = "<<<[TOOL_REQUEST]>>>\n\
                       tool_name:「始」DailyNote「末」\n\
                       command:「始」create「末」\n\
                       Content:{始ESCAPE}before\n\
                       <<<[END_TOOL_REQUEST]>>>\n\
                       after";
        let frame_3 = format!("{frame_2}{{末ESCAPE}}\n<<<[END_TOOL_REQUEST]>>>");

        let mut parser = StreamBlockParser::new();
        let (blocks_1, tail_1, _) = parser.process(frame_1);
        assert!(blocks_1.is_empty());
        assert!(tail_1.starts_with("<<<[TOOL_REQUEST]>>>"));

        let (blocks_2, tail_2, _) = parser.process(frame_2);
        assert!(blocks_2.is_empty());
        assert!(tail_2.contains("after"));

        let (blocks_3, tail_3, _) = parser.process(&frame_3);
        assert!(tail_3.is_empty());
        assert!(matches!(
            blocks_3.as_slice(),
            [StreamBlock::Diary { content, .. }]
                if content.contains("<<<[END_TOOL_REQUEST]>>>") && content.ends_with("after")
        ));

        // Update with escaped end marker does not close early.
        let update_raw = tool_request(
            "tool_name:{始}DailyNote{末}\n\
             command:{始}update{末}\n\
             target:{始ESCAPE}old\n<<<[END_TOOL_REQUEST]>>>\ntext{末ESCAPE}\n\
             replace:{始}new{末}",
        );
        let blocks = StreamBlockParser::new().finalize(&update_raw);
        assert!(matches!(
            blocks.as_slice(),
            [StreamBlock::DiaryUpdate { target, replace, .. }]
                if target.contains("<<<[END_TOOL_REQUEST]>>>") && replace == "new"
        ));

        // Unclosed escape request preserves raw markdown on finalize.
        let unclosed = "<<<[TOOL_REQUEST]>>>\n\
                        tool_name:「始」DailyNote「末」\n\
                        command:「始」create「末」\n\
                        Content:{始ESCAPE}unfinished";
        let blocks = StreamBlockParser::new().finalize(unclosed);
        assert!(matches!(
            blocks.as_slice(),
            [StreamBlock::Markdown { content, .. }] if content == unclosed.trim()
        ));
    }

    #[test]
    fn pending_block_bookmark_growth_and_close_invalidation() {
        let full = "intro para\n\n```rust\nfn main() {\n    let x = 1;\n}\n```\n\noutro";
        let mut incremental = StreamBlockParser::new();
        let mut inc_blocks = Vec::new();
        let mut fed = String::new();
        let mut seen_unclosed = false;
        while fed.len() < full.len() {
            let end = (fed.len() + 7).min(full.len());
            fed.push_str(&full[fed.len()..end]);
            let (blocks, tail, tail_type) = incremental.process(&fed);
            inc_blocks.extend(blocks);
            if tail_type == Some(BlockType::CodeFence) {
                seen_unclosed = true;
                assert!(tail.starts_with('`'), "tail 必须起自围栏起始标记: {tail:?}");
            }
        }
        assert!(seen_unclosed, "增长过程必须经历未闭合 CodeFence 阶段");
        inc_blocks.extend(incremental.finalize(full));

        let mut oneshot = StreamBlockParser::new();
        let mut one_blocks = oneshot.process(full).0;
        one_blocks.extend(oneshot.finalize(full));
        assert_eq!(format!("{:?}", inc_blocks), format!("{:?}", one_blocks));

        // Closing a block invalidates its bookmark and keeps idle frames quiet.
        let mut parser = StreamBlockParser::new();
        let part1 = "```js\nlet a = 1;";
        let (_, tail, tail_type) = parser.process(part1);
        assert_eq!(tail_type, Some(BlockType::CodeFence));
        assert_eq!(tail, part1);
        assert!(parser.pending_block.is_some());

        let mut text = part1.to_string();
        text.push_str("\n```\n\n```py\nprint(1)\n```");
        let (blocks, tail, tail_type) = parser.process(&text);
        assert_eq!(blocks.len(), 2);
        assert!(tail.is_empty());
        assert_eq!(tail_type, None);
        assert!(parser.pending_block.is_none());

        let (blocks2, tail2, tail_type2) = parser.process(&text);
        assert!(blocks2.is_empty());
        assert!(tail2.is_empty());
        assert_eq!(tail_type2, None);
    }

    #[test]
    fn guidance_streaming_close_and_unclosed_eof() {
        let full = " \t<VOICE_GUIDANCE>\n自然清亮\n</voice_guidance>\n[轻笑]你好。";
        let mut parser = StreamBlockParser::new();
        let mut text = String::new();
        let mut completed = Vec::new();
        for ch in full.chars() {
            text.push(ch);
            let (blocks, tail, tail_type) = parser.process(&text);
            if tail_type == Some(BlockType::VoiceGuidance) {
                assert!(tail.starts_with(" \t<VOICE_GUIDANCE>"));
            }
            completed.extend(blocks);
        }
        completed.extend(parser.finalize(full));
        assert!(
            matches!(completed.first(), Some(StreamBlock::VoiceGuidance {
            content, is_complete: true, ..
        }) if content == "自然清亮")
        );
        assert!(
            matches!(completed.last(), Some(StreamBlock::Markdown { content, .. }) if content == "[轻笑]你好。")
        );
        assert_eq!(
            completed
                .iter()
                .filter(|block| matches!(block, StreamBlock::VoiceGuidance { .. }))
                .count(),
            1
        );

        let closed = "<voice_guidance>\n自然\n</voice_guidance>";
        assert!(matches!(StreamBlockParser::new().process(closed).0.as_slice(),
            [StreamBlock::VoiceGuidance { content, is_complete: true, .. }] if content == "自然"));
        let unclosed = "<voice_guidance>\n自然";
        let mut parser = StreamBlockParser::new();
        let (active, tail, tail_type) = parser.process(unclosed);
        assert!(active.is_empty());
        assert_eq!(tail, unclosed);
        assert_eq!(tail_type, Some(BlockType::VoiceGuidance));
        assert!(
            matches!(parser.finalize(unclosed).as_slice(), [StreamBlock::Markdown {
            content, ..
        }] if content == unclosed)
        );
        let mut parser = StreamBlockParser::new();
        assert_eq!(parser.process("<").1, "<");
        assert!(
            matches!(parser.finalize("<").as_slice(), [StreamBlock::Markdown { content, .. }] if content == "<")
        );
    }

    #[test]
    fn guidance_scope_survives_precipitated_markdown_and_opaque_blocks() {
        let guidance = "<voice_guidance>\n示例\n</voice_guidance>\n";
        for example in [
            format!("\n{guidance}"),
            format!("正文\n{guidance}"),
            format!("正文\n\n{guidance}"),
            format!("<think>分析</think>{guidance}"),
            format!("<think>分析</think>\n{guidance}"),
            format!("\u{3000}{guidance}"),
            format!("~~~text\n先前段落\n\n{guidance}~~~\n"),
            format!("```text\n先前段落\n\n{guidance}```\n"),
            format!("<think>\n先前段落\n\n{guidance}</think>\n"),
            format!("<<<[TOOL_REQUEST]>>>\n{guidance}<<<[END_TOOL_REQUEST]>>>\n"),
            "<<<[VOICE_GUIDANCE]>>>\n旧协议\n<<<[END_VOICE_GUIDANCE]>>>".to_string(),
        ] {
            let mut parser = StreamBlockParser::new();
            let mut text = String::new();
            let mut blocks = Vec::new();
            for line in example.split_inclusive('\n') {
                text.push_str(line);
                blocks.extend(parser.process(&text).0);
            }
            blocks.extend(parser.finalize(&text));
            assert!(
                !blocks
                    .iter()
                    .any(|block| matches!(block, StreamBlock::VoiceGuidance { .. })),
                "{example}"
            );
        }
    }

    #[test]
    fn speech_terminal_unwraps_unclosed_tail_while_keeping_closed_blocks() {
        for (raw, expected, block_type) in [
            ("末尾普通正文", "末尾普通正文", None),
            (
                "<voice_guidance>\n没有闭合但需要补读",
                "\n没有闭合但需要补读",
                Some(BlockType::VoiceGuidance),
            ),
            (
                "<think>需要保留的内容",
                "需要保留的内容",
                Some(BlockType::Think),
            ),
            (
                "[--- VCP元思考链 ---]\n需要保留的内容",
                "\n需要保留的内容",
                Some(BlockType::Thought),
            ),
            (
                "<<<[TOOL_REQUEST]>>>\n正文内容",
                "\n正文内容",
                Some(BlockType::Tool),
            ),
            (
                "~~~text\n正文内容",
                "\n正文内容",
                Some(BlockType::CodeFence),
            ),
            ("```rust", "", Some(BlockType::CodeFence)),
            ("<div>正文内容", "正文内容", Some(BlockType::HtmlContainer)),
            ("<style>正文内容", "正文内容", Some(BlockType::Style)),
            (
                "<!doctype html>\n<html>正文内容",
                "\n<html>正文内容",
                Some(BlockType::HtmlDoc),
            ),
        ] {
            let mut parser = StreamBlockParser::new();
            let (stable, _, _) = parser.process(raw);
            assert!(stable.is_empty(), "{raw}");
            let (stable, terminal) = parser.finish_for_speech(raw);
            assert!(stable.is_empty(), "{raw}");
            let terminal = terminal.expect("remaining content");
            assert_eq!(terminal.content, expected, "{raw}");
            assert_eq!(terminal.unclosed_block, block_type, "{raw}");
            let (stable, terminal) = parser.finish_for_speech(raw);
            assert!(stable.is_empty());
            assert!(terminal.is_none(), "terminal must be consumed once: {raw}");
        }

        let mixed = "<voice_guidance>轻声</voice_guidance>\n开头正文。\n\n<think>终态正文";
        let (stable, terminal) = StreamBlockParser::new().finish_for_speech(mixed);
        assert!(
            matches!(stable.as_slice(), [StreamBlock::VoiceGuidance { .. }, StreamBlock::Markdown { content, .. }]
            if content == "开头正文。")
        );
        let terminal = terminal.unwrap();
        assert_eq!(terminal.content, "终态正文");
        assert_eq!(terminal.unclosed_block, Some(BlockType::Think));
    }

    #[test]
    fn tilde_fence_bookmark_matches_complete_input_with_mixed_inner_fences() {
        let full = "  ~~~~text\r\nbody\n```\n~~~\n    ~~~~\n  ~~~~~\n\n正文";
        let mut incremental = StreamBlockParser::new();
        let mut blocks = Vec::new();
        let mut fed = String::new();
        for chunk in [
            "  ~~",
            "~~te",
            "xt\r\nbody\n```\n",
            "~~~\n    ~~~~\n  ~~",
            "~~~\n\n正文",
        ] {
            fed.push_str(chunk);
            blocks.extend(incremental.process(&fed).0);
        }
        assert_eq!(fed, full);
        blocks.extend(incremental.finalize(full));
        let one_shot = StreamBlockParser::new().finalize(full);
        assert_eq!(
            serde_json::to_value(blocks).unwrap(),
            serde_json::to_value(one_shot).unwrap()
        );
    }

    #[test]
    fn tool_batch_streams_incrementally_and_matches_final_content_parser() {
        let batch_id = "2026-11-28T00:00:00.123+08:00";
        let raw = format!(
            "开始\n\n<<<[VCP_TOOL_BATCH_START:{batch_id}]>>>\n[[VCP调用结果信息汇总:\n- 工具名称: ReadFile\n- 执行状态: 成功\n- 返回内容: line1\n<<<[TOOL_REQUEST]>>>\nVCP调用结果结束]]\n[本轮工具调用摘要:]\nReadFile 调用成功\n[本轮工具调用摘要结束]\n<<<[VCP_TOOL_BATCH_END:{batch_id}]>>>\n\n结束正文"
        );
        let mut parser = StreamBlockParser::new();
        let mut streamed = Vec::new();
        let mut fed = String::new();
        for ch in raw.chars() {
            fed.push(ch);
            if fed.len().is_multiple_of(11) {
                streamed.extend(parser.process(&fed).0);
            }
        }
        streamed.extend(parser.finalize(&fed));

        assert!(streamed.iter().any(
            |b| matches!(b, StreamBlock::ToolResult { tool_name, .. } if tool_name == "ReadFile")
        ));
        assert!(streamed
            .iter()
            .any(|b| matches!(b, StreamBlock::ToolCallSummary { items, .. } if items.len() == 1)));
        assert!(!streamed
            .iter()
            .any(|b| matches!(b, StreamBlock::Tool { .. })));
        assert!(
            matches!(streamed.last(), Some(StreamBlock::Markdown { content, .. }) if content == "结束正文")
        );

        let mut speech_parser = StreamBlockParser::new();
        let truncated =
            "<<<[VCP_TOOL_BATCH_START:2026-11-28T00:00:00.999+08:00]>>>\n秘钥原文不应朗读";
        let (_, terminal) = speech_parser.finish_for_speech(truncated);
        assert_eq!(terminal.unwrap().unclosed_block, Some(BlockType::ToolBatch));
    }
}
