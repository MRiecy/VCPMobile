//! Mobile perspective (`SurfaceSpec`) builder for online VChat Hub single-chat
//! and group-chat submissions (Step 3 + Step 4 Q2-A).
//!
//! Never carries secrets, API keys, or tokens — `ChatCore` persists `submit.options`
//! into session records under a 64 KiB cap.

use crate::vcp_modules::agent_types::AgentConfig;
use crate::vcp_modules::chat::context_injection::{
    build_surface_injection_rules, SurfaceInjectionRule,
};
use crate::vcp_modules::chat::voice_service::VoiceReplyPolicy;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_types::GroupConfig;
use crate::vcp_modules::topic_types::TopicKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceModelParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub temperature_explicit: bool,
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_token_limit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SurfaceSpec {
    pub client: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_system_prompts: Option<HashMap<String, String>>,
    #[serde(default)]
    pub injection_rules: Vec<SurfaceInjectionRule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_params: Option<SurfaceModelParams>,
    pub compaction: String,
    pub hosted_native_fc: String,
    pub thought_chain_injection: Option<bool>,
    pub context_sanitizer: Option<bool>,
}

fn append_voice_guidance_rule(
    rules: &mut Vec<SurfaceInjectionRule>,
    reply_policy: Option<&VoiceReplyPolicy>,
) {
    let Some(policy) = reply_policy else {
        return;
    };
    let trimmed = policy.guidance_rules.trim();
    if trimmed.is_empty() {
        return;
    }
    rules.push(SurfaceInjectionRule {
        rule_type: "context_inject".to_string(),
        position: None,
        wrap: false,
        role: Some("user".to_string()),
        depth: Some(0),
        content: trimmed.to_string(),
    });
}

/// Build the single-chat `SurfaceSpec` (`submit.options.surface`).
pub async fn build_agent_surface_spec(
    db: &DbState,
    topic: &TopicKey,
    agent_config: &AgentConfig,
    reply_policy: Option<&VoiceReplyPolicy>,
) -> Result<SurfaceSpec, String> {
    let raw_prompt = if !agent_config.mobile_system_prompt.is_empty() {
        &agent_config.mobile_system_prompt
    } else {
        &agent_config.system_prompt
    };
    let system_prompt = raw_prompt.replace("{{AgentName}}", &agent_config.name);

    let mut injection_rules = build_surface_injection_rules(
        &db.pool,
        topic,
        &agent_config.name,
        "agent",
        db,
    )
    .await?;
    append_voice_guidance_rule(&mut injection_rules, reply_policy);

    let model_params = SurfaceModelParams {
        model: (!agent_config.model.trim().is_empty()).then(|| agent_config.model.clone()),
        temperature_explicit: true,
        temperature: agent_config.use_temperature.then_some(agent_config.temperature),
        max_tokens: (agent_config.max_output_tokens > 0).then_some(agent_config.max_output_tokens),
        context_token_limit: (agent_config.context_token_limit > 0)
            .then_some(agent_config.context_token_limit),
        stream: Some(agent_config.stream_output),
    };

    Ok(SurfaceSpec {
        client: "mobile".to_string(),
        system_prompt: Some(system_prompt),
        member_system_prompts: None,
        injection_rules,
        model_params: Some(model_params),
        compaction: "skip_if_no_window".to_string(),
        hosted_native_fc: "inherit".to_string(),
        thought_chain_injection: None,
        context_sanitizer: Some(false),
    })
}

/// Build the group-chat `SurfaceSpec` (`submit.options.surface`, Step 4 Q2-A).
pub async fn build_group_surface_spec(
    db: &DbState,
    topic: &TopicKey,
    group_config: &GroupConfig,
    members: &[AgentConfig],
    reply_policy: Option<&VoiceReplyPolicy>,
) -> Result<SurfaceSpec, String> {
    let mut injection_rules = build_surface_injection_rules(
        &db.pool,
        topic,
        &group_config.name,
        "group",
        db,
    )
    .await?;
    append_voice_guidance_rule(&mut injection_rules, reply_policy);

    let mut member_prompts = HashMap::new();
    for member in members {
        if !member.mobile_system_prompt.trim().is_empty() {
            member_prompts.insert(
                member.id.clone(),
                member
                    .mobile_system_prompt
                    .replace("{{AgentName}}", &member.name),
            );
        }
    }

    Ok(SurfaceSpec {
        client: "mobile".to_string(),
        system_prompt: None,
        member_system_prompts: (!member_prompts.is_empty()).then_some(member_prompts),
        injection_rules,
        model_params: None,
        compaction: "skip_if_no_window".to_string(),
        hosted_native_fc: "inherit".to_string(),
        thought_chain_injection: None,
        context_sanitizer: Some(false),
    })
}

pub fn surface_to_submit_options(surface: SurfaceSpec) -> Result<Value, String> {
    let val = serde_json::to_value(surface).map_err(|e| format!("序列化 SurfaceSpec 失败: {e}"))?;
    Ok(json!({ "surface": val }))
}
