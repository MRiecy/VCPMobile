//! Persistent user plugin storage (`app_data_dir()/plugins/<PluginName>/`),
//! isolated per-plugin KV store (`kv.json`), Distributed allowlist (`plugin_allowlist.json`),
//! and zip-slip-protected `.zip` / `.vcpplugin` archive importer.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use uuid::Uuid;
use zip::ZipArchive;

use crate::vcp_modules::cli::manifest::VCP_MOBILE_CLI_TOOL_NAME;

use super::manifest::{
    resolve_primary_script_filename, validate_plugin_manifest, validate_safe_relative_script_path,
};
use super::types::{PluginManifest, PluginSourceFiles, UpsertUserPluginRequest};

pub const MANIFEST_FILENAME: &str = "plugin-manifest.json";
pub const CONFIG_FILENAME: &str = "config.json";
pub const KV_FILENAME: &str = "kv.json";
pub const ALLOWLIST_FILENAME: &str = "plugin_allowlist.json";

const ALLOWLIST_SCHEMA_VERSION: u32 = 1;
const MAX_ALLOWLIST_BYTES: u64 = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 512 * 1024;
const MAX_SCRIPT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_KV_BYTES: usize = 1024 * 1024;
const MAX_KV_KEYS: usize = 1024;
const MAX_KV_KEY_BYTES: usize = 256;
pub const MAX_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 256;

#[derive(Debug, Clone)]
pub struct StoredUserPlugin {
    pub dir: PathBuf,
    pub manifest: PluginManifest,
    pub config_values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowlistLoadState {
    Uninitialized,
    Ready,
    RecoveredDisabled,
    PersistenceError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowlistStatus {
    pub state: AllowlistLoadState,
    pub message: Option<String>,
}

impl AllowlistStatus {
    pub fn uninitialized() -> Self {
        Self {
            state: AllowlistLoadState::Uninitialized,
            message: None,
        }
    }

    pub fn ready() -> Self {
        Self {
            state: AllowlistLoadState::Ready,
            message: None,
        }
    }

    pub fn recovered(message: impl Into<String>) -> Self {
        Self {
            state: AllowlistLoadState::RecoveredDisabled,
            message: Some(message.into()),
        }
    }

    pub fn persistence_error(message: impl Into<String>) -> Self {
        Self {
            state: AllowlistLoadState::PersistenceError,
            message: Some(message.into()),
        }
    }
}

pub struct LoadedAllowlistOutcome {
    pub enabled: HashSet<String>,
    pub status: AllowlistStatus,
}

pub fn plugins_root_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_data_dir()
        .map_err(|err| format!("获取应用数据目录失败: {err}"))?;
    Ok(base.join("plugins"))
}

pub fn allowlist_file_path(app: &AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_config_dir()
        .map_err(|err| format!("获取应用配置目录失败: {err}"))?;
    Ok(base.join(ALLOWLIST_FILENAME))
}

/// Applies `default` values from `manifest.config_schema` for keys absent in `raw_values`.
pub fn resolve_effective_config(
    manifest: &PluginManifest,
    raw_values: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut effective = raw_values.clone();
    for (key, schema) in &manifest.config_schema {
        if !effective.contains_key(key) {
            if let Some(default_val) = schema.as_object().and_then(|obj| obj.get("default")) {
                effective.insert(key.clone(), default_val.clone());
            }
        }
    }
    effective
}

/// Scans `<plugins_root>/*` and loads all valid user plugins sorted by plugin name.
pub fn scan_user_plugins_in_dir(
    plugins_root: &Path,
) -> Result<BTreeMap<String, StoredUserPlugin>, String> {
    let mut loaded = BTreeMap::new();
    if !plugins_root.exists() {
        return Ok(loaded);
    }

    let entries = fs::read_dir(plugins_root)
        .map_err(|err| format!("扫描用户插件目录失败 ({}): {err}", plugins_root.display()))?;

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                log::warn!("[PluginHost] 跳过无法读取的插件目录项: {err}");
                continue;
            }
        };
        let file_name = entry.file_name();
        let dir_name = file_name.to_string_lossy();
        if dir_name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join(MANIFEST_FILENAME);
        if !manifest_path.is_file() {
            continue;
        }
        match load_single_user_plugin(&path) {
            Ok(plugin) => {
                if plugin.manifest.name == VCP_MOBILE_CLI_TOOL_NAME {
                    log::warn!(
                        "[PluginHost] 忽略与内置插件同名的用户目录: {}",
                        path.display()
                    );
                    continue;
                }
                loaded.insert(plugin.manifest.name.clone(), plugin);
            }
            Err(err) => {
                log::warn!(
                    "[PluginHost] 加载用户插件目录 '{}' 失败，已跳过: {}",
                    path.display(),
                    err
                );
            }
        }
    }

    Ok(loaded)
}

