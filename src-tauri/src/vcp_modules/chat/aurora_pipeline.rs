use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::vcp_modules::chat::ast_diff::{
    diff_ast_streaming, prime_stream_code_highlighter, render_stream_snapshot, AstMutation,
};
use crate::vcp_modules::content_parser::BlockType;
use crate::vcp_modules::pre_renderer::code_highlighter::IncrementalCodeHighlighter;
use crate::vcp_modules::pre_renderer::markdown_ast::MarkdownNode;
use crate::vcp_modules::stream_block_parser::{
    speculative_thought_tail, speculative_voice_guidance_tail, StreamBlock, StreamBlockParser,
};

/// 推测渲染的 tail 字节上限：超过此阈值跳过 AST 解析，降级为纯文本尾部。
///
/// 取值依据（perf profile 基准，见 benches/ast_tail_bench.rs，约等于发布版热路径速度）：
/// - 代码围栏 tail 走 `code_fence_tail_nodes` 快速路径，每帧成本 O(Δ)（增量高亮补丁），
///   已豁免本上限。
/// - 协议块（Tool/ToolResult/ToolCallSummary）tail 封印为 plaintext 代码节点走同一增量
///   路径，且工具结果必定闭合到达、不存在长期未闭合 tail，已豁免本上限。
/// - 思维链与语音指导 tail 走各自外壳 + 纯文本增量投影（Plain 模式），不做 md AST 解析，
///   与本上限无关。
/// - RawHtml 容器 tail 走 html5ever 树权威 PatchRawHtml 路径（冻结段 + 活跃子树），
///   IPC/前端均 O(增量)，已豁免本上限。
/// - 因此本上限如今只兜底仍是 O(tail)/帧 全量重解析的通用 Markdown tail：
///   正常流中段落会随空行沉淀为 stable 块，tail 难以涨大；64KB 纯属「模型输出永不换行
///   的巨型段落」病理防呆，避免最坏帧在低端机上失控。
const MAX_SPECULATIVE_TAIL_AST_BYTES: usize = 65536;

/// 单进程内单调递增的 Aurora 流身份。一个 `AuroraBuffer` 对应一条独立序列域；
/// 暖接续会创建新 buffer，因此不能继续沿用上一条流的 frameSeq 比较基线。
static NEXT_AURORA_STREAM_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailFrame {
    pub stream_id: u64,
    pub epoch: u64,
    pub revision: u64,
    pub frame_seq: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reset: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Vec<MarkdownNode>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutations: Vec<AstMutation>,
}

#[derive(Debug, Serialize, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuroraUpdateKind {
    Delta,
    Snapshot,
}

#[derive(Debug, Serialize, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TailRenderMode {
    Ast,
    Plain,
}

#[derive(Debug, Serialize, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TailBlockType {
    Markdown,
    HtmlPreview,
    Thought,
    VoiceGuidance,
}

#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StableAppend {
    pub base_count: usize,
    pub blocks: Vec<StreamBlock>,
}

#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TailTextOp {
    Append {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[serde(rename = "previousHash")]
        previous_hash: Option<String>,
        content: String,
        hash: String,
        mode: TailRenderMode,
        #[serde(rename = "blockType")]
        block_type: TailBlockType,
        #[serde(rename = "thoughtTheme", skip_serializing_if = "Option::is_none")]
        thought_theme: Option<String>,
    },
    Replace {
        content: String,
        hash: String,
        mode: TailRenderMode,
        #[serde(rename = "blockType")]
        block_type: TailBlockType,
        #[serde(rename = "thoughtTheme", skip_serializing_if = "Option::is_none")]
        thought_theme: Option<String>,
    },
    Clear,
}

/// Aurora 语义沉淀更新，由 Rust 流式管道推送到前端
/// 采用稀疏序列化：只在字段有变化时才包含在 JSON 中，减少 IPC payload
#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuroraUpdate {
    pub kind: AuroraUpdateKind,
    /// 整条 Aurora 更新所属的流身份；非流式单次响应没有该字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<u64>,
    /// Snapshot 中完整覆盖的已沉淀语义块。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stable_blocks: Option<Vec<StreamBlock>>,
    /// Delta 中从 `base_count` 开始追加的新稳定块。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stable_append: Option<StableAppend>,
    /// Snapshot 中完整覆盖的推测 tail；AST 节点统一由 `tail_frame.snapshot` 承载。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_block: Option<StreamBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_mode: Option<TailRenderMode>,
    /// Delta 中对 tail 显示投影的操作；思维链与语音指导起始标记不进入该正文。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_op: Option<TailTextOp>,
    /// 流式 AST 单帧补丁。每个 frame 是独立发送批次，前端不得累计全历史 mutations。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_frame: Option<TailFrame>,
    /// 全量内容（仅终结事件时发送，正常流式中省略）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// 🆕 推送周期中新增的、尚未推送给前端的纯文本片段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuroraRecoverySnapshot {
    pub stable_blocks: Vec<StreamBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_block: Option<StreamBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_mode: Option<TailRenderMode>,
    pub tail_snapshot: Vec<MarkdownNode>,
}

