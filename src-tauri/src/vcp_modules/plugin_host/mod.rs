//! VCPMobile Dynamic Dual-Track Plugin Host (`PluginHostState`).
//!
//! Manages:
//! 1. Single built-in plugin: `VCPMobileCLI` (`builtin_cli.rs`).
//! 2. Cross-platform user JS plugins via precompiled QuickJS-NG (`vcp-quickjs`, `js_engine.rs`).
//! 3. Android PRoot Alpine `stdio` plugins (`proot_stdio.rs`) and HTTP webhook plugins (`http_bridge.rs`).
//! 4. Persistent user plugin files & Distributed allowlist (`storage.rs`).

pub mod builtin_cli;
pub mod coercion;
pub mod http_bridge;
pub mod js_engine;
pub mod manifest;
pub mod proot_stdio;
pub mod storage;
pub mod types;

pub use types::*;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use dashmap::DashMap;
use serde_json::value::RawValue;
use serde_json::Value;
use tauri::{AppHandle, Manager, State};

use crate::vcp_modules::cli::manifest::VCP_MOBILE_CLI_TOOL_NAME;

use self::builtin_cli::{
    builtin_cli_plugin_manifest, builtin_cli_summary, builtin_cli_wire_manifest,
    cancel_distributed_cli_operation, ensure_builtin_cli_publishable, execute_builtin_cli,
    is_builtin_cli_name,
};
use self::coercion::coerce_plugin_arguments;
use self::http_bridge::{execute_http_plugin, poll_http_static_plugin};
use self::js_engine::{
    app_host_api_dispatcher, execute_js_plugin, poll_js_static_plugin, JsExecutionRequest,
};
use self::manifest::{
    build_vcp_wire_manifest_value, render_vcp_tool_prompt, resolve_primary_script_filename,
    serialize_for_vcp_registration, JS_RUNTIME_KINDS, STDIO_RUNTIME_KINDS,
};
use self::proot_stdio::{
    ensure_proot_stdio_publishable, execute_proot_stdio_plugin, poll_proot_stdio_static_plugin,
    proot_stdio_availability,
};
use self::storage::{
    allowlist_file_path, delete_user_plugin_in_dir, import_plugin_archive_bytes,
    import_plugin_archive_from_path, load_allowlist_from_path, persist_allowlist_to_path,
    plugins_root_dir, read_user_plugin_sources_in_dir, scan_user_plugins_in_dir,
    update_user_plugin_config_in_dir, upsert_user_plugin_in_dir, AllowlistStatus, StoredUserPlugin,
    MAX_ARCHIVE_BYTES,
};

#[derive(Clone)]
pub struct PluginHostState {
    inner: Arc<PluginHostInner>,
}

struct PluginHostInner {
    loaded: AtomicBool,
    load_lock: tokio::sync::Mutex<()>,
    user_plugins: RwLock<BTreeMap<String, StoredUserPlugin>>,
    enabled_plugins: RwLock<HashSet<String>>,
    allowlist_status: RwLock<AllowlistStatus>,
    kv_locks: DashMap<String, Arc<std::sync::Mutex<()>>>,
}