pub fn load_single_user_plugin(plugin_dir: &Path) -> Result<StoredUserPlugin, String> {
    let manifest_path = plugin_dir.join(MANIFEST_FILENAME);
    let manifest_text =
        read_bounded_utf8(&manifest_path, MAX_MANIFEST_BYTES, "plugin-manifest.json")?;
    let parsed: PluginManifest = serde_json::from_str(&manifest_text)
        .map_err(|err| format!("解析 plugin-manifest.json 失败: {err}"))?;
    let manifest = validate_plugin_manifest(&parsed)?;

    let config_path = plugin_dir.join(CONFIG_FILENAME);
    let raw_config: BTreeMap<String, Value> = if config_path.is_file() {
        let cfg_text = read_bounded_utf8(&config_path, MAX_MANIFEST_BYTES, "config.json")?;
        serde_json::from_str(&cfg_text).map_err(|err| format!("解析 config.json 失败: {err}"))?
    } else {
        BTreeMap::new()
    };
    let config_values = resolve_effective_config(&manifest, &raw_config);

    Ok(StoredUserPlugin {
        dir: plugin_dir.to_path_buf(),
        manifest,
        config_values,
    })
}

/// Reads editable source files (`plugin-manifest.json`, primary script, and `config.json`) for a user plugin.
pub fn read_user_plugin_sources_in_dir(
    plugins_root: &Path,
    plugin_name: &str,
) -> Result<PluginSourceFiles, String> {
    if plugin_name == VCP_MOBILE_CLI_TOOL_NAME {
        return Err("内置插件 VCPMobileCLI 不支持源码编辑".to_string());
    }
    let plugin_dir = plugins_root.join(plugin_name);
    if !plugin_dir.is_dir() {
        return Err(format!("未找到用户插件 '{plugin_name}'"));
    }
    let stored = load_single_user_plugin(&plugin_dir)?;
    let manifest_json = read_bounded_utf8(
        &plugin_dir.join(MANIFEST_FILENAME),
        MAX_MANIFEST_BYTES,
        "plugin-manifest.json",
    )?;

    let (script_filename, script_content) =
        if let Some(rel_script) = resolve_primary_script_filename(&stored.manifest) {
            let script_path = plugin_dir.join(&rel_script);
            let content = if script_path.is_file() {
                read_bounded_utf8(&script_path, MAX_SCRIPT_BYTES, &rel_script)?
            } else {
                String::new()
            };
            (rel_script, content)
        } else {
            (String::new(), String::new())
        };

    Ok(PluginSourceFiles {
        manifest_json,
        script_filename,
        script_content,
        config_values: stored.config_values,
    })
}

