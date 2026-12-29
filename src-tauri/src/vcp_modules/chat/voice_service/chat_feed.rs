use super::{
    network::MAX_TEXT_BYTES,
    readable,
    segmentation::{ReplyBuffer, ReplyPiece},
};
use crate::vcp_modules::{
    chat::stream_block_parser::{StreamBlock, StreamBlockParser},
    settings_manager::VOICE_GUIDANCE_MAX_CHARS,
    vcp_client::StreamEvent,
};
use std::sync::Arc;

const TRUNCATION_NOTICE: &str = "语音内容过长，剩余内容已截断";

fn bounded_prefix(text: &str, byte_limit: usize) -> &str {
    let mut end = byte_limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// One message owns its parser, accepted guidance, readable text and emission
/// position. Both call replies and complete bubble narration use this state.
pub(super) struct MessageSpeech {
    text: String,
    parser: StreamBlockParser,
    stable_spoken: String,
    reply: ReplyBuffer,
    instruction: Option<Arc<str>>,
    guidance_locked: bool,
    finished: bool,
    truncated: bool,
    truncation_notice_pending: bool,
}

impl MessageSpeech {
    pub(super) fn new() -> Self {
        Self {
            text: String::new(),
            parser: StreamBlockParser::new(),
            stable_spoken: String::new(),
            reply: ReplyBuffer::new(true),
            instruction: None,
            guidance_locked: false,
            finished: false,
            truncated: false,
            truncation_notice_pending: false,
        }
    }

    pub(super) fn update(&mut self, text: &str, finished: bool) -> Result<(), String> {
        // Bubble narration shares the raw-input cap with chat narration. Its
        // fixed notice is a separate piece, outside the accepted-text budget.
        if self.truncated {
            return Ok(());
        }
        let truncated = text.len() > MAX_TEXT_BYTES;
        self.replace_accepted(bounded_prefix(text, MAX_TEXT_BYTES), finished || truncated)?;
        if truncated {
            self.truncated = true;
            self.truncation_notice_pending = true;
        }
        Ok(())
    }

    fn replace_accepted(&mut self, text: &str, finished: bool) -> Result<(), String> {
        if self.finished {
            return if text == self.text && finished {
                Ok(())
            } else {
                Err("已结束的语音回复不能继续追加。".into())
            };
        }
        let rebuild = !text.starts_with(&self.text);
        if rebuild {
            // Rebuild only parsing/projection caches. Guidance and the already
            // emitted prefix remain owned by this message and cannot rewind.
            self.parser.reset();
            self.stable_spoken.clear();
            self.text.clear();
            self.text.push_str(text);
        } else {
            self.text.push_str(&text[self.text.len()..]);
        }
        self.parse_accepted(finished, rebuild)
    }

    fn append_accepted(&mut self, delta: &str, finished: bool) -> Result<(), String> {
        if self.finished {
            return if delta.is_empty() && finished {
                Ok(())
            } else {
                Err("已结束的语音回复不能继续追加。".into())
            };
        }
        self.text.push_str(delta);
        self.parse_accepted(finished, false)
    }

    fn finish_accepted(&mut self) -> Result<(), String> {
        if !self.finished {
            self.parse_accepted(true, false)?;
        }
        Ok(())
    }

    fn parse_accepted(&mut self, finished: bool, rebuild: bool) -> Result<(), String> {
        let previous_stable = self.stable_spoken.len();
        if finished {
            let (blocks, terminal) = self.parser.finish_for_speech(&self.text);
            self.accept_blocks(blocks);
            if let Some(terminal) = terminal {
                if !matches!(
                    terminal.unclosed_block,
                    Some(
                        crate::vcp_modules::content_parser::BlockType::ToolBatch
                            | crate::vcp_modules::content_parser::BlockType::DesktopPush
                            | crate::vcp_modules::content_parser::BlockType::TopicRiver
                    )
                ) {
                    let readable = if terminal.unclosed_block.is_some() {
                        readable::project_terminal_contents(&terminal.content)
                    } else {
                        readable::project_markdown_block(&terminal.content)
                    };
                    self.append_readable(&readable);
                }
            }
            self.guidance_locked = true;
        } else {
            let blocks = self.parser.process_stable(&self.text);
            self.accept_blocks(blocks);
        }
        let finished = finished || self.truncated;
        if rebuild {
            self.reply.update(self.stable_spoken.clone(), finished)?;
        } else {
            self.reply
                .append(&self.stable_spoken[previous_stable..], finished)?;
        }
        self.finished = finished;
        Ok(())
    }

    fn accept_blocks(&mut self, blocks: Vec<StreamBlock>) {
        for block in blocks {
            if !self.guidance_locked {
                if let StreamBlock::VoiceGuidance { content, .. } = &block {
                    if !content.is_empty() && content.chars().count() <= VOICE_GUIDANCE_MAX_CHARS {
                        self.instruction = Some(Arc::from(content.as_str()));
                    }
                }
                // The parser alone decides whether a block is first-line
                // guidance. No later block gets another chance to supply it.
                self.guidance_locked = true;
            }
            if let StreamBlock::Markdown { content, .. } = block {
                self.append_readable(&readable::project_markdown_block(&content));
            }
        }
    }

    fn append_readable(&mut self, text: &str) {
        if text.is_empty() || self.truncated {
            return;
        }
        let separator = usize::from(!self.stable_spoken.is_empty());
        let remaining = MAX_TEXT_BYTES - self.stable_spoken.len();
        let accepted = bounded_prefix(text, remaining.saturating_sub(separator));
        if remaining >= separator {
            if separator != 0 {
                self.stable_spoken.push('\n');
            }
            self.stable_spoken.push_str(accepted);
        }
        // Markdown projection can expand bytes (e.g. table separators become
        // Chinese pauses). It obeys its own cap without turning normal drain
        // into an error or charging the fixed notice to this buffer.
        if accepted.len() != text.len() {
            self.truncated = true;
            self.truncation_notice_pending = true;
        }
    }
    pub(super) fn next_piece(&mut self) -> (ReplyPiece, Option<Arc<str>>, bool) {
        let piece = self.reply.next();
        if matches!(piece, ReplyPiece::Finished)
            && std::mem::take(&mut self.truncation_notice_pending)
        {
            // Do not inherit model style/guidance for this fixed explanation.
            return (ReplyPiece::Text(TRUNCATION_NOTICE.into()), None, true);
        }
        (piece, self.instruction.clone(), false)
    }

    pub(super) fn has_spoken_text(&self) -> bool {
        self.truncation_notice_pending || self.reply.has_spoken_body()
    }
}

struct MessageText {
    id: String,
    agent_id: Option<String>,
    speech: MessageSpeech,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SpeechPiece {
    pub message_id: String,
    pub agent_id: Option<String>,
    pub text: String,
    pub instruction: Option<Arc<str>>,
    pub notice: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FeedUpdate {
    pub pieces: Vec<SpeechPiece>,
    pub finished: bool,
}

#[derive(Default)]
pub(super) struct ChatFeed {
    messages: Vec<MessageText>,
    group: bool,
    group_turn: Option<String>,
    agent_message: Option<String>,
    agent_request: Option<String>,
    finished: bool,
    dirty: bool,
    cursor: usize,
    accepted_text_bytes: usize,
    truncated: bool,
    truncation_notice_queued: bool,
}

impl ChatFeed {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn is_group(&self) -> bool {
        self.group
    }

    pub(super) fn accept(&mut self, event: &StreamEvent) -> Result<bool, String> {
        let context = event.context.as_ref();
        if context.and_then(|value| value["replayed"].as_bool()) == Some(true) || self.finished {
            return Ok(false);
        }
        self.group |= event.r#type == "group_turn"
            || context.is_some_and(|value| {
                value["ownerType"] == "group" || value["isGroupMessage"] == true
            });
        if event.r#type == "group_turn" {
            let Some(id) = context.and_then(|value| value["turnId"].as_str()) else {
                return Ok(false);
            };
            if self
                .group_turn
                .as_deref()
                .is_some_and(|current| current != id)
            {
                return Ok(false);
            }
            self.group_turn.get_or_insert_with(|| id.into());
            if event
                .chunk
                .as_ref()
                .and_then(|value| value["active"].as_bool())
                == Some(false)
            {
                if self.messages.is_empty() {
                    // invite_only has an initial empty persistence turn before
                    // the separately invited members produce their replies.
                    self.group_turn = None;
                } else {
                    self.finished = true;
                    self.dirty = true;
                }
            }
            return Ok(self.dirty);
        }
        if event.r#type == "request_activity" {
            if self.group {
                return Ok(false);
            }
            let Some(id) = context.and_then(|value| value["requestId"].as_str()) else {
                return Ok(false);
            };
            if self
                .agent_request
                .as_deref()
                .is_some_and(|current| current != id)
            {
                return Ok(false);
            }
            self.agent_request.get_or_insert_with(|| id.into());
            if event
                .chunk
                .as_ref()
                .and_then(|value| value["active"].as_bool())
                == Some(false)
            {
                self.finished = true;
                self.dirty = true;
            }
            return Ok(self.dirty);
        }
        if event.message_id.is_empty() {
            return Ok(false);
        }
        if !self.group {
            if self
                .agent_message
                .as_deref()
                .is_some_and(|id| id != event.message_id)
            {
                return Ok(false);
            }
            self.agent_message
                .get_or_insert_with(|| event.message_id.clone());
        }
        if !matches!(event.r#type.as_str(), "aurora" | "end") {
            return Ok(false);
        }
        let normal_end = event.r#type == "end"
            && event
                .finish_reason
                .as_deref()
                .is_none_or(|reason| matches!(reason, "completed" | "stop" | "length"));
        let replacement = if normal_end {
            event.content.as_deref()
        } else {
            event
                .aurora
                .as_ref()
                .and_then(|update| update.content.as_deref())
        };
        let delta = event
            .aurora
            .as_ref()
            .and_then(|update| update.chunk.as_deref());
        if replacement.is_some() || delta.is_some() {
            let agent_id = context
                .and_then(|value| value["agentId"].as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let index = self
                .messages
                .iter()
                .position(|message| message.id == event.message_id);
            if let Some(index) = index {
                if agent_id.is_some() && self.messages[index].agent_id != agent_id {
                    return Err("朗读消息的发言者发生变化，已停止朗读。".into());
                }
            }
            let previous = index
                .map(|index| self.messages[index].speech.text.len())
                .unwrap_or(0);
            let other_bytes = self.accepted_text_bytes - previous;
            let message_budget = MAX_TEXT_BYTES - other_bytes;
            let index = index.unwrap_or_else(|| {
                self.messages.push(MessageText {
                    id: event.message_id.clone(),
                    agent_id,
                    speech: MessageSpeech::new(),
                });
                self.messages.len() - 1
            });
            let speech = &mut self.messages[index].speech;
            let truncated = if let Some(text) = replacement {
                let accepted = bounded_prefix(text, message_budget);
                let truncated = accepted.len() != text.len();
                speech.replace_accepted(accepted, normal_end || truncated)?;
                truncated
            } else if let Some(text) = delta {
                let accepted = bounded_prefix(text, message_budget - previous);
                let truncated = accepted.len() != text.len();
                speech.append_accepted(accepted, normal_end || truncated)?;
                truncated
            } else {
                unreachable!("replacement or delta was present")
            };
            self.accepted_text_bytes = other_bytes + speech.text.len();
            let truncated = truncated || speech.truncated;
            if truncated {
                // Seal the whole task at its accepted prefix. Previously queued
                // text/PCM stays owned by normal playback and drains in order.
                self.finished = true;
                self.truncated = true;
                speech.truncation_notice_pending = false;
            }
            self.dirty = true;
        }
        if normal_end {
            if let Some(message) = self
                .messages
                .iter_mut()
                .find(|message| message.id == event.message_id)
            {
                message.speech.finish_accepted()?;
                if message.speech.truncated {
                    self.truncated = true;
                    self.finished = true;
                }
            }
            self.dirty = true;
        }
        if normal_end && !self.group {
            self.finished = true;
            self.dirty = true;
        }
        Ok(self.dirty)
    }

    pub(super) fn take_update(&mut self) -> Result<Option<FeedUpdate>, String> {
        if !std::mem::take(&mut self.dirty) {
            return Ok(None);
        }
        for message in &mut self.messages {
            if self.finished && !message.speech.finished {
                message.speech.finish_accepted()?;
            }
            if std::mem::take(&mut message.speech.truncation_notice_pending) {
                self.truncated = true;
            }
        }
        if self.truncated && !self.truncation_notice_queued {
            if let Some(last) = self.messages.last_mut() {
                last.speech.truncation_notice_pending = true;
                self.truncation_notice_queued = true;
            }
        }
        let mut pieces = Vec::new();
        // A member's unfinished tail must not be prepended to the next member,
        // nor may later members interleave with that member's speech.
        while let Some(message) = self.messages.get_mut(self.cursor) {
            let (piece, instruction, notice) = message.speech.next_piece();
            match piece {
                ReplyPiece::Text(text) => pieces.push(SpeechPiece {
                    message_id: message.id.clone(),
                    agent_id: message.agent_id.clone(),
                    text,
                    instruction,
                    notice,
                }),
                ReplyPiece::Wait => break,
                ReplyPiece::Finished => self.cursor += 1,
            }
        }
        Ok(Some(FeedUpdate {
            pieces,
            finished: self.finished && self.cursor == self.messages.len(),
        }))
    }

    pub(super) fn finish_submission(&mut self) {
        self.finished = true;
        self.dirty = true;
    }
}
