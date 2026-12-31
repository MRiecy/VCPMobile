use crate::vcp_modules::agent_types::AgentConfig;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::group::{
    group_session::GroupDecisionContext,
    jev_protocol::{
        encoded_json_len, JevDecisionRequest, JevDecisionResponse, JevQuestion, MAX_REQUEST_BYTES,
    },
};
use crate::vcp_modules::group_types::{GroupConfig, JevFallbackPolicy, JevModeSettings};
use rand::Rng;
use regex::Regex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::LazyLock;

static MENTION_NOISE_BLOCKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)<<<\[TOOL_REQUEST\]>>>.*?<<<\[END_TOOL_REQUEST\]>>>|【工具返回批次开始.*?【工具返回批次结束[^】\n]*】|<!--.*?-->|/\*.*?\*/",
    )
    .expect("valid mention noise block regex")
});

static SPEAKER_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[.*?的发言\]:\s*").expect("valid speaker prefix regex"));

static TAG_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[,，]").expect("valid tag split regex"));

#[inline]
fn is_mention_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || ('\u{4e00}'..='\u{9fa5}').contains(&c)
}

/// 剥离代码块、行内反引号、VCP 工具调用/返回块、HTML/C 注释，返回小写纯文本。
/// 与 VCPChat 桌面端 `core/group/schedule.rs::mention_text` (#568) 保持一致。
fn strip_mention_noise(text: &str) -> String {
    let mut body = String::new();
    let mut fence: Option<(Option<u8>, usize)> = None;
    for line in text.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let ch = trimmed.as_bytes().first().copied();
        let width = trimmed.bytes().take_while(|&b| Some(b) == ch).count();
        let marker = indent <= 3 && matches!(ch, Some(b'`' | b'~')) && width >= 3;
        if let Some((open, size)) = fence {
            if marker
                && ch == open
                && width >= size
                && trimmed[width..].trim_matches([' ', '\t']).is_empty()
            {
                fence = None;
            }
        } else if marker && (ch != Some(b'`') || !trimmed[width..].contains('`')) {
            fence = Some((ch, width));
        } else {
            body.push_str(line);
        }
        body.push('\n');
    }

    let mut plain = String::new();
    for mut line in MENTION_NOISE_BLOCKS.replace_all(&body, " ").lines() {
        while let Some(start) = line.find('`') {
            plain.push_str(&line[..start]);
            line = &line[start..];
            let ticks = line.len() - line.trim_start_matches('`').len();
            let (delimiter, rest) = line.split_at(ticks);
            if let Some((_, tail)) = rest.split_once(delimiter) {
                plain.push(' ');
                line = tail;
            } else {
                plain.push_str(delimiter);
                line = rest;
            }
        }
        plain.push_str(line);
        plain.push('\n');
    }
    plain.to_lowercase()
}

fn has_clean_mention(clean_text: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    for (at, _) in clean_text.match_indices('@') {
        if clean_text[..at]
            .chars()
            .next_back()
            .is_some_and(is_mention_word_char)
        {
            continue;
        }
        let tail = &clean_text[at + 1..];
        if tail
            .strip_prefix(needle_lower)
            .is_some_and(|rest| !rest.chars().next().is_some_and(is_mention_word_char))
        {
            return true;
        }
    }
    false
}

fn extract_clean_group_mentions_from_clean(
    clean_text: &str,
    members: &[(&str, &str)],
) -> Vec<String> {
    let mut ids = Vec::new();
    let aliases: Vec<[String; 2]> = members
        .iter()
        .map(|(id, name)| [name.trim().to_lowercase(), id.trim().to_lowercase()])
        .collect();
    for (at, _) in clean_text.match_indices('@') {
        if clean_text[..at]
            .chars()
            .next_back()
            .is_some_and(is_mention_word_char)
        {
            continue;
        }
        let tail = &clean_text[at + 1..];
        for ((id, _), member_aliases) in members.iter().zip(&aliases) {
            if id.trim().is_empty() {
                continue;
            }
            if member_aliases.iter().any(|alias| {
                !alias.is_empty()
                    && tail
                        .strip_prefix(alias.as_str())
                        .is_some_and(|rest| !rest.chars().next().is_some_and(is_mention_word_char))
            }) && !ids.iter().any(|existing| existing == id)
            {
                ids.push((*id).to_owned());
            }
        }
    }
    ids
}

