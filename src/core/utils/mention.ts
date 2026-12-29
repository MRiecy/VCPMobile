/**
 * @提及 解析工具：与后端发言策略（group_speaking_policy.rs）及桌面端 `#568`
 * 对齐的「代码块/工具块/注释剥离 + 词边界 `@名字`」规则，供 invite_only
 * 模式发送后自动邀约、以及输入框 @提及 高亮（标签化）使用。
 *
 * 兼容性说明：策略层只识别半角 `@`；前端额外容忍中文输入法产生的全角 `＠`
 * （U+FF20），属于纯前端的宽松超集——邀约由前端显式驱动，不改变后端语义。
 */

export interface MentionableMember {
  id: string;
  name: string;
}

export interface MentionSegment {
  text: string;
  mention: boolean;
}

interface MentionHit {
  /** 触发符（@ 或 ＠）的下标 */
  start: number;
  /** 名字之后的下标（不含尾随空白） */
  end: number;
  /** 命中的原始大小写名字 */
  name: string;
}

const EXCLUDED_BLOCK_RE =
  /<<<\[TOOL_REQUEST\]>>>[\s\S]*?<<<\[END_TOOL_REQUEST\]>>>|【工具返回批次开始[\s\S]*?【工具返回批次结束[^】\n]*】|<!--[\s\S]*?-->|\/\*[\s\S]*?\*\//g;

const MENTION_WORD_CHAR_RE = /^[A-Za-z0-9_\u4e00-\u9fa5]$/;

function isMentionWordChar(ch: string | undefined): boolean {
  return ch !== undefined && MENTION_WORD_CHAR_RE.test(ch);
}

/**
 * 将代码块围栏（``` / ~~~）、VCP 工具请求/返回块、HTML/C 注释及行内反引号区间
 * 替换为等长空格，确保输出与原始文本 UTF-16 长度完全一致，供高亮背板精确对齐下标。
 */
export function maskExcludedMentionRanges(content: string): string {
  if (!content) return '';

  // 1. 按行屏蔽围栏代码块（允许最多 3 格缩进、加长结束标记、未闭合末段）
  const fencedParts: string[] = [];
  let fence: { ch: '`' | '~'; width: number } | null = null;
  let cursor = 0;
  while (cursor <= content.length) {
    let lineEnd = cursor;
    while (lineEnd < content.length && content[lineEnd] !== '\n' && content[lineEnd] !== '\r') {
      lineEnd++;
    }
    let nextCursor = lineEnd;
    if (lineEnd < content.length) {
      if (content[lineEnd] === '\r' && content[lineEnd + 1] === '\n') {
        nextCursor = lineEnd + 2;
      } else {
        nextCursor = lineEnd + 1;
      }
    }
    const line = content.slice(cursor, lineEnd);
    const lineBreak = content.slice(lineEnd, nextCursor);

    let indent = 0;
    while (indent < line.length && line[indent] === ' ') {
      indent++;
    }
    const trimmed = line.slice(indent);
    const first = trimmed[0];
    let width = 0;
    if (first === '`' || first === '~') {
      while (width < trimmed.length && trimmed[width] === first) {
        width++;
      }
    }
    const marker = indent <= 3 && (first === '`' || first === '~') && width >= 3;

    if (fence !== null) {
      fencedParts.push(' '.repeat(line.length), lineBreak);
      if (
        marker &&
        first === fence.ch &&
        width >= fence.width &&
        /^[ \t]*$/.test(trimmed.slice(width))
      ) {
        fence = null;
      }
    } else if (marker && (first !== '`' || !trimmed.slice(width).includes('`'))) {
      fence = { ch: first, width };
      fencedParts.push(' '.repeat(line.length), lineBreak);
    } else {
      fencedParts.push(line, lineBreak);
    }

    if (nextCursor === cursor) {
      break;
    }
    cursor = nextCursor;
    if (cursor === content.length && lineBreak.length === 0) {
      break;
    }
  }
  const afterFences = fencedParts.join('');

  // 2. 屏蔽 VCP 工具块、工具返回批次块、HTML 注释与 C 块注释（等长空格替换）
  const afterBlocks = afterFences.replace(EXCLUDED_BLOCK_RE, (match) => ' '.repeat(match.length));

  // 3. 逐行屏蔽成对行内反引号（等长空格替换）
  const plainParts: string[] = [];
  let lineStart = 0;
  while (lineStart <= afterBlocks.length) {
    let lineEnd = lineStart;
    while (
      lineEnd < afterBlocks.length &&
      afterBlocks[lineEnd] !== '\n' &&
      afterBlocks[lineEnd] !== '\r'
    ) {
      lineEnd++;
    }
    let nextStart = lineEnd;
    if (lineEnd < afterBlocks.length) {
      if (afterBlocks[lineEnd] === '\r' && afterBlocks[lineEnd + 1] === '\n') {
        nextStart = lineEnd + 2;
      } else {
        nextStart = lineEnd + 1;
      }
    }
    const line = afterBlocks.slice(lineStart, lineEnd);
    const lineBreak = afterBlocks.slice(lineEnd, nextStart);

    let pos = 0;
    while (pos < line.length) {
      const tickStart = line.indexOf('`', pos);
      if (tickStart === -1) {
        plainParts.push(line.slice(pos));
        break;
      }
      plainParts.push(line.slice(pos, tickStart));
      let tickEnd = tickStart;
      while (tickEnd < line.length && line[tickEnd] === '`') {
        tickEnd++;
      }
      const delimiter = line.slice(tickStart, tickEnd);
      const closeIdx = line.indexOf(delimiter, tickEnd);
      if (closeIdx !== -1) {
        const spanEnd = closeIdx + delimiter.length;
        plainParts.push(' '.repeat(spanEnd - tickStart));
        pos = spanEnd;
      } else {
        plainParts.push(delimiter);
        pos = tickEnd;
      }
    }
    plainParts.push(lineBreak);

    if (nextStart === lineStart) {
      break;
    }
    lineStart = nextStart;
    if (lineStart === afterBlocks.length && lineBreak.length === 0) {
      break;
    }
  }

  return plainParts.join('');
}

