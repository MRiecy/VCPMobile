use crate::vcp_modules::chat::context_injection::{
    ResolvedLocalPluginPrompt, TarvenPluginMode, TarvenRule,
};
use crate::vcp_modules::chat::voice_service::VoiceReplyPolicy;
use crate::vcp_modules::chat_manager::ChatMessage;
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::settings_manager::ChatEndpointMode;
use crate::vcp_modules::topic_types::TopicKey;
use serde_json::{json, Value};
use std::collections::HashMap;
use tauri::Manager;

// =================================================================
// vcp_modules/chat/context_assembler.rs - 上下文级联装配中枢
// =================================================================
// 本模块承载了整个 VCP 大模型会话上下文注入的核心生命周期：
// 1. 【微观编织阶段】(assemble_history_for_vcp)：逐条迭代 SQLite 强类型 ChatMessage，
//    将分钟级时间戳 (带 \n 物理 Token 防火墙) 以及发言人前缀消歧编织进每条消息正文。
// 2. 【宏观拦截阶段】(apply_tarven_pipeline)：针对已序列化好的 messages 列表，
//    进行 System Metadata 环境真理注入、System/User Tavern 规则终极前后拼接拼接与虚拟节点插入。
// 3. 【统一装配外观】(orchestrate_chat_context)：向单聊与群聊业务模块提供极度纯净的 Facade 入口。

pub(crate) struct OrchestratedChatContext {
    pub messages: Vec<Value>,
    pub active_local_plugins: Vec<String>,
}

fn text_references_placeholder(corpus: &str, raw_placeholder: &str) -> bool {
    let clean = raw_placeholder
        .trim()
        .trim_start_matches("{{")
        .trim_end_matches("}}")
        .trim();
    if clean.is_empty() {
        return false;
    }
    let token = format!("{{{{{clean}}}}}");
    corpus.contains(&token)
}