/// 从群消息正文中提取合法 `@提及` 的成员 ID（按出现顺序去重，同时匹配成员 `name` 与 `id`）。
/// `members` 每项为 `(id, name)`；遵循桌面端 `#568` 代码块/工具块/注释剥离与词边界约束。
pub(crate) fn extract_clean_group_mentions(content: &str, members: &[(&str, &str)]) -> Vec<String> {
    if content.is_empty() || members.is_empty() {
        return Vec::new();
    }
    let clean_text = strip_mention_noise(content);
    extract_clean_group_mentions_from_clean(&clean_text, members)
}

pub(crate) struct GroupMemberHistoryStats {
    pub speech_count: i64,
    pub last_speech_distance: i64,
}

pub(crate) fn determine_sequential_speakers(
    members: &[AgentConfig],
    group: &GroupConfig,
) -> Vec<AgentConfig> {
    let order = &group.local_settings.mode_settings.sequential.speaker_order;
    let mut speakers = members.to_vec();
    speakers.sort_by_key(|member| {
        order
            .iter()
            .position(|id| id == &member.id)
            .unwrap_or(usize::MAX)
    });
    speakers
}

pub(crate) fn build_jev_request(
    members: &[AgentConfig],
    group: &GroupConfig,
    runtime: &GroupDecisionContext,
    history_stats: &BTreeMap<String, GroupMemberHistoryStats>,
) -> Result<JevDecisionRequest, String> {
    let settings = &group.local_settings.mode_settings.jev;
    // Reject oversized saved metadata before cloning it into the request. Exact
    // JSON escaping/envelope costs are counted before history is loaded.
    let mut source_bytes = 0usize;
    let mut charge = |text: &str, copies: usize| -> Result<(), String> {
        source_bytes = text
            .len()
            .checked_mul(copies)
            .and_then(|bytes| source_bytes.checked_add(bytes))
            .filter(|bytes| *bytes <= MAX_REQUEST_BYTES)
            .ok_or("Jev 固定配置超过 64 MiB 请求上限。")?;
        Ok(())
    };
    let fixed_text: [&str; 4] = [
        &group.id,
        &group.name,
        group.group_prompt.as_deref().unwrap_or(""),
        &settings.navigator_prompt,
    ];
    for text in fixed_text {
        charge(text, 1)?;
    }
    if let Some(scope) = &runtime.scope {
        charge(&scope.origin, 1)?;
    }
    for member in members {
        charge(&member.id, 1)?;
        charge(&member.name, 2)?;
        charge(
            settings
                .member_styles
                .get(&member.id)
                .map(String::as_str)
                .unwrap_or(""),
            2,
        )?;
    }
    let mut criteria = BTreeMap::new();
    for (index, member) in members.iter().enumerate() {
        let style = settings
            .member_styles
            .get(&member.id)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("未配置特殊触发风格；根据上下文相关性判断。");
        criteria.insert(
            format!("agent_{index}"),
            format!("{}：{style}", member.name),
        );
    }
    criteria.insert(
        "end_conversation".into(),
        "当前话题已经自然结束、问题已解决，或继续发言只会重复已有内容。".into(),
    );
    let mut questions = BTreeMap::new();
    questions.insert(
        "speaker_routing".into(),
        JevQuestion::Choice {
            instructions: if settings.navigator_prompt.trim().is_empty() {
                JevModeSettings::default().navigator_prompt
            } else {
                settings.navigator_prompt.clone()
            },
            criteria,
        },
    );
    questions.insert(
        "continue_discussion".into(),
        JevQuestion::Noul {
            instructions:
                "基于当前对话，继续由群聊成员自主推进是否仍然自然、有价值且不会只是重复？".into(),
        },
    );
    let mut state = serde_json::json!({
            "group": { "id": group.id, "name": group.name, "prompt": group.group_prompt.as_deref().unwrap_or("") },
            "recentMessages": [],
            "runtime": { "trigger": runtime.trigger, "autonomousRound": runtime.rounds + 1,
                "forceContinue": runtime.force_continue, "latestUserMessageId": runtime.scope.as_ref().map(|scope| &scope.origin) }
    });
    state["members"] = serde_json::Value::Array(members.iter().map(|member| serde_json::json!({
                "agentId": member.id, "name": member.name,
                "triggerStyle": settings.member_styles.get(&member.id).map(String::as_str).unwrap_or(""),
                "messagesSinceLastSpeech": history_stats.get(&member.id).map(|stats| stats.last_speech_distance),
                "totalSpeechCount": history_stats.get(&member.id).map(|stats| stats.speech_count).unwrap_or(0),
                "autonomousRunSpeechCount": runtime.counts.get(&member.id).copied().unwrap_or(0),
                "manuallyQueued": false,
            })).collect());
    Ok(JevDecisionRequest { state, questions })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JevHistoryMessage<'a> {
    id: &'a str,
    role: &'a str,
    speaker_name: &'a str,
    agent_id: &'a Option<String>,
    text: &'a str,
    timestamp: u64,
}

