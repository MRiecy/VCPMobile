//! vcp_modules/infra/html2md/export_cleaner.rs
//! 面向人类阅读导出的 HTML -> Markdown 清洗器
//!
//! 结合桌面端 `cleanExportHtmlBlocks` 的词法切片保护思想与移动端 `html5ever + htmd`
//! 能力：
//! 1. **词法级外科手术**（[`clean_markdown_html`]）：借助 `pulldown_cmark` 偏移事件
//!    只定位真正的 `Html` / `InlineHtml` 区间，确保围栏代码块、缩进代码块、行内代码、
//!    LaTeX 数学公式和普通 Markdown 语法 100% 切片原样保留；
//! 2. **惰性 DOM 剪枝 + 结构化转换**（[`clean_html_fragment`]）：使用 `html5ever`
//!    离线解析（不执行脚本、不加载外部资源），剔除 `style / script / template / noscript /
//!    defs / canvas / iframe / object / embed / img / audio / video / picture / source / track`
//!    及隐藏节点；提取 `<svg>` 内的 `<text>`/`<tspan>` 标注文本；再交由导出专用
//!    `htmd` 引擎保留标题、列表、Markdown 表格、加粗、链接与围栏代码块。

use htmd::options::{BulletListMarker, HrStyle, Options};
use htmd::HtmlToMarkdown;
use html5ever::driver::{parse_fragment, ParseOpts};
use html5ever::serialize::{serialize, SerializeOpts, TraversalScope};
use html5ever::tendril::TendrilSink;
use html5ever::{local_name, ns, QualName};
use lazy_static::lazy_static;
use markup5ever_rcdom::{Handle, Node, NodeData, RcDom, SerializableHandle};
use pulldown_cmark::{Event, Options as MdOptions, Parser};
use regex::Regex;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::OnceLock;

static EXPORT_HTMD_ENGINE: OnceLock<HtmlToMarkdown> = OnceLock::new();

lazy_static! {
    static ref MULTI_NEWLINE_RE: Regex = Regex::new(r"\n{3,}").unwrap();
    static ref INLINE_TAG_RE: Regex =
        Regex::new(r"(?is)^<\s*(/?)\s*([a-z][a-z0-9:-]*)(?:\s[^>]*)?(/?)\s*>$").unwrap();
    static ref DISPLAY_NONE_RE: Regex = Regex::new(r"(?i)display\s*:\s*none\b").unwrap();
}

const STRIP_WHOLE_SUBTREE_TAGS: &[&str] = &[
    "style", "script", "template", "noscript", "defs", "canvas", "iframe", "object", "embed",
    "img", "audio", "video", "picture", "source", "track",
];

const MEDIA_INLINE_TAGS: &[&str] = &["img", "audio", "video", "picture", "source", "track"];

fn export_engine() -> &'static HtmlToMarkdown {
    EXPORT_HTMD_ENGINE.get_or_init(|| {
        let options = Options {
            hr_style: HrStyle::Dashes,
            bullet_list_marker: BulletListMarker::Dash,
            ..Options::default()
        };
        HtmlToMarkdown::builder().options(options).build()
    })
}

fn should_drop_element(name: &str, attrs: &[html5ever::Attribute]) -> bool {
    if STRIP_WHOLE_SUBTREE_TAGS
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case(name))
    {
        return true;
    }
    for attr in attrs {
        let attr_name = attr.name.local.as_ref();
        if attr_name.eq_ignore_ascii_case("hidden") {
            return true;
        }
        if attr_name.eq_ignore_ascii_case("style") && DISPLAY_NONE_RE.is_match(attr.value.as_ref())
        {
            return true;
        }
    }
    false
}

