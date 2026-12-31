use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::persistence::tarven_repository;
use crate::vcp_modules::topic_types::TopicKey;
use serde::{Deserialize, Serialize};
use sqlx::{Pool, Sqlite};
use std::collections::HashMap;
use std::sync::OnceLock;
use tauri::State;

#[cfg(test)]
pub(crate) const OFFICIAL_SYSTEM_META_ID: &str = "system_meta_injection";
const OFFICIAL_PRESETS_JSON: &str = include_str!("tarven_official_presets.json");

fn default_user_source() -> String {
    "user".into()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOfficialPreset {
    id: String,
    name: String,
    rule_type: String,
    content: String,
    scope: String,
    #[serde(default)]
    wrap: bool,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    depth: Option<i32>,
    #[serde(default)]
    position: Option<String>,
    #[serde(default)]
    sort_order: i32,
}

struct OfficialPresetRegistry {
    list: Vec<TarvenRule>,
    index_by_id: HashMap<String, usize>,
}

fn official_registry() -> &'static OfficialPresetRegistry {
    static REGISTRY: OnceLock<OfficialPresetRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let parsed: Vec<RawOfficialPreset> = serde_json::from_str(OFFICIAL_PRESETS_JSON)
            .unwrap_or_else(|e| panic!("Invalid tarven_official_presets.json: {e}"));
        let mut list = Vec::with_capacity(parsed.len());
        let mut index_by_id = HashMap::with_capacity(parsed.len());
        for raw in parsed {
            let mut rule = TarvenRule {
                id: raw.id,
                name: raw.name,
                rule_type: raw.rule_type,
                is_enabled: false,
                content: raw.content,
                scope: raw.scope,
                wrap: raw.wrap,
                role: raw.role,
                depth: raw.depth,
                position: raw.position,
                sort_order: raw.sort_order,
                source: "official".into(),
                is_official: true,
                is_customized: false,
                is_applicable: true,
            };
            rule.normalize_fields();
            index_by_id.insert(rule.id.clone(), list.len());
            list.push(rule);
        }
        OfficialPresetRegistry { list, index_by_id }
    })
}

pub fn official_presets() -> &'static [TarvenRule] {
    &official_registry().list
}

pub fn find_official_preset(id: &str) -> Option<&'static TarvenRule> {
    let reg = official_registry();
    reg.index_by_id.get(id).map(|&idx| &reg.list[idx])
}

pub fn is_official_preset_id(id: &str) -> bool {
    official_registry().index_by_id.contains_key(id)
}