impl<'a> From<&'a ChatMessage> for JevHistoryMessage<'a> {
    fn from(message: &'a ChatMessage) -> Self {
        Self {
            id: &message.id,
            role: &message.role,
            speaker_name: message
                .name
                .as_deref()
                .unwrap_or(if message.role == "user" {
                    "用户"
                } else {
                    "AI"
                }),
            agent_id: &message.agent_id,
            text: &message.content,
            timestamp: message.timestamp,
        }
    }
}

/// Retain the newest contiguous complete messages using their exact escaped JSON
/// byte length, then move their strings into the request without a second tree copy.
pub(crate) fn append_jev_history(
    request: &mut JevDecisionRequest,
    history: Vec<ChatMessage>,
    byte_budget: usize,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    if !request
        .state
        .get("recentMessages")
        .and_then(serde_json::Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        return Err("Jev 消息历史已装配或请求结构无效。".into());
    }
    let mut used = 0usize;
    let mut retained = 0usize;
    for message in history.iter().rev() {
        if cancellation.is_cancelled() {
            return Err("Jev 仲裁已取消。".into());
        }
        let separator = usize::from(retained > 0);
        let Some(remaining) = byte_budget.checked_sub(used + separator) else {
            break;
        };
        let bytes = match encoded_json_len(
            &JevHistoryMessage::from(message),
            remaining,
            Some(cancellation),
        ) {
            Ok(bytes) => bytes,
            Err(_) if cancellation.is_cancelled() => return Err("Jev 仲裁已取消。".into()),
            Err(_) => break,
        };
        used += bytes + separator;
        retained += 1;
    }
    let skip = history.len() - retained;
    use serde_json::Value;
    request.state["recentMessages"] = Value::Array(
        history
            .into_iter()
            .skip(skip)
            .map(|message| {
                let speaker_name = message.name.unwrap_or_else(|| {
                    if message.role == "user" {
                        "用户"
                    } else {
                        "AI"
                    }
                    .into()
                });
                Value::Object(serde_json::Map::from_iter([
                    ("id".into(), Value::String(message.id)),
                    ("role".into(), Value::String(message.role)),
                    ("speakerName".into(), Value::String(speaker_name)),
                    (
                        "agentId".into(),
                        message.agent_id.map(Value::String).unwrap_or(Value::Null),
                    ),
                    ("text".into(), Value::String(message.content)),
                    ("timestamp".into(), Value::Number(message.timestamp.into())),
                ]))
            })
            .collect(),
    );
    Ok(())
}

