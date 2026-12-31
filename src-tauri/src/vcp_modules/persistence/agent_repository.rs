//! Agent edits compare their actual baseline inside the shared SQLite write
//! transaction. A local voice edit cannot write back stale synchronized fields.

use super::db_manager::DbState;
use crate::vcp_modules::{
    agent_types::{AgentConfig, AgentVoiceConfig},
    settings_manager::VOICE_TTS_VOICES,
};
use sqlx::{sqlite::SqliteRow, Row, Sqlite};

pub(crate) fn decode_voice_config(value: &str) -> AgentVoiceConfig {
    let defaults = serde_json::json!(AgentVoiceConfig::default());
    AgentVoiceConfig::from_stored(
        &crate::vcp_modules::settings_manager::schema::parse_config_json(value, &defaults),
    )
}

fn stored_field<T>(
    row: &SqliteRow,
    column: &str,
    default: T,
    valid: impl FnOnce(&T) -> bool,
) -> Result<(T, bool), String>
where
    T: for<'r> sqlx::Decode<'r, Sqlite> + sqlx::Type<Sqlite>,
{
    match row.try_get::<Option<T>, _>(column) {
        Ok(Some(value)) if valid(&value) => Ok((value, false)),
        Ok(_) | Err(sqlx::Error::ColumnDecode { .. }) => Ok((default, true)),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) struct DecodedAgent {
    pub config: AgentConfig,
    repaired: bool,
    shared_repaired: bool,
    local_repaired: bool,
}

/// A row's configuration leaves may recover; its identity and query failures
/// never do. Valid siblings retain their exact stored value.
pub(crate) fn decode_agent_row(row: &SqliteRow, agent_id: &str) -> Result<DecodedAgent, String> {
    let defaults = AgentConfig::default();
    let mut repaired = false;
    let mut shared_repaired = false;
    let mut local_repaired = false;
    macro_rules! field {
        ($column:literal, $default:expr, $valid:expr, $shared:expr) => {{
            let (value, changed) = stored_field(row, $column, $default, $valid)?;
            repaired |= changed;
            if $shared {
                shared_repaired |= changed;
            } else {
                local_repaired |= changed;
            }
            value
        }};
    }
    let name = field!("name", defaults.name, |_| true, true);
    let system_prompt = field!("system_prompt", defaults.system_prompt, |_| true, true);
    let mobile_system_prompt = field!(
        "mobile_system_prompt",
        defaults.mobile_system_prompt,
        |_| true,
        false
    );
    let model = field!("model", defaults.model, |_| true, true);
    let temperature = field!(
        "temperature",
        defaults.temperature,
        |value: &f64| value.is_finite() && (0.0..=2.0).contains(value),
        true
    );
    // The UI/consumer defines no narrower token range than the i32 contract.
    let context_token_limit = field!(
        "context_token_limit",
        i64::from(defaults.context_token_limit),
        |value| i32::try_from(*value).is_ok(),
        true
    ) as i32;
    let max_output_tokens = field!(
        "max_output_tokens",
        i64::from(defaults.max_output_tokens),
        |value| i32::try_from(*value).is_ok(),
        true
    ) as i32;
    let stream_output = field!(
        "stream_output",
        i64::from(defaults.stream_output),
        |value| matches!(*value, 0 | 1),
        true
    ) == 1;
    let use_temperature = field!(
        "use_temperature",
        i64::from(defaults.use_temperature),
        |value| matches!(*value, 0 | 1),
        false
    ) == 1;
    let (raw, raw_repaired) = stored_field(row, "voice_config", "{}".to_string(), |_| true)?;
    let voice = decode_voice_config(&raw);
    let voice_repaired = raw_repaired
        || (raw != "{}"
            && serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .as_ref()
                != Some(&serde_json::json!(voice)));
    repaired |= voice_repaired;
    local_repaired |= voice_repaired;
    Ok(DecodedAgent {
        config: AgentConfig {
            id: agent_id.to_owned(),
            name,
            system_prompt,
            mobile_system_prompt,
            model,
            temperature,
            context_token_limit,
            max_output_tokens,
            stream_output,
            use_temperature,
            voice,
            avatar_calculated_color: row
                .try_get::<Option<String>, _>("dominant_color")
                .ok()
                .flatten(),
            topics: Vec::new(),
        },
        repaired,
        shared_repaired,
        local_repaired,
    })
}

async fn stored_agent_rows<'a, E>(
    executor: E,
    agent_id: Option<&str>,
) -> Result<Vec<SqliteRow>, String>
where
    E: sqlx::Executor<'a, Database = Sqlite>,
{
    sqlx::query(
        "SELECT a.agent_id, a.name, a.system_prompt, a.model, a.temperature,
                a.context_token_limit, a.max_output_tokens, a.stream_output,
                COALESCE(alp.mobile_system_prompt, '') AS mobile_system_prompt,
                COALESCE(alp.use_temperature, 0) AS use_temperature,
                COALESCE(alp.voice_config, '{}') AS voice_config
         FROM agents a
         LEFT JOIN agent_local_preferences alp ON alp.agent_id = a.agent_id
         WHERE a.owner_type='agent' AND a.deleted_at IS NULL AND (? IS NULL OR a.agent_id=?)",
    )
    .bind(agent_id)
    .bind(agent_id)
    .fetch_all(executor)
    .await
    .map_err(|error| error.to_string())
}