pub struct AuroraDeliveryCommit {
    pushed_len: usize,
    pushed_stable_count: usize,
    pushed_tail_len: usize,
    pushed_tail_epoch: u64,
    pushed_tail_hash: Option<String>,
    pushed_tail_mode: Option<TailRenderMode>,
    pushed_tail_block_type: Option<TailBlockType>,
    pushed_tail_source_start: Option<usize>,
    consumes_tail_frame: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone)]
struct TailFingerprint {
    state: Sha256,
    content_len: usize,
    source_start: usize,
}

impl TailFingerprint {
    fn from_content(content: &str, source_start: usize) -> Self {
        let mut state = Sha256::new();
        state.update(content.as_bytes());
        Self {
            state,
            content_len: content.len(),
            source_start,
        }
    }

    fn with_suffix(&self, suffix: &str) -> Self {
        let mut next = self.clone();
        next.state.update(suffix.as_bytes());
        next.content_len = next.content_len.saturating_add(suffix.len());
        next
    }

    fn wire_hash(&self) -> String {
        crate::vcp_modules::infra::utils::finalize_sha256_hex(self.state.clone())
    }
}

struct TailProjection {
    fingerprint: TailFingerprint,
    mode: TailRenderMode,
    block_type: TailBlockType,
    thought_theme: Option<String>,
}

fn classify_tail_block(nodes: &[MarkdownNode]) -> TailBlockType {
    match nodes {
        [MarkdownNode::CodeBlock {
            lang: Some(lang), ..
        }] if lang.eq_ignore_ascii_case("html") || lang.eq_ignore_ascii_case("svg") => {
            TailBlockType::HtmlPreview
        }
        _ => TailBlockType::Markdown,
    }
}

/// 未闭合代码围栏 tail 的快速节点构造。
///
/// stream 层只在结束围栏缺席时把 tail 标记为 CodeFence，因此 tail 必然是
/// 「开围栏行 + 未闭合内容」：切首行取 info string 作 lang，其余原文作 code，
/// 与 pulldown 路径语义一致（内容字面保留、未闭合延伸至 EOF）。
/// hash 保持 None：tail 逐帧增长，diff 的 hash 门控必然 miss，计算只是浪费 O(n)。
fn code_fence_tail_nodes(tail: &str) -> Vec<MarkdownNode> {
    let (opener, code) = match tail.find('\n') {
        Some(nl) => (&tail[..nl], &tail[nl + 1..]),
        None => (tail, ""),
    };
    let indent = opener.bytes().take_while(|&ch| ch == b' ').count();
    let opener = opener.trim_end_matches('\r').trim_start_matches(' ');
    let marker = opener.as_bytes().first().copied().unwrap_or_default();
    let fence_len = opener.bytes().take_while(|&b| b == marker).count();
    if !matches!(marker, b'`' | b'~') || fence_len < 3 || indent > 3 {
        // 防御：stream 层已判定 CodeFence，理论上不可达；回退完整管线保持正确性
        return crate::vcp_modules::pre_renderer::parse_markdown_to_ast_streaming(tail);
    }
    // 与 pulldown 的 info string 语义严格对齐：去首尾空白，且恒为 Some（空 info 即 Some("")）
    let info = opener[fence_len..].trim();
    // 与 pulldown 的行尾规范化对齐：CRLF / 孤 CR 统一为 LF
    let mut code = if code.contains('\r') {
        code.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        code.to_string()
    };
    if indent > 0 {
        // CommonMark 围栏内容每行最多移除开围栏的缩进列数；Tab 按四列制表位展开。
        let mut unindented = String::with_capacity(code.len());
        for line in code.split_inclusive('\n') {
            let mut byte_offset = 0;
            let mut columns = 0;
            for ch in line.bytes() {
                if columns >= indent || !matches!(ch, b' ' | b'\t') {
                    break;
                }
                columns += if ch == b'\t' { 4 - columns % 4 } else { 1 };
                byte_offset += 1;
            }
            for _ in indent..columns {
                unindented.push(' ');
            }
            unindented.push_str(&line[byte_offset..]);
        }
        code = unindented;
    }
    vec![MarkdownNode::code_block(Some(info.to_string()), code)]
}

/// 序列化 rcdom 子树为 HTML 字符串。
fn serialize_html_handle(handle: &markup5ever_rcdom::Handle) -> String {
    use html5ever::serialize::{serialize, SerializeOpts, TraversalScope};
    use markup5ever_rcdom::SerializableHandle;

    let serializable: SerializableHandle = handle.clone().into();
    let mut bytes = Vec::new();
    let opts = SerializeOpts {
        // 默认 ChildrenOnly 只会得到 innerHTML；IncludeNode 才包含节点自身标签
        traversal_scope: TraversalScope::IncludeNode,
        ..SerializeOpts::default()
    };
    serialize(&mut bytes, &serializable, opts).expect("html5ever serialize into Vec is infallible");
    String::from_utf8(bytes).unwrap_or_default()
}

/// HtmlContainer tail 的一帧 patch 切片。
struct HtmlTailPatch {
    /// 新闭合定型的内层子节点序列化 HTML（按序拼接）；种子帧恒为空串。
    frozen_html: String,
    /// 种子帧：最外层元素整棵序列化（含已冻结子节点）；稳态帧：当前活跃的
    /// 最内层最后一个子节点（或空串 = 最外层尚无子节点）。
    live_html: String,
    /// 切分后已冻结的内层子节点总数（前端校验/种子帧基线用）。
    frozen_total: usize,
    /// 种子帧：前端应整体重建容器内容并以 frozen_total 建立冻结基线。
    seed: bool,
}

