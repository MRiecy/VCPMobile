use super::{network::MAX_TEXT_BYTES, readable::MAX_AUDIO_TAG_CHARS};

pub(super) const SAMPLE_RATE: u64 = 16000;
const PRE_ROLL_SAMPLES: u64 = SAMPLE_RATE / 2;
const LEADING_PAD_SAMPLES: u64 = SAMPLE_RATE * 300 / 1000;
const CUT_SAMPLES: u64 = SAMPLE_RATE * 25;

#[derive(Debug, Clone, Copy)]
pub(super) struct SegmentWindow {
    pub epoch: u32,
    pub sequence: u32,
    pub start: u64,
    pub end: u64,
    pub final_segment: bool,
}

pub(super) struct CaptureWindow {
    epoch: u32,
    cursor: u64,
    next_cut: u64,
    sequence: u32,
}

impl CaptureWindow {
    pub(super) fn new(
        epoch: u32,
        confirmed_start: u64,
        allowed_after: u64,
        onset_samples: u64,
    ) -> Self {
        // Keep the original half-second for normal settings. Longer custom
        // confirmation includes every onset frame and a short leading margin.
        let pre_roll =
            PRE_ROLL_SAMPLES.max(onset_samples.div_ceil(512) * 512 + LEADING_PAD_SAMPLES);
        Self {
            epoch,
            cursor: confirmed_start.saturating_sub(pre_roll).max(allowed_after),
            next_cut: confirmed_start.saturating_add(CUT_SAMPLES),
            sequence: 0,
        }
    }

    pub(super) fn advance(&mut self, end: u64, finished: bool) -> Vec<SegmentWindow> {
        let mut result = Vec::new();
        if end >= self.next_cut {
            result.push(self.take(self.next_cut, finished && end == self.next_cut));
            self.next_cut = self.next_cut.saturating_add(CUT_SAMPLES);
        }
        if finished && (end > self.cursor || result.is_empty()) {
            result.push(self.take(end, true));
        }
        result
    }

    fn take(&mut self, end: u64, final_segment: bool) -> SegmentWindow {
        let window = SegmentWindow {
            epoch: self.epoch,
            sequence: self.sequence,
            start: self.cursor,
            end,
            final_segment,
        };
        self.cursor = end;
        self.sequence = self.sequence.saturating_add(1);
        window
    }
}

#[derive(Default)]
pub(super) struct ReplyBuffer {
    text: String,
    emitted_bytes: usize,
    finished: bool,
    global_style: Option<String>,
    style_decided: bool,
    inherit_global_style: bool,
    emitted_segments: usize,
    quotes: QuoteState,
}

#[derive(Clone, Copy, Default)]
struct QuoteState {
    single: bool,
    double: bool,
}

struct SpeechChar {
    ch: char,
    end: usize,
    closing: bool,
    quotes: QuoteState,
}

struct ChunkPolicy {
    min_sentence_chars: usize,
    clause_cut_chars: usize,
    max_chars: usize,
}

pub(super) enum ReplyPiece {
    Text(String),
    Wait,
    Finished,
}

impl ReplyBuffer {
    pub(super) fn new(inherit_global_style: bool) -> Self {
        Self {
            inherit_global_style,
            ..Default::default()
        }
    }

    fn policy(&self) -> ChunkPolicy {
        let (min_sentence_chars, clause_cut_chars, max_chars) = match self.emitted_segments {
            0 => (10, 24, 60),
            1 => (40, 80, 150),
            _ => (80, 120, 180),
        };
        ChunkPolicy {
            min_sentence_chars,
            clause_cut_chars,
            max_chars,
        }
    }

    pub(super) fn update(&mut self, text: String, finished: bool) -> Result<(), String> {
        if text.len() > MAX_TEXT_BYTES {
            return Err(format!(
                "语音回复超过 {} KiB，已停止本次朗读。",
                MAX_TEXT_BYTES / 1024
            ));
        }
        if !text.starts_with(&self.text[..self.emitted_bytes]) {
            return Err("已开始朗读的回复正文发生变化，已停止本次朗读。".into());
        }
        if self.finished && (text != self.text || !finished) {
            return Err("已结束的语音回复不能继续追加。".into());
        }
        self.text = text;
        self.finished = finished;
        if self.emitted_bytes == 0 {
            self.global_style = None;
            self.style_decided = false;
        }
        Ok(())
    }