async fn resolve_local_plugin_prompts(
    app: &tauri::AppHandle,
    prompt_corpus: &str,
) -> (TarvenPluginMode, Vec<String>) {
    let Some(plugin_host) = app.try_state::<crate::vcp_modules::plugin_host::PluginHostState>()
    else {
        return (
            TarvenPluginMode::LocalIsomorphic {
                plugins: HashMap::new(),
            },
            Vec::new(),
        );
    };

    let summaries = match plugin_host.list_plugins(app).await {
        Ok(list) => list,
        Err(err) => {
            log::warn!(
                "[ContextAssembler] Failed to list local plugins for direct mode: {}",
                err
            );
            return (
                TarvenPluginMode::LocalIsomorphic {
                    plugins: HashMap::new(),
                },
                Vec::new(),
            );
        }
    };

    let mut resolved_plugins = HashMap::new();
    let mut callable_plugins = Vec::new();

    for summary in summaries.into_iter().filter(|item| item.enabled) {
        if summary.plugin_type != "static" && summary.publishable {
            callable_plugins.push(summary.name.clone());
        }

        let vcp_token = format!("{{{{VCP{}}}}}", summary.name);
        let references_vcp_token = prompt_corpus.contains(&vcp_token);
        let references_static_placeholder = summary
            .placeholders
            .iter()
            .any(|spec| text_references_placeholder(prompt_corpus, &spec.placeholder));

        if !references_vcp_token && !references_static_placeholder {
            continue;
        }

        let has_placeholders = summary.plugin_type == "static" || !summary.placeholders.is_empty();
        let static_placeholders = if has_placeholders {
            match plugin_host.poll_static_plugin(app, &summary.name).await {
                Ok(values) => values,
                Err(err) => {
                    log::warn!(
                        "[ContextAssembler] Failed to poll static placeholders for {}: {}",
                        summary.name,
                        err
                    );
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        };

        let vcp_prompt = if references_vcp_token
            && (!summary.commands.is_empty() || summary.plugin_type != "static")
        {
            match plugin_host.render_plugin_vcp_prompt(app, &summary.name).await {
                Ok(prompt) => prompt,
                Err(err) => {
                    log::warn!(
                        "[ContextAssembler] Failed to render local prompt for {}: {}",
                        summary.name,
                        err
                    );
                    None
                }
            }
        } else {
            None
        };

        if vcp_prompt.is_some() || !static_placeholders.is_empty() {
            resolved_plugins.insert(
                summary.name,
                ResolvedLocalPluginPrompt {
                    vcp_prompt,
                    static_placeholders,
                },
            );
        }
    }

    (
        TarvenPluginMode::LocalIsomorphic {
            plugins: resolved_plugins,
        },
        callable_plugins,
    )
}

/// 统一上下文级联装配外观入口 (Facade Orchestrator)
pub(crate) async fn orchestrate_chat_context(
    db: &DbState,
    history: &[ChatMessage],
    topic: &TopicKey,
    agent_name: &str,
    base_system_prompt: String,
    invite_prompt: Option<String>,
    reply_policy: Option<&VoiceReplyPolicy>,
) -> Result<Vec<Value>, String> {
    Ok(orchestrate_chat_context_with_plugins(
        None,
        ChatEndpointMode::VcpTools,
        db,
        history,
        topic,
        agent_name,
        base_system_prompt,
        invite_prompt,
        reply_policy,
    )
    .await?
    .messages)
}

/// 双模感知的上下文级联装配入口：
/// - `ChatEndpointMode::VcpTools`: 保留用户手写的 `{{VCP<PluginName>}}` / `{{<Placeholder>}}` 交由 `VCPToolBox` 服务端统一展开与执行循环；
/// - `ChatEndpointMode::Standard` | `Raw`: 本地经 `PluginHostState` 按需展开提示词中引用的占位符，并返回本机已启用的可调用插件列表。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn orchestrate_chat_context_with_plugins(
    app: Option<&tauri::AppHandle>,
    endpoint_mode: ChatEndpointMode,
    db: &DbState,
    history: &[ChatMessage],
    topic: &TopicKey,
    agent_name: &str,
    base_system_prompt: String,
    invite_prompt: Option<String>,
    reply_policy: Option<&VoiceReplyPolicy>,
) -> Result<OrchestratedChatContext, String> {
    // One normalized snapshot drives both time anchoring and rule injection.
    let scope = topic.owner_type.as_str();
    let rules = crate::vcp_modules::chat::context_injection::fetch_active_rules(db, scope).await?;
    let enable_time_anchoring = rules.iter().any(|rule| rule.id == "time_anchoring_v2");

    let (plugin_mode, active_local_plugins) = if endpoint_mode == ChatEndpointMode::VcpTools {
        (TarvenPluginMode::VcpToolsServer, Vec::new())
    } else if let Some(app_handle) = app {
        let corpus = build_placeholder_scan_corpus(
            &base_system_prompt,
            invite_prompt.as_deref(),
            history,
            &rules,
        );
        resolve_local_plugin_prompts(app_handle, &corpus).await
    } else {
        (
            TarvenPluginMode::LocalIsomorphic {
                plugins: HashMap::new(),
            },
            Vec::new(),
        )
    };

    // 2. 第一阶段：微观编织。进行强类型的发言人前缀及物理 Token 换行符时间隔离注入
    let is_group = scope == "group";
    let mut messages = assemble_history_for_vcp(history, is_group, enable_time_anchoring);

    // 3. 如果是群聊且存在主动邀请词 (Invite Prompt)，将其作为最新一轮用户消息拼装，以接受后续 Tavern 规则注入
    if let Some(invite) = invite_prompt {
        if !invite.is_empty() {
            messages.push(json!({
                "role": "user",
                "content": invite
            }));
        }
    }

    // 4. 将基础的 System Prompt 注入 Payload 首部
    if !base_system_prompt.is_empty() {
        messages.insert(
            0,
            json!({
                "role": "system",
                "content": base_system_prompt
            }),
        );
    }

    // 5. 第二阶段：宏观拦截。调用 Tavern 拦截器流水线进行环境真理及 System/User 规则的终极拼装
    crate::vcp_modules::chat::context_injection::apply_tarven_pipeline_with_mode(
        &db.pool,
        topic,
        agent_name,
        &rules,
        &mut messages,
        &plugin_mode,
    )
    .await?;

    // A call owns this request's immutable policy. Append after every Tavern
    // rule. The user's rules are the entire final, non-persisted node, even blank.
    if let Some(policy) = reply_policy {
        messages.push(json!({ "role": "user", "content": policy.guidance_rules }));
    }

    Ok(OrchestratedChatContext {
        messages,
        active_local_plugins,
    })
}

fn build_placeholder_scan_corpus(
    base_system_prompt: &str,
    invite_prompt: Option<&str>,
    history: &[ChatMessage],
    rules: &[TarvenRule],
) -> String {
    let mut corpus = String::with_capacity(base_system_prompt.len() + 512);
    corpus.push_str(base_system_prompt);
    if let Some(invite) = invite_prompt {
        corpus.push('\n');
        corpus.push_str(invite);
    }
    if let Some(last_user) = history.iter().rev().find(|msg| msg.role == "user") {
        corpus.push('\n');
        corpus.push_str(&last_user.content);
    }
    for rule in rules {
        corpus.push('\n');
        corpus.push_str(&rule.content);
    }
    corpus
}

fn bounded_attachment_name(value: &str) -> String {
    let basename = value.rsplit(['/', '\\']).next().unwrap_or_default();
    let filtered = basename
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>();
    let trimmed = filtered.trim();
    if trimmed.is_empty() {
        return "附件".to_string();
    }
    let mut end = trimmed.len().min(256);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

/// =================================================================
/// 🌌 微观历史记录编织器 (assemble_history_for_vcp)
/// =================================================================
/// 该函数负责把扁平的、面向 SQLite 的强类型 ChatMessage 关系数据结构，
/// 降维并映射为符合大模型 (LLM) Chat Completion API 规范的多模态 JSON Payload。
///
/// 🛡️ 双重换行物理防火墙 (BPE Token Barrier) 设计：
/// -------------------------------------------------------------
/// 为了防范 LLM 的 BPE 分词器 (Tokenizer) 将 "元数据前缀" 与 "消息正文" 的首个单词
/// 强行融合成单个不可预知的 Token，从而导致指示词语义降级甚至产生幻觉，
/// 我们在 "发言人消歧元数据" 与 "消息内容正文" 之间，
/// 强行硬编码级联插入了物理换行符 `\n`。这在字节层面上彻底切断了前缀与正文的融合通道。
///
/// 格式示意：
/// [Sender的发言]:\n                <--- 物理换行：阻断发言人与正文特征融合
/// 这是正文内容...
///
/// 📂 附件/多模态与内联物理隔离逻辑：
/// -------------------------------------------------------------
/// 1. 【文档类提取】：若附件（如 PDF、DOCX、TXT 等）已被 Rust 底层流水线提取为文本 `extracted_text`，
///    将以极其工整的形式通过内联闭环标签嵌入到文本尾部：
///    `\n\n[附加文件] (文件名: {name})\n{text}\n[/附加文件结束: {name}]`
/// 2. 【多模态富资产】：图片、音频或视频只编译为带 CAS hash/MIME 的 `local_file` 描述；
///    host path 不进入模型消息。底层 VCP Client 按数据库 CAS 事实解析，River full 则生成 attempt copy。
const TOOL_RESULT_START_MARKER: &str = "[[VCP调用结果信息汇总:";
const TOOL_RESULT_END_MARKER: &str = "VCP调用结果结束]]";
const TOOL_BATCH_START_PREFIX: &str = "<<<[VCP_TOOL_BATCH_START:";

fn is_line_leading_blank_for_tool_result(text: &str, index: usize) -> bool {
    let line_start = text[..index].rfind('\n').map(|pos| pos + 1).unwrap_or(0);
    let mut prefix = &text[line_start..index];
    loop {
        prefix = prefix.trim_start_matches([' ', '\t', '\r']);
        if let Some(rest) = prefix.strip_prefix("<!--VCP_THOUGHT_CHAIN_") {
            if let Some(end) = rest.find("-->") {
                if !rest[..end].is_empty() && rest[..end].bytes().all(|b| b.is_ascii_digit()) {
                    prefix = &rest[end + 3..];
                    continue;
                }
            }
        }
        if let Some(rest) = prefix.strip_prefix("<<<[") {
            let after_end = rest.strip_prefix("END_").unwrap_or(rest);
            if let Some(after_role) = after_end.strip_prefix("ROLE_DIVIDE_") {
                if let Some(end) = after_role.find("]>>>") {
                    if !after_role[..end].is_empty()
                        && after_role[..end]
                            .bytes()
                            .all(|b| b.is_ascii_uppercase())
                    {
                        prefix = &after_role[end + 4..];
                        continue;
                    }
                }
            }
        }
        return prefix.is_empty();
    }
}

fn is_line_trailing_blank_for_tool_result(text: &str, after_index: usize) -> bool {
    for byte in text[after_index..].bytes() {
        match byte {
            b'\n' | b'\r' => return true,
            b' ' | b'\t' => continue,
            _ => return false,
        }
    }
    true
}

fn find_next_tool_result_start(text: &str, from: usize) -> Option<usize> {
    let mut cursor = from.min(text.len());
    while cursor < text.len() {
        let rel = text[cursor..].find(TOOL_RESULT_START_MARKER)?;
        let idx = cursor + rel;
        if is_line_leading_blank_for_tool_result(text, idx) {
            return Some(idx);
        }
        cursor = idx + TOOL_RESULT_START_MARKER.len();
    }
    None
}

fn find_next_tool_result_end(text: &str, from: usize) -> Option<usize> {
    let mut cursor = from.min(text.len());
    while cursor <= text.len() {
        let rel = text[cursor..].find(TOOL_RESULT_END_MARKER)?;
        let idx = cursor + rel;
        let after = idx + TOOL_RESULT_END_MARKER.len();
        if is_line_trailing_blank_for_tool_result(text, after) {
            return Some(idx);
        }
        cursor = after;
    }
    None
}

fn find_nested_tool_result_end(text: &str, start_index: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut cursor = start_index + TOOL_RESULT_START_MARKER.len();
    let mut next_start = find_next_tool_result_start(text, cursor);

    while cursor <= text.len() && depth > 0 {
        let next_end = find_next_tool_result_end(text, cursor)?;
        if let Some(ns) = next_start {
            if ns < next_end {
                depth += 1;
                cursor = ns + TOOL_RESULT_START_MARKER.len();
                next_start = find_next_tool_result_start(text, cursor);
                continue;
            }
        }
        depth -= 1;
        cursor = next_end + TOOL_RESULT_END_MARKER.len();
        if depth == 0 {
            return Some(cursor);
        }
        if let Some(ns) = next_start {
            if ns < cursor {
                next_start = find_next_tool_result_start(text, cursor);
            }
        }
    }
    None
}

fn collect_legacy_closed_tool_result_ranges(
    text: &str,
    recover_unclosed: bool,
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if !text.contains(TOOL_RESULT_START_MARKER) {
        return ranges;
    }
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(start) = find_next_tool_result_start(text, cursor) else {
            break;
        };
        if let Some(end) = find_nested_tool_result_end(text, start) {
            ranges.push((start, end));
            cursor = end;
        } else {
            if recover_unclosed {
                if let Some(last_end) = text.rfind(TOOL_RESULT_END_MARKER) {
                    if last_end >= start {
                        ranges.push((start, last_end + TOOL_RESULT_END_MARKER.len()));
                    }
                }
            }
            break;
        }
    }
    ranges
}

fn collect_closed_tool_result_ranges(text: &str) -> Vec<(usize, usize)> {
    if !text.contains(TOOL_RESULT_START_MARKER) {
        return Vec::new();
    }
    if !text.contains(TOOL_BATCH_START_PREFIX) {
        return collect_legacy_closed_tool_result_ranges(text, false);
    }

    let mut batches = Vec::new();
    let mut scan = 0usize;
    while scan < text.len() {
        let Some(rel) = text[scan..].find(TOOL_BATCH_START_PREFIX) else {
            break;
        };
        let start = scan + rel;
        let id_start = start + TOOL_BATCH_START_PREFIX.len();
        let Some(close_rel) = text[id_start..].find("]>>>") else {
            break;
        };
        let batch_id = &text[id_start..id_start + close_rel];
        if batch_id.is_empty() || batch_id.contains(['\r', '\n', ']']) {
            scan = id_start;
            continue;
        }
        let content_start = id_start + close_rel + 4;
        let end_token = format!("<<<[VCP_TOOL_BATCH_END:{batch_id}]>>>");
        if let Some(end_rel) = text[content_start..].find(&end_token) {
            let content_end = content_start + end_rel;
            let end = content_end + end_token.len();
            batches.push((start, content_start, content_end, end, true));
            scan = end;
        } else {
            batches.push((start, content_start, text.len(), text.len(), false));
            break;
        }
    }

    if batches.is_empty() {
        return collect_legacy_closed_tool_result_ranges(text, false);
    }

    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    for (start, content_start, content_end, end, closed) in batches {
        for (s, e) in collect_legacy_closed_tool_result_ranges(&text[cursor..start], false) {
            ranges.push((cursor + s, cursor + e));
        }
        for (s, e) in
            collect_legacy_closed_tool_result_ranges(&text[content_start..content_end], closed)
        {
            ranges.push((content_start + s, content_start + e));
        }
        cursor = end;
    }
    for (s, e) in collect_legacy_closed_tool_result_ranges(&text[cursor..], false) {
        ranges.push((cursor + s, cursor + e));
    }
    ranges
}

fn is_tool_result_hidden(raw: &str) -> bool {
    let Some(after_marker) = raw.strip_prefix(TOOL_RESULT_START_MARKER) else {
        return false;
    };
    let trimmed = after_marker.trim_start_matches([' ', '\t']);
    if trimmed
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("[hidden]"))
        || trimmed
            .get(..13)
            .is_some_and(|s| s.eq_ignore_ascii_case("<!--hidden-->"))
        || trimmed
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("(hidden)"))
    {
        return true;
    }

    let mut limit = raw.len().min(300);
    while limit > 0 && !raw.is_char_boundary(limit) {
        limit -= 1;
    }
    for line in raw[..limit].lines() {
        let trimmed_line = line.trim_start_matches([' ', '\t']);
        let Some(after_dash) = trimmed_line.strip_prefix('-') else {
            continue;
        };
        let rest = after_dash.trim_start_matches([' ', '\t']);
        let value = rest
            .strip_prefix("注入上下文:")
            .or_else(|| rest.strip_prefix("上下文注入:"))
            .or_else(|| rest.strip_prefix("上下文状态:"))
            .or_else(|| {
                rest.get(..8)
                    .filter(|k| k.eq_ignore_ascii_case("context:"))
                    .map(|_| &rest[8..])
            });
        if let Some(val) = value {
            let v = val.trim_start_matches([' ', '\t']);
            if v.starts_with("隐藏")
                || v.starts_with("否")
                || v.get(..6)
                    .is_some_and(|s| s.eq_ignore_ascii_case("hidden"))
                || v.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("false"))
            {
                return true;
            }
        }
    }
    false
}