/// Creates or updates a user plugin on disk atomically with validation.
pub fn upsert_user_plugin_in_dir(
    plugins_root: &Path,
    request: &UpsertUserPluginRequest,
) -> Result<StoredUserPlugin, String> {
    if request.manifest_json.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("plugin-manifest.json 大小超过 512KB 上限".to_string());
    }
    if request.script_content.len() as u64 > MAX_SCRIPT_BYTES {
        return Err("插件脚本内容超过 2MB 上限".to_string());
    }

    let parsed: PluginManifest = serde_json::from_str(&request.manifest_json)
        .map_err(|err| format!("解析 plugin-manifest.json 失败: {err}"))?;
    let mut manifest = validate_plugin_manifest(&parsed)?;

    if manifest.name == VCP_MOBILE_CLI_TOOL_NAME {
        return Err("插件名称 'VCPMobileCLI' 为系统内置保留名称，请更换名称".to_string());
    }

    let is_http = manifest.communication.protocol == "http" || manifest.entry_point.kind == "http";
    let script_rel_path = if !is_http {
        let candidate = if !request.script_filename.trim().is_empty() {
            validate_safe_relative_script_path(&request.script_filename)?
        } else if let Some(primary) = resolve_primary_script_filename(&manifest) {
            primary
        } else {
            return Err("非 HTTP 插件必须提供合法的脚本文件名".to_string());
        };
        // Keep JS entryPoint.command aligned if entryPoint.command matches a single filename
        if super::manifest::JS_RUNTIME_KINDS.contains(&manifest.entry_point.kind.as_str())
            && !request.script_filename.trim().is_empty()
        {
            manifest.entry_point.command = candidate.clone();
        }
        Some(candidate)
    } else if !request.script_filename.trim().is_empty() && !request.script_content.is_empty() {
        Some(validate_safe_relative_script_path(
            &request.script_filename,
        )?)
    } else {
        None
    };

    fs::create_dir_all(plugins_root)
        .map_err(|err| format!("创建插件根目录失败 ({}): {err}", plugins_root.display()))?;

    let plugin_dir = plugins_root.join(&manifest.name);
    fs::create_dir_all(&plugin_dir)
        .map_err(|err| format!("创建插件目录失败 ({}): {err}", plugin_dir.display()))?;

    if let Some(rel_script) = &script_rel_path {
        let script_path = plugin_dir.join(rel_script);
        if let Some(parent) = script_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("创建脚本子目录失败 ({}): {err}", parent.display()))?;
        }
        atomic_write_bytes(&script_path, request.script_content.as_bytes())?;
    }

    let canonical_manifest = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| format!("序列化 plugin-manifest.json 失败: {err}"))?;
    atomic_write_bytes(&plugin_dir.join(MANIFEST_FILENAME), &canonical_manifest)?;

    let effective_config = resolve_effective_config(&manifest, &request.config_values);
    let config_bytes = serde_json::to_vec_pretty(&effective_config)
        .map_err(|err| format!("序列化 config.json 失败: {err}"))?;
    atomic_write_bytes(&plugin_dir.join(CONFIG_FILENAME), &config_bytes)?;

    let kv_path = plugin_dir.join(KV_FILENAME);
    if !kv_path.exists() {
        atomic_write_bytes(&kv_path, b"{}")?;
    }

    Ok(StoredUserPlugin {
        dir: plugin_dir,
        manifest,
        config_values: effective_config,
    })
}

/// Updates `config.json` for an installed user plugin.
pub fn update_user_plugin_config_in_dir(
    plugins_root: &Path,
    plugin_name: &str,
    config_values: &BTreeMap<String, Value>,
) -> Result<StoredUserPlugin, String> {
    if plugin_name == VCP_MOBILE_CLI_TOOL_NAME {
        return Err("内置插件 VCPMobileCLI 无自定义配置项".to_string());
    }
    let plugin_dir = plugins_root.join(plugin_name);
    if !plugin_dir.is_dir() {
        return Err(format!("未找到用户插件 '{plugin_name}'"));
    }
    let mut stored = load_single_user_plugin(&plugin_dir)?;
    let effective = resolve_effective_config(&stored.manifest, config_values);
    let config_bytes = serde_json::to_vec_pretty(&effective)
        .map_err(|err| format!("序列化 config.json 失败: {err}"))?;
    atomic_write_bytes(&plugin_dir.join(CONFIG_FILENAME), &config_bytes)?;
    stored.config_values = effective;
    Ok(stored)
}

