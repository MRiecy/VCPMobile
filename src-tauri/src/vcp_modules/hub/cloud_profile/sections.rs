use super::registry::{
    BlobPostAction, CapturedSection, LocalBlobUpload, PendingBlobDownload, ProfileBlobRef,
    ProfileSection, RestoredSection,
};
use crate::vcp_modules::agent::agent_types::{AgentLocalPreferences, AgentVoiceConfig};
use crate::vcp_modules::chat::context_injection::{
    find_official_preset, is_official_preset_id, TarvenRule,
};
use crate::vcp_modules::chat::voice_service::{CloneSampleFormat, VoiceCloneModelDto};
use crate::vcp_modules::infra::settings_manager::{schema, ConfigDomain};
use crate::vcp_modules::infra::utils::now_millis;
use crate::vcp_modules::plugin_host::storage::{allowlist_file_path, plugins_root_dir};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path};
use tauri::{AppHandle, Manager};

pub fn default_sections() -> Vec<Box<dyn ProfileSection>> {
    vec![
        Box::new(DomainsSection),
        Box::new(AgentLocalSection),
        Box::new(TarvenSection),
        Box::new(ModelsSection),
        Box::new(VoiceLibrarySection),
        Box::new(UserPluginsSection),
    ]
}

// ---------------------------------------------------------------------------
// 1. Typed Settings & UI Preferences (`config_domains`, excluding `Hub`)
// ---------------------------------------------------------------------------

pub struct DomainsSection;