/// HtmlContainer tail 的「树权威」切分：用 html5ever（与浏览器同套 HTML5 解析算法）
/// 做 fragment 解析。持续存在的 HtmlContainer tail 恒为「单个未闭合最外层元素」
/// （最外层一旦闭合，StreamBlockParser 就会把它沉淀为 stable 块），因此冻结域 =
/// 最外层元素的子节点列表：开放元素链（含 adoption agency / foster parenting 的
/// 全部作用域）必然挂在最后一个子节点上，除它之外全部闭合定型。
///
/// `state` 为此前已下发的冻结数（None = 种子帧）。返回 None 表示根结构异常
/// （多根节点等病理形态，如 table foster parenting），调用方应回退种子帧全量下发。
///
/// 代价说明：每帧对 tail 全量 parse 一次（O(tail)，native 速度）；IPC 与前端 parse
/// 均为 O(增量)。tail 只追加 => 冻结总数单调不减。
fn html_tail_patch_parts(tail: &str, state: Option<usize>) -> Option<HtmlTailPatch> {
    use html5ever::driver::{parse_fragment, ParseOpts};
    use html5ever::tendril::TendrilSink;
    use markup5ever_rcdom::{NodeData, RcDom};

    let dom = parse_fragment(
        RcDom::default(),
        ParseOpts::default(),
        // QualName / ns! / local_name! 经 html5ever 的 markup5ever 重导出，
        // 版本随 html5ever 联动，无需单独 pin markup5ever。
        html5ever::QualName::new(None, html5ever::ns!(html), html5ever::local_name!("div")),
        Vec::new(),
        false,
    )
    .one(tail);

    // parse_fragment 的 rcdom 结构：document → <html> 包裹元素 → fragment 根级子节点
    let root = dom.document.children.borrow().first().cloned()?;
    let root_children = root.children.borrow();
    if root_children.len() != 1 {
        return None;
    }
    let outer = root_children[0].clone();
    if !matches!(outer.data, NodeData::Element { .. }) {
        return None;
    }
    drop(root_children);

    let children = outer.children.borrow();
    let total_frozen = children.len().saturating_sub(1);
    match state {
        Some(already) if already <= total_frozen => {
            let frozen_html = children[already..total_frozen]
                .iter()
                .map(serialize_html_handle)
                .collect();
            let live_html = children
                .last()
                .map(serialize_html_handle)
                .unwrap_or_default();
            Some(HtmlTailPatch {
                frozen_html,
                live_html,
                frozen_total: total_frozen,
                seed: false,
            })
        }
        // 种子帧（含 already > total_frozen 的防御性重播种，理论上不可达）
        _ => Some(HtmlTailPatch {
            frozen_html: String::new(),
            live_html: serialize_html_handle(&outer),
            frozen_total: total_frozen,
            seed: true,
        }),
    }
}

/// Aurora 语义沉淀缓冲区
/// 职责：用轻量块解析器识别已闭合/未闭合块，前端增量接收
pub struct AuroraBuffer {
    pub stream_id: u64,
    pub full_text: String,
    pub stable_blocks: Vec<StreamBlock>,
    pub tail_content: String,
    tail_projection: Option<TailProjection>,
    /// 🆕 上一帧的 tail AST 缓存，用于做增量 Diff 对比
    pub prev_tail_ast: Vec<MarkdownNode>,
    /// 🆕 待发送的增量 AST 突变指令暂存池，防抖丢帧时防止中间差异丢失
    pub pending_mutations: Vec<AstMutation>,
    code_highlighter: IncrementalCodeHighlighter,
    pub tail_epoch: u64,
    pub tail_revision: u64,
    pub tail_reset_pending: bool,
    pub tail_frame_seq: u64,
    /// 🆕 记录已被消费并发送的 full_text 长度，用于计算增量 chunk
    pub pushed_len: usize,
    pushed_stable_count: usize,
    pushed_tail_len: usize,
    pushed_tail_epoch: u64,
    pushed_tail_hash: Option<String>,
    pushed_tail_mode: Option<TailRenderMode>,
    pushed_tail_block_type: Option<TailBlockType>,
    pushed_tail_source_start: Option<usize>,
    /// HtmlContainer tail 的冻结前沿：已下发过的「闭合根级子节点」数量。
    /// None = 下一帧需作为种子帧（全量冻结段 + 活跃子树）下发。
    html_tail_frozen_count: Option<usize>,
    parser: StreamBlockParser,
    is_finishing: bool,
}

impl AuroraBuffer {
    pub fn new() -> Self {
        Self::with_stream_id(NEXT_AURORA_STREAM_ID.fetch_add(1, Ordering::Relaxed))
    }

    fn with_stream_id(stream_id: u64) -> Self {
        Self {
            stream_id,
            full_text: String::new(),
            stable_blocks: Vec::new(),
            tail_content: String::new(),
            tail_projection: None,
            prev_tail_ast: Vec::new(),
            pending_mutations: Vec::new(),
            code_highlighter: IncrementalCodeHighlighter::default(),
            tail_epoch: 0,
            tail_revision: 0,
            tail_reset_pending: false,
            tail_frame_seq: 0,
            pushed_len: 0,
            pushed_stable_count: 0,
            pushed_tail_len: 0,
            pushed_tail_epoch: 0,
            pushed_tail_hash: None,
            pushed_tail_mode: None,
            pushed_tail_block_type: None,
            pushed_tail_source_start: None,
            html_tail_frozen_count: None,
            parser: StreamBlockParser::new(),
            is_finishing: false,
        }
    }