fn collect_svg_text_lines(node: &Handle, out: &mut Vec<String>) {
    match &node.data {
        NodeData::Element { name, attrs, .. } => {
            let tag = name.local.as_ref();
            if tag.eq_ignore_ascii_case("defs")
                || tag.eq_ignore_ascii_case("style")
                || tag.eq_ignore_ascii_case("script")
                || should_drop_element(tag, &attrs.borrow())
            {
                return;
            }
            if tag.eq_ignore_ascii_case("text") || tag.eq_ignore_ascii_case("tspan") {
                let mut text = String::new();
                collect_plain_text(node, &mut text);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
                return;
            }
            for child in node.children.borrow().iter() {
                collect_svg_text_lines(child, out);
            }
        }
        _ => {
            for child in node.children.borrow().iter() {
                collect_svg_text_lines(child, out);
            }
        }
    }
}

fn collect_plain_text(node: &Handle, out: &mut String) {
    match &node.data {
        NodeData::Text { contents } => out.push_str(contents.borrow().as_ref()),
        NodeData::Element { name, attrs, .. } => {
            let tag = name.local.as_ref();
            if should_drop_element(tag, &attrs.borrow()) {
                return;
            }
            for child in node.children.borrow().iter() {
                collect_plain_text(child, out);
            }
        }
        _ => {}
    }
}

fn make_text_paragraph(lines: &[String]) -> Handle {
    let p = Node::new(NodeData::Element {
        name: QualName::new(None, ns!(html), local_name!("p")),
        attrs: RefCell::new(Vec::new()),
        template_contents: RefCell::new(None),
        mathml_annotation_xml_integration_point: false,
    });
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            let br = Node::new(NodeData::Element {
                name: QualName::new(None, ns!(html), local_name!("br")),
                attrs: RefCell::new(Vec::new()),
                template_contents: RefCell::new(None),
                mathml_annotation_xml_integration_point: false,
            });
            p.children.borrow_mut().push(br);
        }
        let text_node = Node::new(NodeData::Text {
            contents: RefCell::new(line.as_str().into()),
        });
        p.children.borrow_mut().push(text_node);
    }
    p
}

fn prune_dom_children(parent: &Handle) {
    let old_children: Vec<Handle> = parent.children.borrow().iter().cloned().collect();
    let mut kept = Vec::with_capacity(old_children.len());

    for child in old_children {
        match &child.data {
            NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref();
                if should_drop_element(tag, &attrs.borrow()) {
                    continue;
                }
                if tag.eq_ignore_ascii_case("svg") {
                    let mut lines = Vec::new();
                    collect_svg_text_lines(&child, &mut lines);
                    if !lines.is_empty() {
                        kept.push(make_text_paragraph(&lines));
                    }
                    continue;
                }
                prune_dom_children(&child);
                kept.push(Rc::clone(&child));
            }
            _ => {
                prune_dom_children(&child);
                kept.push(Rc::clone(&child));
            }
        }
    }

    *parent.children.borrow_mut() = kept;
}

fn serialize_children_html(parent: &Handle) -> String {
    let serializable: SerializableHandle = Rc::clone(parent).into();
    let mut bytes = Vec::new();
    let opts = SerializeOpts {
        traversal_scope: TraversalScope::ChildrenOnly(None),
        ..SerializeOpts::default()
    };
    if serialize(&mut bytes, &serializable, opts).is_err() {
        return String::new();
    }
    String::from_utf8(bytes).unwrap_or_default()
}

/// 将一段纯 HTML（或混合 HTML 容器片段）做惰性 DOM 剪枝后转为干净的结构化 Markdown。
pub fn clean_html_fragment(html: &str) -> String {
    if html.trim().is_empty() {
        return String::new();
    }

    let dom = parse_fragment(
        RcDom::default(),
        ParseOpts::default(),
        QualName::new(None, ns!(html), local_name!("div")),
        Vec::new(),
        false,
    )
    .one(html);

    let Some(root) = dom.document.children.borrow().first().cloned() else {
        return String::new();
    };
    prune_dom_children(&root);
    let pruned_html = serialize_children_html(&root);
    if pruned_html.trim().is_empty() {
        return String::new();
    }

    let converted = export_engine()
        .convert(&pruned_html)
        .unwrap_or_else(|_| pruned_html.clone());
    normalize_newlines(&converted)
}