/// Deletes a user plugin directory from `<plugins_root>/<PluginName>`.
pub fn delete_user_plugin_in_dir(plugins_root: &Path, plugin_name: &str) -> Result<(), String> {
    if plugin_name == VCP_MOBILE_CLI_TOOL_NAME {
        return Err("系统内置插件 VCPMobileCLI 不可删除".to_string());
    }
    if !super::manifest::is_valid_plugin_name(plugin_name) {
        return Err(format!("非法的插件名称: '{plugin_name}'"));
    }
    let plugin_dir = plugins_root.join(plugin_name);
    if !plugin_dir.exists() {
        return Err(format!("未找到用户插件 '{plugin_name}'"));
    }
    fs::remove_dir_all(&plugin_dir)
        .map_err(|err| format!("删除插件目录失败 ({}): {err}", plugin_dir.display()))
}

// ============================================================
// Per-plugin isolated KV store (`kv.json`)
// ============================================================

pub fn read_plugin_kv_map(plugin_dir: &Path) -> Result<BTreeMap<String, Value>, String> {
    let kv_path = plugin_dir.join(KV_FILENAME);
    if !kv_path.is_file() {
        return Ok(BTreeMap::new());
    }
    let content = read_bounded_utf8(&kv_path, MAX_KV_BYTES as u64, "kv.json")?;
    if content.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&content).map_err(|err| format!("解析插件 kv.json 失败: {err}"))
}

pub fn write_plugin_kv_entry(
    plugin_dir: &Path,
    key: &str,
    value: Option<Value>,
) -> Result<(), String> {
    if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
        return Err(format!("KV 键名长度必须在 1..={MAX_KV_KEY_BYTES} 字节之间"));
    }
    let mut map = read_plugin_kv_map(plugin_dir)?;
    match value {
        Some(v) => {
            if !map.contains_key(key) && map.len() >= MAX_KV_KEYS {
                return Err(format!("插件 KV 键数量超过上限 ({MAX_KV_KEYS})"));
            }
            map.insert(key.to_string(), v);
        }
        None => {
            map.remove(key);
        }
    }
    let encoded = serde_json::to_vec(&map).map_err(|err| format!("序列化 KV 数据失败: {err}"))?;
    if encoded.len() > MAX_KV_BYTES {
        return Err("插件 kv.json 存储超出 1MB 容量配额".to_string());
    }
    fs::create_dir_all(plugin_dir).map_err(|err| format!("创建插件 KV 目录失败: {err}"))?;
    atomic_write_bytes(&plugin_dir.join(KV_FILENAME), &encoded)
}

// ============================================================
// `.zip` / `.vcpplugin` Archive Import (with Zip-Slip & Bomb Protection)
// ============================================================

