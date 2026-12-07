//! `/workspace` 工作区文件管理与聊天附件桥接命令。
//!
//! 面向移动端「工作区」页签：列表、文本预览、建目录、从手机导入、删除、
//! 以及将工作区产物暂存为聊天附件（经 `file_manager` 统一入库）。

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, State};
use uuid::Uuid;

use super::runtime::MobileCliRuntimeState;
use crate::vcp_modules::infra::file_manager::get_upload_staging_dir;

const DEFAULT_PREVIEW_BYTES: usize = 256 * 1024;
const MAX_PREVIEW_BYTES: usize = 512 * 1024;
const MAX_LIST_ENTRIES: usize = 2_000;
const MAX_USAGE_WALK_ENTRIES: usize = 50_000;
const MAX_CHAT_STAGE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub name: String,
    pub relative_path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceListing {
    pub current_path: String,
    pub entries: Vec<WorkspaceEntry>,
    pub total_bytes: u64,
    pub budget_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFilePreview {
    pub relative_path: String,
    pub name: String,
    pub size_bytes: u64,
    pub is_binary: bool,
    pub truncated: bool,
    pub content: String,
    pub host_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceChatStageResult {
    pub staged_path: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

#[tauri::command]
pub async fn list_vcp_cli_workspace<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, MobileCliRuntimeState>,
    path: Option<String>,
) -> Result<WorkspaceListing, String> {
    let (workspace_root, budget_bytes) = state.workspace_root(&app).await?;
    let relative = path.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        list_workspace_blocking(&workspace_root, &relative, budget_bytes)
    })
    .await
    .map_err(|error| format!("工作区扫描任务失败: {error}"))?
}

#[tauri::command]
pub async fn read_vcp_cli_workspace_file<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, MobileCliRuntimeState>,
    relative_path: String,
    max_bytes: Option<usize>,
) -> Result<WorkspaceFilePreview, String> {
    let (workspace_root, _) = state.workspace_root(&app).await?;
    let limit = max_bytes
        .unwrap_or(DEFAULT_PREVIEW_BYTES)
        .clamp(1, MAX_PREVIEW_BYTES);
    tauri::async_runtime::spawn_blocking(move || {
        read_workspace_file_blocking(&workspace_root, &relative_path, limit)
    })
    .await
    .map_err(|error| format!("读取工作区文件失败: {error}"))?
}

#[tauri::command]
pub async fn create_vcp_cli_workspace_dir<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, MobileCliRuntimeState>,
    relative_path: String,
) -> Result<WorkspaceEntry, String> {
    let (workspace_root, _) = state.workspace_root(&app).await?;
    tauri::async_runtime::spawn_blocking(move || {
        create_workspace_dir_blocking(&workspace_root, &relative_path)
    })
    .await
    .map_err(|error| format!("创建目录失败: {error}"))?
}

#[tauri::command]
pub async fn import_file_to_vcp_cli_workspace<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, MobileCliRuntimeState>,
    source_path: String,
    target_dir: Option<String>,
    file_name: String,
) -> Result<WorkspaceEntry, String> {
    let (workspace_root, budget_bytes) = state.workspace_root(&app).await?;
    let cache_root = app
        .path()
        .app_cache_dir()
        .map_err(|error| format!("无法解析应用缓存目录: {error}"))?;
    let target_dir = target_dir.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        import_file_blocking(
            &workspace_root,
            &cache_root,
            Path::new(&source_path),
            &target_dir,
            &file_name,
            budget_bytes,
        )
    })
    .await
    .map_err(|error| format!("导入工作区文件失败: {error}"))?
}

#[tauri::command]
pub async fn delete_vcp_cli_workspace_entry<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, MobileCliRuntimeState>,
    relative_path: String,
) -> Result<(), String> {
    let (workspace_root, _) = state.workspace_root(&app).await?;
    tauri::async_runtime::spawn_blocking(move || {
        delete_workspace_entry_blocking(&workspace_root, &relative_path)
    })
    .await
    .map_err(|error| format!("删除工作区条目失败: {error}"))?
}