fn normalize_newlines(input: &str) -> String {
    MULTI_NEWLINE_RE
        .replace_all(input.trim(), "\n\n")
        .to_string()
}

#[derive(Debug)]
struct SpanReplacement {
    start: usize,
    end: usize,
    replacement: String,
}

#[derive(Debug, Clone)]
struct InlineTagInfo {
    start: usize,
    end: usize,
    is_closing: bool,
    is_self_closing: bool,
    name: String,
}

fn parse_inline_tag(raw: &str, start: usize, end: usize) -> Option<InlineTagInfo> {
    let caps = INLINE_TAG_RE.captures(raw.trim())?;
    let is_closing = !caps.get(1)?.as_str().is_empty();
    let name = caps.get(2)?.as_str().to_ascii_lowercase();
    let is_self_closing = !caps.get(3)?.as_str().is_empty()
        || matches!(name.as_str(), "br" | "hr" | "img" | "source" | "track");
    Some(InlineTagInfo {
        start,
        end,
        is_closing,
        is_self_closing,
        name,
    })
}

fn semantic_inline_marker(tag: &str) -> Option<&'static str> {
    match tag {
        "b" | "strong" => Some("**"),
        "i" | "em" => Some("*"),
        "s" | "del" | "strike" => Some("~~"),
        "code" => Some("`"),
        _ => None,
    }
}

fn trailing_newline_run(slice: &str) -> &str {
    let bytes = slice.as_bytes();
    let mut idx = bytes.len();
    while idx > 0 && bytes[idx - 1] == b'\n' {
        idx -= 1;
    }
    &slice[idx..]
}

fn collect_inline_replacements(tokens: &[InlineTagInfo]) -> Vec<SpanReplacement> {
    let mut out = Vec::new();

    // 先配对可确定语义的成对行内强调标签（仅当开闭在同序列中成对出现时替换，否则仅剥壳）
    let mut paired_semantic: HashSet<usize> = HashSet::new();
    let mut open_stacks: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    for (idx, tag) in tokens.iter().enumerate() {
        if semantic_inline_marker(&tag.name).is_none() || tag.is_self_closing {
            continue;
        }
        let key = tag.name.as_str();
        if !tag.is_closing {
            open_stacks.entry(key).or_default().push(idx);
        } else if let Some(open_idx) = open_stacks.get_mut(key).and_then(|stack| stack.pop()) {
            paired_semantic.insert(open_idx);
            paired_semantic.insert(idx);
        }
    }

    let mut i = 0;
    while i < tokens.len() {
        let tag = &tokens[i];

        if tag.name == "br" {
            out.push(SpanReplacement {
                start: tag.start,
                end: tag.end,
                replacement: "\n".to_string(),
            });
            i += 1;
            continue;
        }

        if MEDIA_INLINE_TAGS.contains(&tag.name.as_str()) {
            out.push(SpanReplacement {
                start: tag.start,
                end: tag.end,
                replacement: String::new(),
            });
            i += 1;
            continue;
        }

        // 成对行内 <style>/<script>/<canvas>/<svg>
        if !tag.is_closing
            && !tag.is_self_closing
            && matches!(tag.name.as_str(), "style" | "script" | "canvas" | "svg")
        {
            if let Some(close_rel) = tokens[i + 1..]
                .iter()
                .position(|t| t.is_closing && t.name == tag.name)
            {
                let close_idx = i + 1 + close_rel;
                let close_tag = &tokens[close_idx];
                let replacement = if tag.name == "svg" {
                    // 注意：clean_markdown_html 会在调用方拿到原切片，此处标记区间供后续统一处理，
                    // 但这里 tokens 没持有源文本；因此用占位规则由调用方直接按区间传给 clean_html_fragment。
                    // 为避免二次遍历，直接在外层处理；这里先不推进，留给外层切片器。
                    String::new()
                } else {
                    String::new()
                };
                out.push(SpanReplacement {
                    start: tag.start,
                    end: close_tag.end,
                    replacement,
                });
                i = close_idx + 1;
                continue;
            }
        }

        if let Some(marker) = semantic_inline_marker(&tag.name) {
            if paired_semantic.contains(&i) {
                out.push(SpanReplacement {
                    start: tag.start,
                    end: tag.end,
                    replacement: marker.to_string(),
                });
                i += 1;
                continue;
            }
        }

        // 其他纯修饰/布局行内标签（span/div/font/u/mark/center/p 等）：剥离标签本身保留内部文字
        out.push(SpanReplacement {
            start: tag.start,
            end: tag.end,
            replacement: String::new(),
        });
        i += 1;
    }

    out
}

