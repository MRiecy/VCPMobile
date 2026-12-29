//! `app.*` domain handlers: In-App semantic capabilities (Agents, Groups, Topics,
//! Messages/FTS, Diary, Plugin Workspace, and UI Toast notifications).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use super::types::{HostApiError, HostApiErrorCode};
use crate::vcp_modules::agent_service::{self, AgentConfigState};
use crate::vcp_modules::chat::topic_service::{self, TopicSortMode};
use crate::vcp_modules::db_manager::{self, DbState, FtsSearchFilter};
use crate::vcp_modules::diary::diary_types::{DiaryCreateRequest, DiaryNoteKey};
use crate::vcp_modules::diary::{self, DiaryServiceState};
use crate::vcp_modules::group_service::{self, GroupManagerState};
use crate::vcp_modules::message_service;
use crate::vcp_modules::settings_manager::SettingsState;

const PLUGIN_WORKSPACE_DIR_NAME: &str = "plugin_workspace";
const DEFAULT_READ_TEXT_BYTES: usize = 256 * 1024;
const MAX_READ_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_WRITE_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_WORKSPACE_LIST_ENTRIES: usize = 1_000;

fn require_non_empty_str<'a>(params: &'a Value, field: &str) -> Result<&'a str, HostApiError> {
    params
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostApiError::invalid_request(format!("缺少必填字符串参数 '{field}'")))
}

fn optional_trimmed_str(params: &Value, field: &str) -> Result<Option<String>, HostApiError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(HostApiError::invalid_request(format!(
            "参数 '{field}' 必须为字符串"
        ))),
    }
}

fn parse_owner_type(params: &Value, default_agent: bool) -> Result<Option<String>, HostApiError> {
    match optional_trimmed_str(params, "ownerType")? {
        Some(ot) => {
            if ot == "agent" || ot == "group" {
                Ok(Some(ot))
            } else {
                Err(HostApiError::invalid_request(
                    "参数 'ownerType' 仅支持 'agent' 或 'group'",
                ))
            }
        }
        None => {
            if default_agent {
                Ok(Some("agent".to_string()))
            } else {
                Ok(None)
            }
        }
    }
}

fn ensure_db_ready(app: &AppHandle) -> Result<(), HostApiError> {
    if app.try_state::<DbState>().is_none() {
        return Err(HostApiError::execution_failed(
            "应用数据库尚未完成启动初始化，请稍后重试",
        ));
    }
    Ok(())
}

fn map_diary_error(err: String) -> HostApiError {
    if err.starts_with("DIARY_INVALID_REQUEST:") {
        HostApiError::invalid_request(err)
    } else if err.starts_with("DIARY_AUTH_REQUIRED:") || err.starts_with("DIARY_FORBIDDEN:") {
        HostApiError::permission_denied(err)
    } else if err.starts_with("DIARY_TIMEOUT:") {
        HostApiError::new(HostApiErrorCode::Timeout, err)
    } else {
        HostApiError::execution_failed(err)
    }
}

pub async fn handle(app: &AppHandle, method: &str, params: &Value) -> Result<Value, HostApiError> {
    match method {
        "app.agent.list" => handle_agent_list(app).await,
        "app.agent.get" => handle_agent_get(app, params).await,
        "app.group.list" => handle_group_list(app).await,
        "app.group.get" => handle_group_get(app, params).await,
        "app.topic.list" => handle_topic_list(app, params).await,
        "app.topic.read_messages" => handle_topic_read_messages(app, params).await,
        "app.topic.search_messages" => handle_topic_search_messages(app, params).await,
        "app.diary.list_folders" => handle_diary_list_folders(app).await,
        "app.diary.list_notes" => handle_diary_list_notes(app, params).await,
        "app.diary.read_note" => handle_diary_read_note(app, params).await,
        "app.diary.create_note" => handle_diary_create_note(app, params).await,
        "app.workspace.list" => handle_workspace_list(app, params).await,
        "app.workspace.read_text" => handle_workspace_read_text(app, params).await,
        "app.workspace.write_text" => handle_workspace_write_text(app, params).await,
        "app.ui.notify" => handle_ui_notify(app, params).await,
        _ => Err(HostApiError::unknown_method(method)),
    }
}

async fn handle_agent_list(app: &AppHandle) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    if app.try_state::<AgentConfigState>().is_none() {
        return Err(HostApiError::execution_failed("智能体状态尚未初始化"));
    }
    let mut agents = agent_service::get_agents(app.clone(), app.state::<AgentConfigState>())
        .await
        .map_err(HostApiError::execution_failed)?;
    for agent in &mut agents {
        agent.system_prompt.clear();
    }
    Ok(json!({
        "count": agents.len(),
        "agents": agents,
    }))
}