/// A transport failure supplies no probabilities. The configured local fallback
/// uses the first available member in group order, never another mode's ordering.
pub(crate) fn fallback_jev_decision(
    members: &[AgentConfig],
    group: &GroupConfig,
) -> (Vec<String>, Option<String>) {
    if group.local_settings.mode_settings.jev.fallback_policy == JevFallbackPolicy::TopSpeaker {
        if let Some(member) = members.first() {
            return (vec![member.id.clone()], None);
        }
    }
    (
        vec![],
        Some(
            if members.is_empty() {
                "no_active_members"
            } else {
                "network_fallback_stop"
            }
            .into(),
        ),
    )
}

pub(crate) fn parse_jev_decision(
    response: &JevDecisionResponse,
    request: &JevDecisionRequest,
    members: &[AgentConfig],
    group: &GroupConfig,
    force_continue: bool,
) -> Result<(Vec<String>, Option<String>), String> {
    response.validate_for(request).map_err(str::to_string)?;
    let settings = &group.local_settings.mode_settings.jev;
    let routing = response
        .answers
        .get("speaker_routing")
        .and_then(|answer| answer.probabilities.as_ref())
        .ok_or("JEV 缺少发言概率")?;
    let continuation = response
        .answers
        .get("continue_discussion")
        .and_then(|answer| answer.noul)
        .ok_or("JEV 缺少继续概率")?;
    let mut ranked = members
        .iter()
        .enumerate()
        .map(|(index, member)| {
            routing
                .get(&format!("agent_{index}"))
                .copied()
                .map(|probability| (member.id.clone(), probability))
                .ok_or("JEV 缺少成员概率")
        })
        .collect::<Result<Vec<_>, _>>()?;
    ranked.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let end = routing
        .get("end_conversation")
        .copied()
        .ok_or("JEV 缺少结束概率")?;
    if !force_continue && continuation < settings.continue_threshold {
        return Ok((vec![], Some("continue_probability_below_threshold".into())));
    }
    if !force_continue
        && end >= settings.stop_threshold
        && end >= ranked.first().map(|(_, value)| *value).unwrap_or(0.0)
    {
        return Ok((vec![], Some("end_option_selected".into())));
    }
    let mut selected = ranked
        .iter()
        .filter(|(_, value)| *value >= settings.speaker_threshold)
        .take(settings.max_speakers_per_round as usize)
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    if selected.is_empty()
        && (force_continue || settings.fallback_policy == JevFallbackPolicy::TopSpeaker)
    {
        if let Some((id, _)) = ranked.first() {
            selected.push(id.clone());
        }
    }
    let reason = selected
        .is_empty()
        .then(|| "no_speaker_above_threshold".to_string());
    Ok((selected, reason))
}