    /// 将新的文本块追加到全文
    pub fn append_chunk(&mut self, chunk: &str) {
        self.full_text.push_str(chunk);
    }

    /// 🆕 提取自上次推送以来累积消费的新增字符
    #[allow(dead_code)]
    pub fn take_chunk(&mut self) -> Option<String> {
        let current_len = self.full_text.len();
        if current_len > self.pushed_len {
            let chunk = self.full_text[self.pushed_len..current_len].to_string();
            self.pushed_len = current_len;
            Some(chunk)
        } else {
            None
        }
    }

    fn current_tail_metadata(&self) -> (Option<String>, Option<TailRenderMode>) {
        self.tail_projection
            .as_ref()
            .map_or((None, None), |projection| {
                (
                    Some(projection.fingerprint.wire_hash()),
                    Some(projection.mode),
                )
            })
    }

    fn current_tail_wire_block(&self) -> Option<StreamBlock> {
        let projection = self.tail_projection.as_ref()?;
        let content = self.tail_content.clone();
        let hash = projection.fingerprint.wire_hash();
        Some(match projection.block_type {
            TailBlockType::Markdown => StreamBlock::markdown(content, None, hash),
            TailBlockType::HtmlPreview => StreamBlock::HtmlPreview {
                content,
                highlighted_content: None,
                hash,
            },
            TailBlockType::Thought => StreamBlock::thought(
                projection
                    .thought_theme
                    .clone()
                    .unwrap_or_else(|| "思维链".to_string()),
                content,
                false,
                None,
                hash,
            ),
            TailBlockType::VoiceGuidance => StreamBlock::VoiceGuidance {
                content,
                is_complete: false,
                hash,
            },
        })
    }

    fn current_tail_source_start(&self) -> Option<usize> {
        self.tail_projection
            .as_ref()
            .map(|projection| projection.fingerprint.source_start)
    }

    fn next_tail_fingerprint(&self, new_tail: &str, source_start: usize) -> TailFingerprint {
        let Some(projection) = self.tail_projection.as_ref() else {
            return TailFingerprint::from_content(new_tail, source_start);
        };
        let previous = &projection.fingerprint;
        if previous.source_start != source_start
            || previous.content_len != self.tail_content.len()
            || previous.content_len > new_tail.len()
        {
            return TailFingerprint::from_content(new_tail, source_start);
        }

        debug_assert_eq!(
            new_tail.get(..previous.content_len),
            Some(self.tail_content.as_str()),
            "同一 StreamBlockParser tail 起点必须保持严格追加"
        );
        match new_tail.get(previous.content_len..) {
            Some(suffix) => previous.with_suffix(suffix),
            None => TailFingerprint::from_content(new_tail, source_start),
        }
    }

    fn peek_tail_frame(&self, force_snapshot: bool) -> Option<TailFrame> {
        let reset = force_snapshot || self.tail_reset_pending;
        let snapshot = reset.then(|| render_stream_snapshot(&self.prev_tail_ast, "t"));
        let mutations = self.pending_mutations.clone();

        if !reset && snapshot.is_none() && mutations.is_empty() {
            return None;
        }

        Some(TailFrame {
            stream_id: self.stream_id,
            epoch: self.tail_epoch,
            revision: self.tail_revision,
            frame_seq: self.tail_frame_seq.saturating_add(1),
            reset,
            snapshot,
            mutations: if reset { Vec::new() } else { mutations },
        })
    }

    #[allow(dead_code)]
    pub fn take_tail_frame(&mut self) -> Option<TailFrame> {
        let frame = self.peek_tail_frame(false)?;
        self.tail_reset_pending = false;
        self.pending_mutations.clear();
        self.tail_frame_seq = frame.frame_seq;
        Some(frame)
    }

