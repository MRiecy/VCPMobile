//! 独立单文件 HTML 导出：
//! - 复用 `content_parser::parse_content` 与 `pre_renderer`（含 `syntect` ClassStyle::Spaced 高亮）；
//! - 所有 VCP 特殊块渲染为语义化 `<details>` 折叠卡片，`HtmlPreview` 隔离在 `<iframe sandbox="allow-scripts" srcdoc="...">`；
//! - CAS / 本地图片不导出（仅渲染轻量元信息徽章）；
//! - KaTeX 与 Mermaid 按需挂载 CDN（仅当话题中实际存在公式或 Mermaid 图表时才注入脚本，否则 100% 离线）；
//! - 对 `ContentBlock`、`MarkdownNode`、`InlineNode` 均采用无 `_ =>` 的穷尽匹配。

use super::{
    format_export_now, format_message_timestamp, format_size, resolve_sender_name,
    ExportContentOptions, ExportContext,
};
use crate::vcp_modules::chat_manager::{Attachment, ChatMessage};
use crate::vcp_modules::content_parser::{parse_content, ContentBlock};
use crate::vcp_modules::pre_renderer::markdown_ast::{InlineNode, MarkdownNode};
use crate::vcp_modules::pre_renderer::parse_markdown_to_ast;

const KATEX_CSS_CDN: &str = "https://cdn.jsdelivr.net/npm/katex@0.16.11/dist/katex.min.css";
const KATEX_JS_CDN: &str = "https://cdn.jsdelivr.net/npm/katex@0.16.11/dist/katex.min.js";
const KATEX_AUTORENDER_CDN: &str =
    "https://cdn.jsdelivr.net/npm/katex@0.16.11/dist/contrib/auto-render.min.js";
const MERMAID_JS_CDN: &str = "https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.min.js";

struct HtmlRenderState {
    has_math: bool,
    has_mermaid: bool,
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_safe_external_href(href: &str) -> bool {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("data:text/html"))
}