/// 词法级外科手术：只替换 `pulldown_cmark` 识别为真正 HTML 块/行内 HTML 的字节区间，
/// 保证代码块（```html ...```）、行内代码（`<div>`）、数学公式（`$n$`）与其他 Markdown 语法原样保留。
pub fn clean_markdown_html(source: &str) -> String {
    if source.is_empty() {
        return String::new();
    }
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    if !normalized.contains('<') {
        return normalized.trim().to_string();
    }

    let md_opts = MdOptions::ENABLE_TABLES
        | MdOptions::ENABLE_STRIKETHROUGH
        | MdOptions::ENABLE_MATH
        | MdOptions::ENABLE_TASKLISTS;

    let mut html_block_ranges: Vec<(usize, usize)> = Vec::new();
    let mut inline_tokens: Vec<InlineTagInfo> = Vec::new();

    for (event, range) in Parser::new_ext(&normalized, md_opts).into_offset_iter() {
        match event {
            Event::Html(_) => {
                if let Some(last) = html_block_ranges.last_mut() {
                    if normalized[last.1..range.start].trim().is_empty() {
                        last.1 = range.end;
                        continue;
                    }
                }
                html_block_ranges.push((range.start, range.end));
            }
            Event::InlineHtml(text) => {
                if let Some(info) = parse_inline_tag(&text, range.start, range.end) {
                    inline_tokens.push(info);
                }
            }
            _ => {}
        }
    }

    if html_block_ranges.is_empty() && inline_tokens.is_empty() {
        return normalized.trim().to_string();
    }

    let mut replacements: Vec<SpanReplacement> = Vec::new();

    for (start, end) in html_block_ranges {
        let raw = &normalized[start..end];
        let cleaned = clean_html_fragment(raw);
        let trailing = trailing_newline_run(raw);
        let replacement = if cleaned.is_empty() {
            String::new()
        } else {
            format!("{cleaned}{trailing}")
        };
        replacements.push(SpanReplacement {
            start,
            end,
            replacement,
        });
    }

    // 处理成对行内 <svg>...</svg> 保留 <text>，其余按 collect_inline_replacements 处理
    let mut i = 0;
    let mut filtered_inline = Vec::with_capacity(inline_tokens.len());
    while i < inline_tokens.len() {
        let tag = &inline_tokens[i];
        if !tag.is_closing && !tag.is_self_closing && tag.name == "svg" {
            if let Some(close_rel) = inline_tokens[i + 1..]
                .iter()
                .position(|t| t.is_closing && t.name == "svg")
            {
                let close_idx = i + 1 + close_rel;
                let end = inline_tokens[close_idx].end;
                let cleaned = clean_html_fragment(&normalized[tag.start..end]);
                replacements.push(SpanReplacement {
                    start: tag.start,
                    end,
                    replacement: cleaned,
                });
                i = close_idx + 1;
                continue;
            }
        }
        filtered_inline.push(tag.clone());
        i += 1;
    }
    replacements.extend(collect_inline_replacements(&filtered_inline));

    replacements.sort_by_key(|r| (r.start, r.end));

    let mut output = String::with_capacity(normalized.len());
    let mut cursor = 0;
    for item in replacements {
        if item.start < cursor {
            continue;
        }
        output.push_str(&normalized[cursor..item.start]);
        output.push_str(&item.replacement);
        cursor = item.end;
    }
    output.push_str(&normalized[cursor..]);

    normalize_newlines(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_fenced_html_inline_code_and_math_while_cleaning_panels_and_media() {
        let panel = "<div><style>.panel{color:red}</style><div style=\"color:red\">面板标题</div><svg><polygon points=\"0,1 1,0\"/><text>交集收缩核</text></svg><p>保留 $n$ 张图。</p></div>";
        let example = format!("```html\n{panel}\n```");
        let inline = "`<div>行内代码</div>`";
        let image = "<img src=\"https://example.invalid/private/image.png\" width=\"105\">";
        let media = format!("前{image}后，示例：`{image}`。");
        let source = [
            example.clone(),
            panel.to_string(),
            inline.to_string(),
            media,
        ]
        .join("\n\n");

        let cleaned = clean_markdown_html(&source);
        assert!(
            cleaned.contains(&example),
            "fenced html damaged:\n{cleaned}"
        );
        assert!(cleaned.contains(inline), "inline code damaged:\n{cleaned}");
        assert!(
            cleaned.contains(&format!("`{image}`")),
            "inline media code example damaged:\n{cleaned}"
        );
        assert!(
            cleaned.contains("面板标题"),
            "panel title missing:\n{cleaned}"
        );
        assert!(
            cleaned.contains("交集收缩核"),
            "svg text missing:\n{cleaned}"
        );
        assert!(
            cleaned.contains("保留 $n$ 张图。"),
            "math text missing:\n{cleaned}"
        );
        // 样式仅允许保留在围栏代码块示例内，面板正文内必须已剥离
        assert_eq!(
            cleaned.matches(".panel{color:red}").count(),
            1,
            "panel style leaked outside fence:\n{cleaned}"
        );
        assert!(
            cleaned.contains("前后，示例："),
            "inline media not stripped:\n{cleaned}"
        );
    }

    #[test]
    fn converts_rich_html_cards_tables_lists_and_drops_3d_canvas() {
        let html = r#"
<div class="report-card">
  <style>.report-card { border: 1px solid #333; }</style>
  <script>console.log('should vanish')</script>
  <h2>性能对比</h2>
  <ul>
    <li>首帧 <strong>12ms</strong></li>
    <li>内存 <code>48MB</code></li>
  </ul>
  <table>
    <thead><tr><th>指标</th><th>数值</th></tr></thead>
    <tbody><tr><td>FPS</td><td>60</td></tr></tbody>
  </table>
  <canvas id="webgl-scene" width="400" height="300"></canvas>
  <div style="display: none">隐藏内容</div>
</div>"#;

        let md = clean_html_fragment(html);
        assert!(md.contains("## 性能对比"), "heading missing: {md}");
        assert!(md.contains("首帧 **12ms**"), "list/bold missing: {md}");
        assert!(md.contains("`48MB`"), "inline code missing: {md}");
        assert!(
            md.contains("指标") && md.contains("数值"),
            "table header missing: {md}"
        );
        assert!(md.contains("| FPS | 60 |"), "table row missing: {md}");
        assert!(!md.contains("should vanish"), "script leaked: {md}");
        assert!(!md.contains("report-card"), "css leaked: {md}");
        assert!(!md.contains("webgl-scene"), "canvas leaked: {md}");
        assert!(!md.contains("隐藏内容"), "display:none leaked: {md}");
    }

    #[test]
    fn strips_inline_style_spans_and_converts_semantic_inline_tags() {
        let src = "普通文本 <span style=\"color:red\">高亮</span> 与 <b>加粗</b> 换行<br>第二行";
        let md = clean_markdown_html(src);
        assert_eq!(md, "普通文本 高亮 与 **加粗** 换行\n第二行");
    }
}
