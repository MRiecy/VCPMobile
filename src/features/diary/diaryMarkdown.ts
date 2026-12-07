import { Marked } from "marked";
import { withCodeBlockClass } from "../../core/utils/astRenderer";
import { renderKatexHtml } from "../chat/utils/katexRenderer";

const diaryMarked = new Marked({
  gfm: true,
  breaks: true,
});

interface MathSegment {
  token: string;
  latex: string;
  displayMode: boolean;
}

function makeMathTokenPrefix(content: string): string {
  let prefix = "VCPDIARYMATHSEG";
  while (content.includes(prefix)) {
    prefix += "X";
  }
  return prefix;
}

function isEscaped(source: string, index: number): boolean {
  let slashes = 0;
  for (let cursor = index - 1; cursor >= 0 && source[cursor] === "\\"; cursor--) {
    slashes++;
  }
  return slashes % 2 === 1;
}

function findFenceClose(source: string, start: number, fenceChar: string, fenceLen: number): number {
  let cursor = start;
  while (cursor < source.length) {
    const lineEnd = source.indexOf("\n", cursor);
    const nextCursor = lineEnd === -1 ? source.length : lineEnd + 1;
    const line = source.slice(cursor, lineEnd === -1 ? source.length : lineEnd);
    const trimmed = line.replace(/^ {0,3}/, "");
    let count = 0;
    while (count < trimmed.length && trimmed[count] === fenceChar) count++;
    if (count >= fenceLen && trimmed.slice(count).trim() === "") {
      return nextCursor;
    }
    cursor = nextCursor;
  }
  return source.length;
}

function extractMathSegments(content: string): { masked: string; segments: MathSegment[] } {
  const prefix = makeMathTokenPrefix(content);
  const segments: MathSegment[] = [];
  let output = "";
  let index = 0;

  const pushMath = (latex: string, displayMode: boolean): string => {
    const token = `${prefix}${segments.length}END`;
    segments.push({ token, latex, displayMode });
    return token;
  };

  while (index < content.length) {
    const atLineStart = index === 0 || content[index - 1] === "\n";
    if (atLineStart) {
      let spaces = 0;
      while (spaces < 3 && content[index + spaces] === " ") spaces++;
      const ch = content[index + spaces];
      if (ch === "`" || ch === "~") {
        let len = 0;
        while (content[index + spaces + len] === ch) len++;
        if (len >= 3) {
          const firstLineEnd = content.indexOf("\n", index + spaces + len);
          const afterOpenLine = firstLineEnd === -1 ? content.length : firstLineEnd + 1;
          const closeEnd = findFenceClose(content, afterOpenLine, ch, len);
          output += content.slice(index, closeEnd);
          index = closeEnd;
          continue;
        }
      }
    }

    // Inline code spans stay untouched.
    if (content[index] === "`") {
      let ticks = 0;
      while (content[index + ticks] === "`") ticks++;
      const closer = "`".repeat(ticks);
      const closeIndex = content.indexOf(closer, index + ticks);
      if (closeIndex !== -1) {
        output += content.slice(index, closeIndex + ticks);
        index = closeIndex + ticks;
        continue;
      }
      output += closer;
      index += ticks;
      continue;
    }

    // Block math: $$ ... $$
    if (content.startsWith("$$", index) && !isEscaped(content, index)) {
      let searchFrom = index + 2;
      let closeIndex = -1;
      while (searchFrom < content.length) {
        const candidate = content.indexOf("$$", searchFrom);
        if (candidate === -1) break;
        if (!isEscaped(content, candidate)) {
          closeIndex = candidate;
          break;
        }
        searchFrom = candidate + 2;
      }
      if (closeIndex !== -1) {
        const latex = content.slice(index + 2, closeIndex).trim();
        if (latex) {
          output += pushMath(latex, true);
          index = closeIndex + 2;
          continue;
        }
      }
    }

    // Block math: \[ ... \]
    if (content.startsWith("\\[", index) && !isEscaped(content, index)) {
      let searchFrom = index + 2;
      let closeIndex = -1;
      while (searchFrom < content.length) {
        const candidate = content.indexOf("\\]", searchFrom);
        if (candidate === -1) break;
        if (!isEscaped(content, candidate)) {
          closeIndex = candidate;
          break;
        }
        searchFrom = candidate + 2;
      }
      if (closeIndex !== -1) {
        const latex = content.slice(index + 2, closeIndex).trim();
        if (latex) {
          output += pushMath(latex, true);
          index = closeIndex + 2;
          continue;
        }
      }
    }

    // Inline math: \( ... \)
    if (content.startsWith("\\(", index) && !isEscaped(content, index)) {
      let searchFrom = index + 2;
      let closeIndex = -1;
      while (searchFrom < content.length) {
        const candidate = content.indexOf("\\)", searchFrom);
        if (candidate === -1) break;
        if (!isEscaped(content, candidate)) {
          closeIndex = candidate;
          break;
        }
        searchFrom = candidate + 2;
      }
      if (closeIndex !== -1) {
        const raw = content.slice(index + 2, closeIndex);
        if (raw.trim() && !raw.includes("\n\n")) {
          output += pushMath(raw.trim(), false);
          index = closeIndex + 2;
          continue;
        }
      }
    }

    // Inline math: $ ... $ (single-line, non-empty, Pandoc-style currency guard).
    if (
      content[index] === "$"
      && content[index + 1] !== "$"
      && content[index + 1] !== undefined
      && !/\s/.test(content[index + 1])
      && !isEscaped(content, index)
    ) {
      let searchFrom = index + 1;
      let closeIndex = -1;
      while (searchFrom < content.length) {
        const ch = content[searchFrom];
        if (ch === "\n" || ch === "`") break;
        if (ch === "$" && !isEscaped(content, searchFrom)) {
          if (
            content[searchFrom + 1] !== "$"
            && !/\s/.test(content[searchFrom - 1])
            && !/\d/.test(content[searchFrom + 1] ?? "")
          ) {
            closeIndex = searchFrom;
          }
          break;
        }
        searchFrom++;
      }
      if (closeIndex > index + 1) {
        const latex = content.slice(index + 1, closeIndex);
        output += pushMath(latex, false);
        index = closeIndex + 1;
        continue;
      }
    }

    output += content[index];
    index++;
  }

  return { masked: output, segments };
}