impl ProfileSection for DomainsSection {
    fn key(&self) -> &'static str {
        "domains"
    }

    fn capture(
        &self,
        conn: &rusqlite::Connection,
        _app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String> {
        let mut stmt = conn
            .prepare("SELECT domain, value FROM config_domains")
            .map_err(|e| e.to_string())?;
        let mut raw_by_domain: BTreeMap<String, String> = BTreeMap::new();
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (domain, raw) = row.map_err(|e| e.to_string())?;
            raw_by_domain.insert(domain, raw);
        }

        let mut domains_obj = Map::new();
        for domain in ConfigDomain::ALL {
            if domain == ConfigDomain::Hub {
                continue;
            }
            let defaults = schema::domain_defaults(domain);
            let parsed = raw_by_domain
                .get(domain.as_str())
                .map(|raw| schema::parse_config_json(raw, &defaults))
                .unwrap_or(Value::Null);
            let normalized = schema::normalize_domain(domain, &parsed);
            domains_obj.insert(domain.as_str().to_string(), normalized);
        }

        Ok(CapturedSection {
            payload: Value::Object(domains_obj),
            blobs: Vec::new(),
        })
    }

    fn restore(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String> {
        let Some(source) = payload.as_object() else {
            return Ok(RestoredSection::default());
        };
        let now = now_millis();
        for domain in ConfigDomain::ALL {
            if domain == ConfigDomain::Hub {
                continue;
            }
            let Some(raw) = source.get(domain.as_str()) else {
                continue;
            };
            let normalized = schema::normalize_domain(domain, raw);
            let existing_rev: i64 = tx
                .query_row(
                    "SELECT revision FROM config_domains WHERE domain = ?1",
                    [domain.as_str()],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let next_rev = existing_rev.saturating_add(1).max(1);
            tx.execute(
                "INSERT INTO config_domains (domain, schema_version, revision, value, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(domain) DO UPDATE SET
                    schema_version = excluded.schema_version,
                    revision = excluded.revision,
                    value = excluded.value,
                    updated_at = excluded.updated_at",
                rusqlite::params![
                    domain.as_str(),
                    i64::from(domain.schema_version()),
                    next_rev,
                    normalized.to_string(),
                    now,
                ],
            )
            .map_err(|e| format!("恢复配置域 {} 失败: {e}", domain.as_str()))?;
        }
        Ok(RestoredSection::default())
    }
}

// ---------------------------------------------------------------------------
// 2. Agent Local Preferences (`agent_local_preferences`, decoupled by agent_id)
// ---------------------------------------------------------------------------

pub struct AgentLocalSection;

impl ProfileSection for AgentLocalSection {
    fn key(&self) -> &'static str {
        "agent_local"
    }

    fn capture(
        &self,
        conn: &rusqlite::Connection,
        _app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String> {
        let mut stmt = conn
            .prepare(
                "SELECT agent_id, mobile_system_prompt, use_temperature, voice_config
                 FROM agent_local_preferences
                 ORDER BY agent_id ASC",
            )
            .map_err(|e| e.to_string())?;
        let mut map = BTreeMap::<String, AgentLocalPreferences>::new();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (agent_id, mobile_system_prompt, use_temperature, voice_raw) =
                row.map_err(|e| e.to_string())?;
            let defaults = json!(AgentVoiceConfig::default());
            let voice =
                AgentVoiceConfig::from_stored(&schema::parse_config_json(&voice_raw, &defaults));
            map.insert(
                agent_id,
                AgentLocalPreferences {
                    mobile_system_prompt,
                    use_temperature: use_temperature != 0,
                    voice,
                },
            );
        }
        let payload = serde_json::to_value(map).map_err(|e| e.to_string())?;
        Ok(CapturedSection {
            payload,
            blobs: Vec::new(),
        })
    }

    fn restore(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String> {
        let Some(obj) = payload.as_object() else {
            return Ok(RestoredSection::default());
        };
        let now = now_millis();
        tx.execute("DELETE FROM agent_local_preferences", [])
            .map_err(|e| format!("清理旧 Agent 本机偏好失败: {e}"))?;
        let voice_defaults = json!(AgentVoiceConfig::default());

        for (agent_id, raw) in obj {
            let trimmed_id = agent_id.trim();
            if trimmed_id.is_empty() {
                continue;
            }
            let mobile_system_prompt = raw
                .get("mobileSystemPrompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let use_temperature = raw
                .get("useTemperature")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let voice = raw
                .get("voice")
                .map(|v| {
                    let parsed = schema::parse_config_json(&v.to_string(), &voice_defaults);
                    AgentVoiceConfig::from_stored(&parsed)
                })
                .unwrap_or_default();
            let voice_json = serde_json::to_string(&voice).map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO agent_local_preferences
                    (agent_id, mobile_system_prompt, use_temperature, voice_config, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    trimmed_id,
                    mobile_system_prompt,
                    i64::from(use_temperature),
                    voice_json,
                    now,
                ],
            )
            .map_err(|e| format!("恢复 Agent({trimmed_id}) 本机偏好失败: {e}"))?;
        }

        Ok(RestoredSection {
            invalidate_agents_cache: true,
            ..RestoredSection::default()
        })
    }
}

// ---------------------------------------------------------------------------
// 3. Tarven Context Injection (all 3 tables: rules, official overrides, owner states)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TarvenOwnerRuleStateRecord {
    owner_type: String,
    owner_id: String,
    rule_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TarvenSectionPayload {
    user_rules: Vec<TarvenRule>,
    official_overrides: Vec<TarvenRule>,
    owner_rule_states: Vec<TarvenOwnerRuleStateRecord>,
}

pub struct TarvenSection;

impl ProfileSection for TarvenSection {
    fn key(&self) -> &'static str {
        "tarven"
    }

    fn capture(
        &self,
        conn: &rusqlite::Connection,
        _app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String> {
        let mut user_rules = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, rule_type, content, scope, wrap, role, depth, position, sort_order
                     FROM tarven_rules
                     ORDER BY sort_order ASC, created_at ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(TarvenRule {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        rule_type: r.get(2)?,
                        is_enabled: false,
                        content: r.get(3)?,
                        scope: r.get(4)?,
                        wrap: r.get::<_, i64>(5)? != 0,
                        role: r.get(6)?,
                        depth: r.get(7)?,
                        position: r.get(8)?,
                        sort_order: r.get(9)?,
                        source: "user".into(),
                        is_official: false,
                        is_customized: false,
                        is_applicable: true,
                    })
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let mut rule = row.map_err(|e| e.to_string())?;
                if !is_official_preset_id(&rule.id) {
                    rule.normalize();
                    user_rules.push(rule);
                }
            }
        }

        let mut official_overrides = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT preset_id, name, rule_type, content, scope, wrap, role, depth, position
                     FROM tarven_official_overrides
                     ORDER BY preset_id ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)? != 0,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<i32>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (id, name, rule_type, content, scope, wrap, role, depth, position) =
                    row.map_err(|e| e.to_string())?;
                let Some(base) = find_official_preset(&id) else {
                    continue;
                };
                let mut rule = TarvenRule {
                    id,
                    name,
                    rule_type,
                    is_enabled: false,
                    content,
                    scope,
                    wrap,
                    role,
                    depth,
                    position,
                    sort_order: base.sort_order,
                    source: "official".into(),
                    is_official: true,
                    is_customized: true,
                    is_applicable: true,
                };
                rule.normalize();
                if !rule.same_definition_as(base) {
                    official_overrides.push(rule);
                }
            }
        }

        let mut owner_rule_states = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT owner_type, owner_id, rule_id
                     FROM tarven_owner_rule_states
                     ORDER BY owner_type ASC, owner_id ASC, rule_id ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(TarvenOwnerRuleStateRecord {
                        owner_type: r.get(0)?,
                        owner_id: r.get(1)?,
                        rule_id: r.get(2)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                owner_rule_states.push(row.map_err(|e| e.to_string())?);
            }
        }

        let payload = serde_json::to_value(TarvenSectionPayload {
            user_rules,
            official_overrides,
            owner_rule_states,
        })
        .map_err(|e| e.to_string())?;
        Ok(CapturedSection {
            payload,
            blobs: Vec::new(),
        })
    }

    fn restore(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String> {
        let data: TarvenSectionPayload =
            serde_json::from_value(payload.clone()).unwrap_or_default();
        let now = now_millis();

        tx.execute("DELETE FROM tarven_owner_rule_states", [])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM tarven_official_overrides", [])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM tarven_rules", [])
            .map_err(|e| e.to_string())?;

        let mut valid_rule_ids = HashSet::new();
        for (idx, mut rule) in data.user_rules.into_iter().enumerate() {
            let trimmed = rule.id.trim().to_string();
            if trimmed.is_empty() || is_official_preset_id(&trimmed) {
                continue;
            }
            rule.id = trimmed.clone();
            rule.normalize();
            let sort_order = if rule.sort_order == 0 {
                idx as i32
            } else {
                rule.sort_order
            };
            tx.execute(
                "INSERT INTO tarven_rules
                    (id, name, rule_type, content, scope, wrap, role, depth, position, sort_order, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                rusqlite::params![
                    rule.id,
                    rule.name,
                    rule.rule_type,
                    rule.content,
                    rule.scope,
                    i64::from(rule.wrap),
                    rule.role,
                    rule.depth,
                    rule.position,
                    sort_order,
                    now,
                    now,
                ],
            )
            .map_err(|e| format!("恢复 Tarven 自定义规则失败: {e}"))?;
            valid_rule_ids.insert(trimmed);
        }

        for mut rule in data.official_overrides {
            let Some(base) = find_official_preset(&rule.id) else {
                continue;
            };
            rule.normalize();
            if rule.same_definition_as(base) {
                continue;
            }
            tx.execute(
                "INSERT INTO tarven_official_overrides
                    (preset_id, name, rule_type, content, scope, wrap, role, depth, position, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![
                    rule.id,
                    rule.name,
                    rule.rule_type,
                    rule.content,
                    rule.scope,
                    i64::from(rule.wrap),
                    rule.role,
                    rule.depth,
                    rule.position,
                    now,
                ],
            )
            .map_err(|e| format!("恢复 Tarven 官方预设覆写失败: {e}"))?;
        }

        for state in data.owner_rule_states {
            let owner_type = state.owner_type.trim();
            let owner_id = state.owner_id.trim();
            let rule_id = state.rule_id.trim();
            if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() || rule_id.is_empty()
            {
                continue;
            }
            if !is_official_preset_id(rule_id) && !valid_rule_ids.contains(rule_id) {
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO tarven_owner_rule_states
                    (owner_type, owner_id, rule_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![owner_type, owner_id, rule_id, now],
            )
            .map_err(|e| format!("恢复 Tarven 角色规则开关失败: {e}"))?;
        }

        Ok(RestoredSection::default())
    }
}

// ---------------------------------------------------------------------------
// 4. Models (`model_favorites` + `model_usage_stats`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ModelUsageRecord {
    model_id: String,
    usage_count: i64,
    updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ModelsSectionPayload {
    favorites: Vec<String>,
    usage_stats: Vec<ModelUsageRecord>,
}

pub struct ModelsSection;

impl ProfileSection for ModelsSection {
    fn key(&self) -> &'static str {
        "models"
    }

    fn capture(
        &self,
        conn: &rusqlite::Connection,
        _app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String> {
        let mut favorites = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT model_id FROM model_favorites ORDER BY created_at DESC")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for row in rows {
                favorites.push(row.map_err(|e| e.to_string())?);
            }
        }

        let mut usage_stats = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT model_id, usage_count, updated_at
                     FROM model_usage_stats
                     ORDER BY usage_count DESC, updated_at DESC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(ModelUsageRecord {
                        model_id: r.get(0)?,
                        usage_count: r.get(1)?,
                        updated_at: r.get(2)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                usage_stats.push(row.map_err(|e| e.to_string())?);
            }
        }

        let payload = serde_json::to_value(ModelsSectionPayload {
            favorites,
            usage_stats,
        })
        .map_err(|e| e.to_string())?;
        Ok(CapturedSection {
            payload,
            blobs: Vec::new(),
        })
    }

    fn restore(
        &self,
        tx: &rusqlite::Transaction<'_>,
        _app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String> {
        let data: ModelsSectionPayload =
            serde_json::from_value(payload.clone()).unwrap_or_default();
        let now = now_millis();

        tx.execute("DELETE FROM model_favorites", [])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM model_usage_stats", [])
            .map_err(|e| e.to_string())?;

        let total = data.favorites.len();
        let mut seen = HashSet::new();
        for (idx, model_id) in data.favorites.into_iter().enumerate() {
            let trimmed = model_id.trim().to_string();
            if trimmed.is_empty() || !seen.insert(trimmed.clone()) {
                continue;
            }
            let ts = now + ((total - idx) as i64) * 1000;
            tx.execute(
                "INSERT INTO model_favorites (model_id, created_at) VALUES (?1, ?2)",
                rusqlite::params![trimmed, ts],
            )
            .map_err(|e| format!("恢复常用模型收藏失败: {e}"))?;
        }

        for item in data.usage_stats {
            let trimmed = item.model_id.trim();
            if trimmed.is_empty() || item.usage_count <= 0 {
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO model_usage_stats (model_id, usage_count, updated_at)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    trimmed,
                    item.usage_count,
                    if item.updated_at > 0 {
                        item.updated_at
                    } else {
                        now
                    }
                ],
            )
            .map_err(|e| format!("恢复模型使用统计失败: {e}"))?;
        }

        Ok(RestoredSection::default())
    }
}