pub fn import_plugin_archive_from_path(
    plugins_root: &Path,
    archive_path: &Path,
) -> Result<StoredUserPlugin, String> {
    let meta = fs::metadata(archive_path).map_err(|err| {
        format!(
            "读取插件压缩包元数据失败 ({}): {err}",
            archive_path.display()
        )
    })?;
    if !meta.is_file() {
        return Err("选择的插件压缩包路径不是普通文件".to_string());
    }
    if meta.len() > MAX_ARCHIVE_BYTES as u64 {
        return Err(format!(
            "插件压缩包大小 ({} 字节) 超过 16MB 上限",
            meta.len()
        ));
    }
    let mut file = File::open(archive_path).map_err(|err| format!("打开插件压缩包失败: {err}"))?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    std::io::Read::by_ref(&mut file)
        .take((MAX_ARCHIVE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("读取插件压缩包内容失败: {err}"))?;
    import_plugin_archive_bytes(plugins_root, &bytes)
}

pub fn import_plugin_archive_bytes(
    plugins_root: &Path,
    archive_bytes: &[u8],
) -> Result<StoredUserPlugin, String> {
    if archive_bytes.is_empty() {
        return Err("插件压缩包为空".to_string());
    }
    if archive_bytes.len() > MAX_ARCHIVE_BYTES {
        return Err(format!(
            "插件压缩包大小 ({} 字节) 超过 16MB 上限",
            archive_bytes.len()
        ));
    }

    let cursor = Cursor::new(archive_bytes);
    let mut archive =
        ZipArchive::new(cursor).map_err(|err| format!("无效的 ZIP / VCPPlugin 归档格式: {err}"))?;

    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!(
            "插件包内文件数量 ({}) 超过 {MAX_ARCHIVE_ENTRIES} 上限",
            archive.len()
        ));
    }

    let mut extracted_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total_uncompressed: usize = 0;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|err| format!("读取归档条目 #{idx} 失败: {err}"))?;
        let raw_name = entry
            .name()
            .map_err(|err| format!("归档条目 #{idx} 文件名不是有效 UTF-8: {err}"))?
            .to_string();

        if is_ignored_archive_junk(&raw_name) {
            continue;
        }

        if entry.is_symlink() {
            return Err(format!(
                "安全拦截：插件压缩包禁止包含符号链接条目 '{raw_name}'"
            ));
        }

        let safe_rel = sanitize_zip_entry_path(&raw_name)?;
        if entry.is_dir() || safe_rel.is_empty() {
            continue;
        }

        let remaining = MAX_ARCHIVE_BYTES.saturating_sub(total_uncompressed);
        let mut buf = Vec::new();
        entry
            .by_ref()
            .take((remaining as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|err| format!("解压条目 '{safe_rel}' 失败: {err}"))?;
        if buf.len() > remaining {
            return Err("插件包解压后总大小超过 16MB 安全上限".to_string());
        }
        total_uncompressed += buf.len();
        extracted_files.push((safe_rel, buf));
    }

    if extracted_files.is_empty() {
        return Err("插件压缩包内没有有效文件".to_string());
    }

    // Locate `plugin-manifest.json` either at root or inside a single top-level directory.
    let strip_prefix = detect_manifest_prefix(&extracted_files)?;
    let mut normalized_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in extracted_files {
        let rel = if strip_prefix.is_empty() {
            path
        } else if let Some(stripped) = path.strip_prefix(&strip_prefix) {
            if stripped.is_empty() {
                continue;
            }
            stripped.to_string()
        } else {
            continue;
        };
        let validated_rel = validate_safe_relative_script_path(&rel)?;
        normalized_files.insert(validated_rel, bytes);
    }

    let manifest_bytes = normalized_files
        .get(MANIFEST_FILENAME)
        .ok_or_else(|| "插件压缩包缺少 plugin-manifest.json".to_string())?;
    let manifest_text = std::str::from_utf8(manifest_bytes)
        .map_err(|err| format!("plugin-manifest.json 不是有效 UTF-8 文本: {err}"))?;
    let parsed_manifest: PluginManifest = serde_json::from_str(manifest_text)
        .map_err(|err| format!("解析 plugin-manifest.json 失败: {err}"))?;
    let manifest = validate_plugin_manifest(&parsed_manifest)?;

    if manifest.name == VCP_MOBILE_CLI_TOOL_NAME {
        return Err("插件名称 'VCPMobileCLI' 为系统内置保留名称，无法导入覆盖".to_string());
    }

    if let Some(primary_script) = resolve_primary_script_filename(&manifest) {
        if !normalized_files.contains_key(&primary_script) {
            return Err(format!(
                "插件包缺少 manifest 声明的入口文件 '{primary_script}'"
            ));
        }
    }

    fs::create_dir_all(plugins_root).map_err(|err| format!("创建插件根目录失败: {err}"))?;

    let target_dir = plugins_root.join(&manifest.name);
    let existing_config = if target_dir.join(CONFIG_FILENAME).is_file() {
        fs::read(target_dir.join(CONFIG_FILENAME)).ok()
    } else {
        None
    };
    let existing_kv = if target_dir.join(KV_FILENAME).is_file() {
        fs::read(target_dir.join(KV_FILENAME)).ok()
    } else {
        None
    };

    let staging_dir = plugins_root.join(format!(".import-{}-{}", manifest.name, Uuid::new_v4()));
    fs::create_dir_all(&staging_dir).map_err(|err| format!("创建导入暂存目录失败: {err}"))?;

    let install_result = (|| -> Result<StoredUserPlugin, String> {
        for (rel_path, content) in &normalized_files {
            let out_path = staging_dir.join(rel_path);
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|err| format!("创建插件子目录失败: {err}"))?;
            }
            atomic_write_bytes(&out_path, content)?;
        }

        // Write normalized manifest
        let canonical_manifest = serde_json::to_vec_pretty(&manifest)
            .map_err(|err| format!("序列化 plugin-manifest.json 失败: {err}"))?;
        atomic_write_bytes(&staging_dir.join(MANIFEST_FILENAME), &canonical_manifest)?;

        if !staging_dir.join(CONFIG_FILENAME).is_file() {
            if let Some(prev_cfg) = existing_config {
                atomic_write_bytes(&staging_dir.join(CONFIG_FILENAME), &prev_cfg)?;
            } else {
                let default_cfg = resolve_effective_config(&manifest, &BTreeMap::new());
                let cfg_bytes = serde_json::to_vec_pretty(&default_cfg)
                    .map_err(|err| format!("序列化默认 config.json 失败: {err}"))?;
                atomic_write_bytes(&staging_dir.join(CONFIG_FILENAME), &cfg_bytes)?;
            }
        }

        if !staging_dir.join(KV_FILENAME).is_file() {
            if let Some(prev_kv) = existing_kv {
                atomic_write_bytes(&staging_dir.join(KV_FILENAME), &prev_kv)?;
            } else {
                atomic_write_bytes(&staging_dir.join(KV_FILENAME), b"{}")?;
            }
        }

        if target_dir.exists() {
            fs::remove_dir_all(&target_dir)
                .map_err(|err| format!("清理旧版插件目录失败: {err}"))?;
        }
        fs::rename(&staging_dir, &target_dir)
            .map_err(|err| format!("激活导入插件目录失败: {err}"))?;

        load_single_user_plugin(&target_dir)
    })();

    if install_result.is_err() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    install_result
}