impl Default for PluginHostState {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginHostState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(PluginHostInner {
                loaded: AtomicBool::new(false),
                load_lock: tokio::sync::Mutex::new(()),
                user_plugins: RwLock::new(BTreeMap::new()),
                enabled_plugins: RwLock::new(HashSet::new()),
                allowlist_status: RwLock::new(AllowlistStatus::uninitialized()),
                kv_locks: DashMap::new(),
            }),
        }
    }

    fn kv_lock_for(&self, plugin_name: &str) -> Arc<std::sync::Mutex<()>> {
        self.inner
            .kv_locks
            .entry(plugin_name.to_string())
            .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
            .clone()
    }

    /// Ensures user plugins and `plugin_allowlist.json` are loaded from disk.
    pub async fn ensure_loaded(&self, app: &AppHandle) -> Result<(), String> {
        if self.inner.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.inner.load_lock.lock().await;
        if self.inner.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        self.reload_locked(app).await
    }

    /// Force reload user plugins and allowlist from disk (e.g. after CloudProfile restore).
    pub async fn reload_from_disk(&self, app: &AppHandle) -> Result<(), String> {
        let _guard = self.inner.load_lock.lock().await;
        self.reload_locked(app).await
    }

    async fn reload_locked(&self, app: &AppHandle) -> Result<(), String> {
        let plugins_root = plugins_root_dir(app)?;
        let allowlist_path = allowlist_file_path(app)?;

        let (scanned, allowlist_outcome) = tokio::task::spawn_blocking(move || {
            let scanned = scan_user_plugins_in_dir(&plugins_root)?;
            let mut known: HashSet<String> = scanned.keys().cloned().collect();
            known.insert(VCP_MOBILE_CLI_TOOL_NAME.to_string());
            let allowlist = load_allowlist_from_path(&allowlist_path, &known);
            Ok::<_, String>((scanned, allowlist))
        })
        .await
        .map_err(|err| format!("加载插件目录任务失败: {err}"))??;

        {
            let mut plugins_guard = self
                .inner
                .user_plugins
                .write()
                .map_err(|_| "插件缓存锁已损坏".to_string())?;
            *plugins_guard = scanned;
        }
        {
            let mut enabled_guard = self
                .inner
                .enabled_plugins
                .write()
                .map_err(|_| "插件授权锁已损坏".to_string())?;
            *enabled_guard = allowlist_outcome.enabled;
        }
        self.set_allowlist_status(allowlist_outcome.status);
        self.inner.loaded.store(true, Ordering::Release);
        Ok(())
    }

    fn set_allowlist_status(&self, status: AllowlistStatus) {
        match self.inner.allowlist_status.write() {
            Ok(mut guard) => *guard = status,
            Err(poisoned) => *poisoned.into_inner() = status,
        }
    }

    pub fn allowlist_status(&self) -> AllowlistStatus {
        self.inner
            .allowlist_status
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                AllowlistStatus::persistence_error("插件授权状态锁已损坏，全部远程授权保持关闭")
            })
    }

    pub async fn ensure_allowlist_loaded(&self, app: &AppHandle) -> AllowlistStatus {
        if let Err(err) = self.ensure_loaded(app).await {
            let status = AllowlistStatus::persistence_error(err);
            self.set_allowlist_status(status.clone());
            return status;
        }
        self.allowlist_status()
    }

    pub fn is_distributed_enabled(&self, name: &str) -> bool {
        let exists = is_builtin_cli_name(name)
            || self
                .inner
                .user_plugins
                .read()
                .map(|g| g.contains_key(name))
                .unwrap_or(false);
        if !exists {
            return false;
        }
        self.inner
            .enabled_plugins
            .read()
            .map(|g| g.contains(name))
            .unwrap_or(false)
    }

    fn known_plugin_names(&self) -> HashSet<String> {
        let mut names: HashSet<String> = self
            .inner
            .user_plugins
            .read()
            .map(|g| g.keys().cloned().collect())
            .unwrap_or_default();
        names.insert(VCP_MOBILE_CLI_TOOL_NAME.to_string());
        names
    }

    /// Updates and atomically persists the Distributed enabled-plugin allowlist.
    pub async fn update_distributed_enabled_plugins(
        &self,
        app: &AppHandle,
        enabled_names: Vec<String>,
    ) -> Result<bool, String> {
        self.ensure_loaded(app).await?;
        let _guard = self.inner.load_lock.lock().await;
        let known = self.known_plugin_names();
        let mut next_enabled = HashSet::with_capacity(enabled_names.len());
        for name in enabled_names {
            if !known.contains(&name) {
                return Err(format!("未知的插件名称: {name}"));
            }
            if !next_enabled.insert(name.clone()) {
                return Err(format!("插件授权列表包含重复名称: {name}"));
            }
        }

        let allowlist_path = allowlist_file_path(app)?;
        let persisted_copy = next_enabled.clone();
        tokio::task::spawn_blocking(move || {
            persist_allowlist_to_path(&allowlist_path, &persisted_copy)
        })
        .await
        .map_err(|err| format!("写入插件授权列表任务失败: {err}"))??;

        let changed = {
            let mut guard = self
                .inner
                .enabled_plugins
                .write()
                .map_err(|_| "插件授权锁已损坏".to_string())?;
            let diff = *guard != next_enabled;
            *guard = next_enabled;
            diff
        };
        self.set_allowlist_status(AllowlistStatus::ready());
        if changed {
            crate::vcp_modules::hub::cloud_profile::notify_changed(app);
        }
        Ok(changed)
    }

    /// Resets all Distributed plugin grants to disabled and persists `plugin_allowlist.json`.
    pub async fn reset_distributed_enabled_plugins(&self, app: &AppHandle) -> Result<(), String> {
        self.ensure_loaded(app).await?;
        let _guard = self.inner.load_lock.lock().await;
        let allowlist_path = allowlist_file_path(app)?;
        tokio::task::spawn_blocking(move || {
            persist_allowlist_to_path(&allowlist_path, &HashSet::new())
        })
        .await
        .map_err(|err| format!("重置插件授权列表任务失败: {err}"))??;

        if let Ok(mut guard) = self.inner.enabled_plugins.write() {
            guard.clear();
        }
        self.set_allowlist_status(AllowlistStatus::ready());
        crate::vcp_modules::hub::cloud_profile::notify_changed(app);
        Ok(())
    }

    /// Lists all installed plugins (`VCPMobileCLI` first, followed by user plugins sorted by name).
    pub async fn list_plugins(
        &self,
        app: &AppHandle,
    ) -> Result<Vec<InstalledPluginSummary>, String> {
        self.ensure_loaded(app).await?;
        let enabled_snapshot = self
            .inner
            .enabled_plugins
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        let user_snapshot: Vec<StoredUserPlugin> = self
            .inner
            .user_plugins
            .read()
            .map_err(|_| "插件缓存锁已损坏".to_string())?
            .values()
            .cloned()
            .collect();

        let mut summaries = Vec::with_capacity(user_snapshot.len() + 1);
        summaries.push(builtin_cli_summary(
            app,
            enabled_snapshot.contains(VCP_MOBILE_CLI_TOOL_NAME),
        ));

        for stored in &user_snapshot {
            summaries.push(build_user_plugin_summary(
                app,
                stored,
                enabled_snapshot.contains(&stored.manifest.name),
            ));
        }

        Ok(summaries)
    }

    /// Returns the `PluginManifest` for a built-in or user plugin by exact name.
    pub async fn get_plugin_manifest(
        &self,
        app: &AppHandle,
        name: &str,
    ) -> Result<Option<PluginManifest>, String> {
        self.ensure_loaded(app).await?;
        if is_builtin_cli_name(name) {
            return Ok(Some(builtin_cli_plugin_manifest()));
        }
        let guard = self
            .inner
            .user_plugins
            .read()
            .map_err(|_| "插件缓存锁已损坏".to_string())?;
        Ok(guard.get(name).map(|p| p.manifest.clone()))
    }

    /// Renders clean VCP tool instructions + `<<<[TOOL_REQUEST]>>>` examples for local chat injection.
    pub async fn render_plugin_vcp_prompt(
        &self,
        app: &AppHandle,
        name: &str,
    ) -> Result<Option<String>, String> {
        let Some(manifest) = self.get_plugin_manifest(app, name).await? else {
            return Ok(None);
        };
        Ok(Some(render_vcp_tool_prompt(&manifest)))
    }

    /// Evaluates a `static` placeholder plugin and returns `{ "{{Placeholder}}": "value" }` pairs.
    pub async fn poll_static_plugin(
        &self,
        app: &AppHandle,
        name: &str,
    ) -> Result<HashMap<String, String>, String> {
        self.ensure_loaded(app).await?;
        if is_builtin_cli_name(name) {
            return Err("VCPMobileCLI 不是 static 占位符插件".to_string());
        }
        let stored = self.lookup_user_plugin(name)?;
        if stored.manifest.plugin_type != "static" {
            return Err(format!(
                "插件 '{}' 类型为 '{}'，不是 static 占位符插件",
                name, stored.manifest.plugin_type
            ));
        }

        match classify_runtime_track(&stored.manifest) {
            PluginRuntimeTrack::Http => {
                poll_http_static_plugin(&stored.manifest, &stored.config_values).await
            }
            PluginRuntimeTrack::Js => {
                let script_source = load_user_plugin_script(&stored).await?;
                let kv_lock = self.kv_lock_for(&stored.manifest.name);
                poll_js_static_plugin(JsExecutionRequest {
                    manifest: stored.manifest,
                    plugin_dir: stored.dir,
                    script_source,
                    config_values: stored.config_values,
                    kv_lock,
                    host_dispatcher: app_host_api_dispatcher(app.clone()),
                    execution_context: None,
                })
                .await
            }
            PluginRuntimeTrack::ProotStdio => {
                poll_proot_stdio_static_plugin(
                    app,
                    &stored.manifest,
                    &stored.dir,
                    &stored.config_values,
                )
                .await
            }
        }
    }

    /// Executes a plugin by name (`VCPMobileCLI`, JS, PRoot `stdio`, or HTTP).
    ///
    /// - Remote Distributed invocations (`context = Some(ctx)` where `!ctx.is_local_chat`)
    ///   strictly enforce the Distributed allowlist (`plugin_allowlist.json`).
    /// - Local Chat ToolLoop (`ctx.is_local_chat == true`) and Local UI Debug (`context = None`)
    ///   can invoke any installed plugin without exposing it to remote servers.
    pub async fn execute_plugin(
        &self,
        app: &AppHandle,
        tool_name: &str,
        args: Value,
        context: Option<PluginExecutionContext>,
    ) -> Result<Value, String> {
        self.ensure_loaded(app).await?;

        let is_remote_distributed = context.as_ref().is_some_and(|ctx| !ctx.is_local_chat);
        if is_remote_distributed && !self.is_distributed_enabled(tool_name) {
            return Err(format!(
                "Tool '{}' is currently disabled on this mobile node.",
                tool_name
            ));
        }

        if is_builtin_cli_name(tool_name) {
            return execute_builtin_cli(app, args, context).await;
        }

        let stored = self.lookup_user_plugin(tool_name)?;

        // Support one-click local test of `static` plugins via `execute_plugin`
        if stored.manifest.plugin_type == "static" {
            let map = self.poll_static_plugin(app, tool_name).await?;
            return serde_json::to_value(map)
                .map_err(|err| format!("序列化 static 占位符结果失败: {err}"));
        }

        let coerced_args = coerce_plugin_arguments(&stored.manifest, args)?;

        match classify_runtime_track(&stored.manifest) {
            PluginRuntimeTrack::Http => {
                execute_http_plugin(&stored.manifest, &stored.config_values, coerced_args).await
            }
            PluginRuntimeTrack::Js => {
                let script_source = load_user_plugin_script(&stored).await?;
                let kv_lock = self.kv_lock_for(&stored.manifest.name);
                execute_js_plugin(
                    JsExecutionRequest {
                        manifest: stored.manifest,
                        plugin_dir: stored.dir,
                        script_source,
                        config_values: stored.config_values,
                        kv_lock,
                        host_dispatcher: app_host_api_dispatcher(app.clone()),
                        execution_context: context,
                    },
                    coerced_args,
                )
                .await
            }
            PluginRuntimeTrack::ProotStdio => {
                execute_proot_stdio_plugin(
                    app,
                    &stored.manifest,
                    &stored.dir,
                    &stored.config_values,
                    coerced_args,
                )
                .await
            }
        }
    }

    /// Freezes all currently enabled & publishable Distributed plugins for a WebSocket session.
    pub async fn build_distributed_registration_snapshot(
        &self,
        app: &AppHandle,
    ) -> Vec<(PluginManifest, Box<RawValue>)> {
        let _ = self.ensure_loaded(app).await;
        let _guard = self.inner.load_lock.lock().await;

        let mut names: Vec<String> = self
            .inner
            .enabled_plugins
            .read()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        names.sort_unstable();

        let user_map = self
            .inner
            .user_plugins
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut published = Vec::with_capacity(names.len());
        for name in names {
            if is_builtin_cli_name(&name) {
                match ensure_builtin_cli_publishable(app).await {
                    Ok(true) => match builtin_cli_wire_manifest() {
                        Ok(raw) => published.push((builtin_cli_plugin_manifest(), raw)),
                        Err(err) => {
                            log::warn!("[PluginHost] 跳过 VCPMobileCLI 注册清单: {err}");
                        }
                    },
                    Ok(false) => {
                        log::info!("[PluginHost] VCPMobileCLI 已授权但当前平台不可发布");
                    }
                    Err(err) => {
                        log::warn!("[PluginHost] VCPMobileCLI 容器就绪检查未通过: {err}");
                    }
                }
                continue;
            }

            let Some(stored) = user_map.get(&name) else {
                continue;
            };

            if matches!(
                classify_runtime_track(&stored.manifest),
                PluginRuntimeTrack::ProotStdio
            ) {
                match ensure_proot_stdio_publishable(app).await {
                    Ok(true) => {}
                    Ok(false) => {
                        log::info!(
                            "[PluginHost] stdio 插件 '{}' 在当前平台不可发布，已跳过远程注册",
                            name
                        );
                        continue;
                    }
                    Err(err) => {
                        log::warn!(
                            "[PluginHost] stdio 插件 '{}' 容器检查失败，已跳过远程注册: {}",
                            name,
                            err
                        );
                        continue;
                    }
                }
            }

            match serialize_for_vcp_registration(&stored.manifest) {
                Ok(raw) => published.push((stored.manifest.clone(), raw)),
                Err(err) => {
                    log::warn!("[PluginHost] 插件 '{}' 注册清单序列化失败: {}", name, err);
                }
            }
        }

        published
    }

    /// Forwards Distributed `cancel_tool` wire messages to durable jobs (such as `VCPMobileCLI`).
    pub async fn cancel_distributed_request(
        &self,
        app: &AppHandle,
        remote_identity: &str,
        request_id: &str,
    ) {
        if let Err(err) = cancel_distributed_cli_operation(app, remote_identity, request_id).await {
            log::warn!(
                "[PluginHost] cancel_tool failed for requestId={}: {}",
                request_id,
                err
            );
        }
    }

    fn lookup_user_plugin(&self, name: &str) -> Result<StoredUserPlugin, String> {
        let guard = self
            .inner
            .user_plugins
            .read()
            .map_err(|_| "插件缓存锁已损坏".to_string())?;
        guard
            .get(name)
            .cloned()
            .ok_or_else(|| format!("未找到插件 '{name}'"))
    }

    async fn upsert_user_plugin_internal(
        &self,
        app: &AppHandle,
        request: UpsertUserPluginRequest,
    ) -> Result<InstalledPluginSummary, String> {
        self.ensure_loaded(app).await?;
        let _guard = self.inner.load_lock.lock().await;
        let plugins_root = plugins_root_dir(app)?;
        let stored =
            tokio::task::spawn_blocking(move || upsert_user_plugin_in_dir(&plugins_root, &request))
                .await
                .map_err(|err| format!("保存用户插件任务失败: {err}"))??;

        let plugin_name = stored.manifest.name.clone();
        let enabled = self
            .inner
            .enabled_plugins
            .read()
            .map(|g| g.contains(&plugin_name))
            .unwrap_or(false);
        let summary = build_user_plugin_summary(app, &stored, enabled);

        {
            let mut guard = self
                .inner
                .user_plugins
                .write()
                .map_err(|_| "插件缓存锁已损坏".to_string())?;
            guard.insert(plugin_name, stored);
        }

        if enabled {
            notify_distributed_reconfigure(app).await;
        }
        Ok(summary)
    }

    async fn delete_user_plugin_internal(&self, app: &AppHandle, name: &str) -> Result<(), String> {
        self.ensure_loaded(app).await?;
        let _guard = self.inner.load_lock.lock().await;
        let plugins_root = plugins_root_dir(app)?;
        let target_name = name.trim().to_string();
        let del_name = target_name.clone();
        tokio::task::spawn_blocking(move || delete_user_plugin_in_dir(&plugins_root, &del_name))
            .await
            .map_err(|err| format!("删除用户插件任务失败: {err}"))??;

        {
            let mut guard = self
                .inner
                .user_plugins
                .write()
                .map_err(|_| "插件缓存锁已损坏".to_string())?;
            guard.remove(&target_name);
        }
        self.inner.kv_locks.remove(&target_name);

        let was_enabled = {
            let mut enabled_guard = self
                .inner
                .enabled_plugins
                .write()
                .map_err(|_| "插件授权锁已损坏".to_string())?;
            enabled_guard.remove(&target_name)
        };

        if was_enabled {
            let snapshot = self
                .inner
                .enabled_plugins
                .read()
                .map(|g| g.clone())
                .unwrap_or_default();
            if let Ok(allowlist_path) = allowlist_file_path(app) {
                let _ = tokio::task::spawn_blocking(move || {
                    persist_allowlist_to_path(&allowlist_path, &snapshot)
                })
                .await;
            }
            notify_distributed_reconfigure(app).await;
        }

        Ok(())
    }

    async fn update_plugin_config_internal(
        &self,
        app: &AppHandle,
        name: &str,
        config_values: BTreeMap<String, Value>,
    ) -> Result<InstalledPluginSummary, String> {
        self.ensure_loaded(app).await?;
        let _guard = self.inner.load_lock.lock().await;
        let plugins_root = plugins_root_dir(app)?;
        let target_name = name.trim().to_string();
        let cfg_name = target_name.clone();
        let stored = tokio::task::spawn_blocking(move || {
            update_user_plugin_config_in_dir(&plugins_root, &cfg_name, &config_values)
        })
        .await
        .map_err(|err| format!("更新插件配置任务失败: {err}"))??;

        let enabled = self
            .inner
            .enabled_plugins
            .read()
            .map(|g| g.contains(&target_name))
            .unwrap_or(false);
        let summary = build_user_plugin_summary(app, &stored, enabled);

        {
            let mut guard = self
                .inner
                .user_plugins
                .write()
                .map_err(|_| "插件缓存锁已损坏".to_string())?;
            guard.insert(target_name, stored);
        }

        if enabled {
            notify_distributed_reconfigure(app).await;
        }
        Ok(summary)
    }

    async fn import_zip_internal(
        &self,
        app: &AppHandle,
        zip_path: Option<String>,
        zip_base64: Option<String>,
    ) -> Result<InstalledPluginSummary, String> {
        self.ensure_loaded(app).await?;
        let _guard = self.inner.load_lock.lock().await;
        let plugins_root = plugins_root_dir(app)?;

        let stored = if let Some(b64) = zip_base64
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let payload = b64
                .split_once(";base64,")
                .map(|(_, rest)| rest)
                .unwrap_or(b64);
            if payload.len() > (MAX_ARCHIVE_BYTES * 4 / 3) + 128 {
                return Err("导入的 Base64 插件包超出 16MB 限制".to_string());
            }
            let bytes = BASE64_STANDARD
                .decode(payload.as_bytes())
                .map_err(|err| format!("解码插件包 Base64 失败: {err}"))?;
            tokio::task::spawn_blocking(move || import_plugin_archive_bytes(&plugins_root, &bytes))
                .await
                .map_err(|err| format!("解压插件包任务失败: {err}"))??
        } else if let Some(path_str) = zip_path.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            let archive_path = PathBuf::from(path_str);
            tokio::task::spawn_blocking(move || {
                import_plugin_archive_from_path(&plugins_root, &archive_path)
            })
            .await
            .map_err(|err| format!("导入插件压缩包任务失败: {err}"))??
        } else {
            return Err("请提供 zipPath 或 zipBase64 参数以导入插件包".to_string());
        };

        let plugin_name = stored.manifest.name.clone();
        let enabled = self
            .inner
            .enabled_plugins
            .read()
            .map(|g| g.contains(&plugin_name))
            .unwrap_or(false);
        let summary = build_user_plugin_summary(app, &stored, enabled);

        {
            let mut guard = self
                .inner
                .user_plugins
                .write()
                .map_err(|_| "插件缓存锁已损坏".to_string())?;
            guard.insert(plugin_name, stored);
        }

        if enabled {
            notify_distributed_reconfigure(app).await;
        }
        Ok(summary)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginRuntimeTrack {
    Js,
    ProotStdio,
    Http,
}