async fn handle_agent_get(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    if app.try_state::<AgentConfigState>().is_none() {
        return Err(HostApiError::execution_failed("智能体状态尚未初始化"));
    }
    let agent_id = require_non_empty_str(params, "agentId")?.to_string();
    let agent = agent_service::read_agent_config(
        app.clone(),
        app.state::<AgentConfigState>(),
        agent_id,
        Some(false),
    )
    .await
    .map_err(HostApiError::execution_failed)?;
    Ok(json!({ "agent": agent }))
}

async fn handle_group_list(app: &AppHandle) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    if app.try_state::<GroupManagerState>().is_none() {
        return Err(HostApiError::execution_failed("群组状态尚未初始化"));
    }
    let groups = group_service::get_groups(app.clone(), app.state::<GroupManagerState>())
        .await
        .map_err(HostApiError::execution_failed)?;
    Ok(json!({
        "count": groups.len(),
        "groups": groups,
    }))
}

async fn handle_group_get(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    if app.try_state::<GroupManagerState>().is_none() {
        return Err(HostApiError::execution_failed("群组状态尚未初始化"));
    }
    let group_id = require_non_empty_str(params, "groupId")?.to_string();
    let group =
        group_service::read_group_config(app.clone(), app.state::<GroupManagerState>(), group_id)
            .await
            .map_err(HostApiError::execution_failed)?;
    Ok(json!({ "group": group }))
}

async fn handle_topic_list(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    let owner_id = require_non_empty_str(params, "ownerId")?.to_string();
    let owner_type = parse_owner_type(params, true)?.unwrap_or_else(|| "agent".to_string());
    let sort_mode = match optional_trimmed_str(params, "sortBy")?.as_deref() {
        None | Some("updated") => TopicSortMode::Updated,
        Some("created") => TopicSortMode::Created,
        Some(other) => {
            return Err(HostApiError::invalid_request(format!(
                "不支持的 sortBy 取值 '{other}'（仅支持 updated | created）"
            )))
        }
    };
    let topics = topic_service::get_topics(
        app.state::<DbState>(),
        owner_id,
        owner_type,
        Some(sort_mode),
    )
    .await
    .map_err(HostApiError::execution_failed)?;
    Ok(json!({
        "count": topics.len(),
        "topics": topics,
    }))
}

async fn handle_topic_read_messages(
    app: &AppHandle,
    params: &Value,
) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    let owner_id = require_non_empty_str(params, "ownerId")?;
    let owner_type = parse_owner_type(params, true)?.unwrap_or_else(|| "agent".to_string());
    let topic_id = require_non_empty_str(params, "topicId")?;
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 50usize,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| HostApiError::invalid_request("参数 'limit' 必须为正整数"))?
            .clamp(1, 200) as usize,
    };
    let before_timestamp =
        match params.get("beforeTimestamp") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_i64().ok_or_else(|| {
                HostApiError::invalid_request("参数 'beforeTimestamp' 必须为整数")
            })?),
        };
    let before_message_id = optional_trimmed_str(params, "beforeMessageId")?;
    if before_timestamp.is_some() != before_message_id.is_some() {
        return Err(HostApiError::invalid_request(
            "分页游标必须同时提供 beforeTimestamp 与 beforeMessageId",
        ));
    }

    let messages = message_service::load_chat_history_internal(
        app,
        owner_id,
        &owner_type,
        topic_id,
        Some(limit),
        None,
        before_timestamp,
        before_message_id.as_deref(),
        true,
        false,
    )
    .await
    .map_err(HostApiError::execution_failed)?;

    let projected: Vec<Value> = messages
        .into_iter()
        .map(|msg| {
            let attachments: Vec<Value> = msg
                .attachments
                .unwrap_or_default()
                .into_iter()
                .map(|att| {
                    json!({
                        "name": att.name,
                        "mimeType": att.r#type,
                        "size": att.size,
                        "hash": att.hash,
                        "status": att.status,
                    })
                })
                .collect();
            json!({
                "id": msg.id,
                "role": msg.role,
                "name": msg.name,
                "agentId": msg.agent_id,
                "groupId": msg.group_id,
                "topicId": msg.topic_id.unwrap_or_else(|| topic_id.to_string()),
                "content": msg.content,
                "timestamp": msg.timestamp,
                "updatedAt": msg.updated_at,
                "finishReason": msg.finish_reason,
                "attachments": attachments,
            })
        })
        .collect();

    Ok(json!({
        "count": projected.len(),
        "messages": projected,
    }))
}

