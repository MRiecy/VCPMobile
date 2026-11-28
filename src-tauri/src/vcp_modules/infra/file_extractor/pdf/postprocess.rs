/// Normalizes extracted PDF Markdown for LLM consumption without distorting structured blocks.
pub fn clean_page_markdown(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = normalized
        .split('\n')
        .map(clean_line_noise)
        .collect();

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
            if should_join_cjk_lines(prev, &line) {
                let prev_trimmed = prev.trim_end();
                let next_trimmed = line.trim_start();
                *prev = format!("{}{}", prev_trimmed, next_trimmed);
                continue;
            }
        }

        merged.push(line);
    }

    collapse_excess_blank_lines(&merged).trim().to_string()
}

fn clean_line_noise(line: &str) -> String {
    line.chars()
        .filter(|ch| *ch == '\t' || (*ch >= ' ' && *ch != '\u{007f}' && *ch != '\u{fffd}'))
        .collect::<String>()
        .trim_end()
        .to_string()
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

fn is_sentence_or_clause_end(ch: char) -> bool {
    matches!(
        ch,
        '。' | '！' | '？' | '：' | '；' | '…' | '.' | '!' | '?' | ':' | ';'
    )
}

fn is_cjk_join_prev(ch: char) -> bool {
    !is_sentence_or_clause_end(ch) && is_cjk(ch)
}

fn should_join_cjk_lines(prev: &str, next: &str) -> bool {
    let prev_t = prev.trim_end();
    let next_t = next.trim_start();
    if prev_t.is_empty()
        || next_t.is_empty()
        || is_structural_markdown_line(prev_t)
        || is_structural_markdown_line(next_t)
    {
        return false;
    }
    let Some(last) = prev_t.chars().next_back() else {
        return false;
    };
    let Some(first) = next_t.chars().next() else {
        return false;
    };
    is_cjk_join_prev(last) && is_cjk(first)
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
}