#[tauri::command]
pub async fn stage_vcp_cli_workspace_file_for_chat<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, MobileCliRuntimeState>,
    relative_path: String,
) -> Result<WorkspaceChatStageResult, String> {
    let (workspace_root, _) = state.workspace_root(&app).await?;
    let staging_root = get_upload_staging_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        stage_file_for_chat_blocking(&workspace_root, &staging_root, &relative_path)
    })
    .await
    .map_err(|error| format!("暂存聊天附件失败: {error}"))?
}

fn sanitize_relative_path(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err("路径包含非法字符".to_string());
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("路径不允许包含相对跳转".to_string());
        }
        parts.push(segment.to_string());
    }
    Ok(parts)
}

fn sanitize_leaf_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', '\0'])
    {
        return Err("文件名不合法".to_string());
    }
    let candidate = Path::new(trimmed);
    let mut components = candidate.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed.to_string()),
        _ => Err("文件名必须是单级合法名称".to_string()),
    }
}

fn join_relative(parts: &[String]) -> String {
    parts.join("/")
}

fn canonical_workspace_root(root: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(root).map_err(|error| format!("无法初始化工作区目录: {error}"))?;
    fs::canonicalize(root).map_err(|error| format!("无法解析工作区根目录: {error}"))
}

fn resolve_existing_inside(canonical_root: &Path, parts: &[String]) -> Result<PathBuf, String> {
    let mut candidate = canonical_root.to_path_buf();
    for part in parts {
        candidate.push(part);
    }
    let canonical =
        fs::canonicalize(&candidate).map_err(|error| format!("路径不存在或不可访问: {error}"))?;
    if !canonical.starts_with(canonical_root) {
        return Err("路径超出 /workspace 边界".to_string());
    }
    Ok(canonical)
}