async fn handle_topic_search_messages(
    app: &AppHandle,
    params: &Value,
) -> Result<Value, HostApiError> {
    ensure_db_ready(app)?;
    let query = require_non_empty_str(params, "query")?.to_string();
    if query.chars().count() < 2 {
        return Err(HostApiError::invalid_request(
            "参数 'query' 至少需要 2 个字符",
        ));
    }
    let owner_id = optional_trimmed_str(params, "ownerId")?;
    let owner_type = parse_owner_type(params, false)?;
    if owner_id.is_some() != owner_type.is_some() {
        return Err(HostApiError::invalid_request(
            "按会话归属过滤时必须同时提供 ownerId 与 ownerType",
        ));
    }
    let topic_id = optional_trimmed_str(params, "topicId")?;
    if topic_id.is_some() && owner_id.is_none() {
        return Err(HostApiError::invalid_request(
            "提供 topicId 过滤时必须同时提供 ownerId 与 ownerType",
        ));
    }
    let agent_id = optional_trimmed_str(params, "agentId")?;
    let role = optional_trimmed_str(params, "role")?;
    let sort = optional_trimmed_str(params, "sort")?;
    if let Some(ref s) = sort {
        if s != "time" && s != "rank" {
            return Err(HostApiError::invalid_request(
                "参数 'sort' 仅支持 'time' 或 'rank'",
            ));
        }
    }
    let start_time = match params.get("startTime") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| HostApiError::invalid_request("参数 'startTime' 必须为整数"))?,
        ),
    };
    let end_time = match params.get("endTime") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| HostApiError::invalid_request("参数 'endTime' 必须为整数"))?,
        ),
    };
    let limit = match params.get("limit") {
        None | Some(Value::Null) => Some(30),
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| HostApiError::invalid_request("参数 'limit' 必须为整数"))?
                .clamp(1, 200),
        ),
    };

    let filter = FtsSearchFilter {
        query,
        topic_id,
        owner_id,
        owner_type,
        agent_id,
        role,
        start_time,
        end_time,
        limit,
        before_timestamp: None,
        before_owner_type: None,
        before_owner_id: None,
        before_topic_id: None,
        before_message_id: None,
        sort,
    };

    let db = app.state::<DbState>();
    let hits = db_manager::search_messages_fts_local(&db.pool, &filter, false)
        .await
        .map_err(HostApiError::execution_failed)?;
    Ok(json!({
        "count": hits.len(),
        "hits": hits,
    }))
}

fn ensure_diary_ready(app: &AppHandle) -> Result<(), HostApiError> {
    ensure_db_ready(app)?;
    if app.try_state::<DiaryServiceState>().is_none() || app.try_state::<SettingsState>().is_none()
    {
        return Err(HostApiError::execution_failed("日记服务或配置状态尚未就绪"));
    }
    Ok(())
}

async fn handle_diary_list_folders(app: &AppHandle) -> Result<Value, HostApiError> {
    ensure_diary_ready(app)?;
    let list = diary::diary_list_folders(
        app.clone(),
        app.state::<DiaryServiceState>(),
        app.state::<SettingsState>(),
    )
    .await
    .map_err(map_diary_error)?;
    serde_json::to_value(list).map_err(|e| HostApiError::execution_failed(e.to_string()))
}

async fn handle_diary_list_notes(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    ensure_diary_ready(app)?;
    let folder = require_non_empty_str(params, "folder")?.to_string();
    let notes = diary::diary_list_notes(
        app.clone(),
        app.state::<DiaryServiceState>(),
        app.state::<SettingsState>(),
        folder.clone(),
    )
    .await
    .map_err(map_diary_error)?;
    Ok(json!({
        "folder": folder,
        "count": notes.len(),
        "notes": notes,
    }))
}

async fn handle_diary_read_note(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    ensure_diary_ready(app)?;
    let folder = require_non_empty_str(params, "folder")?.to_string();
    let file = require_non_empty_str(params, "file")?.to_string();
    let doc = diary::diary_get_note(
        app.clone(),
        app.state::<DiaryServiceState>(),
        app.state::<SettingsState>(),
        DiaryNoteKey { folder, file },
    )
    .await
    .map_err(map_diary_error)?;
    serde_json::to_value(doc).map_err(|e| HostApiError::execution_failed(e.to_string()))
}