fn classify_runtime_track(manifest: &PluginManifest) -> PluginRuntimeTrack {
    if manifest.communication.protocol == "http" || manifest.entry_point.kind == "http" {
        PluginRuntimeTrack::Http
    } else if manifest.communication.protocol == "stdio"
        || STDIO_RUNTIME_KINDS.contains(&manifest.entry_point.kind.as_str())
    {
        PluginRuntimeTrack::ProotStdio
    } else if JS_RUNTIME_KINDS.contains(&manifest.entry_point.kind.as_str()) {
        PluginRuntimeTrack::Js
    } else {
        PluginRuntimeTrack::ProotStdio
    }
}

fn build_user_plugin_summary(
    app: &AppHandle,
    stored: &StoredUserPlugin,
    enabled: bool,
) -> InstalledPluginSummary {
    let manifest = &stored.manifest;
    let (publishable, unavailable_reason) = match classify_runtime_track(manifest) {
        PluginRuntimeTrack::Js | PluginRuntimeTrack::Http => (true, None),
        PluginRuntimeTrack::ProotStdio => proot_stdio_availability(app),
    };

    let vcp_prompt = (manifest.plugin_type != "static"
        || !manifest.capabilities.invocation_commands.is_empty())
    .then(|| render_vcp_tool_prompt(manifest));
    let manifest_json = serde_json::to_string_pretty(&build_vcp_wire_manifest_value(manifest)).ok();

    InstalledPluginSummary {
        name: manifest.name.clone(),
        display_name: if manifest.display_name.trim().is_empty() {
            manifest.name.clone()
        } else {
            manifest.display_name.clone()
        },
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        author: manifest.author.clone(),
        plugin_type: manifest.plugin_type.clone(),
        runtime_kind: manifest.entry_point.kind.clone(),
        protocol: manifest.communication.protocol.clone(),
        source: PluginSourceKind::User,
        enabled,
        publishable,
        unavailable_reason,
        placeholders: manifest.capabilities.system_prompt_placeholders.clone(),
        commands: manifest.capabilities.invocation_commands.clone(),
        permissions: manifest.permissions.clone(),
        config_schema: manifest.config_schema.clone(),
        config_values: stored.config_values.clone(),
        editable: true,
        vcp_prompt,
        manifest_json,
    }
}