fn is_remote_http_url(src: &str) -> bool {
    let lower = src.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn render_inline_nodes(nodes: &[InlineNode], state: &mut HtmlRenderState, out: &mut String) {
    for node in nodes {
        match node {
            InlineNode::Text { value } => out.push_str(&escape_html(value)),
            InlineNode::Strong { children, .. } => {
                out.push_str("<strong>");
                render_inline_nodes(children, state, out);
                out.push_str("</strong>");
            }
            InlineNode::Emphasis { children, .. } => {
                out.push_str("<em>");
                render_inline_nodes(children, state, out);
                out.push_str("</em>");
            }
            InlineNode::Strikethrough { children, .. } => {
                out.push_str("<del>");
                render_inline_nodes(children, state, out);
                out.push_str("</del>");
            }
            InlineNode::Code { value } => {
                out.push_str("<code class=\"vcp-inline-code\">");
                out.push_str(&escape_html(value));
                out.push_str("</code>");
            }
            InlineNode::Break => out.push_str("<br>"),
            InlineNode::Link {
                href,
                title,
                children,
                ..
            } => {
                if is_safe_external_href(href) {
                    out.push_str("<a href=\"");
                    out.push_str(&escape_html(href));
                    out.push('"');
                    if let Some(t) = title {
                        if !t.is_empty() {
                            out.push_str(" title=\"");
                            out.push_str(&escape_html(t));
                            out.push('"');
                        }
                    }
                    if is_remote_http_url(href) {
                        out.push_str(" target=\"_blank\" rel=\"noopener noreferrer\"");
                    }
                    out.push('>');
                    render_inline_nodes(children, state, out);
                    out.push_str("</a>");
                } else {
                    render_inline_nodes(children, state, out);
                }
            }
            InlineNode::Image {
                src,
                alt,
                title,
                needs_asset_conversion,
                ..
            } => {
                if *needs_asset_conversion || !is_remote_http_url(src) {
                    let label = if alt.trim().is_empty() {
                        "本地图片未导出".to_string()
                    } else {
                        format!("本地图片未导出: {}", alt.trim())
                    };
                    out.push_str("<span class=\"vcp-local-media-badge\">[");
                    out.push_str(&escape_html(&label));
                    out.push_str("]</span>");
                } else {
                    out.push_str("<img src=\"");
                    out.push_str(&escape_html(src));
                    out.push_str("\" alt=\"");
                    out.push_str(&escape_html(alt));
                    out.push('"');
                    if let Some(t) = title {
                        if !t.is_empty() {
                            out.push_str(" title=\"");
                            out.push_str(&escape_html(t));
                            out.push('"');
                        }
                    }
                    out.push_str(" loading=\"lazy\">");
                }
            }
            InlineNode::InlineMath {
                content,
                display_mode,
                ..
            } => {
                state.has_math = true;
                if *display_mode {
                    out.push_str("<div class=\"vcp-math-block\">$$");
                    out.push_str(&escape_html(content));
                    out.push_str("$$</div>");
                } else {
                    out.push_str("<span class=\"vcp-math-inline\">$");
                    out.push_str(&escape_html(content));
                    out.push_str("$</span>");
                }
            }
            InlineNode::VcpCustom {
                kind,
                value,
                children,
                ..
            } => {
                out.push_str("<span class=\"vcp-custom-chip\" data-kind=\"");
                out.push_str(&escape_html(kind));
                out.push_str("\">");
                if let Some(children) = children {
                    render_inline_nodes(children, state, out);
                } else if let Some(value) = value {
                    out.push_str(&escape_html(value));
                }
                out.push_str("</span>");
            }
            InlineNode::RawHtmlInline { content, .. } => {
                let lower = content.trim().to_ascii_lowercase();
                if lower.starts_with("<img")
                    || lower.starts_with("<audio")
                    || lower.starts_with("<video")
                    || lower.starts_with("<source")
                    || lower.starts_with("<script")
                    || lower.starts_with("</script")
                {
                    // 跳过潜在脚本和未导出本地媒体标签
                } else {
                    out.push_str(content);
                }
            }
        }
    }
}

fn render_markdown_nodes(nodes: &[MarkdownNode], state: &mut HtmlRenderState, out: &mut String) {
    for node in nodes {
        match node {
            MarkdownNode::Paragraph { children, .. } => {
                out.push_str("<p>");
                render_inline_nodes(children, state, out);
                out.push_str("</p>");
            }
            MarkdownNode::Heading {
                level, children, ..
            } => {
                let clamped = (*level).clamp(1, 6);
                out.push_str(&format!("<h{clamped}>"));
                render_inline_nodes(children, state, out);
                out.push_str(&format!("</h{clamped}>"));
            }
            MarkdownNode::CodeBlock {
                lang,
                code,
                highlighted_html,
                ..
            } => {
                let lang_name = lang.as_deref().unwrap_or("").trim();
                if lang_name.eq_ignore_ascii_case("mermaid") {
                    state.has_mermaid = true;
                    out.push_str("<div class=\"vcp-mermaid-wrap\"><div class=\"mermaid\">");
                    out.push_str(&escape_html(code));
                    out.push_str("</div></div>");
                } else {
                    out.push_str("<div class=\"vcp-code-card\">");
                    if !lang_name.is_empty() {
                        out.push_str("<div class=\"vcp-code-lang\">");
                        out.push_str(&escape_html(lang_name));
                        out.push_str("</div>");
                    }
                    if let Some(highlighted) = highlighted_html {
                        out.push_str(highlighted);
                    } else {
                        out.push_str("<pre class=\"vcp-code-block\"><code>");
                        out.push_str(&escape_html(code));
                        out.push_str("</code></pre>");
                    }
                    out.push_str("</div>");
                }
            }
            MarkdownNode::Blockquote { children, .. } => {
                out.push_str("<blockquote>");
                render_markdown_nodes(children, state, out);
                out.push_str("</blockquote>");
            }
            MarkdownNode::List { ordered, items, .. } => {
                let tag = if *ordered { "ol" } else { "ul" };
                out.push_str(&format!("<{tag}>"));
                for item in items {
                    out.push_str("<li>");
                    render_markdown_nodes(item, state, out);
                    out.push_str("</li>");
                }
                out.push_str(&format!("</{tag}>"));
            }
            MarkdownNode::Table { header, rows, .. } => {
                out.push_str("<div class=\"vcp-table-wrap\"><table><thead><tr>");
                for cell in header {
                    out.push_str("<th>");
                    render_inline_nodes(cell, state, out);
                    out.push_str("</th>");
                }
                out.push_str("</tr></thead><tbody>");
                for row in rows {
                    out.push_str("<tr>");
                    for cell in row {
                        out.push_str("<td>");
                        render_inline_nodes(cell, state, out);
                        out.push_str("</td>");
                    }
                    out.push_str("</tr>");
                }
                out.push_str("</tbody></table></div>");
            }
            MarkdownNode::ThematicBreak => out.push_str("<hr>"),
            MarkdownNode::RawHtml { content, .. } => {
                let lower = content.to_ascii_lowercase();
                if lower.contains("<script") {
                    out.push_str("<pre class=\"vcp-code-block\"><code>");
                    out.push_str(&escape_html(content));
                    out.push_str("</code></pre>");
                } else {
                    out.push_str(content);
                }
            }
        }
    }
}

fn render_content_block(
    block: &ContentBlock,
    options: &ExportContentOptions,
    state: &mut HtmlRenderState,
    out: &mut String,
) {
    // 严禁 `_ =>`：任何新增 ContentBlock 变体都在编译期显式处理。
    match block {
        ContentBlock::Markdown { content, nodes, .. } => {
            out.push_str("<div class=\"vcp-markdown-block\">");
            if let Some(nodes) = nodes {
                render_markdown_nodes(nodes, state, out);
            } else if let Some(text) = content {
                let parsed = parse_markdown_to_ast(text);
                render_markdown_nodes(&parsed, state, out);
            }
            out.push_str("</div>");
        }
        ContentBlock::Thought {
            theme,
            content,
            nodes,
            ..
        } => {
            if !options.include_thoughts {
                return;
            }
            let title = if theme.trim().is_empty() {
                "元思考链"
            } else {
                theme.trim()
            };
            out.push_str("<details class=\"vcp-fold vcp-fold-thought\"><summary>");
            out.push_str(&escape_html(title));
            out.push_str("</summary><div class=\"vcp-fold-body vcp-markdown-block\">");
            if let Some(nodes) = nodes {
                render_markdown_nodes(nodes, state, out);
            } else {
                let parsed = parse_markdown_to_ast(content);
                render_markdown_nodes(&parsed, state, out);
            }
            out.push_str("</div></details>");
        }
        ContentBlock::ToolUse {
            tool_name, content, ..
        } => {
            if !options.include_tools {
                return;
            }
            out.push_str("<details class=\"vcp-fold vcp-fold-tool\"><summary>工具调用 · ");
            out.push_str(&escape_html(tool_name));
            out.push_str("</summary><div class=\"vcp-fold-body\"><pre class=\"vcp-raw-pre\">");
            out.push_str(&escape_html(content));
            out.push_str("</pre></div></details>");
        }
        ContentBlock::JevToolUse {
            tool_name, content, ..
        } => {
            if !options.include_tools {
                return;
            }
            let title = if tool_name.trim().is_empty() {
                "JEV 调度请求".to_string()
            } else {
                format!("JEV · {}", tool_name.trim())
            };
            out.push_str("<details class=\"vcp-fold vcp-fold-tool\"><summary>");
            out.push_str(&escape_html(&title));
            out.push_str("</summary><div class=\"vcp-fold-body\"><pre class=\"vcp-raw-pre\">");
            out.push_str(&escape_html(content));
            out.push_str("</pre></div></details>");
        }
        ContentBlock::ToolResult {
            tool_name,
            status,
            details,
            footer,
            ..
        } => {
            if !options.include_tools {
                return;
            }
            out.push_str("<details class=\"vcp-fold vcp-fold-result\"><summary>调用结果 · ");
            out.push_str(&escape_html(tool_name));
            out.push_str(" <span class=\"vcp-badge\">");
            out.push_str(&escape_html(status));
            out.push_str("</span></summary><div class=\"vcp-fold-body\">");
            if !details.is_empty() {
                out.push_str("<dl class=\"vcp-kv-list\">");
                for detail in details {
                    out.push_str("<dt>");
                    out.push_str(&escape_html(&detail.key));
                    out.push_str("</dt><dd><pre class=\"vcp-raw-pre\">");
                    out.push_str(&escape_html(&detail.value));
                    out.push_str("</pre></dd>");
                }
                out.push_str("</dl>");
            }
            if !footer.trim().is_empty() {
                out.push_str("<p class=\"vcp-muted\">");
                out.push_str(&escape_html(footer.trim()));
                out.push_str("</p>");
            }
            out.push_str("</div></details>");
        }
        ContentBlock::ToolCallSummary {
            items, raw_content, ..
        } => {
            if !options.include_tools {
                return;
            }
            out.push_str(
                "<details class=\"vcp-fold vcp-fold-summary\"><summary>本轮工具调用摘要 (",
            );
            out.push_str(&items.len().to_string());
            out.push_str(")</summary><div class=\"vcp-fold-body\">");
            if items.is_empty() {
                out.push_str("<pre class=\"vcp-raw-pre\">");
                out.push_str(&escape_html(raw_content.trim()));
                out.push_str("</pre>");
            } else {
                out.push_str("<ul class=\"vcp-summary-list\">");
                for item in items {
                    out.push_str("<li><code>");
                    out.push_str(&escape_html(&item.tool_name));
                    out.push_str("</code> <span class=\"vcp-badge\">");
                    out.push_str(&escape_html(&item.status));
                    out.push_str("</span></li>");
                }
                out.push_str("</ul>");
            }
            out.push_str("</div></details>");
        }
        ContentBlock::Diary {
            maid,
            date,
            folder,
            content,
            nodes,
            ..
        } => {
            if !options.include_diary_and_meta {
                return;
            }
            out.push_str("<details class=\"vcp-fold vcp-fold-diary\" open><summary>日记 · ");
            out.push_str(&escape_html(maid));
            if !folder.is_empty() {
                out.push_str(" / ");
                out.push_str(&escape_html(folder));
            }
            if !date.is_empty() {
                out.push_str(" · ");
                out.push_str(&escape_html(date));
            }
            out.push_str("</summary><div class=\"vcp-fold-body vcp-markdown-block\">");
            if let Some(nodes) = nodes {
                render_markdown_nodes(nodes, state, out);
            } else {
                let parsed = parse_markdown_to_ast(content);
                render_markdown_nodes(&parsed, state, out);
            }
            out.push_str("</div></details>");
        }
        ContentBlock::DiaryUpdate {
            maid,
            folder,
            target,
            replace,
            ..
        } => {
            if !options.include_diary_and_meta {
                return;
            }
            out.push_str("<details class=\"vcp-fold vcp-fold-diary\"><summary>日记更新 · ");
            out.push_str(&escape_html(maid));
            if !folder.is_empty() {
                out.push_str(" / ");
                out.push_str(&escape_html(folder));
            }
            out.push_str("</summary><div class=\"vcp-fold-body\">");
            out.push_str("<div class=\"vcp-diff-label\">原片段</div><pre class=\"vcp-raw-pre\">");
            out.push_str(&escape_html(target));
            out.push_str(
                "</pre><div class=\"vcp-diff-label\">替换为</div><pre class=\"vcp-raw-pre\">",
            );
            out.push_str(&escape_html(replace));
            out.push_str("</pre></div></details>");
        }
        ContentBlock::VoiceGuidance { content, .. } => {
            if !options.include_diary_and_meta {
                return;
            }
            out.push_str(
                "<div class=\"vcp-voice-guidance\"><span class=\"vcp-badge\">语音指导</span> ",
            );
            out.push_str(&escape_html(content));
            out.push_str("</div>");
        }
        ContentBlock::DesktopFold {
            title,
            summary,
            content,
            ..
        } => {
            if !options.include_diary_and_meta {
                return;
            }
            out.push_str("<details class=\"vcp-fold\"><summary>");
            out.push_str(&escape_html(title));
            if !summary.is_empty() {
                out.push_str(" · ");
                out.push_str(&escape_html(summary));
            }
            out.push_str("</summary><pre class=\"vcp-raw-pre\">");
            out.push_str(&escape_html(content));
            out.push_str("</pre></details>");
        }
        ContentBlock::ButtonClick { content, .. } => {
            out.push_str("<span class=\"vcp-button-chip\">");
            out.push_str(&escape_html(content));
            out.push_str("</span>");
        }
        ContentBlock::HtmlPreview {
            content,
            highlighted_content,
            ..
        } => {
            out.push_str("<div class=\"vcp-preview-card\">");
            out.push_str("<div class=\"vcp-preview-bar\">HTML 富媒体交互预览（沙箱隔离）</div>");
            out.push_str("<iframe class=\"vcp-html-frame\" sandbox=\"allow-scripts\" loading=\"lazy\" srcdoc=\"");
            out.push_str(&escape_html(content));
            out.push_str("\"></iframe>");
            out.push_str("<details class=\"vcp-preview-source\"><summary>查看 HTML 源码</summary>");
            if let Some(highlighted) = highlighted_content {
                out.push_str(highlighted);
            } else {
                out.push_str("<pre class=\"vcp-html-block\"><code>");
                out.push_str(&escape_html(content));
                out.push_str("</code></pre>");
            }
            out.push_str("</details></div>");
        }
        ContentBlock::RoleDivider { role, is_end, .. } => {
            let suffix = if *is_end { " 结束" } else { "" };
            out.push_str("<div class=\"vcp-role-divider\"><span>");
            out.push_str(&escape_html(role));
            out.push_str(suffix);
            out.push_str("</span></div>");
        }
        ContentBlock::Style { .. } => {
            // 不允许对话内 <style> 直接污染整份导出网页的全局样式
        }
    }
}

fn render_attachments_html(attachments: &[Attachment], out: &mut String) {
    if attachments.is_empty() {
        return;
    }
    out.push_str("<div class=\"vcp-attachments\">");
    for att in attachments {
        let name = if att.name.trim().is_empty() {
            "未命名附件"
        } else {
            att.name.trim()
        };
        let mime = if att.r#type.trim().is_empty() {
            "application/octet-stream"
        } else {
            att.r#type.trim()
        };
        out.push_str("<span class=\"vcp-attachment-chip\">");
        out.push_str(&escape_html(name));
        out.push_str(" · ");
        out.push_str(&escape_html(mime));
        out.push_str(" · ");
        out.push_str(&escape_html(&format_size(att.size)));
        out.push_str("</span>");
    }
    out.push_str("</div>");
}