pub fn is_scope_applicable(rule_scope: &str, owner_type: Option<&str>) -> bool {
    match owner_type {
        None => true,
        Some(target) => rule_scope == "global" || rule_scope == target,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TarvenRule {
    pub id: String,
    pub name: String,
    pub rule_type: String, // 'system_suffix' | 'user_suffix' | 'context_inject'
    #[serde(default)]
    pub is_enabled: bool,
    pub content: String,
    pub scope: String, // 'global' | 'agent' | 'group'
    #[serde(default)]
    pub wrap: bool,

    // context_inject 专用
    pub role: Option<String>, // 'user' | 'assistant'
    pub depth: Option<i32>,

    // system_suffix / user_suffix 专用
    pub position: Option<String>, // 'prepend' | 'append'

    #[serde(default)]
    pub sort_order: i32,

    #[serde(default = "default_user_source")]
    pub source: String, // 'official' | 'user'

    #[serde(default)]
    pub is_official: bool,

    #[serde(default)]
    pub is_customized: bool,

    #[serde(default = "default_true")]
    pub is_applicable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceInjectionRule {
    #[serde(rename = "type")]
    pub rule_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    pub wrap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    pub content: String,
}

impl Default for TarvenRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            rule_type: "system_suffix".into(),
            is_enabled: false,
            content: String::new(),
            scope: "global".into(),
            wrap: false,
            role: None,
            depth: None,
            position: Some("append".into()),
            sort_order: 0,
            source: "user".into(),
            is_official: false,
            is_customized: false,
            is_applicable: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResolvedLocalPluginPrompt {
    pub vcp_prompt: Option<String>,
    pub static_placeholders: HashMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub enum TarvenPluginMode {
    /// Connected to `VCPToolBox` (`/v1/chatvcp/completions`):
    /// Preserve user-authored `{{VCP<PluginName>}}` / `{{<Placeholder>}}` verbatim for server expansion.
    #[default]
    VcpToolsServer,
    /// Direct Upstream (`ChatEndpointMode::Standard` | `ChatEndpointMode::Raw`):
    /// Expand static placeholders and local VCP invocation manuals in-process.
    LocalIsomorphic {
        plugins: HashMap<String, ResolvedLocalPluginPrompt>,
    },
}

impl TarvenRule {
    pub(crate) fn normalize(&mut self) {
        let official = is_official_preset_id(&self.id);
        self.is_official = official;
        self.source = if official {
            "official".into()
        } else {
            "user".into()
        };
        self.normalize_fields();
    }

    fn normalize_fields(&mut self) {
        if !matches!(
            self.rule_type.as_str(),
            "system_suffix" | "user_suffix" | "context_inject"
        ) {
            self.rule_type = "system_suffix".into();
        }
        if !matches!(self.scope.as_str(), "global" | "agent" | "group") {
            self.scope = "global".into();
        }
        if !matches!(self.role.as_deref(), None | Some("user" | "assistant")) {
            self.role = None;
        }
        if !matches!(self.position.as_deref(), None | Some("prepend" | "append")) {
            self.position = None;
        }
        if self.depth.is_some_and(|depth| depth < 0) {
            self.depth = Some(0);
        }

        match self.rule_type.as_str() {
            "system_suffix" | "user_suffix" => {
                self.role = None;
                self.depth = None;
                if self.position.is_none() {
                    self.position = Some("append".into());
                }
            }
            "context_inject" => {
                self.position = None;
                if self.role.is_none() {
                    self.role = Some("user".into());
                }
                if self.depth.is_none() {
                    self.depth = Some(0);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn same_definition_as(&self, other: &Self) -> bool {
        self.name == other.name
            && self.rule_type == other.rule_type
            && self.content == other.content
            && self.scope == other.scope
            && self.wrap == other.wrap
            && self.role == other.role
            && self.depth == other.depth
            && self.position == other.position
    }
}

// ---------------------------------------------------------
// 注入逻辑内部引擎
// ---------------------------------------------------------

fn canonical_placeholder_token(raw_key: &str) -> Option<String> {
    let clean = raw_key
        .trim()
        .trim_start_matches("{{")
        .trim_end_matches("}}")
        .trim();
    (!clean.is_empty()).then(|| format!("{{{{{clean}}}}}"))
}

fn expand_local_placeholders_in_text(
    text: &mut String,
    plugins: &HashMap<String, ResolvedLocalPluginPrompt>,
) {
    let mut plugin_names: Vec<&String> = plugins.keys().collect();
    plugin_names.sort();
    for plugin_name in plugin_names {
        let Some(resolved) = plugins.get(plugin_name) else {
            continue;
        };
        let mut static_entries: Vec<(&String, &String)> =
            resolved.static_placeholders.iter().collect();
        static_entries.sort_by_key(|(a, _)| *a);
        for (raw_key, value) in &static_entries {
            if let Some(token) = canonical_placeholder_token(raw_key) {
                if text.contains(&token) {
                    *text = text.replace(&token, value);
                }
            }
        }
        let vcp_token = format!("{{{{VCP{plugin_name}}}}}");
        if text.contains(&vcp_token) {
            if let Some(prompt) = resolved
                .vcp_prompt
                .as_deref()
                .filter(|prompt| !prompt.trim().is_empty())
            {
                *text = text.replace(&vcp_token, prompt);
            } else if !static_entries.is_empty() {
                let joined = static_entries
                    .iter()
                    .map(|(_, val)| val.as_str())
                    .filter(|val| !val.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                *text = text.replace(&vcp_token, &joined);
            }
        }
    }
}

struct RuntimeTemplateVars<'a> {
    app_version: &'a str,
    platform_name: &'a str,
    topic_created_at: Option<&'a str>,
    agent_name: &'a str,
}

fn current_platform_name() -> &'static str {
    #[cfg(target_os = "ios")]
    {
        "iOS 移动端"
    }
    #[cfg(not(target_os = "ios"))]
    {
        "Android 移动端"
    }
}

fn expand_topic_created_at(text: &str, topic_created_at: Option<&str>) -> String {
    if !text.contains("{{TopicCreatedAt}}") {
        return text.to_string();
    }
    if let Some(ts) = topic_created_at.filter(|value| !value.trim().is_empty()) {
        return text.replace("{{TopicCreatedAt}}", ts);
    }
    let mut kept = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.ends_with("{{TopicCreatedAt}}") {
            let prefix = trimmed.trim_end_matches("{{TopicCreatedAt}}").trim_end();
            if prefix.is_empty() || prefix.ends_with(':') || prefix.ends_with('：') {
                continue;
            }
        }
        kept.push(line.replace("{{TopicCreatedAt}}", ""));
    }
    kept.join("\n")
}

/// 展开本机运行时模板变量（保留 `{{VCP...}}` 服务端占位符原样透传）。
fn expand_runtime_template_vars(text: &str, vars: &RuntimeTemplateVars<'_>) -> String {
    let mut out = expand_topic_created_at(text, vars.topic_created_at);
    if out.contains("{{AppVersion}}") {
        out = out.replace("{{AppVersion}}", vars.app_version);
    }
    if out.contains("{{PlatformName}}") {
        out = out.replace("{{PlatformName}}", vars.platform_name);
    }
    if out.contains("{{AgentName}}") {
        out = out.replace("{{AgentName}}", vars.agent_name);
    }
    out
}

fn wrap_injection_content(body: String, wrap: bool) -> String {
    if wrap {
        format!("<vcp_injection>\n{}\n</vcp_injection>", body)
    } else {
        body
    }
}

fn render_rule_content_with_mode(
    rule: &TarvenRule,
    plugin_mode: &TarvenPluginMode,
    vars: &RuntimeTemplateVars<'_>,
) -> Option<String> {
    let mut body = expand_runtime_template_vars(&rule.content, vars);
    if let TarvenPluginMode::LocalIsomorphic { plugins } = plugin_mode {
        expand_local_placeholders_in_text(&mut body, plugins);
    }
    if body.trim().is_empty() {
        return None;
    }

    Some(wrap_injection_content(body, rule.wrap))
}

fn message_text_content_mut(message: &mut serde_json::Value) -> Option<&mut String> {
    match message.get_mut("content")? {
        serde_json::Value::String(text) => Some(text),
        serde_json::Value::Array(parts) => parts.iter_mut().find_map(|part| {
            if part.get("type").and_then(serde_json::Value::as_str) != Some("text") {
                return None;
            }
            match part.get_mut("text") {
                Some(serde_json::Value::String(text)) => Some(text),
                _ => None,
            }
        }),
        _ => None,
    }
}

fn apply_user_suffix_rules(
    messages: &mut [serde_json::Value],
    rules: &[&TarvenRule],
    plugin_mode: &TarvenPluginMode,
    vars: &RuntimeTemplateVars<'_>,
) {
    if rules.is_empty() {
        return;
    }
    let Some(user_idx) = messages
        .iter()
        .rposition(|message| message["role"].as_str() == Some("user"))
    else {
        return;
    };

    let mut prepend_parts = Vec::new();
    let mut append_parts = Vec::new();
    for rule in rules {
        let Some(rendered) = render_rule_content_with_mode(rule, plugin_mode, vars) else {
            continue;
        };
        if rule.position.as_deref() == Some("prepend") {
            prepend_parts.push(rendered);
        } else {
            append_parts.push(rendered);
        }
    }

    let Some(user_content) = message_text_content_mut(&mut messages[user_idx]) else {
        return;
    };
    if !prepend_parts.is_empty() {
        let prepend = prepend_parts.join("\n\n");
        *user_content = if user_content.is_empty() {
            prepend
        } else {
            format!("{}\n\n{}", prepend, user_content)
        };
    }
    if !append_parts.is_empty() {
        let append = append_parts.join("\n\n");
        *user_content = if user_content.is_empty() {
            append
        } else {
            format!("{}\n\n{}", user_content, append)
        };
    }
}

pub async fn fetch_active_rules_for_owner(
    db: &DbState,
    owner_type: &str,
    owner_id: &str,
) -> Result<Vec<TarvenRule>, String> {
    tarven_repository::fetch_active_rules_for_owner(db, owner_type, owner_id).await
}

fn render_surface_injection_rules(
    rules: &[TarvenRule],
    vars: &RuntimeTemplateVars<'_>,
) -> Vec<SurfaceInjectionRule> {
    let mut rendered_rules = Vec::with_capacity(rules.len());
    for rule in rules.iter().filter(|rule| rule.is_enabled) {
        let content = expand_runtime_template_vars(&rule.content, vars);
        if content.trim().is_empty() {
            continue;
        }
        // 手机端视角预包裹 `<vcp_injection>`，传给 Hub 时置 `wrap: false`，
        // 避免 Hub 用桌面端的 `[本信息由VCPChat客户端注入]` 覆盖移动端包裹体。
        let content = wrap_injection_content(content, rule.wrap);
        match rule.rule_type.as_str() {
            "system_suffix" | "user_suffix" => {
                rendered_rules.push(SurfaceInjectionRule {
                    rule_type: rule.rule_type.clone(),
                    position: Some(
                        rule.position
                            .clone()
                            .unwrap_or_else(|| "append".to_string()),
                    ),
                    wrap: false,
                    role: None,
                    depth: None,
                    content,
                });
            }
            "context_inject" => {
                rendered_rules.push(SurfaceInjectionRule {
                    rule_type: rule.rule_type.clone(),
                    position: None,
                    wrap: false,
                    role: Some(rule.role.clone().unwrap_or_else(|| "user".to_string())),
                    depth: Some(rule.depth.unwrap_or(0).max(0) as u32),
                    content,
                });
            }
            _ => {}
        }
    }
    rendered_rules
}

/// 为 VChat Hub `SurfaceSpec` 构建已展开本机模板变量的有序注入规则列表。
pub async fn build_surface_injection_rules(
    db: &DbState,
    topic: &TopicKey,
    agent_name: &str,
) -> Result<Vec<SurfaceInjectionRule>, String> {
    let rules =
        tarven_repository::fetch_active_rules_for_owner(db, &topic.owner_type, &topic.owner_id)
            .await?;
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let needs_topic_created_at = rules
        .iter()
        .any(|rule| rule.content.contains("{{TopicCreatedAt}}"));
    let topic_created_at = if needs_topic_created_at {
        tarven_repository::fetch_topic_created_at(&db.pool, topic).await
    } else {
        None
    };
    let vars = RuntimeTemplateVars {
        app_version: env!("CARGO_PKG_VERSION"),
        platform_name: current_platform_name(),
        topic_created_at: topic_created_at.as_deref(),
        agent_name,
    };
    Ok(render_surface_injection_rules(&rules, &vars))
}

fn apply_tarven_pipeline_inner(
    rules: &[TarvenRule],
    messages: &mut Vec<serde_json::Value>,
    plugin_mode: &TarvenPluginMode,
    vars: &RuntimeTemplateVars<'_>,
) {
    // 1. 处理 System Prompt 注入
    let system_index = messages
        .iter()
        .position(|m| m["role"].as_str() == Some("system"));

    let mut system_content = if let Some(idx) = system_index {
        messages[idx]["content"].as_str().unwrap_or("").to_string()
    } else {
        String::new()
    };

    if let TarvenPluginMode::LocalIsomorphic { plugins } = plugin_mode {
        expand_local_placeholders_in_text(&mut system_content, plugins);
    }
    if system_content.contains("{{AgentName}}") {
        system_content = system_content.replace("{{AgentName}}", vars.agent_name);
    }

    let system_rules: Vec<&TarvenRule> = rules
        .iter()
        .filter(|r| r.is_enabled && r.rule_type == "system_suffix")
        .collect();

    let mut system_prepend_parts = Vec::new();
    let mut system_append_parts = Vec::new();

    for rule in system_rules {
        let Some(rendered) = render_rule_content_with_mode(rule, plugin_mode, vars) else {
            continue;
        };
        if rule.position.as_deref() == Some("prepend") {
            system_prepend_parts.push(rendered);
        } else {
            system_append_parts.push(rendered);
        }
    }

    if !system_prepend_parts.is_empty() {
        let prepend_str = system_prepend_parts.join("\n\n");
        if !system_content.is_empty() {
            system_content = format!("{}\n\n{}", prepend_str, system_content);
        } else {
            system_content = prepend_str;
        }
    }

    if !system_append_parts.is_empty() {
        let append_str = system_append_parts.join("\n\n");
        if !system_content.is_empty() {
            system_content = format!("{}\n\n{}", system_content, append_str);
        } else {
            system_content = append_str;
        }
    }

    if let Some(idx) = system_index {
        messages[idx]["content"] = serde_json::Value::String(system_content);
    } else if !system_content.is_empty() {
        messages.insert(
            0,
            serde_json::json!({
                "role": "system",
                "content": system_content
            }),
        );
    }

    // 2. 处理 User Suffix 注入（追加到最新一轮用户输入文本中，仅在大模型上下文生效，不写历史记录表）
    let user_rules: Vec<&TarvenRule> = rules
        .iter()
        .filter(|r| r.is_enabled && r.rule_type == "user_suffix")
        .collect();

    apply_user_suffix_rules(messages, &user_rules, plugin_mode, vars);

    // 3. 处理 Context Inject 上下文独立节点插入
    let context_rules: Vec<&TarvenRule> = rules
        .iter()
        .filter(|r| r.is_enabled && r.rule_type == "context_inject")
        .collect();

    if !context_rules.is_empty() {
        let mut system_msgs = Vec::new();
        let mut non_system_msgs = Vec::new();

        for msg in messages.drain(..) {
            if msg["role"].as_str() == Some("system") {
                system_msgs.push(msg);
            } else {
                non_system_msgs.push(msg);
            }
        }

        // 根据 depth 从大到小排列，确保 insert 的 index 不会因前面元素的插入而错位
        let mut sorted_context_rules = context_rules;
        sorted_context_rules.sort_by(|a, b| {
            let depth_b = b.depth.unwrap_or(0);
            let depth_a = a.depth.unwrap_or(0);
            depth_b.cmp(&depth_a)
        });

        for rule in sorted_context_rules {
            let Some(rendered) = render_rule_content_with_mode(rule, plugin_mode, vars) else {
                continue;
            };
            let role = rule.role.as_deref().unwrap_or("user");
            let depth = rule.depth.unwrap_or(0).max(0) as usize;
            let insert_index = if non_system_msgs.len() > depth {
                non_system_msgs.len() - depth
            } else {
                0
            };

            let virtual_msg = serde_json::json!({
                "role": role,
                "content": rendered,
                "__tavernInjected": true
            });

            non_system_msgs.insert(insert_index, virtual_msg);
        }

        messages.extend(system_msgs);
        messages.extend(non_system_msgs);
    }
}

// 核心流水线：将 VCP 待发送消息列表进行就地拦截与多方位注入
pub async fn apply_tarven_pipeline_with_mode(
    pool: &Pool<Sqlite>,
    topic: &TopicKey,
    agent_name: &str,
    rules: &[TarvenRule],
    messages: &mut Vec<serde_json::Value>,
    plugin_mode: &TarvenPluginMode,
) -> Result<(), String> {
    let needs_topic_created_at = rules
        .iter()
        .any(|rule| rule.is_enabled && rule.content.contains("{{TopicCreatedAt}}"));
    let topic_created_at = if needs_topic_created_at {
        tarven_repository::fetch_topic_created_at(pool, topic).await
    } else {
        None
    };
    let vars = RuntimeTemplateVars {
        app_version: env!("CARGO_PKG_VERSION"),
        platform_name: current_platform_name(),
        topic_created_at: topic_created_at.as_deref(),
        agent_name,
    };
    apply_tarven_pipeline_inner(rules, messages, plugin_mode, &vars);
    Ok(())
}

// ---------------------------------------------------------
// Tauri Commands
// ---------------------------------------------------------

#[tauri::command]
pub async fn get_tarven_rules(
    db_state: State<'_, DbState>,
    owner_type: Option<String>,
    owner_id: Option<String>,
) -> Result<Vec<TarvenRule>, String> {
    let owner = match (owner_type.as_deref(), owner_id.as_deref()) {
        (Some(t), Some(id)) => Some((t, id)),
        _ => None,
    };
    tarven_repository::list_rules_for_owner(&db_state, owner).await
}

#[tauri::command]
pub async fn save_tarven_rule(
    app: tauri::AppHandle,
    db_state: State<'_, DbState>,
    rule: TarvenRule,
) -> Result<(), String> {
    tarven_repository::save_rule(&db_state, rule).await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub async fn reset_official_tarven_rule(
    app: tauri::AppHandle,
    db_state: State<'_, DbState>,
    id: String,
) -> Result<(), String> {
    tarven_repository::reset_official_rule(&db_state, &id).await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub async fn delete_tarven_rule(
    app: tauri::AppHandle,
    db_state: State<'_, DbState>,
    id: String,
) -> Result<(), String> {
    tarven_repository::delete_user_rule(&db_state, &id).await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub async fn set_tarven_rule_enabled(
    app: tauri::AppHandle,
    db_state: State<'_, DbState>,
    owner_type: String,
    owner_id: String,
    rule_id: String,
    enabled: bool,
) -> Result<(), String> {
    tarven_repository::set_owner_rule_enabled(&db_state, &owner_type, &owner_id, &rule_id, enabled)
        .await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub async fn reorder_rules(
    app: tauri::AppHandle,
    db_state: State<'_, DbState>,
    rule_ids: Vec<String>,
) -> Result<(), String> {
    tarven_repository::reorder_user_rules(&db_state, &rule_ids).await?;
    crate::vcp_modules::hub::cloud_profile::notify_changed(&app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_presets_manifest_loads_3_valid_presets_default_disabled() {
        let presets = official_presets();
        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0].id, OFFICIAL_SYSTEM_META_ID);
        assert_eq!(presets[1].id, "builtin_forbid_tools");
        assert_eq!(presets[2].id, "builtin_server_auth_code");
        for preset in presets {
            assert_eq!(preset.source, "official");
            assert!(preset.is_official);
            assert!(!preset.is_customized);
            assert!(!preset.is_enabled);
            assert!(!preset.wrap);
        }

        let mut legacy_fake = TarvenRule {
            id: "custom_1".into(),
            rule_type: "time_anchoring_v2".into(),
            ..TarvenRule::default()
        };
        legacy_fake.normalize();
        assert_eq!(legacy_fake.rule_type, "system_suffix");
        assert!(!legacy_fake.is_official);
        assert_eq!(legacy_fake.source, "user");
    }

    #[test]
    fn runtime_template_expander_handles_vars_and_preserves_vcp_placeholders() {
        let vars = RuntimeTemplateVars {
            app_version: "2.0.0",
            platform_name: "Android 移动端",
            topic_created_at: Some("2026-12-29 20:00:00 +08:00"),
            agent_name: "Nova",
        };
        let rendered = expand_runtime_template_vars(
            "<system_metadata>\n- 运行环境: VCPMobile v{{AppVersion}} ({{PlatformName}})\n- 当前话题创建于: {{TopicCreatedAt}}\n- 角色: {{AgentName}} / {{VCPChatAgentName}} / {{VCPDailyNote}}\n</system_metadata>",
            &vars,
        );
        assert!(rendered.contains("VCPMobile v2.0.0 (Android 移动端)"));
        assert!(rendered.contains("- 当前话题创建于: 2026-12-29 20:00:00 +08:00"));
        assert!(rendered.contains("- 角色: Nova / {{VCPChatAgentName}} / {{VCPDailyNote}}"));

        let without_topic_time = RuntimeTemplateVars {
            topic_created_at: None,
            ..vars
        };
        let meta_template = &find_official_preset(OFFICIAL_SYSTEM_META_ID)
            .unwrap()
            .content;
        let omitted = expand_runtime_template_vars(meta_template, &without_topic_time);
        assert_eq!(
            omitted,
            "<system_metadata>\n- 运行环境: VCPMobile v2.0.0 (Android 移动端)\n</system_metadata>"
        );
    }

    #[test]
    fn surface_injection_rules_skip_blank_and_serialize_clean_contract() {
        let vars = RuntimeTemplateVars {
            app_version: "2.0.0",
            platform_name: "Android 移动端",
            topic_created_at: None,
            agent_name: "Nova",
        };
        let mut active_meta = find_official_preset(OFFICIAL_SYSTEM_META_ID)
            .unwrap()
            .clone();
        active_meta.is_enabled = true;

        let rules = vec![
            active_meta,
            TarvenRule {
                id: "blank".into(),
                rule_type: "user_suffix".into(),
                content: "{{TopicCreatedAt}}".into(),
                is_enabled: true,
                ..TarvenRule::default()
            },
            TarvenRule {
                id: "ctx".into(),
                rule_type: "context_inject".into(),
                content: "你好 {{AgentName}} {{VCPMemory}}".into(),
                role: Some("user".into()),
                depth: Some(1),
                wrap: true,
                is_enabled: true,
                ..TarvenRule::default()
            },
        ];

        let surface = render_surface_injection_rules(&rules, &vars);
        assert_eq!(surface.len(), 2);

        let first = serde_json::to_value(&surface[0]).unwrap();
        assert_eq!(first["type"], "system_suffix");
        assert_eq!(first["position"], "append");
        assert_eq!(first["wrap"], false);
        assert!(first.get("role").is_none());
        assert!(first.get("depth").is_none());

        let second = serde_json::to_value(&surface[1]).unwrap();
        assert_eq!(second["type"], "context_inject");
        assert_eq!(second["role"], "user");
        assert_eq!(second["depth"], 1);
        assert_eq!(second["wrap"], false);
        assert!(second.get("position").is_none());
        assert_eq!(
            second["content"],
            "<vcp_injection>\n你好 Nova {{VCPMemory}}\n</vcp_injection>"
        );
    }
}
