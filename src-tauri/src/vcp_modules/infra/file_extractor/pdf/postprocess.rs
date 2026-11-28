/// Normalizes extracted PDF Markdown for LLM consumption without distorting structured blocks.
pub fn clean_page_markdown(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = normalized.split('\n').map(clean_line_noise).collect();

    let mut merged = Vec::<String>::with_capacity(lines.len());
    let mut in_code_fence = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            merged.push(line);
            continue;
        }
        if in_code_fence {
            merged.push(line);
            continue;
        }

        if let Some(prev) = merged.last_mut() {
            if should_join_hyphenated(prev, &line) {
                let prev_trimmed = prev.trim_end();
                let next_trimmed = line.trim_start();
                let without_hyphen = &prev_trimmed[..prev_trimmed.len() - 1];
                *prev = format!("{}{}", without_hyphen, next_trimmed);
                continue;
            }
            if let Some(sep) = cjk_line_join_separator(prev, &line) {
                let prev_trimmed = prev.trim_end();
                let next_trimmed = line.trim_start();
                *prev = format!("{prev_trimmed}{sep}{next_trimmed}");
                continue;
            }
        }

        merged.push(line);
    }

    collapse_excess_blank_lines(&merged).trim().to_string()
}

fn clean_line_noise(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        match ch {
            '\u{fb00}' => out.push_str("ff"),
            '\u{fb01}' => out.push_str("fi"),
            '\u{fb02}' => out.push_str("fl"),
            '\u{fb03}' => out.push_str("ffi"),
            '\u{fb04}' => out.push_str("ffl"),
            '\u{fb05}' | '\u{fb06}' => out.push_str("st"),
            '\t' => out.push(ch),
            _ if ch >= ' ' && ch != '\u{007f}' && ch != '\u{fffd}' => out.push(ch),
            _ => {}
        }
    }
    out.trim_end().to_string()
}

fn is_standalone_bold_line(trimmed: &str) -> bool {
    trimmed.starts_with("**")
        && trimmed.ends_with("**")
        && trimmed.len() > 4
        && !trimmed[2..trimmed.len() - 2].contains("**")
}

fn is_structural_markdown_line(trimmed: &str) -> bool {
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('>')
        || trimmed.starts_with('|')
        || trimmed.starts_with("```")
        || trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || trimmed.starts_with("---")
        || trimmed.starts_with("***")
        || is_standalone_bold_line(trimmed)
    {
        return true;
    }
    // Numbered list item like "1. " or "12) "
    let digits_end = trimmed
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_digit())
        .last()
        .map(|(idx, ch)| idx + ch.len_utf8());
    if let Some(idx) = digits_end {
        let rest = &trimmed[idx..];
        if rest.starts_with(". ") || rest.starts_with(") ") {
            return true;
        }
    }
    false
}

fn should_join_hyphenated(prev: &str, next: &str) -> bool {
    let prev_t = prev.trim_end();
    let next_t = next.trim_start();
    if is_structural_markdown_line(prev_t) || is_structural_markdown_line(next_t) {
        return false;
    }
    let Some(before_hyphen) = prev_t.strip_suffix('-') else {
        return false;
    };
    let Some(prev_char) = before_hyphen.chars().next_back() else {
        return false;
    };
    let Some(next_char) = next_t.chars().next() else {
        return false;
    };
    prev_char.is_ascii_alphabetic() && next_char.is_ascii_lowercase()
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0xF900..=0xFAFF
            | 0x3000..=0x303F
            | 0xFF00..=0xFFEF
    )
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

fn is_sentence_or_clause_end(ch: char) -> bool {
    matches!(
        ch,
        '。' | '！' | '？' | '：' | '；' | '…' | '.' | '!' | '?' | ':' | ';'
    )
}

fn is_open_bracket_or_quote(ch: char) -> bool {
    matches!(ch, '(' | '[' | '“' | '‘' | '（' | '【' | '《')
}

fn is_close_bracket_or_quote(ch: char) -> bool {
    matches!(ch, ')' | ']' | '”' | '’' | '）' | '】' | '》')
}