    /// Stable speech only grows on the delta path. Snapshot replacements still
    /// use `update` to validate the already emitted prefix before replacing it.
    pub(super) fn append(&mut self, suffix: &str, finished: bool) -> Result<(), String> {
        if self.text.len().saturating_add(suffix.len()) > MAX_TEXT_BYTES {
            return Err(format!(
                "语音回复超过 {} KiB，已停止本次朗读。",
                MAX_TEXT_BYTES / 1024
            ));
        }
        if self.finished && (!suffix.is_empty() || !finished) {
            return Err("已结束的语音回复不能继续追加。".into());
        }
        self.text.push_str(suffix);
        self.finished = finished;
        if self.emitted_bytes == 0 {
            self.global_style = None;
            self.style_decided = false;
        }
        Ok(())
    }

    pub(super) fn has_spoken_body(&self) -> bool {
        let style_end = global_style(&self.text, self.inherit_global_style).map_or(0, |style| {
            self.text.len() - self.text.trim_start().len() + style.len()
        });
        speech_chars(&self.text, style_end, QuoteState::default())
            .next()
            .is_some()
    }

    pub(super) fn next(&mut self) -> ReplyPiece {
        if !self.style_decided {
            self.global_style =
                global_style(&self.text, self.inherit_global_style).map(str::to_owned);
            if self.text.is_empty() && !self.finished {
                return ReplyPiece::Wait;
            }
            self.style_decided = true;
        }
        loop {
            let remaining = &self.text[self.emitted_bytes..];
            if remaining.is_empty() {
                return if self.finished {
                    ReplyPiece::Finished
                } else {
                    ReplyPiece::Wait
                };
            }
            let style_prefix_end = if self.emitted_bytes == 0 {
                self.global_style.as_ref().map_or(0, |style| {
                    remaining.len() - remaining.trim_start().len() + style.len()
                })
            } else {
                0
            };
            let policy = self.policy();
            // One segment plus one bounded punctuation run is sufficient to
            // distinguish attachment from a run that itself exceeds the limit.
            let body: Vec<_> = speech_chars(remaining, style_prefix_end, self.quotes)
                .take(2 * policy.max_chars + 1)
                .collect();
            if body.is_empty() {
                // A style or action without speech cannot occupy a TTS request.
                // Keep it available for the next stable input until finalization.
                if self.finished {
                    self.emitted_bytes = self.text.len();
                    return ReplyPiece::Finished;
                }
                return ReplyPiece::Wait;
            }
            let cut_chars = body.iter().enumerate().find_map(|(index, character)| {
                let count = index + 1;
                let sentence = count >= policy.min_sentence_chars && is_sentence_end(&body, index);
                let clause = count >= policy.clause_cut_chars && is_clause_end(character.ch);
                if sentence || clause {
                    let attached = attach_punctuation(&body, count);
                    return Some(if attached <= policy.max_chars {
                        attached
                    } else {
                        hard_cut(&body, policy.max_chars)
                    });
                }
                (count >= policy.max_chars).then(|| hard_cut(&body, policy.max_chars))
            });
            let Some(cut_chars) = cut_chars.or_else(|| self.finished.then_some(body.len())) else {
                return ReplyPiece::Wait;
            };
            let last = &body[cut_chars - 1];
            let cut = last.end;
            let mut piece = speech_pauses(&remaining[..cut]);
            let first_piece = self.emitted_segments == 0;
            self.emitted_bytes += cut;
            self.quotes = last.quotes;
            if !piece.is_empty() {
                if !first_piece {
                    if let Some(style) = &self.global_style {
                        piece.insert_str(0, style);
                    }
                }
                self.emitted_segments += 1;
                return ReplyPiece::Text(piece);
            }
        }
    }
}

fn global_style(text: &str, inherit_global_style: bool) -> Option<&str> {
    let start = text.trim_start();
    let closing = match (inherit_global_style, start.chars().next()) {
        (true, Some('(')) => ')',
        (true, Some('（')) => '）',
        _ => return None,
    };
    for (count, (offset, ch)) in start.char_indices().skip(1).enumerate() {
        if ch == closing {
            return (count > 0).then_some(&start[..offset + ch.len_utf8()]);
        }
        if count >= 80
            || matches!(
                ch,
                '\n' | '\r' | '。' | '！' | '？' | '!' | '?' | '.' | '(' | '（'
            )
        {
            return None;
        }
    }
    None
}