    pub fn prepare_delta_update(&self) -> Option<(AuroraUpdate, AuroraDeliveryCommit)> {
        let chunk = (self.full_text.len() > self.pushed_len)
            .then(|| self.full_text[self.pushed_len..].to_string());
        let stable_append =
            (self.stable_blocks.len() > self.pushed_stable_count).then(|| StableAppend {
                base_count: self.pushed_stable_count,
                blocks: self.stable_blocks[self.pushed_stable_count..].to_vec(),
            });
        let (current_tail_hash, current_tail_mode) = self.current_tail_metadata();
        let current_tail_block_type = self
            .tail_projection
            .as_ref()
            .map(|projection| projection.block_type);
        let current_thought_theme = self
            .tail_projection
            .as_ref()
            .and_then(|projection| projection.thought_theme.clone());
        let current_tail_source_start = self.current_tail_source_start();
        let tail_state_changed = self.tail_content.len() != self.pushed_tail_len
            || self.tail_epoch != self.pushed_tail_epoch
            || current_tail_hash != self.pushed_tail_hash
            || current_tail_mode != self.pushed_tail_mode
            || current_tail_block_type != self.pushed_tail_block_type;
        let tail_op = if !tail_state_changed {
            None
        } else if self.tail_projection.is_none() {
            Some(TailTextOp::Clear)
        } else {
            let hash = current_tail_hash.clone().unwrap_or_default();
            let mode = current_tail_mode.unwrap_or(TailRenderMode::Ast);
            let block_type = current_tail_block_type.unwrap_or(TailBlockType::Markdown);
            let can_append = self.tail_epoch == self.pushed_tail_epoch
                && self.tail_content.len() > self.pushed_tail_len
                && current_tail_mode == self.pushed_tail_mode
                && current_tail_block_type == self.pushed_tail_block_type
                && current_tail_source_start == self.pushed_tail_source_start;
            if can_append {
                if let Some(suffix) = self.tail_content.get(self.pushed_tail_len..) {
                    Some(TailTextOp::Append {
                        previous_hash: self.pushed_tail_hash.clone(),
                        content: suffix.to_string(),
                        hash,
                        mode,
                        block_type,
                        thought_theme: current_thought_theme.clone(),
                    })
                } else {
                    Some(TailTextOp::Replace {
                        content: self.tail_content.clone(),
                        hash,
                        mode,
                        block_type,
                        thought_theme: current_thought_theme.clone(),
                    })
                }
            } else {
                Some(TailTextOp::Replace {
                    content: self.tail_content.clone(),
                    hash,
                    mode,
                    block_type,
                    thought_theme: current_thought_theme,
                })
            }
        };
        let tail_frame = self.peek_tail_frame(false);

        if chunk.is_none() && stable_append.is_none() && tail_op.is_none() && tail_frame.is_none() {
            return None;
        }

        let update = AuroraUpdate {
            kind: AuroraUpdateKind::Delta,
            stream_id: Some(self.stream_id),
            stable_blocks: None,
            stable_append,
            tail_block: None,
            tail_mode: None,
            tail_op,
            tail_frame,
            content: None,
            chunk,
        };
        let commit = AuroraDeliveryCommit {
            pushed_len: self.full_text.len(),
            pushed_stable_count: self.stable_blocks.len(),
            pushed_tail_len: self.tail_content.len(),
            pushed_tail_epoch: self.tail_epoch,
            pushed_tail_hash: current_tail_hash,
            pushed_tail_mode: current_tail_mode,
            pushed_tail_block_type: current_tail_block_type,
            pushed_tail_source_start: current_tail_source_start,
            consumes_tail_frame: update.tail_frame.is_some(),
        };
        Some((update, commit))
    }

    pub fn prepare_snapshot_update(&self) -> (AuroraUpdate, AuroraDeliveryCommit) {
        let tail_block = self.current_tail_wire_block();
        let (current_tail_hash, current_tail_mode) = self.current_tail_metadata();
        let current_tail_block_type = self
            .tail_projection
            .as_ref()
            .map(|projection| projection.block_type);
        let current_tail_source_start = self.current_tail_source_start();
        let update = AuroraUpdate {
            kind: AuroraUpdateKind::Snapshot,
            stream_id: Some(self.stream_id),
            stable_blocks: Some(self.stable_blocks.clone()),
            stable_append: None,
            tail_block,
            tail_mode: current_tail_mode,
            tail_op: None,
            tail_frame: self.peek_tail_frame(true),
            content: Some(self.full_text.clone()),
            chunk: None,
        };
        let commit = AuroraDeliveryCommit {
            pushed_len: self.full_text.len(),
            pushed_stable_count: self.stable_blocks.len(),
            pushed_tail_len: self.tail_content.len(),
            pushed_tail_epoch: self.tail_epoch,
            pushed_tail_hash: current_tail_hash,
            pushed_tail_mode: current_tail_mode,
            pushed_tail_block_type: current_tail_block_type,
            pushed_tail_source_start: current_tail_source_start,
            consumes_tail_frame: true,
        };
        (update, commit)
    }

    pub fn commit_delivery(&mut self, commit: AuroraDeliveryCommit) {
        self.pushed_len = commit.pushed_len;
        self.pushed_stable_count = commit.pushed_stable_count;
        self.pushed_tail_len = commit.pushed_tail_len;
        self.pushed_tail_epoch = commit.pushed_tail_epoch;
        self.pushed_tail_hash = commit.pushed_tail_hash;
        self.pushed_tail_mode = commit.pushed_tail_mode;
        self.pushed_tail_block_type = commit.pushed_tail_block_type;
        self.pushed_tail_source_start = commit.pushed_tail_source_start;
        if commit.consumes_tail_frame {
            self.tail_reset_pending = false;
            self.pending_mutations.clear();
            self.tail_frame_seq = self.tail_frame_seq.saturating_add(1);
        }
    }

    /// A detached consumer will receive a fresh snapshot on attachment. Keep
    /// the parser's current AST, but do not retain obsolete delivery mutations.
    pub fn discard_pending_delivery(&mut self) {
        self.pending_mutations.clear();
        self.tail_reset_pending = true;
    }

    /// 暖接续的权威数据基线：一次性完整覆盖 content/stable/tail 与 reset AST。
    #[allow(dead_code)]
    pub fn take_recovery_baseline(&mut self) -> AuroraUpdate {
        let (update, commit) = self.prepare_snapshot_update();
        self.commit_delivery(commit);
        update
    }