pub(crate) async fn normalize_agent_configs<F>(
    db: &DbState,
    agent_id: Option<&str>,
    on_repaired: F,
) -> Result<bool, String>
where
    F: FnOnce() + Send + 'static,
{
    let rows = stored_agent_rows(&db.pool, agent_id).await?;
    let mut needed = false;
    for row in &rows {
        needed |= decode_agent_row(row, "")?.repaired;
    }
    if !needed {
        return Ok(false);
    }
    let db = db.clone();
    let agent_id = agent_id.map(str::to_owned);
    // Re-read in the real write owner so a late repair cannot overwrite newer
    // synchronized data; dropping the read caller cannot abandon a commit.
    tokio::spawn(async move {
        let mut tx = db.write_transaction("identity.agent.normalize").await?;
        let mut changed = false;
        let now = crate::vcp_modules::infra::utils::now_millis();
        for row in stored_agent_rows(&mut *tx, agent_id.as_deref()).await? {
            let id: String = row.try_get("agent_id").map_err(|error| error.to_string())?;
            let decoded = decode_agent_row(&row, &id)?;
            if !decoded.repaired {
                continue;
            }
            let config = decoded.config;
            if decoded.shared_repaired {
                sqlx::query(
                    "UPDATE agents SET name=?,system_prompt=?,model=?,temperature=?,
                        context_token_limit=?,max_output_tokens=?,stream_output=?,
                        updated_at=?
                     WHERE owner_type='agent' AND agent_id=? AND deleted_at IS NULL",
                )
                .bind(&config.name)
                .bind(&config.system_prompt)
                .bind(&config.model)
                .bind(config.temperature)
                .bind(config.context_token_limit)
                .bind(config.max_output_tokens)
                .bind(config.stream_output)
                .bind(now)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
            }
            if decoded.local_repaired {
                let voice_json =
                    serde_json::to_string(&config.voice).map_err(|error| error.to_string())?;
                sqlx::query(
                    "INSERT INTO agent_local_preferences
                        (agent_id, mobile_system_prompt, use_temperature, voice_config, updated_at)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(agent_id) DO UPDATE SET
                        mobile_system_prompt = excluded.mobile_system_prompt,
                        use_temperature = excluded.use_temperature,
                        voice_config = excluded.voice_config,
                        updated_at = excluded.updated_at",
                )
                .bind(&id)
                .bind(&config.mobile_system_prompt)
                .bind(i64::from(config.use_temperature))
                .bind(voice_json)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
            }
            changed = true;
        }
        tx.commit().await.map_err(|error| error.to_string())?;
        if changed {
            on_repaired();
        }
        Ok(changed)
    })
    .await
    .map_err(|error| format!("助手配置修复任务异常：{error}"))?
}

fn merge_agent_edit(
    current: &mut AgentConfig,
    draft: &AgentConfig,
    baseline: &AgentConfig,
) -> Result<(), String> {
    if draft.id.is_empty() || draft.id != baseline.id || draft.id != current.id {
        return Err("助手设置保存目标与编辑基准不一致".into());
    }
    let mut conflicts = Vec::new();
    macro_rules! merge {
        ($label:literal, $($field:ident).+) => {
            if draft.$($field).+ != baseline.$($field).+ {
                if current.$($field).+ != baseline.$($field).+
                    && current.$($field).+ != draft.$($field).+
                {
                    conflicts.push($label);
                } else {
                    current.$($field).+ = draft.$($field).+.clone();
                }
            }
        };
    }
    merge!("名称", name);
    merge!("移动端提示词", mobile_system_prompt);
    merge!("模型", model);
    merge!("温度", temperature);
    merge!("上下文 Token 上限", context_token_limit);
    merge!("最大输出 Token", max_output_tokens);
    merge!("流式输出", stream_output);
    merge!("发送温度参数", use_temperature);
    // Mode and its selected handle form one edit: merging their pieces can
    // combine two visits into a voice selection that neither editor chose.
    merge!("语音设置", voice);
    if !conflicts.is_empty() {
        return Err(format!(
            "以下助手设置已被其他操作修改：{}。请重新打开设置后重试。",
            conflicts.join("、")
        ));
    }
    if !VOICE_TTS_VOICES.contains(&current.voice.voice.as_str()) {
        return Err("请选择有效的预置音色".into());
    }
    Ok(())
}

