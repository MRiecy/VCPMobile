use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::topic_types::TopicKey;
use chrono::{Local, TimeZone};
use log::warn;
use serde::{Deserialize, Serialize};
use sqlx::{sqlite::SqliteRow, Pool, Row, Sqlite};
use std::collections::HashMap;
use tauri::State;

pub const OFFICIAL_SYSTEM_META_ID: &str = "system_meta_injection";
const OFFICIAL_SYSTEM_META_NAME: &str = "系统环境元数据注入";
const OFFICIAL_SYSTEM_META_TEMPLATE: &str = "<system_metadata>\n- 运行环境: VCPMobile v{{AppVersion}} ({{PlatformName}})\n- 当前话题创建于: {{TopicCreatedAt}}\n</system_metadata>";

pub fn is_official_preset_id(id: &str) -> bool {
    id == OFFICIAL_SYSTEM_META_ID
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TarvenRule {
    pub id: String,
    pub name: String,
    pub rule_type: String, // 'system_suffix' | 'user_suffix' | 'context_inject'
    pub is_enabled: bool,
    pub content: String,
    pub scope: String, // 'global' | 'agent' | 'group'
    pub wrap: bool,

    // context_inject 专用
    pub role: Option<String>, // 'user' | 'assistant'
    pub depth: Option<i32>,

    // system_suffix / user_suffix 专用
    pub position: Option<String>, // 'prepend' | 'append'

    pub sort_order: i32,

    // 官方预设元数据（由已知官方预设 ID 派生，无需变更 DB Schema）
    #[serde(default)]
    pub is_official: bool,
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
            is_enabled: true,
            content: String::new(),
            scope: "global".into(),
            wrap: false,
            role: Some("user".into()),
            depth: Some(0),
            position: Some("append".into()),
            sort_order: 0,
            is_official: false,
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
    pub(crate) fn defaults_for_id(id: &str) -> Self {
        if id == OFFICIAL_SYSTEM_META_ID {
            return Self {
                id: OFFICIAL_SYSTEM_META_ID.into(),
                name: OFFICIAL_SYSTEM_META_NAME.into(),
                rule_type: "system_suffix".into(),
                is_enabled: true,
                content: OFFICIAL_SYSTEM_META_TEMPLATE.into(),
                scope: "global".into(),
                wrap: false,
                role: None,
                depth: None,
                position: Some("append".into()),
                sort_order: 0,
                is_official: true,
            };
        }
        Self {
            id: id.into(),
            ..Self::default()
        }
    }

    fn normalize(&mut self) {
        let defaults = Self::defaults_for_id(&self.id);
        self.is_official = is_official_preset_id(&self.id);
        if !matches!(
            self.rule_type.as_str(),
            "system_suffix" | "user_suffix" | "context_inject"
        ) {
            self.rule_type = defaults.rule_type;
        }
        if !matches!(self.scope.as_str(), "global" | "agent" | "group") {
            self.scope = defaults.scope;
        }
        if !matches!(self.role.as_deref(), None | Some("user" | "assistant")) {
            self.role = defaults.role;
        }
        if !matches!(self.position.as_deref(), None | Some("prepend" | "append")) {
            self.position = defaults.position;
        }
        if self.depth.is_some_and(|depth| depth < 0) {
            self.depth = defaults.depth;
        }
        match self.rule_type.as_str() {
            "system_suffix" | "user_suffix" => {
                if self.position.is_none() {
                    self.position = Some("append".into());
                }
            }
            "context_inject" => {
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
}

fn stored_rule_field<T>(
    row: &SqliteRow,
    key: &str,
    default: T,
    changed: &mut bool,
) -> Result<T, String>
where
    T: for<'r> sqlx::Decode<'r, Sqlite> + sqlx::Type<Sqlite>,
{
    match row.try_get(key) {
        Ok(value) => Ok(value),
        Err(sqlx::Error::ColumnDecode { .. }) => {
            *changed = true;
            Ok(default)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn decode_rule(row: &SqliteRow) -> Result<(TarvenRule, bool), String> {
    let id: String = row.try_get("id").map_err(|error| error.to_string())?;
    if id.is_empty() {
        return Err("注入规则缺少标识，无法恢复配置".into());
    }
    let defaults = TarvenRule::defaults_for_id(&id);
    let mut changed = false;
    let mut boolean = |key, default| -> Result<bool, String> {
        let value: i64 = stored_rule_field(row, key, i64::from(default), &mut changed)?;
        match value {
            0 => Ok(false),
            1 => Ok(true),
            _ => {
                changed = true;
                Ok(default)
            }
        }
    };
    let is_enabled = boolean("is_enabled", defaults.is_enabled)?;
    let wrap = boolean("wrap", defaults.wrap)?;
    let is_official = is_official_preset_id(&id);
    let mut rule = TarvenRule {
        id,
        is_enabled,
        wrap,
        name: stored_rule_field(row, "name", defaults.name, &mut changed)?,
        rule_type: stored_rule_field(row, "rule_type", defaults.rule_type, &mut changed)?,
        content: stored_rule_field(row, "content", defaults.content, &mut changed)?,
        scope: stored_rule_field(row, "scope", defaults.scope, &mut changed)?,
        role: stored_rule_field(row, "role", defaults.role, &mut changed)?,
        depth: stored_rule_field(row, "depth", defaults.depth, &mut changed)?,
        position: stored_rule_field(row, "position", defaults.position, &mut changed)?,
        sort_order: stored_rule_field(row, "sort_order", defaults.sort_order, &mut changed)?,
        is_official,
    };
    let before = rule.clone();
    rule.normalize();
    changed |= rule != before;
    Ok((rule, changed))
}

const RULE_QUERY: &str = "SELECT id,name,rule_type,is_enabled,content,scope,wrap,role,depth,position,sort_order FROM tarven_rules ORDER BY sort_order ASC";

async fn read_tarven_rules(db: &DbState) -> Result<Vec<TarvenRule>, String> {
    let rows = sqlx::query(RULE_QUERY)
        .fetch_all(&db.pool)
        .await
        .map_err(|error| error.to_string())?;
    let decoded = rows
        .iter()
        .map(decode_rule)
        .collect::<Result<Vec<_>, _>>()?;
    if !decoded.iter().any(|(_, changed)| *changed) {
        return Ok(decoded.into_iter().map(|(rule, _)| rule).collect());
    }
    let db = db.clone();
    tokio::spawn(async move {
        let mut tx = db.write_transaction("context.rule.normalize").await?;
        let rows = sqlx::query(RULE_QUERY).fetch_all(&mut *tx).await.map_err(|error| error.to_string())?;
        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            let (rule, changed) = decode_rule(&row)?;
            if changed {
                sqlx::query("UPDATE tarven_rules SET name=?,rule_type=?,is_enabled=?,content=?,scope=?,wrap=?,role=?,depth=?,position=?,sort_order=? WHERE id=?")
                    .bind(&rule.name).bind(&rule.rule_type).bind(rule.is_enabled).bind(&rule.content)
                    .bind(&rule.scope).bind(rule.wrap).bind(&rule.role).bind(rule.depth).bind(&rule.position)
                    .bind(rule.sort_order).bind(&rule.id).execute(&mut *tx).await.map_err(|error| error.to_string())?;
            }
            rules.push(rule);
        }
        tx.commit().await.map_err(|error| error.to_string())?;
        rules.sort_by_key(|rule| rule.sort_order);
        Ok(rules)
    }).await.map_err(|error| format!("注入规则修复任务失败：{error}"))?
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

pub async fn fetch_active_rules(db: &DbState, scope: &str) -> Result<Vec<TarvenRule>, String> {
    Ok(read_tarven_rules(db)
        .await?
        .into_iter()
        .filter(|rule| rule.is_enabled && (rule.scope == "global" || rule.scope == scope))
        .collect())
}

async fn fetch_topic_created_at(pool: &Pool<Sqlite>, topic: &TopicKey) -> Option<String> {
    match sqlx::query(
        "SELECT created_at FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&topic.owner_type)
    .bind(&topic.owner_id)
    .bind(&topic.topic_id)
    .fetch_optional(pool)
    .await
    {
        Ok(Some(row)) => {
            let created_at: i64 = row.get("created_at");
            Local
                .timestamp_millis_opt(created_at)
                .single()
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S %Z").to_string())
        }
        Ok(None) => None,
        Err(e) => {
            warn!(
                "Failed to fetch topic created_at for topic_id {}: {:?}",
                topic.topic_id, e
            );
            None
        }
    }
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
    pool: &Pool<Sqlite>,
    topic: &TopicKey,
    agent_name: &str,
    scope: &str,
    db: &DbState,
) -> Result<Vec<SurfaceInjectionRule>, String> {
    let rules = fetch_active_rules(db, scope).await?;
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let needs_topic_created_at = rules
        .iter()
        .any(|rule| rule.content.contains("{{TopicCreatedAt}}"));
    let topic_created_at = if needs_topic_created_at {
        fetch_topic_created_at(pool, topic).await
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
        fetch_topic_created_at(pool, topic).await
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
pub async fn get_tarven_rules(db_state: State<'_, DbState>) -> Result<Vec<TarvenRule>, String> {
    read_tarven_rules(&db_state).await
}

#[tauri::command]
pub async fn save_tarven_rule(
    db_state: State<'_, DbState>,
    mut rule: TarvenRule,
) -> Result<(), String> {
    rule.normalize();
    let now = Local::now().timestamp_millis();
    let is_enabled_int = if rule.is_enabled { 1 } else { 0 };
    let wrap_int = if rule.wrap { 1 } else { 0 };

    let mut tx = db_state.write_transaction("context.rule.save").await?;
    sqlx::query(
        "INSERT INTO tarven_rules (id, name, rule_type, is_enabled, content, scope, wrap, role, depth, position, sort_order, created_at, updated_at) 
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET 
            name = excluded.name,
            rule_type = excluded.rule_type,
            is_enabled = excluded.is_enabled,
            content = excluded.content,
            scope = excluded.scope,
            wrap = excluded.wrap,
            role = excluded.role,
            depth = excluded.depth,
            position = excluded.position,
            sort_order = excluded.sort_order,
            updated_at = excluded.updated_at"
    )
    .bind(rule.id)
    .bind(rule.name)
    .bind(rule.rule_type)
    .bind(is_enabled_int)
    .bind(rule.content)
    .bind(rule.scope)
    .bind(wrap_int)
    .bind(rule.role)
    .bind(rule.depth)
    .bind(rule.position)
    .bind(rule.sort_order)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Failed to save rule: {}", e))?;
    tx.commit().await.map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub async fn delete_tarven_rule(db_state: State<'_, DbState>, id: String) -> Result<(), String> {
    if is_official_preset_id(&id) {
        return Err("官方预设规则不可删除，可关闭或编辑其内容".to_string());
    }

    let mut tx = db_state.write_transaction("context.rule.delete").await?;
    sqlx::query("DELETE FROM tarven_rules WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to delete rule: {}", e))?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn toggle_rule_enabled(
    db_state: State<'_, DbState>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let enabled_int = if enabled { 1 } else { 0 };
    let now = Local::now().timestamp_millis();

    let mut tx = db_state.write_transaction("context.rule.toggle").await?;
    sqlx::query("UPDATE tarven_rules SET is_enabled = ?, updated_at = ? WHERE id = ?")
        .bind(enabled_int)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to toggle rule: {}", e))?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn reorder_rules(
    db_state: State<'_, DbState>,
    rule_ids: Vec<String>,
) -> Result<(), String> {
    let now = Local::now().timestamp_millis();
    let mut tx = db_state.write_transaction("context.rule.reorder").await?;

    for (index, id) in rule_ids.iter().enumerate() {
        sqlx::query("UPDATE tarven_rules SET sort_order = ?, updated_at = ? WHERE id = ?")
            .bind(index as i32)
            .bind(now)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Failed to update sort order for {}: {}", id, e))?;
    }

    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn preview_tarven_injection(
    mut rules: Vec<TarvenRule>,
    mock_messages: Option<Vec<serde_json::Value>>,
) -> Result<Vec<serde_json::Value>, String> {
    for rule in &mut rules {
        rule.normalize();
    }
    let mut messages = mock_messages.unwrap_or_else(|| {
        vec![
            serde_json::json!({ "role": "system", "content": "你是一个智能助手。" }),
            serde_json::json!({ "role": "user", "content": "你好，请问你是？" }),
            serde_json::json!({ "role": "assistant", "content": "我是你的 AI 助手，有什么可以帮你的吗？" }),
            serde_json::json!({ "role": "user", "content": "帮我写一首关于秋天的诗。" }),
        ]
    });

    let mock_created_at = Local::now().format("%Y-%m-%d %H:%M:%S %Z").to_string();
    let vars = RuntimeTemplateVars {
        app_version: env!("CARGO_PKG_VERSION"),
        platform_name: current_platform_name(),
        topic_created_at: Some(&mock_created_at),
        agent_name: "秋水智能体",
    };
    apply_tarven_pipeline_inner(&rules, &mut messages, &TarvenPluginMode::VcpToolsServer, &vars);

    Ok(messages)
}

pub async fn sync_system_preset_rules(pool: &Pool<Sqlite>) -> Result<(), String> {
    let now = chrono::Local::now().timestamp_millis();
    let preset = TarvenRule::defaults_for_id(OFFICIAL_SYSTEM_META_ID);
    sqlx::query(
        "INSERT OR IGNORE INTO tarven_rules
         (id, name, rule_type, is_enabled, content, scope, wrap, role, depth, position, sort_order, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&preset.id)
    .bind(&preset.name)
    .bind(&preset.rule_type)
    .bind(if preset.is_enabled { 1i64 } else { 0i64 })
    .bind(&preset.content)
    .bind(&preset.scope)
    .bind(if preset.wrap { 1i64 } else { 0i64 })
    .bind(&preset.role)
    .bind(preset.depth)
    .bind(&preset.position)
    .bind(preset.sort_order)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .map_err(|e| format!("Failed to seed official preset rule: {}", e))?;

    Ok(())
}

pub async fn import_tarven_rules(
    connection: &mut sqlx::SqliteConnection,
    rules: &[TarvenRule],
) -> Result<(), String> {
    for rule in rules {
        if rule.id.trim().is_empty() {
            continue;
        }
        let mut normalized = rule.clone();
        normalized.normalize();
        let now = chrono::Local::now().timestamp_millis();
        let is_enabled_int = if normalized.is_enabled { 1i64 } else { 0i64 };
        let wrap_int = if normalized.wrap { 1i64 } else { 0i64 };

        sqlx::query(
            "INSERT INTO tarven_rules (id, name, rule_type, is_enabled, content, scope, wrap, role, depth, position, sort_order, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                rule_type = excluded.rule_type,
                is_enabled = excluded.is_enabled,
                content = excluded.content,
                scope = excluded.scope,
                wrap = excluded.wrap,
                role = excluded.role,
                depth = excluded.depth,
                position = excluded.position,
                sort_order = excluded.sort_order,
                updated_at = excluded.updated_at",
        )
        .bind(&normalized.id)
        .bind(&normalized.name)
        .bind(&normalized.rule_type)
        .bind(is_enabled_int)
        .bind(&normalized.content)
        .bind(&normalized.scope)
        .bind(wrap_int)
        .bind(&normalized.role)
        .bind(normalized.depth)
        .bind(&normalized.position)
        .bind(normalized.sort_order)
        .bind(now)
        .bind(now)
        .execute(&mut *connection)
        .await
        .map_err(|e| format!("写入注入规则失败 {}: {}", normalized.id, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_preset_uses_standard_system_suffix_and_rejects_fake_types() {
        let preset = TarvenRule::defaults_for_id(OFFICIAL_SYSTEM_META_ID);
        assert_eq!(preset.rule_type, "system_suffix");
        assert_eq!(preset.position.as_deref(), Some("append"));
        assert_eq!(preset.scope, "global");
        assert!(!preset.wrap);
        assert!(preset.is_enabled);
        assert!(preset.is_official);

        let mut legacy_fake = TarvenRule {
            id: "custom_1".into(),
            rule_type: "time_anchoring_v2".into(),
            ..TarvenRule::default()
        };
        legacy_fake.normalize();
        assert_eq!(legacy_fake.rule_type, "system_suffix");
        assert!(!legacy_fake.is_official);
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
        let omitted = expand_runtime_template_vars(OFFICIAL_SYSTEM_META_TEMPLATE, &without_topic_time);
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
        let rules = vec![
            TarvenRule::defaults_for_id(OFFICIAL_SYSTEM_META_ID),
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