fn is_ignored_archive_junk(raw_name: &str) -> bool {
    let normalized = raw_name.replace('\\', "/");
    normalized.starts_with("__MACOSX/")
        || normalized == "__MACOSX"
        || normalized.ends_with("/.DS_Store")
        || normalized == ".DS_Store"
}

fn sanitize_zip_entry_path(raw_name: &str) -> Result<String, String> {
    if raw_name.contains('\0') {
        return Err("安全拦截：ZIP 条目名称包含空字节 (NUL)".to_string());
    }
    let trimmed = raw_name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if raw_name.starts_with('/') || raw_name.starts_with('\\') || raw_name.contains(':') {
        return Err(format!(
            "安全拦截 (Zip-Slip)：拒绝绝对路径或盘符条目 '{raw_name}'"
        ));
    }

    let normalized = trimmed.replace('\\', "/");
    let path = Path::new(&normalized);
    let mut segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("ZIP 条目包含非法 UTF-8 路径: '{raw_name}'"))?;
                if s == ".." || s.is_empty() {
                    return Err(format!(
                        "安全拦截 (Zip-Slip)：拒绝路径穿越条目 '{raw_name}'"
                    ));
                }
                segments.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "安全拦截 (Zip-Slip)：拒绝越界路径条目 '{raw_name}'"
                ));
            }
        }
    }
    Ok(segments.join("/"))
}

fn detect_manifest_prefix(files: &[(String, Vec<u8>)]) -> Result<String, String> {
    if files.iter().any(|(path, _)| path == MANIFEST_FILENAME) {
        return Ok(String::new());
    }

    let mut candidate_roots: HashSet<String> = HashSet::new();
    for (path, _) in files {
        if let Some((top, rest)) = path.split_once('/') {
            if rest == MANIFEST_FILENAME {
                candidate_roots.insert(format!("{top}/"));
            }
        }
    }

    if candidate_roots.len() == 1 {
        Ok(candidate_roots.into_iter().next().unwrap_or_default())
    } else if candidate_roots.is_empty() {
        Err("插件压缩包内未找到 plugin-manifest.json（需位于根目录或单一顶层目录内）".to_string())
    } else {
        Err("插件压缩包包含多个顶层 plugin-manifest.json，请每次仅导入单个插件包".to_string())
    }
}

