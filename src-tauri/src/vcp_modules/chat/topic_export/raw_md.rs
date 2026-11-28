//! Markdown 原文导出：完整保留每条消息的原始输出文本与协议标记，不做 HTML/VCP 清洗。

use super::{
    format_attachments_markdown, format_export_now, format_message_timestamp, resolve_sender_name,
    ExportContext,
};
use crate::vcp_modules::chat_manager::ChatMessage;

pub(super) fn render(ctx: &ExportContext, messages: &[ChatMessage]) -> String {
    let mut out = String::with_capacity(messages.len() * 512);
    out.push_str(&format!("# {}\n\n", ctx.topic_title));
    out.push_str("> 模式: Markdown 原文（保留全部原始输出与 VCP 协议标记）\n");
    out.push_str(&format!(
        "> 会话: {} ({}) · 话题 ID: `{}`\n",
        ctx.owner_name, ctx.owner_type, ctx.topic_id
    ));
    out.push_str(&format!(
        "> 消息数: {} · 导出时间: {}\n\n",
        messages.len(),
        format_export_now()
    ));

    for (index, message) in messages.iter().enumerate() {
        let sender = resolve_sender_name(message, ctx);
        let role = if message.role.is_empty() {
            "unknown"
        } else {
            message.role.as_str()
        };
        let ts = format_message_timestamp(message.timestamp);

        out.push_str(&format!("===== 消息 {} =====\n", index + 1));
        out.push_str(&format!("Role: {role}\n"));
        out.push_str(&format!("Sender: {sender}\n"));
        if let Some(ref agent_id) = message.agent_id {
            if !agent_id.is_empty() {
                out.push_str(&format!("AgentId: {agent_id}\n"));
            }
        }
        if !ts.is_empty() {
            out.push_str(&format!("Timestamp: {ts}\n"));
        }
        out.push('\n');
        out.push_str(message.content.trim_end());
        out.push('\n');

        if let Some(ref attachments) = message.attachments {
            if !attachments.is_empty() {
                out.push('\n');
                out.push_str(&format_attachments_markdown(attachments));
            }
        }
        out.push('\n');
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::chat_manager::Attachment;

    #[test]
    fn raw_markdown_preserves_original_content_and_vcp_markers() {
        let ctx = ExportContext {
            topic_title: "测试话题".to_string(),
            topic_id: "topic_1".to_string(),
            owner_type: "agent".to_string(),
            owner_name: "Aria".to_string(),
        };
        let msg = ChatMessage {
            id: "m1".to_string(),
            role: "assistant".to_string(),
            name: Some("Aria".to_string()),
            content: "<div style=\"color:red\">富文本</div>\n<<<[TOOL_REQUEST]>>>\ntool_name:「始」Demo「末」\n<<<[END_TOOL_REQUEST]>>>".to_string(),
            timestamp: 1_700_000_000_000,
            attachments: Some(vec![Attachment {
                name: "diagram.png".to_string(),
                r#type: "image/png".to_string(),
                size: 2048,
                ..Default::default()
            }]),
            ..Default::default()
        };

        let rendered = render(&ctx, &[msg]);
        assert!(rendered.contains("# 测试话题"));
        assert!(rendered.contains("===== 消息 1 ====="));
        assert!(rendered.contains("<div style=\"color:red\">富文本</div>"));
        assert!(rendered.contains("<<<[TOOL_REQUEST]>>>"));
        assert!(rendered.contains("diagram.png"));
    }
}
