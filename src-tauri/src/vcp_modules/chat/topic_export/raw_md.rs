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