/// 剥离消息中已标记为隐藏（`[HIDDEN]` / `注入上下文: 隐藏`）的已闭合 VCP 工具结果块，
/// 与 VCPChat 桌面端 `stripHiddenToolResults` 保持一致。
pub fn strip_hidden_tool_results(text: &str) -> String {
    if !text.contains(TOOL_RESULT_START_MARKER) {
        return text.to_string();
    }
    let ranges = collect_closed_tool_result_ranges(text);
    if ranges.is_empty() {
        return text.to_string();
    }
    let hidden: Vec<(usize, usize)> = ranges
        .into_iter()
        .filter(|&(start, end)| is_tool_result_hidden(&text[start..end]))
        .collect();
    if hidden.is_empty() {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end) in hidden {
        if start > cursor {
            out.push_str(&text[cursor..start]);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);

    // 收拢因剔除块留下的连续 3 个及以上换行
    let mut collapsed = String::with_capacity(out.len());
    let mut newline_run = 0usize;
    for ch in out.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                collapsed.push(ch);
            }
        } else {
            newline_run = 0;
            collapsed.push(ch);
        }
    }
    collapsed
}

pub fn assemble_history_for_vcp(
    history: &[ChatMessage],
    is_group: bool,
    enable_time_anchoring: bool,
) -> Vec<Value> {
    let mut result = Vec::new();

    for msg in history
        .iter()
        .filter(|msg| !msg.is_thinking.unwrap_or(false))
    {
        use chrono::TimeZone;
        let formatted_time = if let Some(dt) = chrono::Local
            .timestamp_millis_opt(msg.timestamp as i64)
            .single()
        {
            dt.format("%Y-%m-%d %H:%M").to_string()
        } else {
            chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()
        };

        let mut combined_text = String::new();

        // 2. 发言人消歧前缀 (元数据 B) + 物理换行 2
        if is_group {
            let speaker_name = msg
                .name
                .as_ref()
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    if msg.role == "user" {
                        "User".to_string()
                    } else {
                        "AI".to_string()
                    }
                });
            combined_text.push_str(&format!("[{}的发言]:\n", speaker_name));
        }

        // 3. 核心消息正文（剥离已标记为 [HIDDEN] 的隐藏工具结果块）
        let effective_content = strip_hidden_tool_results(&msg.content);
        combined_text.push_str(&effective_content);

        let mut content_parts = Vec::new();
        let mut has_any_attachment = false;
        let mut has_visible_attachment = false;

        if let Some(attachments) = &msg.attachments {
            for att in attachments {
                has_any_attachment = true;
                if att.hidden_in_context {
                    continue;
                }
                has_visible_attachment = true;
                let attachment_name = bounded_attachment_name(&att.name);
                let is_desktop_only = att.status.as_deref() == Some("desktop_only");
                let valid_hash = att
                    .hash
                    .as_deref()
                    .filter(|hash| crate::vcp_modules::infra::utils::is_valid_cas_hash(hash));
                let is_local_ready =
                    matches!(att.status.as_deref(), Some("ready" | "done")) && valid_hash.is_some();

                if is_desktop_only {
                    if let Some(text) = &att.extracted_text {
                        if !text.is_empty() {
                            combined_text.push_str(&format!(
                                "\n\n[桌面附件文本: {}]\n{}\n[/桌面附件文本结束: {}]",
                                attachment_name, text, attachment_name
                            ));
                        } else {
                            combined_text.push_str(&format!(
                                "\n\n[桌面专用附件: {}，内容未同步至移动端]",
                                attachment_name
                            ));
                        }
                    } else {
                        combined_text.push_str(&format!(
                            "\n\n[桌面专用附件: {}，内容未同步至移动端]",
                            attachment_name
                        ));
                    }
                    continue;
                }

                // 2. 处理多模态与 PDF 资产 (图片/音频/视频/PDF 由请求预处理器统一进行图文交错组装)
                let mime = &att.r#type;
                let is_image = mime.starts_with("image/");
                let is_audio = mime.starts_with("audio/");
                let is_video = mime.starts_with("video/");
                let is_pdf = crate::vcp_modules::file_manager::is_pdf_attachment(
                    std::path::Path::new(&att.internal_path),
                    mime,
                ) || attachment_name.to_ascii_lowercase().ends_with(".pdf");

                if (is_image || is_audio || is_video || is_pdf) && is_local_ready {
                    let effective_mime = if is_pdf {
                        "application/pdf"
                    } else {
                        mime.as_str()
                    };
                    let mut local_part = json!({
                        "type": "local_file",
                        "hash": valid_hash,
                        "name": attachment_name,
                        "mime": effective_mime,
                        "size_bytes": att.size
                    });
                    if is_pdf {
                        if let Some(text) = &att.extracted_text {
                            if !text.is_empty() {
                                local_part["fallback_text"] = json!(text);
                            }
                        }
                    }
                    content_parts.push(local_part);
                    continue;
                }

                // 3. 普通文档类与未就绪回退文本 (TXT / Code / Office / 缺失 CAS 的 PDF)
                if let Some(text) = &att.extracted_text {
                    if !text.is_empty() {
                        combined_text.push_str(&format!(
                            "\n\n[附加文件] (文件名: {})\n{}\n[/附加文件结束: {}]",
                            attachment_name, text, attachment_name
                        ));
                        continue;
                    }
                }

                if matches!(att.status.as_deref(), Some("ready" | "done")) {
                    combined_text.push_str(&format!(
                        "\n\n[附加文件] (文件名: {}；本机 CAS 引用不可用)",
                        attachment_name
                    ));
                }
            }
        }

        if let Some(live_refs) = &msg.live_references {
            for live_ref in live_refs {
                has_any_attachment = true;
                if live_ref.hidden_in_context {
                    continue;
                }
                has_visible_attachment = true;
                let display_name = bounded_attachment_name(&live_ref.display_name);
                let source_path = live_ref.source_path.trim();
                if source_path.is_empty() {
                    combined_text.push_str(&format!("\n\n[桌面实时引用: {}]", display_name));
                } else {
                    combined_text.push_str(&format!(
                        "\n\n[桌面实时引用: {} ({})]",
                        display_name, source_path
                    ));
                }
            }
        }

        if msg.role == "user"
            && has_any_attachment
            && !has_visible_attachment
            && content_parts.is_empty()
            && effective_content.trim().is_empty()
        {
            combined_text.push_str("(用户消息中的附件已从上下文隐藏)");
        }

        // 4. 新版时间锚定机制 (元数据 A - 伪系统/user内联块格式)
        if enable_time_anchoring && msg.role == "user" {
            // 对于 user 消息块，直接在内部注入
            let username = msg
                .name
                .as_deref()
                .filter(|n| !n.is_empty())
                .unwrap_or("User");
            combined_text.push_str(&format!(
                "\n<system_meta>[系统提示]：{}发送于{}.</system_meta>",
                username, formatted_time
            ));
        }

        if !combined_text.trim().is_empty() {
            content_parts.insert(
                0,
                json!({
                    "type": "text",
                    "text": combined_text
                }),
            );
        }

        let final_content = if content_parts.is_empty() {
            Value::String(String::new())
        } else if content_parts.len() == 1 && content_parts[0]["type"] == "text" {
            content_parts[0]["text"].clone()
        } else {
            json!(content_parts)
        };

        let mut val = json!({
            "role": msg.role,
            "name": msg.name,
            "content": final_content
        });
        if !msg.id.is_empty() {
            val["__vcpchatTimestampMeta"] = json!({
                "messageId": msg.id,
                "role": msg.role,
                "timestamp": msg.timestamp,
                "contentHash": msg.content_hash
            });
        }
        // 将当前消息推入结果列表
        result.push(val);

        // 如果是 非user 消息且启用了时间锚定，在后面追加一个伪系统 user 块
        if enable_time_anchoring && msg.role != "user" {
            let agent_name = msg
                .name
                .as_deref()
                .filter(|n| !n.is_empty())
                .unwrap_or("AI");
            let pseudo_user_msg = json!({
                "role": "user",
                "content": format!(
                    "<system_meta>[系统提示]：上条消息由{}发送于{}.</system_meta>",
                    agent_name, formatted_time
                )
            });
            result.push(pseudo_user_msg);
        }
    }

    result
}