    pub fn compile_recovery_snapshot(content: String) -> AuroraRecoverySnapshot {
        // 无状态重建不创建新的 live 序列域，避免一次 UI 自愈消耗 Aurora streamId。
        let mut buffer = Self::with_stream_id(0);
        buffer.append_chunk(&content);
        let _ = buffer.process_queue();
        let tail_block = buffer.current_tail_wire_block();
        let (_, tail_mode) = buffer.current_tail_metadata();
        AuroraRecoverySnapshot {
            stable_blocks: buffer.stable_blocks,
            tail_block,
            tail_mode,
            tail_snapshot: render_stream_snapshot(&buffer.prev_tail_ast, "t"),
        }
    }

    /// 运行块解析器，识别已闭合块和未闭合尾部
    /// 返回 (stable_changed, tail_changed)
    pub fn process_queue(&mut self) -> (bool, bool) {
        if self.is_finishing {
            return (false, false);
        }

        let prev_stable_count = self.stable_blocks.len();

        // 1. 增量解析全文，产出本次新增的已闭合块 + 尾部纯文本
        let (new_blocks, raw_new_tail, raw_tail_type) = self.parser.process(&self.full_text);
        let raw_new_tail_start = self.parser.tail_start();
        let speculative_thought = speculative_thought_tail(&raw_new_tail, raw_tail_type);
        let speculative_guidance = speculative_voice_guidance_tail(&raw_new_tail, raw_tail_type);
        let (new_tail, new_tail_start, next_thought_theme, next_plain_block_type) =
            match speculative_thought {
                Some(projection) => (
                    projection.content.to_string(),
                    raw_new_tail_start.saturating_add(projection.content_offset),
                    Some(projection.theme),
                    Some(TailBlockType::Thought),
                ),
                None => match speculative_guidance {
                    Some((content, offset)) => (
                        content.to_string(),
                        raw_new_tail_start.saturating_add(offset),
                        None,
                        Some(TailBlockType::VoiceGuidance),
                    ),
                    None => (raw_new_tail, raw_new_tail_start, None, None),
                },
            };
        let previous_tail_block_type = self
            .tail_projection
            .as_ref()
            .map(|projection| projection.block_type);
        let previous_thought_theme = self
            .tail_projection
            .as_ref()
            .and_then(|projection| projection.thought_theme.as_deref());
        let previous_plain_block_type = previous_tail_block_type.filter(|block_type| {
            matches!(
                block_type,
                TailBlockType::Thought | TailBlockType::VoiceGuidance
            )
        });
        // O(1) tail 等价判定：full_text 严格只增不减（next_tail_fingerprint 内有
        // debug_assert 守护该不变量），同一 tail 起点 + 同一长度即同一内容，
        // 无需 O(tail) memcmp；theme 状态变化单独检查。
        let tail_text_changed = match self.tail_projection.as_ref() {
            Some(projection) => {
                projection.fingerprint.source_start != new_tail_start
                    || projection.fingerprint.content_len != new_tail.len()
            }
            None => !new_tail.is_empty(),
        };
        let tail_changed = tail_text_changed
            || previous_plain_block_type != next_plain_block_type
            || previous_thought_theme != next_thought_theme.as_deref();
        let next_fingerprint = (!new_tail.is_empty() || next_plain_block_type.is_some())
            .then(|| self.next_tail_fingerprint(&new_tail, new_tail_start));

        if !new_blocks.is_empty() {
            self.stable_blocks.extend(new_blocks);
            self.tail_epoch = self.tail_epoch.saturating_add(1);
            self.tail_revision = 0;
            self.tail_reset_pending = true;
            self.pending_mutations.clear();
            self.prev_tail_ast.clear();
            self.code_highlighter.clear();
            self.html_tail_frozen_count = None;
        }

        self.tail_content = new_tail;

        // 2. 推测渲染 (Speculative Rendering)：普通 tail 使用 Markdown AST；
        //    未闭合思维链与语音指导保留专用外壳，正文走纯文本增量投影（Plain
        //    模式），不做 md 解析——未闭合思维链会把 processed_len 钉在起始标记上、
        //    tail 可涨至全流级别，md AST 在此意味着每帧 O(全流) 解析。
        //    当普通 tail 显示正文超过 MAX_SPECULATIVE_TAIL_AST_BYTES 时同样跳过 AST
        //    解析降级纯文本，避免在流式热路径上产生性能悬崖
        if !self.tail_content.is_empty() || next_plain_block_type.is_some() {
            if raw_tail_type == Some(BlockType::HtmlContainer) {
                // === HtmlContainer 树权威 patch 路径（全程增量，不受投机上限约束）===
                // 后端 html5ever 规范级解析切出「新闭合根子节点 / 活跃子树」；前端对
                // 冻结段只 parse 一次并永久挂载，morphdom 只收敛活跃子树。
                let block_type = TailBlockType::Markdown; // 与原 classify_tail_block([raw_html]) 输出一致
                if previous_tail_block_type.is_some()
                    && previous_tail_block_type != Some(block_type)
                    && !self.tail_reset_pending
                {
                    self.tail_epoch = self.tail_epoch.saturating_add(1);
                    self.tail_revision = 0;
                    self.tail_reset_pending = true;
                    self.pending_mutations.clear();
                    self.code_highlighter.clear();
                    self.html_tail_frozen_count = None;
                }

                if self.tail_reset_pending {
                    // reset 帧的 snapshot 由 prev_tail_ast 构造：仅此刻构造全量节点
                    let mut node = MarkdownNode::raw_html(self.tail_content.clone());
                    node.compute_hashes_recursively();
                    self.prev_tail_ast = vec![node];
                    self.html_tail_frozen_count = None; // reset 后的下一帧按种子帧下发
                    self.tail_revision = self.tail_revision.saturating_add(1);
                } else if tail_changed {
                    // 根结构非「单个元素」时（起始标签未写完整、foster parenting 等）
                    // patch 切分不适用：回退旧的整块 Replace，并清空 patch 状态，
                    // 结构恢复后的下一帧会按种子帧重新建立基线。
                    let mutation = match html_tail_patch_parts(
                        &self.tail_content,
                        self.html_tail_frozen_count,
                    ) {
                        Some(patch) => {
                            let seed = patch.seed || self.html_tail_frozen_count.is_none();
                            let mutation = AstMutation::PatchRawHtml {
                                id: "t0".to_string(),
                                frozen_html: patch.frozen_html,
                                live_html: patch.live_html,
                                frozen_total: patch.frozen_total,
                                seed,
                            };
                            self.html_tail_frozen_count = Some(patch.frozen_total);
                            mutation
                        }
                        None => {
                            let mut node = MarkdownNode::raw_html(self.tail_content.clone());
                            node.compute_hashes_recursively();
                            self.html_tail_frozen_count = None;
                            AstMutation::Replace {
                                id: "t0".to_string(),
                                node,
                            }
                        }
                    };
                    self.prev_tail_ast.clear();

                    // 与暂存池中上一条未发送的稳态 patch 合并（冻结段有序拼接，活跃区取最新）；
                    // 种子帧与 Replace 帧语义不同（live_html 为整棵外层），绝不参与合并。
                    let mergeable =
                        matches!(&mutation, AstMutation::PatchRawHtml { seed: false, .. });
                    match (mergeable, self.pending_mutations.last_mut()) {
                        (
                            true,
                            Some(AstMutation::PatchRawHtml {
                                frozen_html: pending_frozen,
                                live_html: pending_live,
                                frozen_total: pending_total,
                                seed: false,
                                ..
                            }),
                        ) => {
                            if let AstMutation::PatchRawHtml {
                                frozen_html,
                                live_html,
                                frozen_total,
                                ..
                            } = mutation
                            {
                                pending_frozen.push_str(&frozen_html);
                                *pending_live = live_html;
                                *pending_total = frozen_total;
                            }
                        }
                        _ => self.pending_mutations.push(mutation),
                    }
                    self.tail_revision = self.tail_revision.saturating_add(1);
                }

                self.tail_projection = Some(TailProjection {
                    fingerprint: next_fingerprint.unwrap_or_else(|| {
                        TailFingerprint::from_content(&self.tail_content, new_tail_start)
                    }),
                    mode: TailRenderMode::Ast,
                    block_type,
                    thought_theme: None,
                });
            } else {
                let exceeds_speculative_cap =
                    self.tail_content.len() > MAX_SPECULATIVE_TAIL_AST_BYTES;
                // 代码围栏 / HtmlDoc / 协议块 tail 均为增量路径（O(chunk)/帧），不再受投机
                // 上限约束；上限如今只兜底仍是 O(tail)/帧 的通用 Markdown tail。
                let incremental_tail = matches!(
                    raw_tail_type,
                    Some(
                        BlockType::CodeFence
                            | BlockType::HtmlDoc
                            | BlockType::Tool
                            | BlockType::ToolBatch
                            | BlockType::ToolResult
                            | BlockType::ToolCallSummary
                            | BlockType::DesktopPush
                            | BlockType::TopicRiver
                    )
                );
                let nodes = if next_plain_block_type.is_some() {
                    // 思维链与语音指导：专用外壳 + 纯文本增量（TailRenderMode::Plain）。
                    // 未闭合思维链会把 processed_len 钉在起始标记上、tail 可涨至全流
                    // 级别；走 md AST 意味着每帧 O(全流) 解析，且越涨越慢。改为纯文本
                    // 投影后每帧 O(Δ)，闭合时仍由 stream 层沉淀为正式 Thought 卡片。
                    // （与桌面端「封印」语义对齐，但保留自有 Thought 外壳。）
                    None
                } else if exceeds_speculative_cap && !incremental_tail {
                    None
                } else if raw_tail_type == Some(BlockType::CodeFence) {
                    // 代码围栏 tail 快速路径：stream 层已保证 tail = 开围栏行 + 未闭合内容，
                    // 跳过整条 Markdown 预处理管线（4 道全文本预处理 + pulldown），直接构造节点
                    Some(code_fence_tail_nodes(&self.tail_content))
                } else if raw_tail_type == Some(BlockType::HtmlDoc) {
                    // HtmlDoc = 未写围栏的完整 HTML 文档，与 ```html 围栏同族：
                    // 流式期按 html 源码走增量高亮（与围栏代码块共用下游 PatchCode 管线），
                    // 闭合后由 stream 层沉淀为 HtmlPreview 卡片。
                    Some(vec![MarkdownNode::code_block(
                        Some("html".to_string()),
                        self.tail_content.clone(),
                    )])
                } else if matches!(
                    raw_tail_type,
                    Some(
                        BlockType::Tool
                            | BlockType::ToolBatch
                            | BlockType::ToolResult
                            | BlockType::ToolCallSummary
                            | BlockType::DesktopPush
                            | BlockType::TopicRiver
                    )
                ) {
                    // 未闭合协议块 tail：与桌面端 VCPChat 的「封印」语义对齐——转义原文包在
                    // 等宽 pre 里逐字显示（此处借 plaintext 代码节点走增量高亮的纯文本路径）。
                    // 协议文本不是 Markdown：逐帧解析既浪费，又可能被 * / $$ 等字符意外格式化。
                    // Diary/Style 不在此列（日记正文本身是 Markdown；思维链已在上方路由进
                    // Thought 外壳纯文本投影；HtmlDoc 已路由进 html 源码增量路径）。
                    Some(vec![MarkdownNode::code_block(
                        Some("plaintext".to_string()),
                        self.tail_content.clone(),
                    )])
                } else {
                    Some(
                        crate::vcp_modules::pre_renderer::parse_markdown_to_ast_streaming(
                            &self.tail_content,
                        ),
                    )
                };
                let (mode, block_type) = if let Some(new_nodes) = nodes {
                    let block_type = classify_tail_block(&new_nodes);
                    if previous_tail_block_type.is_some()
                        && previous_tail_block_type != Some(block_type)
                        && !self.tail_reset_pending
                    {
                        self.tail_epoch = self.tail_epoch.saturating_add(1);
                        self.tail_revision = 0;
                        self.tail_reset_pending = true;
                        self.pending_mutations.clear();
                        self.code_highlighter.clear();
                    }
                    // reset 帧直接从最新 prev_tail_ast 按需构造 snapshot，其间无需保留第二份树。
                    if !self.tail_reset_pending {
                        let mutations = diff_ast_streaming(
                            &self.prev_tail_ast,
                            &new_nodes,
                            "t",
                            &mut self.code_highlighter,
                        );
                        if !mutations.is_empty() {
                            self.pending_mutations.extend(mutations);
                        }
                    } else {
                        prime_stream_code_highlighter(&new_nodes, "t", &mut self.code_highlighter);
                    }
                    self.tail_revision = self.tail_revision.saturating_add(1);
                    self.prev_tail_ast = new_nodes;
                    (TailRenderMode::Ast, block_type)
                } else {
                    // 超长 tail（> MAX_SPECULATIVE_TAIL_AST_BYTES）降级为纯文本尾部。
                    // 不再逐帧产出 AST 帧，由 tail text op 走前端纯文本路径渲染（绝不留白）。
                    // 仅在「首次从 AST 模式跨入纯文本模式」时触发一次 epoch reset 清空旧 AST 沙箱，
                    // 之后保持安静，避免逐帧 epoch 自增与空转 reset 帧。
                    let was_ast_mode = !self.prev_tail_ast.is_empty();
                    self.prev_tail_ast.clear();
                    self.pending_mutations.clear();
                    self.code_highlighter.clear();
                    if was_ast_mode && !self.tail_reset_pending {
                        self.tail_epoch = self.tail_epoch.saturating_add(1);
                        self.tail_revision = 0;
                        self.tail_reset_pending = true;
                    }
                    (
                        TailRenderMode::Plain,
                        next_plain_block_type.unwrap_or(TailBlockType::Markdown),
                    )
                };

                self.tail_projection = Some(TailProjection {
                    fingerprint: next_fingerprint.unwrap_or_else(|| {
                        TailFingerprint::from_content(&self.tail_content, new_tail_start)
                    }),
                    mode,
                    block_type,
                    thought_theme: next_thought_theme,
                });
            }
        } else {
            self.tail_projection = None;
            if !self.prev_tail_ast.is_empty() || !self.tail_content.is_empty() {
                self.tail_epoch = self.tail_epoch.saturating_add(1);
                self.tail_revision = 0;
                self.tail_reset_pending = true;
                self.pending_mutations.clear();
            }
            self.prev_tail_ast.clear();
            self.code_highlighter.clear();
            self.html_tail_frozen_count = None;
        }

        let stable_changed = self.stable_blocks.len() != prev_stable_count;

        (stable_changed, tail_changed)
    }

    /// 结束流：强制完成剩余内容
    pub fn finalize(&mut self) {
        if self.is_finishing {
            return;
        }
        self.is_finishing = true;
        let final_new_blocks = self.parser.finalize(&self.full_text);

        self.stable_blocks.extend(final_new_blocks);
        self.tail_content.clear();
        self.tail_projection = None;
        self.prev_tail_ast.clear();
        self.pending_mutations.clear();
        self.code_highlighter.clear();
        self.tail_epoch = self.tail_epoch.saturating_add(1);
        self.tail_revision = 0;
        self.tail_reset_pending = true;
    }
}

#[tauri::command]
pub async fn rebuild_aurora_snapshot(content: String) -> Result<AuroraRecoverySnapshot, String> {
    Ok(AuroraBuffer::compile_recovery_snapshot(content))
}
