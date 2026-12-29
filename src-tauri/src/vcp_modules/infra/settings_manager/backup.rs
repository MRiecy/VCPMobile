use super::schema;
use super::{read_config_snapshot, ConfigDomain, ConfigSnapshot, SettingsState};
use crate::vcp_modules::agent::{agent_service, agent_types::AgentLocalSettingsPatch};
use crate::vcp_modules::chat::context_injection::TarvenRule;
use crate::vcp_modules::group::{
    group_service,
    group_types::{GroupLocalSettings, GroupLocalSettingsPatch},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tauri::{AppHandle, Manager, Runtime, State};
use tokio::io::AsyncReadExt;

const MAX_CONFIG_BACKUP_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StandaloneBackupData {
    #[serde(default)]
    pub model_favorites: Vec<String>,
    #[serde(default)]
    pub tarven_rules: Vec<TarvenRule>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ParsedConfigBackup {
    pub domains: Map<String, Value>,
    pub preferences: Map<String, Value>,
    pub agent_preferences: BTreeMap<String, AgentLocalSettingsPatch>,
    pub group_preferences: BTreeMap<String, GroupLocalSettingsPatch>,
    pub standalone_data: StandaloneBackupData,
    pub exported_at: String,
}

pub fn parse_standalone_data_backup(
    value: &Value,
) -> Result<(Vec<String>, Vec<TarvenRule>), String> {
    let Some(obj) = value.as_object() else {
        return Ok((Vec::new(), Vec::new()));
    };
    let model_favorites: Vec<String> = match obj.get("modelFavorites") {
        Some(v) => serde_json::from_value(v.clone()).unwrap_or_default(),
        None => Vec::new(),
    };
    let tarven_rules: Vec<TarvenRule> = match obj.get("tarvenRules") {
        Some(v) => serde_json::from_value(v.clone()).unwrap_or_default(),
        None => Vec::new(),
    };
    Ok((model_favorites, tarven_rules))
}

// Preferences keep their frontend owners. Preserve supplied values for their
// typed normalization without inventing a second default table in Rust.
fn parse_backup_preferences(raw: Option<&Value>) -> Result<Map<String, Value>, String> {
    let mut preferences = Map::new();
    let Some(raw) = raw else {
        return Ok(preferences);
    };
    let Some(source) = raw.as_object() else {
        preferences.insert("theme".into(), Value::Null);
        preferences.insert("chat".into(), Value::Null);
        preferences.insert("topic".into(), Value::Null);
        preferences.insert("diary".into(), Value::Null);
        preferences.insert("client".into(), Value::Null);
        return Ok(preferences);
    };
    for (group, fields) in [
        ("theme", &["themeKey", "mode"][..]),
        (
            "chat",
            &[
                "presentationMode",
                "smoothStreamingEnabled",
                "messageHapticsEnabled",
                "toolPresentation",
                "toolExpansion",
            ][..],
        ),
        ("topic", &["sortMode", "pinnedTopicKeys"][..]),
        (
            "diary",
            &["hiddenFolders", "folderOrder", "collapsedCategories"][..],
        ),
        ("client", &["autoCheckUpdate"][..]),
    ] {
        let Some(value) = source.get(group) else {
            continue;
        };
        if let Some(object) = value.as_object() {
            let filtered: Map<String, Value> = fields
                .iter()
                .filter_map(|key| object.get(*key).map(|value| ((*key).into(), value.clone())))
                .collect();
            if !filtered.is_empty() {
                preferences.insert(group.into(), filtered.into());
            }
        } else {
            preferences.insert(group.into(), value.clone());
        }
    }
    Ok(preferences)
}

fn parse_domain_fields(domain: ConfigDomain, raw: &Value) -> Result<Value, String> {
    let normalized = schema::normalize_domain_patch(domain, raw);
    let mut parsed = Value::Object(Map::new());
    for field in schema::domain_fields(domain)
        .into_iter()
        .filter(|field| field.backup)
    {
        if let Some(value) = schema::value_at_path(&normalized, &field.path) {
            schema::set_value_at_path(&mut parsed, &field.path, value.clone())?;
        }
    }
    Ok(parsed)
}

/// One-way v1 import keeps only explicitly provided portable fields. Unlike
/// database migration, absent old fields never acquire defaults here.
fn parse_v1_backup(raw: &Value) -> Result<ParsedConfigBackup, String> {
    let source = raw["settings"]
        .as_object()
        .ok_or_else(|| "备份文件缺少 settings 配置内容".to_string())?;
    let mut domains = Map::new();
    for (domain, old_name, path) in super::migration::legacy_fields() {
        let Some(value) = source.get(*old_name) else {
            continue;
        };
        if !schema::domain_fields(*domain)
            .iter()
            .any(|field| field.path == *path && field.backup)
        {
            continue;
        }
        let target = domains
            .entry(domain.as_str().to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        schema::set_value_at_path(target, path, value.clone())?;
    }
    for domain in ConfigDomain::ALL {
        if let Some(value) = domains.get_mut(domain.as_str()) {
            *value = parse_domain_fields(domain, value)?;
        }
    }
    Ok(ParsedConfigBackup {
        domains,
        // v1 never owned UI preferences; even unexpected preferences are ignored.
        preferences: Map::new(),
        agent_preferences: BTreeMap::new(),
        group_preferences: BTreeMap::new(),
        standalone_data: StandaloneBackupData::default(),
        exported_at: raw["exportedAt"].as_str().unwrap_or_default().to_string(),
    })
}

fn parse_backup_bytes(bytes: &[u8]) -> Result<ParsedConfigBackup, String> {
    if bytes.len() as u64 > MAX_CONFIG_BACKUP_BYTES {
        return Err("备份文件过大（超过 1 MiB），已拒绝导入".into());
    }
    // Validate the envelope separately from configuration content: one numeric
    // overflow in a preference must not discard unrelated, valid settings.
    let source: BTreeMap<String, &serde_json::value::RawValue> =
        serde_json::from_slice(bytes).map_err(|_| "备份文件不是合法的 JSON".to_string())?;
    let mut raw = Map::new();
    for key in ["app", "kind", "version", "exportedAt"] {
        if let Some(value) = source.get(key) {
            raw.insert(
                key.into(),
                serde_json::from_str(value.get())
                    .map_err(|_| format!("备份字段 {key} 类型不正确"))?,
            );
        }
    }
    for (key, shape) in [
        ("domains", serde_json::json!(super::Settings::default())),
        ("settings", serde_json::json!({})),
        // Only the shape belongs here; defaults remain with the frontend owner.
        (
            "preferences",
            serde_json::json!({"theme":{},"chat":{},"topic":{},"diary":{},"client":{}}),
        ),
    ] {
        if let Some(value) = source.get(key) {
            raw.insert(key.into(), schema::parse_config_json(value.get(), &shape));
        }
    }
    if let Some(value) = source.get("agentPreferences") {
        let agents =
            serde_json::from_str::<BTreeMap<String, &serde_json::value::RawValue>>(value.get());
        let shape = serde_json::json!(
            crate::vcp_modules::agent::agent_types::AgentLocalPreferences::default()
        );
        raw.insert(
            "agentPreferences".into(),
            match agents {
                Ok(agents) => Value::Object(
                    agents
                        .into_iter()
                        .map(|(id, value)| (id, schema::parse_config_json(value.get(), &shape)))
                        .collect(),
                ),
                Err(_) => Value::Null,
            },
        );
    }
    if let Some(value) = source.get("groupPreferences") {
        let groups =
            serde_json::from_str::<BTreeMap<String, &serde_json::value::RawValue>>(value.get());
        let shape = serde_json::json!(GroupLocalSettings::default());
        raw.insert(
            "groupPreferences".into(),
            match groups {
                Ok(groups) => Value::Object(
                    groups
                        .into_iter()
                        .map(|(id, value)| (id, schema::parse_config_json(value.get(), &shape)))
                        .collect(),
                ),
                Err(_) => Value::Null,
            },
        );
    }
    if let Some(value) = source.get("standaloneData") {
        if let Ok(parsed) = serde_json::from_str::<Value>(value.get()) {
            raw.insert("standaloneData".into(), parsed);
        }
    }
    let raw = Value::Object(raw);
    if raw["app"] != "vcp-mobile" || raw["kind"] != "vcp-mobile-settings-backup" {
        return Err("这不是 VCP Mobile 的配置备份文件".into());
    }
    match raw["version"].as_u64() {
        Some(1) => return parse_v1_backup(&raw),
        Some(2) => {}
        _ => return Err("不支持的备份版本".into()),
    }
    if raw
        .get("exportedAt")
        .is_some_and(|value| !value.is_string())
    {
        return Err("备份字段 exportedAt 类型不正确".into());
    }
    let source = raw["domains"]
        .as_object()
        .ok_or_else(|| "备份文件缺少 domains 配置内容".to_string())?;
    let mut domains = Map::new();
    for (name, raw_domain) in source {
        let Some(domain) = ConfigDomain::ALL
            .into_iter()
            .find(|domain| domain.as_str() == name)
        else {
            continue;
        };
        let parsed = parse_domain_fields(domain, raw_domain)?;
        if parsed.as_object().is_some_and(|object| !object.is_empty()) {
            domains.insert(name.clone(), parsed);
        }
    }
    Ok(ParsedConfigBackup {
        domains,
        preferences: parse_backup_preferences(raw.get("preferences"))?,
        agent_preferences: match raw.get("agentPreferences") {
            Some(value) => agent_service::parse_agent_local_settings_backup(value)?,
            None => BTreeMap::new(),
        },
        group_preferences: match raw.get("groupPreferences") {
            Some(value) => group_service::parse_group_local_settings_backup(value)?,
            None => BTreeMap::new(),
        },
        standalone_data: match raw.get("standaloneData") {
            Some(value) => {
                let (model_favorites, tarven_rules) = parse_standalone_data_backup(value)?;
                StandaloneBackupData {
                    model_favorites,
                    tarven_rules,
                }
            }
            None => StandaloneBackupData::default(),
        },
        exported_at: raw["exportedAt"].as_str().unwrap_or_default().to_string(),
    })
}

/// Native selection hands over a temporary path; no external file bytes enter Vue.
#[tauri::command]
pub async fn parse_config_backup(path: String) -> Result<ParsedConfigBackup, String> {
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| error.to_string())?;
    let metadata = file.metadata().await.map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("请选择配置备份文件".into());
    }
    if metadata.len() > MAX_CONFIG_BACKUP_BYTES {
        return Err("备份文件过大（超过 1 MiB），已拒绝导入".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BACKUP_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| error.to_string())?;
    parse_backup_bytes(&bytes)
}

/// Portable fields come from one committed, typed configuration snapshot.
#[tauri::command]
pub async fn export_config_domains<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, SettingsState>,
) -> Result<Map<String, Value>, String> {
    let snapshot = read_config_snapshot(app, state).await?;
    backup_domains(&snapshot)
}

fn backup_domains(snapshot: &ConfigSnapshot) -> Result<Map<String, Value>, String> {
    let values = schema::settings_to_domains(&snapshot.data)?;
    let mut domains = Map::new();
    for domain in ConfigDomain::ALL {
        let fields = schema::domain_fields(domain)
            .into_iter()
            .filter(|field| field.backup)
            .collect::<Vec<_>>();
        if fields.is_empty() {
            continue;
        }
        let value = values
            .get(&domain)
            .ok_or_else(|| "配置快照缺少领域".to_string())?;
        let mut filtered = Value::Object(Map::new());
        for field in fields {
            let value = schema::value_at_path(value, &field.path)
                .ok_or_else(|| "配置快照缺少字段".to_string())?;
            schema::set_value_at_path(&mut filtered, &field.path, value.clone())?;
        }
        domains.insert(domain.as_str().to_owned(), filtered);
    }
    Ok(domains)
}

#[tauri::command]
pub async fn export_group_preferences<R: Runtime>(
    app: AppHandle<R>,
) -> Result<BTreeMap<String, GroupLocalSettings>, String> {
    group_service::export_group_local_settings(
        &app.state::<crate::vcp_modules::db_manager::DbState>(),
    )
    .await
}