#[cfg(test)]
mod voice_policy_tests {
    use super::*;
    use crate::vcp_modules::settings_manager::{
        Settings, VoiceConfig, VoiceGuidanceConfig, VoiceTtsConfig, VoiceTtsMode,
    };

    async fn pool_with_tail_rule() -> DbState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tarven_rules
             (id, name, rule_type, is_enabled, content, scope, wrap, role, depth,
              sort_order, created_at, updated_at)
             VALUES ('tail', 'tail', 'context_inject', 1, 'Tavern tail', 'global',
                     0, 'user', 0, 1, 1, 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        DbState::new(pool, std::path::PathBuf::new())
    }

    fn policy(mode: VoiceTtsMode, rules: &str) -> VoiceReplyPolicy {
        VoiceReplyPolicy::from_settings(&Settings {
            voice: VoiceConfig {
                tts: VoiceTtsConfig {
                    mode,
                    ..Default::default()
                },
                guidance: VoiceGuidanceConfig {
                    rules: rules.into(),
                },
                ..Default::default()
            },
            ..Settings::default()
        })
    }

    #[tokio::test]
    async fn voice_rules_injected_verbatim_after_tavern_including_blank_rules() {
        let pool = pool_with_tail_rule().await;
        let history = vec![ChatMessage {
            id: "origin".into(),
            role: "user".into(),
            content: "用户原话".into(),
            ..Default::default()
        }];
        for (mode, scope, invite) in [
            (VoiceTtsMode::Builtin, "agent", None),
            (VoiceTtsMode::Builtin, "group", Some("请成员发言".into())),
            (VoiceTtsMode::Clone, "agent", None),
            (VoiceTtsMode::Clone, "group", Some("请成员发言".into())),
        ] {
            let rules = "  用户自定义风格规则\n只回答正文，不生成标签。\n";
            let reply_policy = policy(mode, rules);
            let topic = TopicKey::new(scope, "owner", "topic");
            let messages = orchestrate_chat_context(
                &pool,
                &history,
                &topic,
                "成员",
                "角色规则".into(),
                invite.clone(),
                Some(&reply_policy),
            )
            .await
            .unwrap();
            let last = messages.last().unwrap();
            assert_eq!(last["role"], "user");
            assert_eq!(last["content"].as_str().unwrap(), rules);
            assert_eq!(messages[messages.len() - 2]["content"], "Tavern tail");
            assert!(last.get("__vcpchatTimestampMeta").is_none());

            let ordinary = orchestrate_chat_context(
                &pool,
                &history,
                &topic,
                "成员",
                "角色规则".into(),
                invite,
                None,
            )
            .await
            .unwrap();
            assert_eq!(&messages[..messages.len() - 1], ordinary.as_slice());
        }

        // Blank or whitespace rules are injected verbatim without defaults.
        let topic = TopicKey::new("agent", "owner", "topic");
        let ordinary =
            orchestrate_chat_context(&pool, &[], &topic, "成员", String::new(), None, None)
                .await
                .unwrap();
        assert_eq!(ordinary.last().unwrap()["content"], "Tavern tail");
        for rules in ["", " \n\t", "占位中"] {
            let reply_policy = policy(VoiceTtsMode::Builtin, rules);
            let messages = orchestrate_chat_context(
                &pool,
                &[],
                &topic,
                "成员",
                String::new(),
                None,
                Some(&reply_policy),
            )
            .await
            .unwrap();
            assert_eq!(&messages[..messages.len() - 1], ordinary.as_slice());
            assert_eq!(
                messages.last().unwrap(),
                &json!({"role":"user", "content":rules})
            );
        }
    }