// ---------------------------------------------------------------------------
// 5. Voice Clone Library (`voice_library/registry.json` + CAS audio blobs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct VoiceLibrarySectionPayload {
    samples: Vec<VoiceCloneModelDto>,
}

fn voice_sample_extension(sample: &VoiceCloneModelDto) -> &'static str {
    match sample.format {
        CloneSampleFormat::Mp3 => "mp3",
        CloneSampleFormat::Wav => "wav",
    }
}

fn is_safe_sample_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub struct VoiceLibrarySection;

impl ProfileSection for VoiceLibrarySection {
    fn key(&self) -> &'static str {
        "voice_library"
    }

    fn capture(
        &self,
        _conn: &rusqlite::Connection,
        app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String> {
        let Some(app) = app else {
            return Ok(CapturedSection {
                payload: json!({ "samples": [] }),
                blobs: Vec::new(),
            });
        };
        let root = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("voice_library");
        let registry_path = root.join("registry.json");
        if !registry_path.is_file() {
            return Ok(CapturedSection {
                payload: json!({ "samples": [] }),
                blobs: Vec::new(),
            });
        }
        let bytes = fs::read(&registry_path).map_err(|e| format!("读取声音库索引失败: {e}"))?;
        let parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
        let samples: Vec<VoiceCloneModelDto> = parsed
            .get("samples")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let mut valid_samples = Vec::with_capacity(samples.len());
        let mut blobs = Vec::with_capacity(samples.len());
        for sample in samples {
            if !is_safe_sample_id(&sample.id) || sample.file_hash.len() != 64 {
                continue;
            }
            let audio_path = root.join("samples").join(format!(
                "{}.{}",
                sample.id,
                voice_sample_extension(&sample)
            ));
            if let Ok(meta) = fs::metadata(&audio_path) {
                if meta.is_file() {
                    blobs.push(LocalBlobUpload {
                        blob: ProfileBlobRef {
                            sha256: sample.file_hash.to_ascii_lowercase(),
                            size: meta.len(),
                        },
                        path: audio_path,
                    });
                    valid_samples.push(sample);
                }
            }
        }

        let payload = serde_json::to_value(VoiceLibrarySectionPayload {
            samples: valid_samples,
        })
        .map_err(|e| e.to_string())?;
        Ok(CapturedSection { payload, blobs })
    }

    fn restore(
        &self,
        _tx: &rusqlite::Transaction<'_>,
        app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String> {
        let Some(app) = app else {
            return Ok(RestoredSection::default());
        };
        let data: VoiceLibrarySectionPayload =
            serde_json::from_value(payload.clone()).unwrap_or_default();
        let root = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("voice_library");
        let samples_dir = root.join("samples");
        fs::create_dir_all(&samples_dir).map_err(|e| format!("创建声音库目录失败: {e}"))?;

        let mut sanitized = Vec::with_capacity(data.samples.len());
        let mut pending_downloads = Vec::new();
        for sample in data.samples {
            if !is_safe_sample_id(&sample.id) || sample.file_hash.len() != 64 {
                continue;
            }
            let audio_path =
                samples_dir.join(format!("{}.{}", sample.id, voice_sample_extension(&sample)));
            let needs_download = match compute_file_sha256(&audio_path) {
                Ok((hash, _)) => !hash.eq_ignore_ascii_case(&sample.file_hash),
                Err(_) => true,
            };
            if needs_download {
                pending_downloads.push(PendingBlobDownload {
                    sha256: sample.file_hash.to_ascii_lowercase(),
                    target_path: audio_path,
                    post_action: BlobPostAction::None,
                });
            }
            sanitized.push(sample);
        }

        let registry_doc = json!({
            "version": 1,
            "samples": sanitized,
        });
        let encoded = serde_json::to_vec_pretty(&registry_doc).map_err(|e| e.to_string())?;
        let tmp_path = root.join(".registry.json.tmp");
        fs::write(&tmp_path, &encoded).map_err(|e| format!("写入声音库索引失败: {e}"))?;
        fs::rename(&tmp_path, root.join("registry.json"))
            .map_err(|e| format!("替换声音库索引失败: {e}"))?;

        Ok(RestoredSection {
            pending_downloads,
            ..RestoredSection::default()
        })
    }
}

// ---------------------------------------------------------------------------
// 6. User Plugins & Allowlist (`plugins/*` + `plugin_allowlist.json` as CAS blobs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PluginFileManifestEntry {
    relative_path: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct UserPluginsSectionPayload {
    allowlist: Option<Value>,
    files: Vec<PluginFileManifestEntry>,
}

fn is_safe_relative_path(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > 512 || rel.starts_with('/') || rel.starts_with('\\') {
        return false;
    }
    let path = Path::new(rel);
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return false;
                };
                if s.is_empty() || s.starts_with('.') {
                    return false;
                }
                has_normal = true;
            }
            _ => return false,
        }
    }
    has_normal
}