/**
 * 扫描文本中的 @提及 命中区间。纯函数。
 *
 * - 触发符：`@` 或全角 `＠`；
 * - 排除代码块、行内代码、VCP 工具块、HTML/C 注释中的伪提及；
 * - 词边界约束：`@` 之前及名字之后不得紧邻 `[A-Za-z0-9_\u4e00-\u9fa5]`；
 * - 同一位置多个名字前缀重叠时取最长者（如 "Ab" 与 "Ab-2"）；
 * - 命中区间互不重叠，下标严格对应原始文本，按出现位置升序返回。
 */
export function scanMentionHits(content: string, names: string[]): MentionHit[] {
  if (!content) return [];
  const candidates = names
    .map((n) => n.trim())
    .filter((n) => n.length > 0)
    .map((n) => ({ name: n, lower: n.toLowerCase() }))
    .sort((a, b) => b.lower.length - a.lower.length);
  if (candidates.length === 0) return [];

  const masked = maskExcludedMentionRanges(content);
  const hits: MentionHit[] = [];
  let i = 0;
  while (i < masked.length) {
    const ch = masked[i];
    if (ch !== '@' && ch !== '＠') {
      i++;
      continue;
    }
    if (i > 0 && isMentionWordChar(masked[i - 1])) {
      i++;
      continue;
    }
    const hit = candidates.find((c) => {
      const end = i + 1 + c.name.length;
      if (end > masked.length) return false;
      if (masked.slice(i + 1, end).toLowerCase() !== c.lower) return false;
      return end === masked.length || !isMentionWordChar(masked[end]);
    });
    if (hit) {
      hits.push({ start: i, end: i + 1 + hit.name.length, name: hit.name });
      i += 1 + hit.name.length;
    } else {
      i++;
    }
  }
  return hits;
}

/**
 * 解析消息文本中被 @ 的成员 id。
 *
 * - 命中规则：`@`/`＠` + 成员名或成员 id（不区分大小写，带 #568 噪声剥离与词边界约束）；
 * - 顺序：按在文中首次出现的位置从前到后（发言接力顺序）；
 * - 去重：同一成员多次提及只邀约一次；重名成员取先定义者；
 * - 空名字/空 id 不参与匹配。
 */
export function extractMentionedMemberIds(
  content: string,
  members: MentionableMember[],
): string[] {
  const idByAlias = new Map<string, string>();
  for (const m of members) {
    const nameKey = m.name.trim().toLowerCase();
    if (nameKey && !idByAlias.has(nameKey)) idByAlias.set(nameKey, m.id);
  }
  for (const m of members) {
    const idKey = m.id.trim().toLowerCase();
    if (idKey && !idByAlias.has(idKey)) idByAlias.set(idKey, m.id);
  }
  const hits = scanMentionHits(content, [...idByAlias.keys()]);
  const seen = new Set<string>();
  const ids: string[] = [];
  for (const hit of hits) {
    const id = idByAlias.get(hit.name.toLowerCase());
    if (id && !seen.has(id)) {
      seen.add(id);
      ids.push(id);
    }
  }
  return ids;
}

/**
 * 将文本切分为「提及 / 普通」分段，供输入框高亮背板渲染。
 *
 * 分段拼接后与原文完全一致（不改变任何字符），提及段可用于橙色系
 * 标签化样式；无命中时返回单个普通段。
 */
export function splitMentionSegments(
  content: string,
  names: string[],
): MentionSegment[] {
  if (!content) return [];
  const hits = scanMentionHits(content, names);
  if (hits.length === 0) return [{ text: content, mention: false }];

  const segments: MentionSegment[] = [];
  let cursor = 0;
  for (const hit of hits) {
    if (hit.start > cursor) {
      segments.push({ text: content.slice(cursor, hit.start), mention: false });
    }
    segments.push({ text: content.slice(hit.start, hit.end), mention: true });
    cursor = hit.end;
  }
  if (cursor < content.length) {
    segments.push({ text: content.slice(cursor), mention: false });
  }
  return segments;
}