    #[test]
    fn history_preserves_guidance_and_body_verbatim_for_both_roles() {
        let block = "<voice_guidance>\n低声轻柔\n</voice_guidance>\n";
        let source = format!("{block}[轻笑]保留正文与[链接](https://example.invalid)。");
        let mut assistant = ChatMessage {
            role: "assistant".into(),
            content: source.clone(),
            ..Default::default()
        };
        let user = ChatMessage {
            role: "user".into(),
            content: source.clone(),
            ..Default::default()
        };
        let projected = assemble_history_for_vcp(&[assistant.clone(), user], false, false);
        assert_eq!(projected[0]["content"], source);
        assert_eq!(projected[1]["content"], source);

        assistant.content = format!("```text\n{block}```\n> 引用中的普通标签 [叹气]");
        let example = assemble_history_for_vcp(&[assistant.clone()], false, false);
        assert_eq!(example[0]["content"], assistant.content);
    }
}

#[cfg(test)]
mod desktop_only_tests {
    use super::assemble_history_for_vcp;
    use crate::vcp_modules::chat_manager::{Attachment, ChatMessage};

    fn message_with_attachment(attachment: Attachment) -> ChatMessage {
        ChatMessage {
            id: "message".into(),
            role: "user".into(),
            content: "hello".into(),
            timestamp: 1,
            attachments: Some(vec![attachment]),
            ..Default::default()
        }
    }

