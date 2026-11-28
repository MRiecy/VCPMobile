//! 话题导出子系统：在 Rust 侧直接读取完整历史并写出/分享，避免大文本跨 WebView IPC 内存复制。
//!
//! 联动依赖：
//! - `clean_md.rs` 与 `html.rs` 强依赖 `content_parser::{ContentBlock, parse_content_segments}`
//!   及 `infra::html2md::export_cleaner`；两者均对 `ContentBlock` 做无 `_ =>` 的穷尽匹配。

mod clean_md;
mod html;
mod raw_md;

use crate::vcp_modules::chat_manager::{Attachment, ChatMessage};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::message_service;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};

const MAX_TOPIC_EXPORT_BYTES: u64 = 128 * 1024 * 1024;
const EXPORT_STAGING_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    CleanMarkdown,
    RawMarkdown,
    Html,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportTarget {
    Save,
    Share,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportContentOptions {
    #[serde(default = "default_true")]
    pub include_thoughts: bool,
    #[serde(default = "default_true")]
    pub include_tools: bool,
    #[serde(default = "default_true")]
    pub include_diary_and_meta: bool,
}

fn default_true() -> bool {
    true
}

impl Default for ExportContentOptions {
    fn default() -> Self {
        Self {
            include_thoughts: true,
            include_tools: true,
            include_diary_and_meta: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportTopicRequest {
    pub owner_id: String,
    pub owner_type: String,
    pub topic_id: String,
    pub format: ExportFormat,
    pub target: ExportTarget,
    #[serde(default)]
    pub options: ExportContentOptions,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportTopicResult {
    pub target: ExportTarget,
    pub outcome: String,
    pub file_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    pub message_count: usize,
}

#[derive(Debug, Clone)]
pub(super) struct ExportContext {
    pub topic_title: String,
    pub topic_id: String,
    pub owner_type: String,
    pub owner_name: String,
}

pub(super) fn resolve_sender_name(message: &ChatMessage, ctx: &ExportContext) -> String {
    if let Some(ref name) = message.name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if message.role == "user" {
        return "用户".to_string();
    }
    if !ctx.owner_name.trim().is_empty() {
        return ctx.owner_name.clone();
    }
    "Assistant".to_string()
}

pub(super) fn format_message_timestamp(ts_ms: u64) -> String {
    if ts_ms == 0 {
        return String::new();
    }
    let Ok(ms) = i64::try_from(ts_ms) else {
        return String::new();
    };
    DateTime::from_timestamp_millis(ms)
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

pub(super) fn format_export_now() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

pub(super) fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(super) fn format_attachments_markdown(attachments: &[Attachment]) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let mut out = String::from("> 附件清单（本地 CAS 媒体不随文档导出）:\n");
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
        out.push_str(&format!(
            "> - `{}` ({}, {})\n",
            name,
            mime,
            format_size(att.size)
        ));
    }
    out
}

fn sanitize_filename_stem(title: &str) -> String {
    let mut cleaned = String::with_capacity(title.len().min(60));
    for ch in title.trim().chars() {
        let safe = match ch {
            '/' | '\\' | '?' | '%' | '*' | ':' | '|' | '"' | '<' | '>' => '-',
            c if c.is_control() => ' ',
            c => c,
        };
        cleaned.push(safe);
        if cleaned.chars().count() >= 60 {
            break;
        }
    }
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "topic-export".to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_export_filename(title: &str, format: ExportFormat) -> (String, &'static str) {
    let stem = sanitize_filename_stem(title);
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    match format {
        ExportFormat::CleanMarkdown => (format!("{stem}-{stamp}.md"), "text/markdown"),
        ExportFormat::RawMarkdown => (format!("{stem}-原文-{stamp}.md"), "text/markdown"),
        ExportFormat::Html => (format!("{stem}-{stamp}.html"), "text/html"),
    }
}

async fn prune_stale_export_staging(root: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(root).await else {
        return;
    };
    let now = std::time::SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(elapsed) = now.duration_since(modified) else {
            continue;
        };
        if elapsed.as_secs() >= EXPORT_STAGING_TTL_SECS {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

async fn load_export_context(
    pool: &sqlx::SqlitePool,
    owner_id: &str,
    owner_type: &str,
    topic_id: &str,
) -> Result<ExportContext, String> {
    let topic_row = sqlx::query(
        "SELECT title FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(topic_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?
    .ok_or_else(|| "话题不存在或已删除".to_string())?;

    let topic_title = topic_row
        .try_get::<Option<String>, _>("title")
        .map_err(|error| error.to_string())?
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| topic_id.to_string());

    let owner_query = if owner_type == "group" {
        "SELECT name FROM groups WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL"
    } else {
        "SELECT name FROM agents WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL"
    };
    let owner_name = sqlx::query_scalar::<_, Option<String>>(owner_query)
        .bind(owner_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| owner_id.to_string());

    Ok(ExportContext {
        topic_title,
        topic_id: topic_id.to_string(),
        owner_type: owner_type.to_string(),
        owner_name,
    })
}

fn render_export_content(
    ctx: &ExportContext,
    messages: &[ChatMessage],
    format: ExportFormat,
    options: &ExportContentOptions,
) -> String {
    match format {
        ExportFormat::CleanMarkdown => clean_md::render(ctx, messages, options),
        ExportFormat::RawMarkdown => raw_md::render(ctx, messages),
        ExportFormat::Html => html::render(ctx, messages, options),
    }
}

#[tauri::command]
pub async fn export_topic(
    app_handle: AppHandle,
    request: ExportTopicRequest,
) -> Result<ExportTopicResult, String> {
    if request.owner_type != "agent" && request.owner_type != "group" {
        return Err("无效的会话类型".to_string());
    }
    if request.owner_id.trim().is_empty() || request.topic_id.trim().is_empty() {
        return Err("话题标识不完整".to_string());
    }

    let db_state = app_handle.state::<DbState>();
    let ctx = load_export_context(
        &db_state.pool,
        &request.owner_id,
        &request.owner_type,
        &request.topic_id,
    )
    .await?;

    let history = message_service::load_chat_history_internal(
        &app_handle,
        &request.owner_id,
        &request.owner_type,
        &request.topic_id,
        None,
        None,
        None,
        None,
        true,
        false,
    )
    .await?;

    let export_messages: Vec<ChatMessage> = history
        .into_iter()
        .filter(|msg| msg.role != "system" && msg.is_thinking != Some(true))
        .collect();

    if export_messages.is_empty() {
        return Err("此话题没有可导出的对话内容".to_string());
    }

    let message_count = export_messages.len();
    let format = request.format;
    let options = request.options.clone();
    let ctx_for_worker = ctx.clone();

    let rendered = tokio::task::spawn_blocking(move || {
        render_export_content(&ctx_for_worker, &export_messages, format, &options)
    })
    .await
    .map_err(|error| format!("话题导出渲染失败: {error}"))?;

    if rendered.trim().is_empty() {
        return Err("当前过滤条件下没有可导出的内容".to_string());
    }
    if rendered.len() as u64 > MAX_TOPIC_EXPORT_BYTES {
        return Err("导出内容超出大小限制 (128MB)".to_string());
    }

    let (file_name, mime_type) = build_export_filename(&ctx.topic_title, format);
    let cache_root = app_handle
        .path()
        .app_cache_dir()
        .map_err(|error| error.to_string())?
        .join("topic_exports");
    tokio::fs::create_dir_all(&cache_root)
        .await
        .map_err(|error| error.to_string())?;
    prune_stale_export_staging(&cache_root).await;

    let staging_dir = cache_root.join(uuid::Uuid::new_v4().to_string());
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .map_err(|error| error.to_string())?;
    let staged_file: PathBuf = staging_dir.join(&file_name);
    if let Err(error) = tokio::fs::write(&staged_file, rendered.as_bytes()).await {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        return Err(format!("写入导出临时文件失败: {error}"));
    }

    let staged_path = staged_file.to_string_lossy().into_owned();
    let result = match request.target {
        ExportTarget::Save => {
            let saved = tauri_plugin_vcp_mobile::system::save_file_to_downloads(
                app_handle,
                staged_path,
                file_name.clone(),
                Some(mime_type.to_string()),
                MAX_TOPIC_EXPORT_BYTES,
            )
            .await;
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let info = saved?;
            ExportTopicResult {
                target: ExportTarget::Save,
                outcome: "saved".to_string(),
                file_name: info.display_name,
                uri: Some(info.uri),
                message_count,
            }
        }
        ExportTarget::Share => {
            let shared = tauri_plugin_vcp_mobile::system::open_file_native(
                app_handle,
                staged_path,
                Some("share".to_string()),
                None,
                Some(file_name.clone()),
            )
            .await;
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let action_res = shared?;
            ExportTopicResult {
                target: ExportTarget::Share,
                outcome: action_res.outcome,
                file_name,
                uri: None,
                message_count,
            }
        }
    };

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_replaces_illegal_chars_and_falls_back() {
        assert_eq!(sanitize_filename_stem("a/b:c*d?"), "a-b-c-d-");
        assert_eq!(sanitize_filename_stem("   ...  "), "topic-export");
    }

    #[test]
    fn build_export_filename_uses_expected_suffixes_and_extensions() {
        let (clean, clean_mime) = build_export_filename("Demo", ExportFormat::CleanMarkdown);
        assert!(clean.starts_with("Demo-") && clean.ends_with(".md"));
        assert!(!clean.contains("-原文-"));
        assert_eq!(clean_mime, "text/markdown");

        let (raw, raw_mime) = build_export_filename("Demo", ExportFormat::RawMarkdown);
        assert!(raw.starts_with("Demo-原文-") && raw.ends_with(".md"));
        assert_eq!(raw_mime, "text/markdown");

        let (html, html_mime) = build_export_filename("Demo", ExportFormat::Html);
        assert!(html.starts_with("Demo-") && html.ends_with(".html"));
        assert_eq!(html_mime, "text/html");
    }
}