fn compute_file_sha256(path: &Path) -> Result<(String, u64), String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn collect_plugin_files(
    root: &Path,
    dir: &Path,
    out_manifest: &mut Vec<PluginFileManifestEntry>,
    out_blobs: &mut Vec<LocalBlobUpload>,
) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        if file_name.to_str().is_none_or(|s| s.starts_with('.')) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_plugin_files(root, &path, out_manifest, out_blobs)?;
        } else if file_type.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if !is_safe_relative_path(&rel_str) {
                continue;
            }
            if let Ok((sha256, size)) = compute_file_sha256(&path) {
                out_manifest.push(PluginFileManifestEntry {
                    relative_path: rel_str,
                    sha256: sha256.clone(),
                    size,
                });
                out_blobs.push(LocalBlobUpload {
                    blob: ProfileBlobRef { sha256, size },
                    path,
                });
            }
        }
    }
    Ok(())
}

pub struct UserPluginsSection;

impl ProfileSection for UserPluginsSection {
    fn key(&self) -> &'static str {
        "user_plugins"
    }

    fn capture(
        &self,
        _conn: &rusqlite::Connection,
        app: Option<&AppHandle>,
    ) -> Result<CapturedSection, String> {
        let Some(app) = app else {
            return Ok(CapturedSection {
                payload: json!({ "allowlist": null, "files": [] }),
                blobs: Vec::new(),
            });
        };
        let allowlist = allowlist_file_path(app)
            .ok()
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());

        let mut files = Vec::new();
        let mut blobs = Vec::new();
        if let Ok(plugins_root) = plugins_root_dir(app) {
            if plugins_root.is_dir() {
                collect_plugin_files(&plugins_root, &plugins_root, &mut files, &mut blobs)?;
            }
        }

        let payload = serde_json::to_value(UserPluginsSectionPayload { allowlist, files })
            .map_err(|e| e.to_string())?;
        Ok(CapturedSection { payload, blobs })
    }

    fn restore(
        &self,
        _tx: &rusqlite::Transaction<'_>,
        app: Option<&AppHandle>,
        payload: &Value,
    ) -> Result<RestoredSection, String> {
        let Some(app) = app else {
            return Ok(RestoredSection::default());
        };
        let data: UserPluginsSectionPayload =
            serde_json::from_value(payload.clone()).unwrap_or_default();

        if let Some(allowlist) = data.allowlist {
            if let Ok(allowlist_path) = allowlist_file_path(app) {
                if let Some(parent) = allowlist_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(encoded) = serde_json::to_vec_pretty(&allowlist) {
                    let tmp = allowlist_path.with_extension("json.tmp");
                    if fs::write(&tmp, &encoded).is_ok() {
                        let _ = fs::rename(&tmp, &allowlist_path);
                    }
                }
            }
        }

        let plugins_root = plugins_root_dir(app)?;
        fs::create_dir_all(&plugins_root).map_err(|e| format!("创建插件目录失败: {e}"))?;

        let mut target_files = HashSet::new();
        let mut pending_downloads = Vec::new();
        for entry in data.files {
            if !is_safe_relative_path(&entry.relative_path) || entry.sha256.len() != 64 {
                continue;
            }
            let target_path = plugins_root.join(&entry.relative_path);
            target_files.insert(entry.relative_path.clone());
            let needs_download = match compute_file_sha256(&target_path) {
                Ok((hash, _)) => !hash.eq_ignore_ascii_case(&entry.sha256),
                Err(_) => true,
            };
            if needs_download {
                pending_downloads.push(PendingBlobDownload {
                    sha256: entry.sha256.to_ascii_lowercase(),
                    target_path,
                    post_action: BlobPostAction::ReloadPlugins,
                });
            }
        }

        // Remove stale plugin directories/files that are no longer in the restored cloud manifest.
        let mut existing = Vec::new();
        let mut ignored_blobs = Vec::new();
        let _ = collect_plugin_files(
            &plugins_root,
            &plugins_root,
            &mut existing,
            &mut ignored_blobs,
        );
        for old in existing {
            if !target_files.contains(&old.relative_path) {
                let _ = fs::remove_file(plugins_root.join(&old.relative_path));
            }
        }

        Ok(RestoredSection {
            pending_downloads,
            reload_plugins: true,
            invalidate_agents_cache: false,
        })
    }
}
