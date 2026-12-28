//! 清洗后 Markdown 导出：
//! - 复用 `content_parser::parse_content_segments` 拆分 VCP 协议块（零重复正则）；
//! - **所有 VCP 特殊块保留原始协议标记**，按导出开关决定是否保留；
//! - 普通 Markdown 与 HTML 容器交由 `infra::html2md::export_cleaner` 做词法保护 + 惰性 DOM 剪枝清洗；
//! - 对 `ContentBlock` 执行无 `_ =>` 的穷尽匹配，新增语法变体时编译期强制联动。

use super::{
    format_attachments_markdown, format_export_now, format_message_timestamp, resolve_sender_name,
    ExportContentOptions, ExportContext,
};
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::content_parser::{parse_content_segments, ContentBlock};
use crate::vcp_modules::infra::html2md::{clean_html_fragment, clean_markdown_html};

fn push_section(parts: &mut Vec<String>, text: &str) {
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
}

pub(super) fn sanitize_message_for_export(
    raw_content: &str,
    options: &ExportContentOptions,
) -> String {
    let segments = parse_content_segments(raw_content);
    let mut parts: Vec<String> = Vec::with_capacity(segments.len());

    for segment in segments {
        // 严禁使用 `_ =>`：任何新增 ContentBlock 变体都必须在此显式决策导出行为。
        match &segment.block {
            ContentBlock::Thought { .. } => {
                if options.include_thoughts {
                    push_section(&mut parts, &segment.raw);
                }
            }
            ContentBlock::ToolUse { .. }
            | ContentBlock::JevToolUse { .. }
            | ContentBlock::ToolResult { .. }
            | ContentBlock::ToolCallSummary { .. } => {
                if options.include_tools {
                    push_section(&mut parts, &segment.raw);
                }
            }
            ContentBlock::Diary { .. }
            | ContentBlock::DiaryUpdate { .. }
            | ContentBlock::VoiceGuidance { .. }
            | ContentBlock::DesktopFold { .. } => {
                if options.include_diary_and_meta {
                    push_section(&mut parts, &segment.raw);
                }
            }
            ContentBlock::Style { .. } => {
                // 全局样式块对 Markdown 阅读无意义，直接剥离
            }
            ContentBlock::RoleDivider { .. } | ContentBlock::ButtonClick { .. } => {
                push_section(&mut parts, &segment.raw);
            }
            ContentBlock::HtmlPreview { content, .. } => {
                let cleaned = clean_html_fragment(content);
                if cleaned.is_empty() {
                    parts.push("*[HTML / 3D 交互预览块]*".to_string());
                } else {
                    parts.push(cleaned);
                }
            }
            ContentBlock::Markdown { .. } => {
                let cleaned = if segment.is_html_container {
                    clean_html_fragment(&segment.raw)
                } else {
                    clean_markdown_html(&segment.raw)
                };
                push_section(&mut parts, &cleaned);
            }
        }
    }

    parts.join("\n\n")
}

pub(super) fn render(
    ctx: &ExportContext,
    messages: &[ChatMessage],
    options: &ExportContentOptions,
) -> String {
    let mut entries: Vec<String> = Vec::with_capacity(messages.len());

    for message in messages {
        let sender = resolve_sender_name(message, ctx);
        let ts = format_message_timestamp(message.timestamp);
        let header = if ts.is_empty() {
            format!("**{sender}**")
        } else {
            format!("**{sender}** · `{ts}`")
        };

        let body = sanitize_message_for_export(&message.content, options);
        let attachment_md = message
            .attachments
            .as_deref()
            .filter(|items| !items.is_empty())
            .map(format_attachments_markdown)
            .unwrap_or_default();

        if body.is_empty() && attachment_md.is_empty() {
            continue;
        }

        let mut block = String::new();
        block.push_str(&header);
        block.push_str("\n\n");
        if !body.is_empty() {
            block.push_str(&body);
        }
        if !attachment_md.is_empty() {
            if !body.is_empty() {
                block.push_str("\n\n");
            }
            block.push_str(attachment_md.trim());
        }
        entries.push(block);
    }

    let mut out = String::with_capacity(messages.len() * 512);
    out.push_str(&format!("# {}\n\n", ctx.topic_title));
    out.push_str(&format!(
        "> 会话: {} ({}) · 话题 ID: `{}` · 消息数: {} · 导出时间: {}\n\n",
        ctx.owner_name,
        ctx.owner_type,
        ctx.topic_id,
        entries.len(),
        format_export_now()
    ));

    if !entries.is_empty() {
        out.push_str(&entries.join("\n\n---\n\n"));
        out.push('\n');
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_md_retains_vcp_markers_when_enabled_and_filters_when_disabled() {
        let raw = "[--- VCP元思考链: \"规划\" ---]\n先检索资料\n[--- 元思考链结束 ---]\n\n\
            <<<[TOOL_REQUEST]>>>\ntool_name:「始」Search「末」\n<<<[END_TOOL_REQUEST]>>>\n\n\
            <<<DailyNoteStart>>>\n今日记录\n<<<DailyNoteEnd>>>\n\n\
            <div class=\"panel\"><style>.panel{color:red}</style><h2>结论</h2><p>完成 <strong>100%</strong>。</p></div>";

        let all_on = sanitize_message_for_export(raw, &ExportContentOptions::default());
        assert!(all_on.contains("[--- VCP元思考链: \"规划\" ---]"));
        assert!(all_on.contains("[--- 元思考链结束 ---]"));
        assert!(all_on.contains("<<<[TOOL_REQUEST]>>>"));
        assert!(all_on.contains("<<<DailyNoteStart>>>"));
        assert!(all_on.contains("## 结论"));
        assert!(all_on.contains("**100%**"));
        assert!(!all_on.contains(".panel{color:red}"));

        let only_body = sanitize_message_for_export(
            raw,
            &ExportContentOptions {
                include_thoughts: false,
                include_tools: false,
                include_diary_and_meta: false,
            },
        );
        assert!(!only_body.contains("VCP元思考链"));
        assert!(!only_body.contains("TOOL_REQUEST"));
        assert!(!only_body.contains("DailyNoteStart"));
        assert!(only_body.contains("## 结论"));
        assert!(only_body.contains("**100%**"));

        // Non-HTML code fences stay verbatim while HTML preview fences become placeholder.
        let fenced = "```rust\nfn demo() { println!(\"<div>ok</div>\"); }\n```\n\n\
            ```html\n<div><canvas id=\"c3d\"></canvas></div>\n```";
        let cleaned = sanitize_message_for_export(fenced, &ExportContentOptions::default());
        assert!(cleaned.contains("```rust"));
        assert!(cleaned.contains("*[HTML / 3D 交互预览块]*"));
    }
}