pub(crate) struct SaveAgentEditOutcome {
    pub enqueued_hub_mutation: bool,
    pub local_changed: bool,
}

/// Voice handles are device-local selections. Missing/deleted library entries
/// remain stored and are resolved as unavailable by the narration owner.
pub(crate) async fn save_agent_edit(
    db: &DbState,
    draft: &AgentConfig,
    baseline: &AgentConfig,
    hub_enabled: bool,
) -> Result<SaveAgentEditOutcome, String> {
    let mut tx = db.write_transaction("identity.agent.save").await?;
    let row = sqlx::query(
        "SELECT a.name, a.system_prompt, a.model, a.temperature,
                a.context_token_limit, a.max_output_tokens, a.stream_output,
                COALESCE(alp.mobile_system_prompt, '') AS mobile_system_prompt,
                COALESCE(alp.use_temperature, 0) AS use_temperature,
                COALESCE(alp.voice_config, '{}') AS voice_config
         FROM agents a
         LEFT JOIN agent_local_preferences alp ON alp.agent_id = a.agent_id
         WHERE a.owner_type = 'agent' AND a.agent_id = ? AND a.deleted_at IS NULL",
    )
    .bind(&draft.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| error.to_string())?
    .ok_or_else(|| "助手已不存在，无法保存设置".to_string())?;
    let before = decode_agent_row(&row, &draft.id)?.config;
    let mut current = before.clone();
    merge_agent_edit(&mut current, draft, baseline)?;
    let shared_changed = current.name != before.name
        || current.system_prompt != before.system_prompt
        || current.model != before.model
        || (current.temperature - before.temperature).abs() > f64::EPSILON
        || current.context_token_limit != before.context_token_limit
        || current.max_output_tokens != before.max_output_tokens
        || current.stream_output != before.stream_output;
    let local_changed = current.mobile_system_prompt != before.mobile_system_prompt
        || current.use_temperature != before.use_temperature
        || current.voice != before.voice;
    let now = crate::vcp_modules::infra::utils::now_millis();

    if shared_changed {
        sqlx::query(
            "UPDATE agents SET name = ?, system_prompt = ?, model = ?, temperature = ?,
                context_token_limit = ?, max_output_tokens = ?, stream_output = ?,
                updated_at = ?
             WHERE owner_type = 'agent' AND agent_id = ? AND deleted_at IS NULL",
        )
        .bind(&current.name)
        .bind(&current.system_prompt)
        .bind(&current.model)
        .bind(current.temperature)
        .bind(current.context_token_limit)
        .bind(current.max_output_tokens)
        .bind(current.stream_output)
        .bind(now)
        .bind(&current.id)
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    }

    if local_changed {
        let voice = serde_json::to_string(&current.voice).map_err(|error| error.to_string())?;
        sqlx::query(
            "INSERT INTO agent_local_preferences
                (agent_id, mobile_system_prompt, use_temperature, voice_config, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(agent_id) DO UPDATE SET
                mobile_system_prompt = excluded.mobile_system_prompt,
                use_temperature = excluded.use_temperature,
                voice_config = excluded.voice_config,
                updated_at = excluded.updated_at",
        )
        .bind(&current.id)
        .bind(&current.mobile_system_prompt)
        .bind(i64::from(current.use_temperature))
        .bind(voice)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
    }

    // Only enqueue changed shared fields (exclude mobile_system_prompt / use_temperature / voice).
    let mut enqueued = false;
    if hub_enabled && shared_changed {
        let mut patch = serde_json::Map::new();
        if current.name != before.name {
            patch.insert("name".into(), serde_json::json!(current.name));
        }
        if current.model != before.model {
            patch.insert("model".into(), serde_json::json!(current.model));
        }
        if (current.temperature - before.temperature).abs() > f64::EPSILON {
            patch.insert("temperature".into(), serde_json::json!(current.temperature));
        }
        if current.context_token_limit != before.context_token_limit {
            patch.insert(
                "contextTokenLimit".into(),
                serde_json::json!(current.context_token_limit),
            );
        }
        if current.max_output_tokens != before.max_output_tokens {
            patch.insert(
                "maxOutputTokens".into(),
                serde_json::json!(current.max_output_tokens),
            );
        }
        if current.stream_output != before.stream_output {
            patch.insert(
                "streamOutput".into(),
                serde_json::json!(current.stream_output),
            );
        }
        if !patch.is_empty() {
            enqueued = crate::vcp_modules::hub::ports::HubMutationPort::record_in_tx(
                &mut tx,
                true,
                crate::vcp_modules::hub::ports::HubMutation::OwnerPatch {
                    owner_type: "agent",
                    owner_id: &current.id,
                    patch,
                },
            )
            .await?;
        }
    }

    tx.commit().await.map_err(|error| error.to_string())?;
    Ok(SaveAgentEditOutcome {
        enqueued_hub_mutation: enqueued,
        local_changed,
    })
}