    #[test]
    fn attachment_assembly_isolates_desktop_only_and_ready_media_paths() {
        let desktop = message_with_attachment(Attachment {
            r#type: "image/png".into(),
            name: "desktop.png".into(),
            hash: Some("a".repeat(64)),
            status: Some("desktop_only".into()),
            extracted_text: Some("可信提取文本".into()),
            ..Default::default()
        });
        let desktop_json =
            serde_json::to_string(&assemble_history_for_vcp(&[desktop], false, false))
                .expect("serialize context");
        assert!(desktop_json.contains("桌面附件文本"));
        assert!(desktop_json.contains("可信提取文本"));
        assert!(!desktop_json.contains("local_file"));
        assert!(!desktop_json.contains("file://"));

        let empty = message_with_attachment(Attachment {
            r#type: "image/png".into(),
            name: "missing.png".into(),
            status: Some("ready".into()),
            ..Default::default()
        });
        let ready = message_with_attachment(Attachment {
            r#type: "image/png".into(),
            name: "/private/attachments/ready.png".into(),
            status: Some("ready".into()),
            hash: Some("b".repeat(64)),
            internal_path: "/private/attachments/secret.png".into(),
            src: "file:///private/attachments/secret.png".into(),
            ..Default::default()
        });

        let empty_json = serde_json::to_string(&assemble_history_for_vcp(&[empty], false, false))
            .expect("serialize empty context");
        let ready_json = serde_json::to_string(&assemble_history_for_vcp(&[ready], false, false))
            .expect("serialize ready context");
        assert!(!empty_json.contains("local_file"));
        assert!(ready_json.contains("local_file"));
        assert!(ready_json.contains(&"b".repeat(64)));
        assert!(!ready_json.contains("[附加图片]"));
        assert!(!ready_json.contains("/private/attachments"));
        assert!(!ready_json.contains("file://"));
    }

