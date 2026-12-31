//! Strongly-typed `#[derive(Deserialize)]` metadata normalization for Hub
//! Agents, Groups, and Topics.
//!
//! Replaces fragile hand-rolled `serde_json::Value` probing across `apply.rs`.

use crate::vcp_modules::group_types::{
    parse_group_mode_settings, serialize_member_tags, MemberTags,
};
use crate::vcp_modules::hub::state::revision::WatermarkVersion;
use crate::vcp_modules::hub::types::{HubOwnerDto, HubTopicDto};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::HashSet;

fn deserialize_opt_i64_flexible<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
    }))
}

fn deserialize_opt_f64_flexible<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|v| v.as_f64().filter(|f| f.is_finite())))
}

fn deserialize_string_vec_lenient<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    let Some(Value::Array(arr)) = raw else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::with_capacity(arr.len());
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            if !s.is_empty() && seen.insert(s.to_string()) {
                out.push(s.to_string());
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawAgentMetadata {
    name: Option<String>,
    system_prompt: Option<String>,
    model: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_f64_flexible")]
    temperature: Option<f64>,
    #[serde(deserialize_with = "deserialize_opt_i64_flexible")]
    context_token_limit: Option<i64>,
    #[serde(deserialize_with = "deserialize_opt_i64_flexible")]
    max_output_tokens: Option<i64>,
    stream_output: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawNaturalRandomSettings {
    member_tags: Option<Value>,
    tag_match_mode: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawGroupModeSettingsMeta {
    naturerandom: Option<RawNaturalRandomSettings>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawGroupMetadata {
    name: Option<String>,
    mode: Option<String>,
    group_prompt: Option<String>,
    invite_prompt: Option<String>,
    use_unified_model: Option<bool>,
    unified_model: Option<String>,
    member_tags: Option<Value>,
    tag_match_mode: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_i64_flexible")]
    created_at: Option<i64>,
    #[serde(deserialize_with = "deserialize_string_vec_lenient")]
    members: Vec<String>,
    mode_settings: Option<Value>,
    enable_context_message_window: Option<bool>,
    #[serde(deserialize_with = "deserialize_opt_i64_flexible")]
    context_message_window_size: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawTopicMetadata {
    name: Option<String>,
    title: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_i64_flexible")]
    created_at: Option<i64>,
    unread: Option<bool>,
    #[serde(deserialize_with = "deserialize_opt_i64_flexible")]
    archived_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NormalizedAgentMeta {
    pub agent_id: String,
    pub name: String,
    pub system_prompt: String,
    pub model: String,
    pub temperature: f64,
    pub context_token_limit: i32,
    pub max_output_tokens: i32,
    pub stream_output: bool,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NormalizedGroupMeta {
    pub group_id: String,
    pub name: String,
    pub mode: String,
    pub has_mode_settings: bool,
    pub mode_settings_json: String,
    pub enable_context_message_window: Option<i32>,
    pub context_message_window_size: Option<i32>,
    pub group_prompt: Option<String>,
    pub invite_prompt: Option<String>,
    pub use_unified_model: bool,
    pub unified_model: Option<String>,
    pub tag_match_mode: String,
    pub member_tags_json: String,
    pub members: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct NormalizedTopicMeta {
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub unread: bool,
    pub archived_at: Option<i64>,
    pub remote_msg_count: i64,
    pub remote_last_message_at: i64,
    pub version: WatermarkVersion,
    pub remote_change_seq: i64,
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn parse_string_map(value: &Value) -> MemberTags {
    let mut tags = MemberTags::new();
    if let Some(obj) = value.as_object() {
        for (k, v) in obj {
            if k.is_empty() {
                continue;
            }
            if let Some(s) = v.as_str() {
                tags.insert(k.clone(), s.to_string());
            }
        }
    }
    tags
}

pub fn normalize_group_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sequential" => "sequential",
        "naturerandom" => "naturerandom",
        "invite_only" | "" => "invite_only",
        "jev" => "jev",
        _ => "invite_only",
    }
}

pub fn parse_embedded_topic_timestamp(topic_id: &str) -> Option<i64> {
    let suffix = topic_id
        .strip_prefix("group_topic_")
        .or_else(|| topic_id.strip_prefix("topic_"))?;
    let digits: String = suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 10 {
        digits.parse::<i64>().ok()
    } else {
        None
    }
}

pub fn normalize_agent_dto(owner: &HubOwnerDto, now_ms: i64) -> NormalizedAgentMeta {
    let raw: RawAgentMetadata = serde_json::from_value(owner.metadata.clone()).unwrap_or_default();
    let updated_at = if owner.updated_at > 0 {
        owner.updated_at
    } else {
        now_ms
    };
    let name = non_empty_trimmed(Some(owner.display_name.as_str()))
        .or_else(|| non_empty_trimmed(raw.name.as_deref()))
        .unwrap_or(&owner.owner_id)
        .to_string();
    let model = non_empty_trimmed(raw.model.as_deref())
        .unwrap_or("gemini-2.5-flash")
        .to_string();
    let temperature = raw
        .temperature
        .filter(|t| (0.0..=2.0).contains(t))
        .unwrap_or(1.0);
    let context_token_limit = raw
        .context_token_limit
        .filter(|&v| v > 0)
        .unwrap_or(1_000_000) as i32;
    let max_output_tokens = raw
        .max_output_tokens
        .filter(|&v| v > 0)
        .unwrap_or(64_000) as i32;

    NormalizedAgentMeta {
        agent_id: owner.owner_id.clone(),
        name,
        system_prompt: raw.system_prompt.unwrap_or_default(),
        model,
        temperature,
        context_token_limit,
        max_output_tokens,
        stream_output: raw.stream_output.unwrap_or(true),
        updated_at,
    }
}

pub fn normalize_group_dto(
    owner: &HubOwnerDto,
    now_ms: i64,
) -> Result<NormalizedGroupMeta, String> {
    let raw: RawGroupMetadata = serde_json::from_value(owner.metadata.clone()).unwrap_or_default();
    let updated_at = if owner.updated_at > 0 {
        owner.updated_at
    } else {
        now_ms
    };
    let name = non_empty_trimmed(Some(owner.display_name.as_str()))
        .or_else(|| non_empty_trimmed(raw.name.as_deref()))
        .unwrap_or(&owner.owner_id)
        .to_string();
    let raw_mode = non_empty_trimmed(Some(owner.owner_mode.as_str()))
        .or_else(|| raw.mode.as_deref())
        .unwrap_or("");
    let mode = normalize_group_mode(raw_mode).to_string();

    let mut member_tags = raw
        .member_tags
        .as_ref()
        .map(parse_string_map)
        .unwrap_or_default();
    let parsed_ms_meta: RawGroupModeSettingsMeta = raw
        .mode_settings
        .as_ref()
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if let Some(nr) = parsed_ms_meta.naturerandom.as_ref() {
        if let Some(nr_tags) = nr.member_tags.as_ref() {
            if nr_tags.is_null() {
                member_tags.clear();
            } else if let Some(obj) = nr_tags.as_object() {
                if !obj.is_empty() {
                    for (k, v) in obj {
                        if k.is_empty() {
                            continue;
                        }
                        if let Some(s) = v.as_str() {
                            member_tags.insert(k.clone(), s.to_string());
                        }
                    }
                }
            }
        }
    }
    let member_tags_json = serialize_member_tags(Some(&member_tags))?;

    let nr_match = parsed_ms_meta
        .naturerandom
        .as_ref()
        .and_then(|n| n.tag_match_mode.as_deref());
    let tag_match_mode = if matches!(nr_match, Some(s) if s.eq_ignore_ascii_case("natural"))
        || matches!(raw.tag_match_mode.as_deref(), Some(s) if s.eq_ignore_ascii_case("natural"))
    {
        "natural".to_string()
    } else {
        "strict".to_string()
    };

    let has_mode_settings = raw.mode_settings.as_ref().is_some_and(Value::is_object);
    let mode_settings_json = if has_mode_settings {
        let raw_ms = raw
            .mode_settings
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok());
        let parsed_ms = parse_group_mode_settings(raw_ms.as_deref());
        serde_json::to_string(&parsed_ms).unwrap_or_else(|_| "{}".to_string())
    } else {
        "{}".to_string()
    };

    let created_at = raw.created_at.filter(|&v| v > 0).unwrap_or(updated_at);
    let enable_context_message_window = raw
        .enable_context_message_window
        .map(|b| if b { 1 } else { 0 });
    let context_message_window_size = raw
        .context_message_window_size
        .filter(|&v| (1..=10_000).contains(&v))
        .map(|v| v as i32);

    Ok(NormalizedGroupMeta {
        group_id: owner.owner_id.clone(),
        name,
        mode,
        has_mode_settings,
        mode_settings_json,
        enable_context_message_window,
        context_message_window_size,
        group_prompt: raw.group_prompt,
        invite_prompt: raw.invite_prompt,
        use_unified_model: raw.use_unified_model.unwrap_or(false),
        unified_model: raw.unified_model,
        tag_match_mode,
        member_tags_json,
        members: raw.members,
        created_at,
        updated_at,
    })
}

pub fn normalize_topic_dto(
    topic: &HubTopicDto,
    fallback_epoch: &str,
    now_ms: i64,
) -> NormalizedTopicMeta {
    let raw: RawTopicMetadata = serde_json::from_value(topic.metadata.clone()).unwrap_or_default();
    let title = non_empty_trimmed(topic.display_name.as_deref())
        .or_else(|| non_empty_trimmed(raw.name.as_deref()))
        .or_else(|| non_empty_trimmed(raw.title.as_deref()))
        .unwrap_or(&topic.topic_id)
        .to_string();

    let updated_at = if topic.updated_at > 0 {
        topic.updated_at
    } else {
        now_ms
    };

    let created_at = topic
        .created_at
        .filter(|&v| v > 0)
        .or_else(|| raw.created_at.filter(|&v| v > 0))
        .or_else(|| parse_embedded_topic_timestamp(&topic.topic_id))
        .unwrap_or(updated_at);

    let unread = topic.unread.or(raw.unread).unwrap_or(false);
    let archived_at = if topic.is_archived {
        Some(raw.archived_at.filter(|&v| v > 0).unwrap_or(updated_at))
    } else {
        None
    };

    let epoch = if topic.hub_epoch.trim().is_empty() {
        fallback_epoch
    } else {
        topic.hub_epoch.as_str()
    };

    NormalizedTopicMeta {
        title,
        created_at,
        updated_at,
        unread,
        archived_at,
        remote_msg_count: topic.msg_count.max(0),
        remote_last_message_at: topic.last_message_at.max(0),
        version: WatermarkVersion::new(epoch, topic.history_reset_seq),
        remote_change_seq: topic.message_change_seq.max(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_agent_group_and_topic_with_typed_defaults() {
        let agent_dto = HubOwnerDto {
            owner_type: "agent".into(),
            owner_id: "a1".into(),
            display_name: " ".into(),
            owner_mode: String::new(),
            metadata: json!({
                "name": "Alpha",
                "systemPrompt": "hi",
                "model": "claude-4",
                "temperature": 0.7,
                "contextTokenLimit": 200000.0,
                "maxOutputTokens": 8192,
                "streamOutput": false
            }),
            updated_at: 5000,
            deleted_at: None,
            change_seq: 1,
        };
        let agent = normalize_agent_dto(&agent_dto, 9999);
        assert_eq!(agent.name, "Alpha");
        assert_eq!(agent.model, "claude-4");
        assert_eq!(agent.context_token_limit, 200_000);
        assert!(!agent.stream_output);

        let group_dto = HubOwnerDto {
            owner_type: "group".into(),
            owner_id: "g1".into(),
            display_name: "Team".into(),
            owner_mode: "".into(),
            metadata: json!({
                "members": ["a1", "a2", "a1", ""],
                "memberTags": { "a1": "old" },
                "modeSettings": {
                    "naturerandom": {
                        "memberTags": { "a1": "coder" },
                        "tagMatchMode": "natural"
                    }
                }
            }),
            updated_at: 0,
            deleted_at: None,
            change_seq: 2,
        };
        let group = normalize_group_dto(&group_dto, 7777).expect("group norm");
        assert_eq!(group.mode, "invite_only");
        assert_eq!(group.members, vec!["a1", "a2"]);
        assert_eq!(group.tag_match_mode, "natural");
        assert!(group.member_tags_json.contains("coder"));
        assert_eq!(group.updated_at, 7777);

        let topic_dto = HubTopicDto {
            owner_type: "group".into(),
            owner_id: "g1".into(),
            topic_id: "group_topic_1700000000123_abc".into(),
            display_name: None,
            created_at: None,
            metadata: json!({ "title": "Discussion", "unread": true }),
            unread: None,
            msg_count: 12,
            last_message_at: 6000,
            change_seq: 8,
            message_change_seq: 7,
            hub_epoch: String::new(),
            history_reset_seq: 3,
            is_archived: false,
            updated_at: 6500,
            deleted_at: None,
        };
        let topic = normalize_topic_dto(&topic_dto, "ep-9", 9999);
        assert_eq!(topic.title, "Discussion");
        assert_eq!(topic.created_at, 1700000000123);
        assert!(topic.unread);
        assert_eq!(topic.version, WatermarkVersion::new("ep-9", 3));
    }
}