fn cjk_line_join_separator(prev: &str, next: &str) -> Option<&'static str> {
    let prev_t = prev.trim_end();
    let next_t = next.trim_start();
    if prev_t.is_empty()
        || next_t.is_empty()
        || is_structural_markdown_line(prev_t)
        || is_structural_markdown_line(next_t)
    {
        return None;
    }
    let effective_prev = prev_t
        .strip_suffix("**")
        .filter(|s| !s.is_empty())
        .unwrap_or(prev_t);
    let effective_next = next_t
        .strip_prefix("**")
        .filter(|s| !s.is_empty())
        .unwrap_or(next_t);
    let last = effective_prev.chars().next_back()?;
    let first = effective_next.chars().next()?;
    if is_sentence_or_clause_end(last) {
        return None;
    }

    if is_cjk(last) && is_cjk(first) {
        return Some("");
    }
    if (is_cjk(last) && is_open_bracket_or_quote(first) && contains_cjk(next_t))
        || (is_close_bracket_or_quote(last) && is_cjk(first) && contains_cjk(prev_t))
        || (is_open_bracket_or_quote(last) && is_cjk(first))
        || (is_cjk(last) && is_close_bracket_or_quote(first))
    {
        return Some("");
    }
    if (is_cjk(last) && first.is_ascii_alphanumeric() && contains_cjk(next_t))
        || (last.is_ascii_alphanumeric() && contains_cjk(prev_t) && is_cjk(first))
    {
        return Some(" ");
    }

    None
}

fn collapse_excess_blank_lines(lines: &[String]) -> String {
    let mut out = String::new();
    let mut blank_run = 0usize;
    for line in lines {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_cjk_soft_wraps_and_english_hyphens_while_preserving_structure() {
        let raw = "# 标题\r\n这是第一行中\r\n文续行。\r\n\r\n第一段结束。\n第二段开始。\r\n\r\n- hyphen-\r\n  ated item\r\n\r\ninter-\r\nnational standard\r\n\r\n| A | B |\r\n| - | - |\r\n| 1 | 2 |\r\n";
        let cleaned = clean_page_markdown(raw);
        assert!(cleaned.contains("# 标题\n这是第一行中文续行。"));
        assert!(cleaned.contains("第一段结束。\n第二段开始。"));
        assert!(cleaned.contains("international standard"));
        // Structural list marker prevents cross-type corruption while preserving table rows.
        assert!(cleaned.contains("| A | B |\n| - | - |\n| 1 | 2 |"));
    }

    #[test]
    fn strips_replacement_chars_and_preserves_code_blocks() {
        let raw = "```rust\nlet x = 1;\n// keep-\n// line\n```\nHello\u{fffd}World";
        let cleaned = clean_page_markdown(raw);
        assert!(cleaned.contains("```rust\nlet x = 1;\n// keep-\n// line\n```"));
        assert!(cleaned.contains("HelloWorld"));
    }

    #[test]
    fn normalizes_latin_ligatures() {
        let raw = "Con\u{fb01}gurations and af\u{fb01}ne \u{fb02}ow in o\u{fb03}ce ba\u{fb04}e \u{fb00} \u{fb05} \u{fb06}";
        let cleaned = clean_page_markdown(raw);
        assert_eq!(
            cleaned,
            "Configurations and affine flow in office baffle ff st st"
        );
    }

    #[test]
    fn joins_mixed_cjk_ascii_lines_and_preserves_pure_english_and_bold_headers() {
        let raw = "**前言**\n使用同一款\nAI 工具完成。\n关于 VCP\n架构说明\n\nPlain English line one\nPlain English line two\n\n**加粗一**普通文字**加粗二**\n续行中文";
        let cleaned = clean_page_markdown(raw);
        assert!(cleaned.contains("**前言**\n使用同一款 AI 工具完成。"));
        assert!(cleaned.contains("关于 VCP 架构说明"));
        assert!(cleaned.contains("Plain English line one\nPlain English line two"));
        assert!(cleaned.contains("**加粗一**普通文字**加粗二**续行中文"));
    }
}