fn modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn compute_workspace_bytes(root: &Path) -> u64 {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0_usize;
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            visited += 1;
            if visited > MAX_USAGE_WALK_ENTRIES {
                return total;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push(entry.path());
            } else if meta.file_type().is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn list_workspace_blocking(
    workspace_root: &Path,
    relative: &str,
    budget_bytes: u64,
) -> Result<WorkspaceListing, String> {
    let canonical_root = canonical_workspace_root(workspace_root)?;
    let parts = sanitize_relative_path(relative)?;
    let target_dir = resolve_existing_inside(&canonical_root, &parts)?;
    let target_meta =
        fs::metadata(&target_dir).map_err(|error| format!("无法读取目录元数据: {error}"))?;
    if !target_meta.is_dir() {
        return Err("目标路径不是目录".to_string());
    }

    let current_path = join_relative(&parts);
    let mut entries = Vec::new();
    for entry in fs::read_dir(&target_dir).map_err(|error| format!("读取目录失败: {error}"))? {
        if entries.len() >= MAX_LIST_ENTRIES {
            break;
        }
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let entry_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        let (is_dir, size_bytes, host_path) = if meta.file_type().is_symlink() {
            match fs::canonicalize(&entry_path) {
                Ok(resolved) if resolved.starts_with(&canonical_root) => {
                    let Ok(target_meta) = fs::metadata(&resolved) else {
                        continue;
                    };
                    (
                        target_meta.is_dir(),
                        if target_meta.is_file() {
                            target_meta.len()
                        } else {
                            0
                        },
                        target_meta
                            .is_file()
                            .then(|| resolved.to_string_lossy().into_owned()),
                    )
                }
                _ => continue,
            }
        } else {
            (
                meta.is_dir(),
                if meta.is_file() { meta.len() } else { 0 },
                meta.is_file()
                    .then(|| entry_path.to_string_lossy().into_owned()),
            )
        };
        let entry_relative = if current_path.is_empty() {
            name.clone()
        } else {
            format!("{current_path}/{name}")
        };
        entries.push(WorkspaceEntry {
            name,
            relative_path: entry_relative,
            is_dir,
            size_bytes,
            modified_ms: modified_ms(&meta),
            host_path,
        });
    }

    entries.sort_by(|left, right| {
        right
            .is_dir
            .cmp(&left.is_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });

    Ok(WorkspaceListing {
        current_path,
        entries,
        total_bytes: compute_workspace_bytes(&canonical_root),
        budget_bytes,
    })
}

fn read_workspace_file_blocking(
    workspace_root: &Path,
    relative_path: &str,
    max_bytes: usize,
) -> Result<WorkspaceFilePreview, String> {
    let canonical_root = canonical_workspace_root(workspace_root)?;
    let parts = sanitize_relative_path(relative_path)?;
    if parts.is_empty() {
        return Err("不能预览工作区根目录".to_string());
    }
    let target = resolve_existing_inside(&canonical_root, &parts)?;
    let meta = fs::metadata(&target).map_err(|error| format!("读取文件信息失败: {error}"))?;
    if !meta.is_file() {
        return Err("目标不是普通文件".to_string());
    }
    let size_bytes = meta.len();
    let mut file = File::open(&target).map_err(|error| format!("打开文件失败: {error}"))?;
    let mut buffer = Vec::new();
    let read_limit = (max_bytes as u64).saturating_add(1);
    file.by_ref()
        .take(read_limit)
        .read_to_end(&mut buffer)
        .map_err(|error| format!("读取文件内容失败: {error}"))?;
    let truncated = buffer.len() > max_bytes;
    if truncated {
        buffer.truncate(max_bytes);
    }

    let (is_binary, content) = decode_preview_bytes(&buffer, truncated);
    let name = parts.last().cloned().unwrap_or_default();
    Ok(WorkspaceFilePreview {
        relative_path: join_relative(&parts),
        name,
        size_bytes,
        is_binary,
        truncated,
        content,
        host_path: target.to_string_lossy().into_owned(),
    })
}

fn decode_preview_bytes(bytes: &[u8], truncated: bool) -> (bool, String) {
    if bytes.contains(&0) {
        return (true, String::new());
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => (false, text.to_string()),
        Err(error) => {
            if truncated && error.error_len().is_none() {
                // 截断恰好落在多字节 UTF-8 字符中间，保留前面合法部分。
                let valid = &bytes[..error.valid_up_to()];
                match std::str::from_utf8(valid) {
                    Ok(text) => (false, text.to_string()),
                    Err(_) => (true, String::new()),
                }
            } else {
                (true, String::new())
            }
        }
    }
}

fn create_workspace_dir_blocking(
    workspace_root: &Path,
    relative_path: &str,
) -> Result<WorkspaceEntry, String> {
    let canonical_root = canonical_workspace_root(workspace_root)?;
    let parts = sanitize_relative_path(relative_path)?;
    if parts.is_empty() {
        return Err("目录名称不能为空".to_string());
    }
    let parent_parts = &parts[..parts.len() - 1];
    let leaf = sanitize_leaf_name(parts.last().map(String::as_str).unwrap_or(""))?;
    let parent_dir = resolve_existing_inside(&canonical_root, parent_parts)?;
    if !parent_dir.is_dir() {
        return Err("父路径不是目录".to_string());
    }
    let destination = parent_dir.join(&leaf);
    if destination.exists() {
        return Err(format!("已存在同名条目: {leaf}"));
    }
    fs::create_dir(&destination).map_err(|error| format!("创建目录失败: {error}"))?;
    let meta = fs::metadata(&destination).map_err(|error| format!("读取目录状态失败: {error}"))?;
    Ok(WorkspaceEntry {
        name: leaf,
        relative_path: join_relative(&parts),
        is_dir: true,
        size_bytes: 0,
        modified_ms: modified_ms(&meta),
        host_path: None,
    })
}

fn unique_destination_name(dir: &Path, desired: &str) -> String {
    if !dir.join(desired).exists() {
        return desired.to_string();
    }
    let (stem, ext) = match desired.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, Some(ext)),
        _ => (desired, None),
    };
    for index in 1..=9_999 {
        let candidate = match ext {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        if !dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{}-{desired}", Uuid::new_v4())
}

fn import_file_blocking(
    workspace_root: &Path,
    cache_root: &Path,
    source_path: &Path,
    target_dir_relative: &str,
    file_name: &str,
    budget_bytes: u64,
) -> Result<WorkspaceEntry, String> {
    let canonical_cache =
        fs::canonicalize(cache_root).map_err(|error| format!("无法解析缓存目录: {error}"))?;
    let canonical_source =
        fs::canonicalize(source_path).map_err(|error| format!("导入源文件不存在: {error}"))?;
    if !canonical_source.starts_with(&canonical_cache) {
        return Err("仅支持从系统文件选择器导入文件".to_string());
    }
    let source_meta =
        fs::metadata(&canonical_source).map_err(|error| format!("无法读取源文件信息: {error}"))?;
    if !source_meta.is_file() {
        return Err("导入目标不是普通文件".to_string());
    }

    let canonical_root = canonical_workspace_root(workspace_root)?;
    let used = compute_workspace_bytes(&canonical_root);
    if used.saturating_add(source_meta.len()) > budget_bytes {
        return Err("导入后将超出工作区空间配额".to_string());
    }

    let target_parts = sanitize_relative_path(target_dir_relative)?;
    let target_dir = resolve_existing_inside(&canonical_root, &target_parts)?;
    if !target_dir.is_dir() {
        return Err("目标位置不是目录".to_string());
    }

    let clean_name = sanitize_leaf_name(file_name)?;
    let final_name = unique_destination_name(&target_dir, &clean_name);
    let destination = target_dir.join(&final_name);

    let mut input =
        File::open(&canonical_source).map_err(|error| format!("无法打开源文件: {error}"))?;
    let mut output =
        File::create(&destination).map_err(|error| format!("无法写入工作区文件: {error}"))?;
    if let Err(error) = io::copy(&mut input, &mut output) {
        let _ = fs::remove_file(&destination);
        return Err(format!("复制文件失败: {error}"));
    }
    let meta = fs::metadata(&destination).map_err(|error| format!("读取写入结果失败: {error}"))?;

    let relative_path = if target_parts.is_empty() {
        final_name.clone()
    } else {
        format!("{}/{final_name}", join_relative(&target_parts))
    };
    Ok(WorkspaceEntry {
        name: final_name,
        relative_path,
        is_dir: false,
        size_bytes: meta.len(),
        modified_ms: modified_ms(&meta),
        host_path: Some(destination.to_string_lossy().into_owned()),
    })
}

fn delete_workspace_entry_blocking(
    workspace_root: &Path,
    relative_path: &str,
) -> Result<(), String> {
    let canonical_root = canonical_workspace_root(workspace_root)?;
    let parts = sanitize_relative_path(relative_path)?;
    if parts.is_empty() {
        return Err("不能删除 /workspace 根目录".to_string());
    }
    let parent_parts = &parts[..parts.len() - 1];
    let leaf = parts.last().cloned().unwrap_or_default();
    let parent_dir = resolve_existing_inside(&canonical_root, parent_parts)?;
    let target = parent_dir.join(&leaf);
    let meta =
        fs::symlink_metadata(&target).map_err(|error| format!("目标条目不存在: {error}"))?;

    if meta.file_type().is_symlink() {
        fs::remove_file(&target).map_err(|error| format!("删除链接失败: {error}"))?;
        return Ok(());
    }

    let canonical_target =
        fs::canonicalize(&target).map_err(|error| format!("解析目标路径失败: {error}"))?;
    if canonical_target == canonical_root || !canonical_target.starts_with(&canonical_root) {
        return Err("拒绝删除工作区外路径".to_string());
    }
    if meta.is_dir() {
        fs::remove_dir_all(&canonical_target).map_err(|error| format!("删除目录失败: {error}"))
    } else {
        fs::remove_file(&canonical_target).map_err(|error| format!("删除文件失败: {error}"))
    }
}

fn stage_file_for_chat_blocking(
    workspace_root: &Path,
    staging_root: &Path,
    relative_path: &str,
) -> Result<WorkspaceChatStageResult, String> {
    let canonical_root = canonical_workspace_root(workspace_root)?;
    let parts = sanitize_relative_path(relative_path)?;
    if parts.is_empty() {
        return Err("不能发送目录".to_string());
    }
    let target = resolve_existing_inside(&canonical_root, &parts)?;
    let meta = fs::metadata(&target).map_err(|error| format!("读取文件信息失败: {error}"))?;
    if !meta.is_file() {
        return Err("只能将普通文件发送回聊天".to_string());
    }
    if meta.len() > MAX_CHAT_STAGE_BYTES {
        return Err("文件超过聊天附件上限 (512 MB)".to_string());
    }

    let name = parts.last().cloned().unwrap_or_else(|| "file".to_string());
    fs::create_dir_all(staging_root).map_err(|error| format!("创建附件暂存目录失败: {error}"))?;
    let staged_name = format!("cli-{}-{name}", Uuid::new_v4());
    let staged_path = staging_root.join(staged_name);
    fs::copy(&target, &staged_path).map_err(|error| format!("复制暂存附件失败: {error}"))?;

    let mime_type = guess_mime_type(&name).to_string();
    Ok(WorkspaceChatStageResult {
        staged_path: staged_path.to_string_lossy().into_owned(),
        name,
        mime_type,
        size_bytes: meta.len(),
    })
}

fn guess_mime_type(file_name: &str) -> &'static str {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("md" | "markdown") => "text/markdown",
        Some("csv") => "text/csv",
        Some("txt" | "log" | "py" | "sh" | "rs" | "ts" | "js" | "yaml" | "yml" | "toml") => {
            "text/plain"
        }
        Some("html" | "htm") => "text/html",
        Some("zip") => "application/zip",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_sorts_directories_before_files_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("workspace tempdir");
        fs::write(dir.path().join("b.txt"), b"hello").expect("write file");
        fs::create_dir(dir.path().join("alpha")).expect("create dir");
        fs::write(dir.path().join("alpha/nested.py"), b"print(1)").expect("write nested");

        let listing = list_workspace_blocking(dir.path(), "", 1024 * 1024).expect("list root");
        assert_eq!(listing.current_path, "");
        assert_eq!(listing.entries.len(), 2);
        assert!(listing.entries[0].is_dir);
        assert_eq!(listing.entries[0].name, "alpha");
        assert!(!listing.entries[1].is_dir);
        assert_eq!(listing.entries[1].name, "b.txt");
        assert_eq!(listing.total_bytes, 13);

        assert!(list_workspace_blocking(dir.path(), "../outside", 1024).is_err());
    }

    #[test]
    fn preview_distinguishes_text_truncated_utf8_and_binary() {
        let dir = tempfile::tempdir().expect("workspace tempdir");
        fs::write(dir.path().join("note.txt"), "你好世界".as_bytes()).expect("write utf8");
        fs::write(dir.path().join("bin.dat"), [0_u8, 1, 2, 3]).expect("write binary");

        let text = read_workspace_file_blocking(dir.path(), "note.txt", 4).expect("read truncated");
        assert!(!text.is_binary);
        assert!(text.truncated);
        assert_eq!(text.content, "你");

        let bin = read_workspace_file_blocking(dir.path(), "bin.dat", 64).expect("read binary");
        assert!(bin.is_binary);
        assert!(bin.content.is_empty());
    }

    #[test]
    fn import_deduplicates_name_and_delete_protects_root() {
        let workspace = tempfile::tempdir().expect("workspace");
        let cache = tempfile::tempdir().expect("cache");
        let picked = cache.path().join("pick.txt");
        fs::write(&picked, b"content").expect("write picked");

        let first = import_file_blocking(
            workspace.path(),
            cache.path(),
            &picked,
            "",
            "report.txt",
            1024 * 1024,
        )
        .expect("first import");
        let second = import_file_blocking(
            workspace.path(),
            cache.path(),
            &picked,
            "",
            "report.txt",
            1024 * 1024,
        )
        .expect("second import");
        assert_eq!(first.name, "report.txt");
        assert_eq!(second.name, "report (1).txt");

        assert!(delete_workspace_entry_blocking(workspace.path(), "").is_err());
        delete_workspace_entry_blocking(workspace.path(), "report (1).txt").expect("delete file");
        assert!(!workspace.path().join("report (1).txt").exists());
    }
}