function restoreMathSegments(html: string, segments: MathSegment[]): string {
  if (segments.length === 0) return html;
  let rendered = html;
  for (const segment of segments) {
    const mathHtml = renderKatexHtml(segment.latex, segment.displayMode);
    if (segment.displayMode) {
      const wrappedParagraph = `<p>${segment.token}</p>`;
      if (rendered.includes(wrappedParagraph)) {
        rendered = rendered.replace(wrappedParagraph, () => mathHtml);
        continue;
      }
    }
    rendered = rendered.replace(segment.token, () => mathHtml);
  }
  return rendered;
}

/**
 * Diary bodies are a trusted server-side content class by product contract.
 * Keep this as the sole v-html input boundary; filenames, errors and search
 * metadata must continue to use Vue text bindings.
 */
export function renderDiaryMarkdown(content: string): string {
  try {
    const safeReferences = content.replace(/^(\s*)\[([^\]]+)\]:/gm, "$1\\[$2\\]:");
    const { masked, segments } = extractMathSegments(safeReferences);
    const parsedHtml = withCodeBlockClass(diaryMarked.parse(masked) as string);
    return restoreMathSegments(parsedHtml, segments);
  } catch (error) {
    console.error("[DiaryCenter] Markdown render failed", error);
    return "<p>正文渲染失败，请切换到编辑态查看原文。</p>";
  }
}

const HIGHLIGHT_EXCLUDED_TAGS = new Set([
  "CODE",
  "MARK",
  "NOSCRIPT",
  "PRE",
  "SCRIPT",
  "STYLE",
  "TEXTAREA",
]);

function canHighlightTextNode(node: Text): boolean {
  let parent = node.parentElement;
  while (parent) {
    if (HIGHLIGHT_EXCLUDED_TAGS.has(parent.tagName) || parent.classList.contains("katex")) {
      return false;
    }
    parent = parent.parentElement;
  }
  return true;
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Adds visual-only literal matches without altering trusted body markup. */
export function highlightDiarySearchText(html: string, term: string): string {
  const needle = term.trim();
  if (!needle || typeof document === "undefined") return html;

  const template = document.createElement("template");
  template.innerHTML = html;
  const walker = document.createTreeWalker(template.content, NodeFilter.SHOW_TEXT);
  const nodes: Text[] = [];
  let current = walker.nextNode();
  while (current) {
    if (current instanceof Text && canHighlightTextNode(current)) nodes.push(current);
    current = walker.nextNode();
  }

  const matcher = new RegExp(escapeRegExp(needle), "giu");
  for (const node of nodes) {
    const value = node.nodeValue ?? "";
    const matches = [...value.matchAll(matcher)];
    if (matches.length === 0) continue;

    const fragment = document.createDocumentFragment();
    let cursor = 0;
    for (const match of matches) {
      const matchIndex = match.index;
      const matchedText = match[0];
      fragment.append(value.slice(cursor, matchIndex));
      const mark = document.createElement("mark");
      mark.className = "diary-search-mark";
      mark.textContent = matchedText;
      fragment.append(mark);
      cursor = matchIndex + matchedText.length;
    }
    fragment.append(value.slice(cursor));
    node.replaceWith(fragment);
  }

  return template.innerHTML;
}

export function renderDiaryMarkdownWithHighlight(content: string, term = ""): string {
  return highlightDiarySearchText(renderDiaryMarkdown(content), term);
}