async fn handle_diary_create_note(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    ensure_diary_ready(app)?;
    let maid = require_non_empty_str(params, "maid")?.to_string();
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'content'"))?
        .to_string();
    let date = optional_trimmed_str(params, "date")?
        .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
    let folder = optional_trimmed_str(params, "folder")?;
    let file_name_suffix = optional_trimmed_str(params, "fileNameSuffix")?;
    let tag = optional_trimmed_str(params, "tag")?;

    let outcome = diary::diary_create_note(
        app.clone(),
        app.state::<DiaryServiceState>(),
        app.state::<SettingsState>(),
        DiaryCreateRequest {
            maid,
            date,
            folder,
            file_name_suffix,
            tag,
            content,
        },
    )
    .await
    .map_err(map_diary_error)?;
    serde_json::to_value(outcome).map_err(|e| HostApiError::execution_failed(e.to_string()))
}

fn sanitize_workspace_relative_segments(
    raw: &str,
    allow_empty: bool,
) -> Result<Vec<String>, HostApiError> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(HostApiError::invalid_request(
            "plugin_workspace 路径必须为相对路径，不允许以 '/' 或 '\\' 开头",
        ));
    }
    if trimmed.contains('\0') || trimmed.contains('\\') || trimmed.contains(':') {
        return Err(HostApiError::invalid_request(
            "plugin_workspace 路径包含非法字符",
        ));
    }
    let stripped = trimmed.trim_matches('/');
    if stripped.is_empty() {
        return if allow_empty {
            Ok(Vec::new())
        } else {
            Err(HostApiError::invalid_request("文件路径不能为空"))
        };
    }
    if stripped.len() > 512 {
        return Err(HostApiError::invalid_request("路径总长度超出上限"));
    }

    let mut segments = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.len() > 180 {
            return Err(HostApiError::invalid_request(
                "路径禁止包含相对目录跳转 ('.' 或 '..') 或空段",
            ));
        }
        segments.push(seg.to_string());
    }
    Ok(segments)
}

fn resolve_safe_workspace_target(
    root_dir: &Path,
    segments: &[String],
) -> Result<(PathBuf, PathBuf, String), HostApiError> {
    fs::create_dir_all(root_dir)
        .map_err(|e| HostApiError::execution_failed(format!("无法创建 plugin_workspace: {e}")))?;
    let canonical_root = fs::canonicalize(root_dir).map_err(|e| {
        HostApiError::execution_failed(format!("无法规范化 plugin_workspace 根目录: {e}"))
    })?;

    let mut target = canonical_root.clone();
    for seg in segments {
        target.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(HostApiError::permission_denied(
                    "禁止通过符号链接访问 plugin_workspace 外部路径",
                ));
            }
        }
    }

    let mut existing_probe = target.as_path();
    while !existing_probe.exists() {
        existing_probe = existing_probe.parent().ok_or_else(|| {
            HostApiError::permission_denied("无法验证 plugin_workspace 父目录边界")
        })?;
    }
    let canonical_existing = fs::canonicalize(existing_probe)
        .map_err(|e| HostApiError::execution_failed(format!("路径边界校验失败: {e}")))?;
    if !canonical_existing.starts_with(&canonical_root) {
        return Err(HostApiError::permission_denied(
            "目标路径越出 plugin_workspace 沙箱边界",
        ));
    }

    let normalized_rel = segments.join("/");
    Ok((canonical_root, target, normalized_rel))
}

fn plugin_workspace_root(app: &AppHandle) -> Result<PathBuf, HostApiError> {
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|e| HostApiError::execution_failed(format!("无法解析 app_data_dir: {e}")))?;
    Ok(app_data.join(PLUGIN_WORKSPACE_DIR_NAME))
}