/// NatureRandom 决策引擎
pub fn determine_naturerandom_speakers(
    active_members: &[AgentConfig],
    history: &[ChatMessage],
    group_config: &GroupConfig,
    user_message: &ChatMessage,
) -> Vec<AgentConfig> {
    let mut speakers = Vec::new();
    let mut spoken_this_turn = std::collections::HashSet::new();

    let user_text = user_message.content.to_lowercase();
    let clean_user_text = strip_mention_noise(&user_message.content);

    // 基础上下文窗口 (对齐桌面端 CONTEXT_WINDOW = 8)
    const CONTEXT_WINDOW: usize = 8;
    let history_len = history.len();
    let start_idx = history_len.saturating_sub(CONTEXT_WINDOW + 1);
    // 排除最后一条 (当前用户消息)
    let end_idx = history_len.saturating_sub(1);

    let recent_history = if start_idx < end_idx {
        &history[start_idx..end_idx]
    } else {
        &[]
    };

    let context_text = recent_history
        .iter()
        .map(|m| {
            // 简单去除发言头 [Nova的发言]:
            SPEAKER_PREFIX_RE.replace(&m.content, "").to_lowercase()
        })
        .collect::<Vec<_>>()
        .join(" \n ");

    let tag_match_mode = group_config.tag_match_mode.as_deref().unwrap_or("strict");

    // 1. 优先级: @角色名 / @角色ID（遵循 #568 剥离与词边界约束）
    let member_pairs: Vec<(&str, &str)> = active_members
        .iter()
        .map(|member| (member.id.as_str(), member.name.as_str()))
        .collect();
    for mentioned_id in extract_clean_group_mentions_from_clean(&clean_user_text, &member_pairs) {
        if let Some(member) = active_members.iter().find(|m| m.id == mentioned_id) {
            if spoken_this_turn.insert(member.id.clone()) {
                speakers.push(member.clone());
                log::info!(
                    "[GroupSpeakingPolicy] @{} triggered by direct mention.",
                    member.name
                );
            }
        }
    }

    // 2. 优先级: Tag 匹配
    for member in active_members {
        if spoken_this_turn.contains(&member.id) {
            continue;
        }

        let tags_val = group_config
            .member_tags
            .as_ref()
            .and_then(|t| t.get(&member.id))
            .map(String::as_str)
            .unwrap_or("");

        if tags_val.is_empty() {
            continue;
        }
        let tags: Vec<&str> = TAG_SPLIT_RE
            .split(tags_val)
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();

        if tag_match_mode == "natural" {
            // Natural 模式: 分档逻辑
            let tag_in_others = recent_history
                .iter()
                .filter(|m| m.agent_id.as_deref() != Some(&member.id))
                .any(|m| {
                    let clean_content = SPEAKER_PREFIX_RE.replace(&m.content, "").to_lowercase();
                    tags.iter()
                        .any(|t| clean_content.contains(&t.to_lowercase()))
                })
                || tags.iter().any(|t| user_text.contains(&t.to_lowercase()));

            if tags
                .iter()
                .any(|t| has_clean_mention(&clean_user_text, &t.to_lowercase()))
                || tag_in_others
            {
                speakers.push(member.clone());
                spoken_this_turn.insert(member.id.clone());
            } else {
                // 仅出现在自身历史消息 -> 动态概率
                let tag_in_own = recent_history
                    .iter()
                    .filter(|m| m.agent_id.as_deref() == Some(&member.id))
                    .any(|m| {
                        tags.iter()
                            .any(|t| m.content.to_lowercase().contains(&t.to_lowercase()))
                    });

                if tag_in_own {
                    let last_ai_msg = history
                        .iter()
                        .rev()
                        .skip(1) // 跳过当前用户消息
                        .find(|m| m.role == "assistant");

                    let is_last_speaker =
                        last_ai_msg.and_then(|m| m.agent_id.as_deref()) == Some(&member.id);
                    let own_msg_count = recent_history
                        .iter()
                        .filter(|m| m.agent_id.as_deref() == Some(&member.id))
                        .count();

                    let speak_chance = if is_last_speaker {
                        (0.5 + (own_msg_count as f32 * 0.1)).min(0.75)
                    } else {
                        0.2
                    };

                    if rand::thread_rng().gen::<f32>() < speak_chance {
                        speakers.push(member.clone());
                        spoken_this_turn.insert(member.id.clone());
                    }
                }
            }
        } else {
            // Strict 模式: 包含即触发
            if tags.iter().any(|t| {
                context_text.contains(&t.to_lowercase()) || user_text.contains(&t.to_lowercase())
            }) {
                speakers.push(member.clone());
                spoken_this_turn.insert(member.id.clone());
            }
        }
    }

    // 3. 优先级: @所有人（遵循 #568 剥离与词边界约束）
    if has_clean_mention(&clean_user_text, "所有人") {
        for member in active_members {
            if spoken_this_turn.insert(member.id.clone()) {
                speakers.push(member.clone());
            }
        }
    }

    // 4. 优先级: 概率发言 (15%)
    let mut rng = rand::thread_rng();
    for member in active_members {
        if spoken_this_turn.contains(&member.id) {
            continue;
        }

        let mut speak_chance = 0.15;
        if tag_match_mode == "strict" {
            let tags_val = group_config
                .member_tags
                .as_ref()
                .and_then(|t| t.get(&member.id))
                .map(String::as_str)
                .unwrap_or("");
            if !tags_val.is_empty() {
                let tags: Vec<&str> = TAG_SPLIT_RE.split(tags_val).map(|t| t.trim()).collect();
                if tags
                    .iter()
                    .any(|t| context_text.contains(&t.to_lowercase()))
                {
                    speak_chance = 0.85;
                }
            }
        }

        if rng.gen::<f32>() < speak_chance {
            speakers.push(member.clone());
            spoken_this_turn.insert(member.id.clone());
        }
    }

    // 5. 优先级: 保底发言
    if speakers.is_empty() && !active_members.is_empty() {
        let relevant_members: Vec<_> = active_members
            .iter()
            .filter(|m| {
                let tags_val = group_config
                    .member_tags
                    .as_ref()
                    .and_then(|t| t.get(&m.id))
                    .map(String::as_str)
                    .unwrap_or("");
                if tags_val.is_empty() {
                    return false;
                }
                let tags: Vec<&str> = TAG_SPLIT_RE.split(tags_val).map(|t| t.trim()).collect();
                tags.iter()
                    .any(|t| context_text.contains(&t.to_lowercase()))
            })
            .collect();

        let fallback = if !relevant_members.is_empty() {
            relevant_members[rng.gen_range(0..relevant_members.len())].clone()
        } else {
            active_members[rng.gen_range(0..active_members.len())].clone()
        };
        speakers.push(fallback);
    }

    // 排序优化: 用户最新发言命中的排在最前
    speakers.sort_by_cached_key(|member| {
        let tags_val = group_config
            .member_tags
            .as_ref()
            .and_then(|t| t.get(&member.id))
            .map(String::as_str)
            .unwrap_or("");
        let tags: Vec<&str> = TAG_SPLIT_RE.split(tags_val).map(|t| t.trim()).collect();

        if tags.iter().any(|t| user_text.contains(&t.to_lowercase())) {
            0 // Rank 0 (highest)
        } else if tags
            .iter()
            .any(|t| context_text.contains(&t.to_lowercase()))
        {
            1 // Rank 1
        } else {
            2 // Rank 2
        }
    });

    speakers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_mentions_strip_code_tools_and_comments_and_enforce_boundaries() {
        let members = [
            ("agent_alice", "Alice"),
            ("agent_bob", "小红"),
            ("agent_carol", "Carol"),
        ];
        let text = "\
foo@Alice.com 不应触发\n\
@Alice_bot 和 @小红帽 不应触发\n\
行内 `@Alice` 和 ``@Carol`` 不应触发\n\
```rust\n\
// @Alice\n\
```\n\
~~~\n\
@小红\n\
~~~\n\
<<<[TOOL_REQUEST]>>>\n\
@Alice\n\
<<<[END_TOOL_REQUEST]>>>\n\
【工具返回批次开始】@Carol【工具返回批次结束】\n\
<!-- @Alice --> /* @小红 */\n\
正式请 @agent_bob 和 @Alice 来看看，再次 @Alice\n\
   ```\n\
@Carol 未闭合围栏内不应触发";

        let ids = extract_clean_group_mentions(text, &members);
        assert_eq!(
            ids,
            vec!["agent_bob".to_string(), "agent_alice".to_string()]
        );
    }

    #[test]
    fn clean_mention_guard_for_everyone_ignores_noise_and_suffixes() {
        assert!(!has_clean_mention(
            &strip_mention_noise("`@所有人`"),
            "所有人"
        ));
        assert!(!has_clean_mention(
            &strip_mention_noise("foo@所有人"),
            "所有人"
        ));
        assert!(!has_clean_mention(
            &strip_mention_noise("@所有人好"),
            "所有人"
        ));
        assert!(has_clean_mention(
            &strip_mention_noise("请 @所有人，注意查收"),
            "所有人"
        ));
    }
}