fn speech_chars(
    text: &str,
    style_end: usize,
    mut quotes: QuoteState,
) -> impl Iterator<Item = SpeechChar> + '_ {
    let mut previous: Option<char> = None;
    let mut tag_end = 0;
    let mut pending_tag = false;
    let mut characters = text.char_indices().peekable();
    std::iter::from_fn(move || {
        while let Some((offset, ch)) = characters.next() {
            let end = offset + ch.len_utf8();
            if end <= style_end || end <= tag_end {
                continue;
            }
            if ch == '[' {
                for (count, (inner, tag_ch)) in text[end..].char_indices().enumerate() {
                    if tag_ch == ']' {
                        tag_end = end + inner + tag_ch.len_utf8();
                        pending_tag = true;
                        break;
                    }
                    if count >= MAX_AUDIO_TAG_CHARS || matches!(tag_ch, '\n' | '\r' | '[') {
                        break;
                    }
                }
                if end <= tag_end {
                    continue;
                }
            }
            // Tags and their separating whitespace belong to the following speech.
            // Keeping cuts at body character ends leaves those tags with that speech.
            if ch.is_whitespace() && (previous.is_none() || pending_tag) {
                continue;
            }
            pending_tag = false;
            let closing = match ch {
                '"' => {
                    let closing = quotes.double;
                    quotes.double = !quotes.double;
                    closing
                }
                '\'' => {
                    let previous_is_word = previous.is_some_and(char::is_alphanumeric);
                    let next_is_word = characters
                        .peek()
                        .is_some_and(|(_, next)| next.is_alphanumeric());
                    if previous_is_word && next_is_word {
                        false
                    } else {
                        let closing = quotes.single;
                        quotes.single = !quotes.single;
                        closing
                    }
                }
                _ => is_closing_symbol(ch),
            };
            previous = Some(ch);
            return Some(SpeechChar {
                ch,
                end,
                closing,
                quotes,
            });
        }
        None
    })
}

fn is_clause_end(ch: char) -> bool {
    matches!(ch, '，' | ',' | '；' | ';' | '：' | ':' | '、')
}

fn is_pause_punctuation(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '!' | '?' | '…' | '.') || is_clause_end(ch)
}

fn is_closing_symbol(ch: char) -> bool {
    matches!(
        ch,
        '”' | '’' | '」' | '』' | '）' | ')' | '】' | ']' | '》' | '〉' | '}'
    )
}

fn is_sentence_end(body: &[SpeechChar], index: usize) -> bool {
    let ch = body[index].ch;
    if matches!(ch, '。' | '！' | '？' | '!' | '?' | '…' | '\n') {
        return true;
    }
    if ch != '.' || index == 0 {
        return false;
    }
    let previous = &body[index - 1];
    if !previous.ch.is_alphanumeric()
        && previous.ch != '_'
        && previous.ch != '.'
        && !previous.closing
    {
        return false;
    }
    // A period within a decimal or identifier is not a sentence boundary.
    // No abbreviation dictionary: only the stable text's actual boundaries matter.
    body[index + 1..]
        .iter()
        .find(|next| next.ch != '.' && !next.closing)
        .is_none_or(|next| next.ch.is_whitespace())
}

fn attach_punctuation(body: &[SpeechChar], mut cut: usize) -> usize {
    while body
        .get(cut)
        .is_some_and(|next| is_pause_punctuation(next.ch) || next.closing)
    {
        cut += 1;
    }
    cut
}

fn hard_cut(body: &[SpeechChar], limit: usize) -> usize {
    let limit = limit.min(body.len());
    if let Some(index) = body[..limit]
        .iter()
        .rposition(|item| item.ch.is_whitespace())
    {
        if index + 1 > limit / 2 {
            return index + 1;
        }
    }
    if body
        .get(limit)
        .is_some_and(|next| is_pause_punctuation(next.ch) || next.closing)
    {
        // Move one spoken character with its punctuation when the complete
        // punctuation/closing-symbol run would exceed this segment's budget.
        let run_start = body[..limit]
            .iter()
            .rposition(|item| !is_pause_punctuation(item.ch) && !item.closing)
            .map_or(0, |index| index + 1);
        if run_start > 1 && attach_punctuation(body, run_start) - run_start < limit {
            return run_start - 1;
        }
    }
    limit
}

fn speech_pauses(text: &str) -> String {
    let mut output = String::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if !output.is_empty() {
            let previous = output
                .chars()
                .rev()
                .find(|ch| !is_closing_symbol(*ch) && !matches!(ch, '\'' | '"'));
            output.push(if previous.is_some_and(is_pause_punctuation) {
                ' '
            } else {
                '，'
            });
        }
        output.push_str(line);
    }
    output
}