async fn handle_workspace_list(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let raw_path = optional_trimmed_str(params, "path")?.unwrap_or_default();
    let segments = sanitize_workspace_relative_segments(&raw_path, true)?;
    let root = plugin_workspace_root(app)?;

    tauri::async_runtime::spawn_blocking(move || {
        let (_, target_dir, rel_dir) = resolve_safe_workspace_target(&root, &segments)?;
        if !target_dir.exists() {
            if segments.is_empty() {
                return Ok(json!({ "path": "", "count": 0, "entries": [] }));
            }
            return Err(HostApiError::execution_failed(format!(
                "目录 '{rel_dir}' 不存在"
            )));
        }
        if !target_dir.is_dir() {
            return Err(HostApiError::invalid_request(format!(
                "'{rel_dir}' 不是目录"
            )));
        }

        let read_dir = fs::read_dir(&target_dir)
            .map_err(|e| HostApiError::execution_failed(format!("读取目录失败: {e}")))?;
        let mut entries = Vec::new();

        for item in read_dir {
            if entries.len() >= MAX_WORKSPACE_LIST_ENTRIES {
                break;
            }
            let entry =
                item.map_err(|e| HostApiError::execution_failed(format!("读取目录项失败: {e}")))?;
            let meta = entry
                .metadata()
                .map_err(|e| HostApiError::execution_failed(format!("读取元数据失败: {e}")))?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let entry_rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            entries.push((
                !meta.is_dir(),
                name.clone(),
                json!({
                    "name": name,
                    "relativePath": entry_rel,
                    "isDir": meta.is_dir(),
                    "sizeBytes": if meta.is_file() { meta.len() } else { 0 },
                    "modifiedMs": modified_ms,
                }),
            ));
        }

        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let items: Vec<Value> = entries.into_iter().map(|(_, _, v)| v).collect();

        Ok(json!({
            "path": rel_dir,
            "count": items.len(),
            "entries": items,
        }))
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("工作区列表任务异常: {e}")))?
}

async fn handle_workspace_read_text(
    app: &AppHandle,
    params: &Value,
) -> Result<Value, HostApiError> {
    let raw_path = require_non_empty_str(params, "path")?;
    let segments = sanitize_workspace_relative_segments(raw_path, false)?;
    let max_bytes = match params.get("maxBytes") {
        None | Some(Value::Null) => DEFAULT_READ_TEXT_BYTES,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| HostApiError::invalid_request("参数 'maxBytes' 必须为正整数"))?
            .clamp(1, MAX_READ_TEXT_BYTES as u64) as usize,
    };
    let root = plugin_workspace_root(app)?;

    tauri::async_runtime::spawn_blocking(move || {
        let (_, target_file, rel_path) = resolve_safe_workspace_target(&root, &segments)?;
        let meta = fs::symlink_metadata(&target_file)
            .map_err(|_| HostApiError::execution_failed(format!("文件 '{rel_path}' 不存在")))?;
        if meta.file_type().is_symlink() {
            return Err(HostApiError::permission_denied("禁止读取符号链接文件"));
        }
        if !meta.is_file() {
            return Err(HostApiError::invalid_request(format!(
                "'{rel_path}' 不是普通文件"
            )));
        }

        let total_size = meta.len();
        let file = File::open(&target_file)
            .map_err(|e| HostApiError::execution_failed(format!("打开文件失败: {e}")))?;
        let mut buf = Vec::with_capacity(max_bytes.min(total_size as usize) + 1);
        file.take((max_bytes + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| HostApiError::execution_failed(format!("读取文件失败: {e}")))?;

        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        if buf.contains(&0) {
            return Err(HostApiError::invalid_request(format!(
                "文件 '{rel_path}' 包含二进制数据，无法按 UTF-8 文本读取"
            )));
        }

        let content = match String::from_utf8(buf) {
            Ok(s) => s,
            Err(err) => {
                let valid_up_to = err.utf8_error().valid_up_to();
                let bytes = err.into_bytes();
                if truncated && valid_up_to + 4 >= bytes.len() {
                    String::from_utf8_lossy(&bytes[..valid_up_to]).into_owned()
                } else {
                    return Err(HostApiError::invalid_request(format!(
                        "文件 '{rel_path}' 不是有效的 UTF-8 编码文本"
                    )));
                }
            }
        };

        Ok(json!({
            "path": rel_path,
            "content": content,
            "sizeBytes": total_size,
            "truncated": truncated,
        }))
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("工作区读取任务异常: {e}")))?
}