async fn load_user_plugin_script(stored: &StoredUserPlugin) -> Result<String, String> {
    let rel_script = resolve_primary_script_filename(&stored.manifest)
        .ok_or_else(|| format!("插件 '{}' 缺少有效的脚本入口文件", stored.manifest.name))?;
    let script_path = stored.dir.join(&rel_script);
    let plugin_name = stored.manifest.name.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::read_to_string(&script_path).map_err(|err| {
            format!(
                "读取插件 '{plugin_name}' 入口脚本 '{}' 失败: {err}",
                rel_script
            )
        })
    })
    .await
    .map_err(|err| format!("读取插件脚本任务失败: {err}"))?
}

async fn notify_distributed_reconfigure(app: &AppHandle) {
    if let Some(dist_state) = app.try_state::<crate::distributed::DistributedState>() {
        let client = dist_state.client.read().await;
        if client.is_running().await {
            client.reconfigure_tools().await;
        }
    }
}

// ============================================================
// Tauri IPC Commands (registered in `commands.rs`)
// ============================================================

#[tauri::command]
pub async fn list_installed_plugins(
    app: AppHandle,
    state: State<'_, PluginHostState>,
) -> Result<Vec<InstalledPluginSummary>, String> {
    state.list_plugins(&app).await
}

#[tauri::command]
pub async fn read_user_plugin_sources(
    app: AppHandle,
    state: State<'_, PluginHostState>,
    name: String,
) -> Result<PluginSourceFiles, String> {
    state.ensure_loaded(&app).await?;
    let plugins_root = plugins_root_dir(&app)?;
    let target = name.trim().to_string();
    tokio::task::spawn_blocking(move || read_user_plugin_sources_in_dir(&plugins_root, &target))
        .await
        .map_err(|err| format!("读取插件源码任务失败: {err}"))?
}

#[tauri::command]
pub async fn upsert_user_plugin(
    app: AppHandle,
    state: State<'_, PluginHostState>,
    request: UpsertUserPluginRequest,
) -> Result<InstalledPluginSummary, String> {
    let res = state.upsert_user_plugin_internal(&app, request).await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(res)
}

#[tauri::command]
pub async fn delete_user_plugin(
    app: AppHandle,
    state: State<'_, PluginHostState>,
    name: String,
) -> Result<(), String> {
    state.delete_user_plugin_internal(&app, &name).await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub async fn update_plugin_config(
    app: AppHandle,
    state: State<'_, PluginHostState>,
    name: String,
    config_values: BTreeMap<String, Value>,
) -> Result<InstalledPluginSummary, String> {
    let res = state
        .update_plugin_config_internal(&app, &name, config_values)
        .await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(res)
}

#[tauri::command]
pub async fn import_user_plugin_zip(
    app: AppHandle,
    state: State<'_, PluginHostState>,
    zip_path: Option<String>,
    zip_base64: Option<String>,
) -> Result<InstalledPluginSummary, String> {
    let res = state
        .import_zip_internal(&app, zip_path, zip_base64)
        .await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(res)
}