// ============================================================
// Distributed Plugin Allowlist (`plugin_allowlist.json`)
// ============================================================

pub fn load_allowlist_from_path(
    allowlist_path: &Path,
    known_plugins: &HashSet<String>,
) -> LoadedAllowlistOutcome {
    let meta = match fs::metadata(allowlist_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Missing allowlist initializes empty cleanly with ZERO warning banner!
            let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
            return LoadedAllowlistOutcome {
                enabled: HashSet::new(),
                status: AllowlistStatus::ready(),
            };
        }
        Err(err) => {
            return LoadedAllowlistOutcome {
                enabled: HashSet::new(),
                status: AllowlistStatus::persistence_error(format!(
                    "读取插件授权配置元数据失败: {err}"
                )),
            };
        }
    };

    if !meta.is_file() {
        return LoadedAllowlistOutcome {
            enabled: HashSet::new(),
            status: AllowlistStatus::persistence_error(
                "plugin_allowlist.json 不是普通文件".to_string(),
            ),
        };
    }

    if meta.len() > MAX_ALLOWLIST_BYTES {
        let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
        return LoadedAllowlistOutcome {
            enabled: HashSet::new(),
            status: AllowlistStatus::recovered("插件授权配置超出大小上限，已重置为空授权列表"),
        };
    }

    let mut content = String::new();
    match File::open(allowlist_path).and_then(|mut f| f.read_to_string(&mut content)) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
            return LoadedAllowlistOutcome {
                enabled: HashSet::new(),
                status: AllowlistStatus::recovered("插件授权配置编码损坏，已重置为空授权列表"),
            };
        }
        Err(err) => {
            return LoadedAllowlistOutcome {
                enabled: HashSet::new(),
                status: AllowlistStatus::persistence_error(format!("读取插件授权配置失败: {err}")),
            };
        }
    }

    let parsed: Value = match serde_json::from_str(&content) {
        Ok(val) => val,
        Err(err) => {
            let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
            return LoadedAllowlistOutcome {
                enabled: HashSet::new(),
                status: AllowlistStatus::recovered(format!(
                    "解析插件授权配置失败 ({err})，已重置为空授权列表"
                )),
            };
        }
    };

    let Some(obj) = parsed.as_object() else {
        let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
        return LoadedAllowlistOutcome {
            enabled: HashSet::new(),
            status: AllowlistStatus::recovered("插件授权配置格式不合法，已重置为空授权列表"),
        };
    };

    let version = obj.get("schemaVersion").and_then(Value::as_u64);
    let raw_list = obj
        .get("enabledPlugins")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());

    let (Some(ver), Some(names)) = (version, raw_list) else {
        let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
        return LoadedAllowlistOutcome {
            enabled: HashSet::new(),
            status: AllowlistStatus::recovered(
                "插件授权配置缺少 schemaVersion 或 enabledPlugins，已重置为空授权列表",
            ),
        };
    };

    if ver != u64::from(ALLOWLIST_SCHEMA_VERSION) {
        let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
        return LoadedAllowlistOutcome {
            enabled: HashSet::new(),
            status: AllowlistStatus::recovered(format!(
                "不支持的插件授权配置版本 ({ver})，已重置为空授权列表"
            )),
        };
    }

    let mut seen = HashSet::with_capacity(names.len());
    let mut enabled = HashSet::with_capacity(names.len());
    for name in names {
        if !seen.insert(name.clone()) {
            let _ = persist_allowlist_to_path(allowlist_path, &HashSet::new());
            return LoadedAllowlistOutcome {
                enabled: HashSet::new(),
                status: AllowlistStatus::recovered(format!(
                    "插件授权配置包含重复项 '{name}'，已重置为空授权列表"
                )),
            };
        }
        if known_plugins.contains(&name) {
            enabled.insert(name);
        }
    }

    LoadedAllowlistOutcome {
        enabled,
        status: AllowlistStatus::ready(),
    }
}