    #[test]
    fn ready_pdf_emits_local_file_with_fallback_without_leading_duplicate_text() {
        let ready_pdf = message_with_attachment(Attachment {
            r#type: "application/pdf".into(),
            name: "/private/docs/paper.pdf".into(),
            status: Some("ready".into()),
            hash: Some("c".repeat(64)),
            internal_path: "/private/attachments/secret.pdf".into(),
            extracted_text: Some("--- [第 1/1 页] ---\n正文".into()),
            ..Default::default()
        });

        let assembled = assemble_history_for_vcp(&[ready_pdf], false, false);
        let content = assembled[0]["content"].as_array().expect("array content");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "hello");
        assert_eq!(content[1]["type"], "local_file");
        assert_eq!(content[1]["mime"], "application/pdf");
        assert_eq!(content[1]["name"], "paper.pdf");
        assert_eq!(content[1]["fallback_text"], "--- [第 1/1 页] ---\n正文");

        let desktop_pdf = message_with_attachment(Attachment {
            r#type: "application/pdf".into(),
            name: "desktop.pdf".into(),
            status: Some("desktop_only".into()),
            hash: Some("d".repeat(64)),
            extracted_text: Some("桌面 PDF 文本".into()),
            ..Default::default()
        });
        let desktop_json =
            serde_json::to_string(&assemble_history_for_vcp(&[desktop_pdf], false, false))
                .expect("serialize desktop pdf");
        assert!(desktop_json.contains("桌面附件文本"));
        assert!(!desktop_json.contains("local_file"));
    }

    #[test]
    fn hidden_attachments_are_excluded_from_outbound_context() {
        let hidden_only = ChatMessage {
            id: "m1".into(),
            role: "user".into(),
            content: String::new(),
            timestamp: 1,
            attachments: Some(vec![Attachment {
                r#type: "image/png".into(),
                name: "secret.png".into(),
                hash: Some("e".repeat(64)),
                status: Some("ready".into()),
                hidden_in_context: true,
                ..Default::default()
            }]),
            ..Default::default()
        };
        let assembled = assemble_history_for_vcp(&[hidden_only], false, false);
        assert_eq!(assembled[0]["content"], "(用户消息中的附件已从上下文隐藏)");

        let mixed = ChatMessage {
            id: "m2".into(),
            role: "user".into(),
            content: "看看附件".into(),
            timestamp: 2,
            attachments: Some(vec![
                Attachment {
                    r#type: "text/plain".into(),
                    name: "hidden.txt".into(),
                    hash: Some("a".repeat(64)),
                    status: Some("desktop_only".into()),
                    extracted_text: Some("绝密文本".into()),
                    hidden_in_context: true,
                    ..Default::default()
                },
                Attachment {
                    r#type: "text/plain".into(),
                    name: "visible.txt".into(),
                    hash: Some("b".repeat(64)),
                    status: Some("ready".into()),
                    extracted_text: Some("公开文本".into()),
                    hidden_in_context: false,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let mixed_json = serde_json::to_string(&assemble_history_for_vcp(&[mixed], false, false))
            .expect("serialize mixed");
        assert!(!mixed_json.contains("绝密文本"));
        assert!(!mixed_json.contains("hidden.txt"));
        assert!(mixed_json.contains("公开文本"));
        assert!(mixed_json.contains("visible.txt"));
    }

    #[test]
    fn hidden_tool_results_are_stripped_while_preserving_visible_and_batch_markers() {
        let content = concat!(
            "前半段\n\n",
            "<<<[VCP_TOOL_BATCH_START:2026-12-28T16:00:00+08:00]>>>\n",
            "[[VCP调用结果信息汇总: [HIDDEN]\n- 工具名称: SecretTool\n- 状态: SUCCESS\nVCP调用结果结束]]\n\n",
            "[[VCP调用结果信息汇总:\n- 工具名称: VisibleTool\n- 状态: SUCCESS\nVCP调用结果结束]]\n",
            "<<<[VCP_TOOL_BATCH_END:2026-12-28T16:00:00+08:00]>>>\n\n",
            "[[VCP调用结果信息汇总:\n- 工具名称: MetaHidden\n- 注入上下文: 隐藏\nVCP调用结果结束]]\n\n",
            "后半段"
        );
        let msg = ChatMessage {
            id: "m3".into(),
            role: "assistant".into(),
            content: content.into(),
            timestamp: 3,
            ..Default::default()
        };
        let assembled = assemble_history_for_vcp(&[msg], false, false);
        let out = assembled[0]["content"].as_str().expect("string content");
        assert!(out.contains("前半段"));
        assert!(out.contains("VisibleTool"));
        assert!(out.contains("<<<[VCP_TOOL_BATCH_START:2026-12-28T16:00:00+08:00]>>>"));
        assert!(out.contains("<<<[VCP_TOOL_BATCH_END:2026-12-28T16:00:00+08:00]>>>"));
        assert!(out.contains("后半段"));
        assert!(!out.contains("SecretTool"));
        assert!(!out.contains("MetaHidden"));
    }

    #[test]
    fn live_references_append_honest_note_only_when_visible_without_mutating_content() {
        use crate::vcp_modules::chat_manager::LiveReferenceMeta;

        let msg = ChatMessage {
            id: "m-live-ref".into(),
            role: "user".into(),
            content: "请看一下这份资料".into(),
            timestamp: 10,
            live_references: Some(vec![
                LiveReferenceMeta {
                    ref_order: 0,
                    display_name: "spec.md".into(),
                    source_path: "proj:docs/spec.md".into(),
                    live_source: "workspace".into(),
                    hidden_in_context: false,
                },
                LiveReferenceMeta {
                    ref_order: 1,
                    display_name: "secret.md".into(),
                    source_path: "notes/secret.md".into(),
                    live_source: "note".into(),
                    hidden_in_context: true,
                },
            ]),
            ..Default::default()
        };
        let assembled = assemble_history_for_vcp(&[msg.clone()], false, false);
        let out = assembled[0]["content"].as_str().expect("string content");
        assert!(out.contains("[桌面实时引用: spec.md (proj:docs/spec.md)]"));
        assert!(!out.contains("secret.md"));
        assert!(!out.contains("notes/secret.md"));
        assert_eq!(msg.content, "请看一下这份资料");
    }
}