pub(super) fn render(
    ctx: &ExportContext,
    messages: &[ChatMessage],
    options: &ExportContentOptions,
) -> String {
    let mut state = HtmlRenderState {
        has_math: false,
        has_mermaid: false,
    };
    let mut messages_html = String::with_capacity(messages.len() * 1024);
    let mut rendered_count = 0usize;

    for message in messages {
        let blocks = parse_content(&message.content);
        let mut body_html = String::new();
        for block in &blocks {
            render_content_block(block, options, &mut state, &mut body_html);
        }
        let attachments = message.attachments.as_deref().unwrap_or(&[]);
        if body_html.trim().is_empty() && attachments.is_empty() {
            continue;
        }

        rendered_count += 1;
        let sender = resolve_sender_name(message, ctx);
        let role = if message.role.is_empty() {
            "assistant"
        } else {
            message.role.as_str()
        };
        let role_class = if role == "user" {
            "msg-user"
        } else {
            "msg-assistant"
        };
        let ts = format_message_timestamp(message.timestamp);

        messages_html.push_str(&format!("<article class=\"vcp-msg {role_class}\">"));
        messages_html.push_str("<header class=\"vcp-msg-head\">");
        messages_html.push_str("<span class=\"vcp-msg-sender\">");
        messages_html.push_str(&escape_html(&sender));
        messages_html.push_str("</span>");
        messages_html.push_str("<span class=\"vcp-msg-role\">");
        messages_html.push_str(&escape_html(role));
        messages_html.push_str("</span>");
        if !ts.is_empty() {
            messages_html.push_str("<time class=\"vcp-msg-time\">");
            messages_html.push_str(&escape_html(&ts));
            messages_html.push_str("</time>");
        }
        messages_html.push_str("</header>");
        messages_html.push_str("<div class=\"vcp-msg-body\">");
        messages_html.push_str(&body_html);
        render_attachments_html(attachments, &mut messages_html);
        messages_html.push_str("</div></article>");
    }

    let katex_head = if state.has_math {
        format!(
            "<link rel=\"stylesheet\" href=\"{KATEX_CSS_CDN}\">\n\
             <script defer src=\"{KATEX_JS_CDN}\"></script>\n\
             <script defer src=\"{KATEX_AUTORENDER_CDN}\"></script>"
        )
    } else {
        String::new()
    };

    let mermaid_head = if state.has_mermaid {
        format!("<script defer src=\"{MERMAID_JS_CDN}\"></script>")
    } else {
        String::new()
    };

    let runtime_script = if state.has_math || state.has_mermaid {
        let mut s =
            String::from("<script>window.addEventListener('DOMContentLoaded', function() {");
        if state.has_math {
            s.push_str(
                "if (typeof renderMathInElement === 'function') { \
                 renderMathInElement(document.body, { \
                   delimiters: [ \
                     { left: '$$', right: '$$', display: true }, \
                     { left: '$', right: '$', display: false } \
                   ], \
                   throwOnError: false \
                 }); \
                }",
            );
        }
        if state.has_mermaid {
            s.push_str(
                "if (typeof mermaid !== 'undefined') { \
                 var isDark = window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches; \
                 mermaid.initialize({ startOnLoad: true, theme: isDark ? 'dark' : 'default' }); \
                }",
            );
        }
        s.push_str("});</script>");
        s
    } else {
        String::new()
    };

    let title = escape_html(&ctx.topic_title);
    let owner = escape_html(&ctx.owner_name);
    let owner_type = escape_html(&ctx.owner_type);
    let topic_id = escape_html(&ctx.topic_id);
    let exported_at = escape_html(&format_export_now());

    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>{title} - VCP Topic Export</title>
{katex_head}
{mermaid_head}
<style>
:root {{
  color-scheme: light dark;
  --bg: #f6f7f9;
  --surface: #ffffff;
  --surface-soft: #f0f2f5;
  --text: #111827;
  --muted: #6b7280;
  --border: rgba(17, 24, 39, 0.1);
  --accent: #2563eb;
  --code-bg: #f3f4f6;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    --bg: #0b0f17;
    --surface: #111827;
    --surface-soft: #1f2937;
    --text: #e5e7eb;
    --muted: #9ca3af;
    --border: rgba(255, 255, 255, 0.1);
    --accent: #60a5fa;
    --code-bg: #0d1117;
  }}
}}
* {{ box-sizing: border-box; }}
body {{
  margin: 0;
  padding: 24px 16px 48px;
  background: var(--bg);
  color: var(--text);
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  line-height: 1.65;
}}
.vcp-doc {{ max-width: 900px; margin: 0 auto; }}
.vcp-doc-header {{
  padding: 16px 20px;
  background: var(--surface);
  border: 1px solid var(--border);
  border-left: 3px solid var(--accent);
  border-radius: 12px;
  margin-bottom: 18px;
}}
.vcp-doc-header h1 {{ margin: 0 0 6px; font-size: 1.35rem; }}
.vcp-doc-meta {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12px;
  color: var(--muted);
  display: flex;
  flex-wrap: wrap;
  gap: 8px 14px;
}}
.vcp-msg {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  margin-bottom: 14px;
  overflow: hidden;
}}
.vcp-msg.msg-user {{ border-left: 3px solid #10b981; }}
.vcp-msg.msg-assistant {{ border-left: 3px solid var(--accent); }}
.vcp-msg-head {{
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 10px 16px;
  border-bottom: 1px solid var(--border);
  background: var(--surface-soft);
  font-size: 13px;
}}
.vcp-msg-sender {{ font-weight: 700; }}
.vcp-msg-role, .vcp-msg-time, .vcp-badge {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11px;
  color: var(--muted);
}}
.vcp-msg-time {{ margin-left: auto; }}
.vcp-msg-body {{ padding: 14px 16px; min-width: 0; overflow-wrap: anywhere; }}
.vcp-markdown-block h1, .vcp-markdown-block h2, .vcp-markdown-block h3 {{
  color: var(--accent);
  margin: 0.9em 0 0.4em;
}}
.vcp-markdown-block p {{ margin: 0 0 0.7em; }}
.vcp-markdown-block p:last-child {{ margin-bottom: 0; }}
.vcp-markdown-block blockquote {{
  margin: 10px 0;
  padding: 4px 12px;
  border-left: 3px solid var(--accent);
  color: var(--muted);
}}
.vcp-inline-code {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 0.88em;
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--surface-soft);
}}
.vcp-code-card {{
  margin: 10px 0;
  border: 1px solid var(--border);
  border-radius: 8px;
  overflow: hidden;
  background: var(--code-bg);
}}
.vcp-code-lang {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11px;
  color: var(--muted);
  padding: 4px 10px;
  border-bottom: 1px solid var(--border);
}}
pre.vcp-code-block, pre.vcp-html-block, pre.vcp-raw-pre {{
  margin: 0;
  padding: 10px 12px;
  overflow-x: auto;
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12.5px;
  line-height: 1.5;
  background: var(--code-bg);
}}
:is(.vcp-html-block, .vcp-code-block) span {{ display: inline !important; }}
.vcp-code-block .keyword, .vcp-code-block .storage, .vcp-code-block .tag, .vcp-code-block .name,
.vcp-html-block .keyword, .vcp-html-block .storage, .vcp-html-block .tag, .vcp-html-block .name {{ color: #d73a49; }}
.vcp-code-block .attribute, .vcp-code-block .support, .vcp-code-block .constant, .vcp-code-block .numeric,
.vcp-html-block .attribute, .vcp-html-block .support, .vcp-html-block .constant, .vcp-html-block .numeric {{ color: #005cc5; }}
.vcp-code-block .string, .vcp-html-block .string {{ color: #032f62; }}
.vcp-code-block .comment, .vcp-html-block .comment {{ color: #6a737d; font-style: italic; }}
.vcp-code-block .variable, .vcp-html-block .variable {{ color: #e36209; }}
@media (prefers-color-scheme: dark) {{
  .vcp-code-block .keyword, .vcp-code-block .storage, .vcp-code-block .tag, .vcp-code-block .name,
  .vcp-html-block .keyword, .vcp-html-block .storage, .vcp-html-block .tag, .vcp-html-block .name {{ color: #ff7b72; }}
  .vcp-code-block .attribute, .vcp-code-block .support,
  .vcp-html-block .attribute, .vcp-html-block .support {{ color: #79c0ff; }}
  .vcp-code-block .string, .vcp-html-block .string {{ color: #a5d6ff; }}
  .vcp-code-block .comment, .vcp-html-block .comment {{ color: #8b949e; font-style: italic; }}
  .vcp-code-block .constant, .vcp-code-block .numeric,
  .vcp-html-block .constant, .vcp-html-block .numeric {{ color: #d2a8ff; }}
  .vcp-code-block .variable, .vcp-html-block .variable {{ color: #ffa657; }}
  .vcp-code-block .punctuation, .vcp-html-block .punctuation {{ color: #c9d1d9; }}
}}
.vcp-table-wrap {{ overflow-x: auto; margin: 10px 0; }}
table {{ border-collapse: collapse; width: 100%; font-size: 13px; }}
th, td {{ border: 1px solid var(--border); padding: 6px 10px; text-align: left; }}
th {{ background: var(--surface-soft); }}
.vcp-fold {{
  margin: 10px 0;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--surface-soft);
}}
.vcp-fold > summary {{
  cursor: pointer;
  padding: 8px 12px;
  font-size: 13px;
  font-weight: 600;
}}
.vcp-fold-body {{
  padding: 10px 12px;
  border-top: 1px solid var(--border);
  background: var(--surface);
}}
.vcp-preview-card {{
  margin: 10px 0;
  border: 1px solid var(--border);
  border-radius: 8px;
  overflow: hidden;
}}
.vcp-preview-bar {{
  padding: 6px 10px;
  font-size: 11px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  color: var(--muted);
  background: var(--surface-soft);
  border-bottom: 1px solid var(--border);
}}
.vcp-html-frame {{
  width: 100%;
  min-height: 260px;
  border: 0;
  background: #ffffff;
  display: block;
}}
.vcp-preview-source > summary {{
  cursor: pointer;
  padding: 6px 10px;
  font-size: 12px;
  color: var(--muted);
  border-top: 1px solid var(--border);
}}
.vcp-local-media-badge, .vcp-attachment-chip, .vcp-button-chip, .vcp-custom-chip {{
  display: inline-block;
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11.5px;
  padding: 2px 7px;
  border-radius: 6px;
  border: 1px solid var(--border);
  background: var(--surface-soft);
  color: var(--muted);
  margin: 2px 4px 2px 0;
}}
.vcp-attachments {{ margin-top: 10px; padding-top: 8px; border-top: 1px dashed var(--border); }}
.vcp-voice-guidance {{
  margin: 8px 0;
  padding: 8px 12px;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--surface-soft);
  font-size: 13px;
}}
.vcp-role-divider {{
  display: flex;
  align-items: center;
  gap: 10px;
  margin: 10px 0;
  color: var(--muted);
  font-size: 12px;
}}
.vcp-role-divider::before, .vcp-role-divider::after {{
  content: "";
  flex: 1;
  border-bottom: 1px dashed var(--border);
}}
.vcp-kv-list {{ margin: 0; }}
.vcp-kv-list dt {{ font-weight: 600; font-size: 12px; margin-top: 6px; }}
.vcp-kv-list dd {{ margin: 4px 0 0; }}
.vcp-mermaid-wrap {{ overflow-x: auto; margin: 10px 0; padding: 8px; background: var(--surface-soft); border-radius: 8px; }}
img {{ max-width: 100%; height: auto; border-radius: 8px; }}
</style>
</head>
<body>
<main class="vcp-doc">
  <header class="vcp-doc-header">
    <h1>{title}</h1>
    <div class="vcp-doc-meta">
      <span>会话: {owner} ({owner_type})</span>
      <span>话题 ID: {topic_id}</span>
      <span>消息数: {rendered_count}</span>
      <span>导出时间: {exported_at}</span>
    </div>
  </header>
  {messages_html}
</main>
{runtime_script}
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> ExportContext {
        ExportContext {
            topic_title: "HTML 导出测试".to_string(),
            topic_id: "topic_html".to_string(),
            owner_type: "agent".to_string(),
            owner_name: "Aria".to_string(),
        }
    }

    #[test]
    fn conditional_cdn_injected_only_when_math_or_mermaid_present() {
        let plain_msg = ChatMessage {
            role: "assistant".to_string(),
            content: "普通回复 **粗体**\n\n![本地图](cas://abc.png)".to_string(),
            ..Default::default()
        };
        let plain_html = render(&test_ctx(), &[plain_msg], &ExportContentOptions::default());
        assert!(!plain_html.contains("katex.min.js"));
        assert!(!plain_html.contains("mermaid.min.js"));
        assert!(plain_html.contains("[本地图片未导出: 本地图]"));

        let rich_msg = ChatMessage {
            role: "assistant".to_string(),
            content:
                "公式 $E=mc^2$\n\n```mermaid\ngraph TD;\nA-->B;\n```\n\n```html\n<div>3D</div>\n```"
                    .to_string(),
            ..Default::default()
        };
        let rich_html = render(&test_ctx(), &[rich_msg], &ExportContentOptions::default());
        assert!(rich_html.contains("katex.min.js"));
        assert!(rich_html.contains("mermaid.min.js"));
        assert!(rich_html.contains("sandbox=\"allow-scripts\""));
        assert!(rich_html.contains("srcdoc=\"&lt;div&gt;3D&lt;/div&gt;"));
    }
}