pub fn persist_allowlist_to_path(
    allowlist_path: &Path,
    enabled: &HashSet<String>,
) -> Result<(), String> {
    let parent = allowlist_path
        .parent()
        .ok_or_else(|| "plugin_allowlist.json 缺少父目录".to_string())?;
    fs::create_dir_all(parent).map_err(|err| format!("创建插件配置目录失败: {err}"))?;

    let mut sorted: Vec<String> = enabled.iter().cloned().collect();
    sorted.sort_unstable();
    let doc = json!({
        "schemaVersion": ALLOWLIST_SCHEMA_VERSION,
        "enabledPlugins": sorted,
    });
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|err| format!("序列化 plugin_allowlist.json 失败: {err}"))?;
    atomic_write_bytes(allowlist_path, &bytes)
}

// ============================================================
// Atomic File IO Helpers
// ============================================================

fn read_bounded_utf8(path: &Path, max_bytes: u64, label: &str) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|err| format!("读取 {label} 元数据失败: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{label} 不是普通文件"));
    }
    if meta.len() > max_bytes {
        return Err(format!("{label} 大小超过 {max_bytes} 字节上限"));
    }
    let mut file = File::open(path).map_err(|err| format!("打开 {label} 失败: {err}"))?;
    let mut content = String::with_capacity(meta.len() as usize);
    file.read_to_string(&mut content)
        .map_err(|err| format!("读取 {label} UTF-8 内容失败: {err}"))?;
    Ok(content)
}

pub fn atomic_write_bytes(target_path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = target_path
        .parent()
        .ok_or_else(|| format!("目标路径缺少父目录: {}", target_path.display()))?;
    fs::create_dir_all(parent).map_err(|err| format!("创建目录失败: {err}"))?;

    let file_name = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let temp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let write_res = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)
            .map_err(|err| format!("创建临时文件失败: {err}"))?;
        file.write_all(content)
            .map_err(|err| format!("写入临时文件失败: {err}"))?;
        file.sync_all()
            .map_err(|err| format!("同步临时文件落盘失败: {err}"))?;
        drop(file);
        fs::rename(&temp_path, target_path)
            .map_err(|err| format!("原子替换文件失败 ({}): {err}", target_path.display()))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn make_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let options = SimpleFileOptions::default();
            for (name, data) in entries {
                writer.start_file(*name, options).expect("start zip entry");
                writer.write_all(data).expect("write zip entry");
            }
            writer.finish().expect("finish zip");
        }
        cursor.into_inner()
    }

    #[test]
    fn missing_allowlist_initializes_empty_without_warning() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join(ALLOWLIST_FILENAME);
        let known = HashSet::from(["VCPMobileCLI".to_string()]);

        let outcome = load_allowlist_from_path(&path, &known);
        assert!(outcome.enabled.is_empty());
        assert_eq!(outcome.status.state, AllowlistLoadState::Ready);
        assert_eq!(outcome.status.message, None);
        assert!(path.is_file());
    }

    #[test]
    fn zip_import_blocks_zip_slip_and_unwraps_single_top_folder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let manifest = br#"{
            "manifestVersion": "1.0.0",
            "name": "ZipHello",
            "version": "1.0.0",
            "displayName": "Zip Hello",
            "description": "Imported from zip",
            "pluginType": "synchronous",
            "entryPoint": { "type": "js", "command": "main.js" }
        }"#;

        // 1. Zip-slip attempt must be rejected
        let evil_zip = make_zip_bytes(&[
            ("plugin-manifest.json", manifest),
            ("../escape.js", b"evil()"),
        ]);
        let err = import_plugin_archive_bytes(temp.path(), &evil_zip)
            .expect_err("zip-slip must be blocked");
        assert!(err.contains("Zip-Slip"));

        // 2. Single top-level folder archive imports cleanly
        let clean_zip = make_zip_bytes(&[
            ("ZipHello/plugin-manifest.json", manifest),
            (
                "ZipHello/main.js",
                b"async function execute(args) { return args; }",
            ),
        ]);
        let imported =
            import_plugin_archive_bytes(temp.path(), &clean_zip).expect("clean zip import");
        assert_eq!(imported.manifest.name, "ZipHello");
        assert!(temp.path().join("ZipHello/main.js").is_file());
    }
}