async fn handle_workspace_write_text(
    app: &AppHandle,
    params: &Value,
) -> Result<Value, HostApiError> {
    let raw_path = require_non_empty_str(params, "path")?;
    let segments = sanitize_workspace_relative_segments(raw_path, false)?;
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| HostApiError::invalid_request("缺少必填字符串参数 'content'"))?
        .to_string();
    if content.len() > MAX_WRITE_TEXT_BYTES {
        return Err(HostApiError::invalid_request(format!(
            "单次写入文本大小不能超过 {} MiB",
            MAX_WRITE_TEXT_BYTES / (1024 * 1024)
        )));
    }
    let append = params
        .get("append")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let create_dirs = params
        .get("createDirs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let root = plugin_workspace_root(app)?;

    tauri::async_runtime::spawn_blocking(move || {
        let (_, target_file, rel_path) = resolve_safe_workspace_target(&root, &segments)?;
        if let Some(parent) = target_file.parent() {
            if !parent.exists() {
                if create_dirs {
                    fs::create_dir_all(parent).map_err(|e| {
                        HostApiError::execution_failed(format!("创建父目录失败: {e}"))
                    })?;
                } else {
                    return Err(HostApiError::execution_failed(
                        "目标父目录不存在且 createDirs 为 false",
                    ));
                }
            }
        }

        if let Ok(meta) = fs::symlink_metadata(&target_file) {
            if meta.file_type().is_symlink() {
                return Err(HostApiError::permission_denied("禁止向符号链接写入数据"));
            }
            if meta.is_dir() {
                return Err(HostApiError::invalid_request(format!(
                    "'{rel_path}' 是已存在的目录，无法作为文件写入"
                )));
            }
        }

        let bytes = content.as_bytes();
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&target_file)
            .map_err(|e| HostApiError::execution_failed(format!("打开写入文件失败: {e}")))?;
        file.write_all(bytes)
            .map_err(|e| HostApiError::execution_failed(format!("写入文件失败: {e}")))?;
        file.flush()
            .map_err(|e| HostApiError::execution_failed(format!("刷盘失败: {e}")))?;

        let final_size = file
            .metadata()
            .map(|m| m.len())
            .unwrap_or(bytes.len() as u64);
        Ok(json!({
            "path": rel_path,
            "bytesWritten": bytes.len(),
            "sizeBytes": final_size,
            "appended": append,
        }))
    })
    .await
    .map_err(|e| HostApiError::execution_failed(format!("工作区写入任务异常: {e}")))?
}

async fn handle_ui_notify(app: &AppHandle, params: &Value) -> Result<Value, HostApiError> {
    let message = require_non_empty_str(params, "message")?.to_string();
    let title =
        optional_trimmed_str(params, "title")?.unwrap_or_else(|| "VCP 插件通知".to_string());
    let level = optional_trimmed_str(params, "level")?.unwrap_or_else(|| "info".to_string());
    if !matches!(level.as_str(), "info" | "success" | "warning" | "error") {
        return Err(HostApiError::invalid_request(
            "参数 'level' 仅支持 info | success | warning | error",
        ));
    }
    let send_native = params
        .get("native")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let payload = json!({
        "level": level,
        "title": title,
        "message": message,
    });

    app.emit("vcp-host-ui-toast", &payload)
        .map_err(|e| HostApiError::execution_failed(format!("发送前端 Toast 事件失败: {e}")))?;

    if send_native {
        let app_clone = app.clone();
        let native_title = title.clone();
        let native_body = message.clone();
        tauri::async_runtime::spawn_blocking(move || {
            tauri_plugin_vcp_mobile::system::send_notification_native(
                app_clone,
                native_title,
                native_body,
            )
        })
        .await
        .map_err(|e| HostApiError::execution_failed(format!("通知任务异常: {e}")))?
        .map_err(HostApiError::execution_failed)?;
    }

    Ok(json!({
        "delivered": true,
        "channel": if send_native { "toast+native" } else { "toast" },
        "level": level,
        "title": title,
        "message": message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_relative_path_rejects_traversal_and_absolute_paths() {
        assert!(sanitize_workspace_relative_segments("", true).is_ok());
        assert!(sanitize_workspace_relative_segments("", false).is_err());
        assert_eq!(
            sanitize_workspace_relative_segments("notes/daily.md", false).ok(),
            Some(vec!["notes".to_string(), "daily.md".to_string()])
        );
        for bad in [
            "../secret.txt",
            "notes/../../secret.txt",
            "/etc/passwd",
            "\\windows\\system32",
            "C:/temp/a.txt",
            "notes/./a.txt",
            "notes\\a.txt",
            "a\0b.txt",
        ] {
            assert!(
                sanitize_workspace_relative_segments(bad, false).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn workspace_sandbox_resolves_inside_root_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("plugin_workspace");
        let segs = sanitize_workspace_relative_segments("sub/hello.txt", false).expect("valid");
        let (canonical_root, target, rel) =
            resolve_safe_workspace_target(&root, &segs).expect("resolved");
        assert_eq!(rel, "sub/hello.txt");
        assert!(target.starts_with(&canonical_root));
    }
}
