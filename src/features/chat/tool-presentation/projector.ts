import type { ContentBlock } from '../../../core/types/chat';
import type { ToolPresentationStyle } from '../preferences/model';
import {
  buildCallRowMeta,
  extractRequestSummary,
  extractResultMeta,
  extractSummaryMeta,
  TOOL_STATUS_LABELS,
  type ToolActionKind,
  type ToolCallRowMeta,
  type ToolSemanticStatus,
  type ToolSummaryMeta,
} from './metadata';

export interface ProjectedRegularBlock {
  kind: 'block';
  key: string;
  block: ContentBlock;
  index: number;
}

export interface ProjectedToolCall {
  kind: 'tool-call';
  key: string;
  request?: ContentBlock;
  requestKey?: string;
  result?: ContentBlock;
  resultKey?: string;
  isPending: boolean;
  status: ToolSemanticStatus | 'request';
  row: ToolCallRowMeta;
}

export interface ProjectedToolSummary {
  kind: 'tool-summary';
  key: string;
  block: ContentBlock;
  meta: ToolSummaryMeta;
}

export type ProjectedLeafItem =
  | ProjectedRegularBlock
  | ProjectedToolCall
  | ProjectedToolSummary;

export interface ProjectedToolGroup {
  kind: 'tool-group';
  key: string;
  variant: 'panel' | 'inline-family' | 'turn';
  title: string;
  stats: string;
  iconKind?: ToolActionKind;
  hasProblem: boolean;
  hasWaiting: boolean;
  hasRunning: boolean;
  hasRichMedia: boolean;
  items: ProjectedLeafItem[];
}

export type ProjectedBubbleItem = ProjectedLeafItem | ProjectedToolGroup;

export interface ProjectBubbleOptions {
  style: ToolPresentationStyle;
  isStreaming: boolean;
  getBlockKey: (block: ContentBlock, index: number) => string;
}

export function isToolRequestBlock(block: ContentBlock): boolean {
  return block.type === 'tool-use' || block.type === 'jev-tool-use';
}

export function isToolProtocolBlock(block: ContentBlock): boolean {
  return isToolRequestBlock(block) || block.type === 'tool-result' || block.type === 'tool-call-summary';
}

function isBlankMarkdownBlock(block: ContentBlock): boolean {
  if (block.type !== 'markdown') return false;
  if (block.content && block.content.trim()) return false;
  if (!block.nodes || block.nodes.length === 0) return !block.content?.trim();
  return block.nodes.every((node) => {
    if (node.type === 'paragraph') {
      return !node.children || node.children.length === 0 || node.children.every((child) => {
        if (child.type === 'text') return !child.value?.trim();
        return child.type === 'break';
      });
    }
    return false;
  });
}

function isWrapperContentBlock(block: ContentBlock): boolean {
  return block.type === 'tool-result' || block.type === 'tool-call-summary';
}

/**
 * 识别仅包裹工具结果/摘要的成对 role-divider 外壳。
 * 真正的角色切换分界或中间夹杂正文/请求的分界原样保留。
 */
export function findResultWrapperDividerIndices(blocks: readonly ContentBlock[]): Set<number> {
  const hidden = new Set<number>();
  for (let i = 0; i < blocks.length; i++) {
    const start = blocks[i];
    if (start.type !== 'role-divider' || start.is_end) continue;
    let results = 0;
    let j = i + 1;
    while (j < blocks.length) {
      const candidate = blocks[j];
      if (isBlankMarkdownBlock(candidate)) {
        j++;
        continue;
      }
      if (isWrapperContentBlock(candidate)) {
        results++;
        j++;
        continue;
      }
      break;
    }
    if (results > 0 && j < blocks.length) {
      const end = blocks[j];
      if (end.type === 'role-divider' && end.is_end && end.role === start.role) {
        hidden.add(i);
        hidden.add(j);
      }
    }
  }
  return hidden;
}

function nextVisibleNonBlankIndex(
  blocks: readonly ContentBlock[],
  from: number,
  hiddenIndices: Set<number>,
): number {
  for (let i = from; i < blocks.length; i++) {
    if (hiddenIndices.has(i) || isBlankMarkdownBlock(blocks[i])) continue;
    return i;
  }
  return -1;
}

function summarizeGroupItems(items: readonly ProjectedLeafItem[]): {
  title: string;
  stats: string;
  hasProblem: boolean;
  hasWaiting: boolean;
  hasRunning: boolean;
  hasRichMedia: boolean;
} {
  let requests = 0;
  let results = 0;
  let summaries = 0;
  let singleCall: ProjectedToolCall | null = null;
  const statusCounts = new Map<ToolSemanticStatus | 'request', number>();
  let hasProblem = false;
  let hasWaiting = false;
  let hasRunning = false;
  let hasRichMedia = false;

  for (const item of items) {
    if (item.kind === 'tool-summary') {
      summaries++;
      if (item.meta.hasFailure) hasProblem = true;
      continue;
    }
    if (item.kind !== 'tool-call') continue;
    if (item.request) requests++;
    if (item.result) results++;
    if (!singleCall) singleCall = item;
    if (item.row.isProblem) hasProblem = true;
    if (item.row.isWaiting) hasWaiting = true;
    if (item.status === 'running') hasRunning = true;
    if (item.row.hasRichMedia) hasRichMedia = true;
    statusCounts.set(item.status, (statusCounts.get(item.status) || 0) + 1);
  }

  let title = `工具过程 · ${[requests && `${requests} 请求`, results && `${results} 结果`]
    .filter(Boolean)
    .join(' ')}`;
  if (requests === 0 && results === 0 && summaries > 0) {
    title = '工具调用摘要';
  } else if (requests + results === 1 && singleCall) {
    if (singleCall.result && !singleCall.request) {
      title = `${extractResultMeta(singleCall.result).name} · 1 结果`;
    } else if (singleCall.request) {
      title = `${extractRequestSummary(singleCall.request).action} · 1 请求`;
    }
  }

  const order: (ToolSemanticStatus | 'request')[] = [
    'failed',
    'waiting',
    'running',
    'stopped',
    'unknown',
    'success',
  ];
  const stats = order
    .filter((s) => (statusCounts.get(s) || 0) > 0)
    .map((s) => `${statusCounts.get(s)} ${TOOL_STATUS_LABELS[s]}`)
    .join(' · ');

  return { title, stats, hasProblem, hasWaiting, hasRunning, hasRichMedia };
}

function buildPanelGroups(items: readonly ProjectedLeafItem[]): ProjectedBubbleItem[] {
  const result: ProjectedBubbleItem[] = [];
  let pending: ProjectedLeafItem[] = [];

  const flush = () => {
    const toolItems = pending.filter((item) => item.kind !== 'block');
    if (toolItems.length > 0) {
      const summary = summarizeGroupItems(toolItems);
      result.push({
        kind: 'tool-group',
        key: `panel:${toolItems[0].key}`,
        variant: 'panel',
        ...summary,
        items: toolItems,
      });
    }
    pending = [];
  };

  for (const item of items) {
    if (item.kind !== 'block') {
      pending.push(item);
    } else if (isBlankMarkdownBlock(item.block)) {
      if (pending.length > 0) pending.push(item);
      else result.push(item);
    } else {
      flush();
      result.push(item);
    }
  }
  flush();
  return result;
}

function buildInlineFamilyGroups(items: readonly ProjectedLeafItem[]): ProjectedBubbleItem[] {
  const result: ProjectedBubbleItem[] = [];
  let members: ProjectedLeafItem[] = [];
  let family: 'explore' | 'command' | null = null;

  const flush = () => {
    const calls = members.filter((m): m is ProjectedToolCall => m.kind === 'tool-call');
    if (calls.length >= 2 && family) {
      const failed = calls.filter((c) => c.status === 'failed').length;
      const waiting = calls.some((c) => c.status === 'waiting');
      const running = calls.some((c) => c.status === 'running');
      const hasRichMedia = calls.some((c) => c.row.hasRichMedia);
      const failureText = failed ? `，${failed} 个失败` : '';
      let title = '终端';
      let stats = `${calls.length} 个命令${failureText}`;
      let iconKind: ToolActionKind = 'command';
      if (family === 'explore') {
        title = '查阅';
        iconKind = 'read';
        const reads = calls.filter((c) => c.row.kind === 'read').length;
        const searches = calls.length - reads;
        stats = [reads && `${reads} 个文件`, searches && `${searches} 次搜索`]
          .filter(Boolean)
          .join('，') + failureText;
      }
      result.push({
        kind: 'tool-group',
        key: `inline:${calls[0].key}`,
        variant: 'inline-family',
        title,
        stats,
        iconKind,
        hasProblem: calls.some((c) => c.row.isProblem),
        hasWaiting: waiting,
        hasRunning: running,
        hasRichMedia,
        items: calls,
      });
    } else {
      result.push(...members);
    }
    members = [];
    family = null;
  };

  for (const item of items) {
    if (item.kind === 'tool-call') {
      const nextFamily =
        item.row.kind === 'read' || item.row.kind === 'search'
          ? 'explore'
          : item.row.kind === 'command'
            ? 'command'
            : null;
      if (!nextFamily || nextFamily !== family) {
        flush();
      }
      if (nextFamily) {
        family = nextFamily;
        members.push(item);
      } else {
        result.push(item);
      }
    } else if (item.kind === 'block' && isBlankMarkdownBlock(item.block)) {
      if (members.length > 0) members.push(item);
      else result.push(item);
    } else {
      flush();
      result.push(item);
    }
  }
  flush();
  return result;
}

function buildProcessTurnGroup(
  items: readonly ProjectedLeafItem[],
  isStreaming: boolean,
): ProjectedBubbleItem[] {
  if (isStreaming) return [...items];
  const calls = items.filter((item): item is ProjectedToolCall => item.kind === 'tool-call');
  if (calls.length < 2) return [...items];

  const firstToolIdx = items.findIndex((item) => item.kind !== 'block');
  let lastToolIdx = -1;
  for (let i = items.length - 1; i >= 0; i--) {
    if (items[i].kind !== 'block') {
      lastToolIdx = i;
      break;
    }
  }
  if (firstToolIdx < 0 || lastToolIdx <= firstToolIdx) return [...items];

  const groupedSlice = items.slice(firstToolIdx, lastToolIdx + 1);
  const failed = calls.filter((c) => c.status === 'failed').length;
  const hasWaiting = calls.some((c) => c.status === 'waiting');
  const hasRunning = calls.some((c) => c.status === 'running');
  const hasRichMedia = calls.some((c) => c.row.hasRichMedia);

  const turnGroup: ProjectedToolGroup = {
    kind: 'tool-group',
    key: `turn:${groupedSlice[0].key}`,
    variant: 'turn',
    title: `已处理 · ${calls.length} 次工具调用`,
    stats: failed ? `${failed} 个失败` : '',
    hasProblem: calls.some((c) => c.row.isProblem),
    hasWaiting,
    hasRunning,
    hasRichMedia,
    items: groupedSlice,
  };

  return [
    ...items.slice(0, firstToolIdx),
    turnGroup,
    ...items.slice(lastToolIdx + 1),
  ];
}

export function projectBubbleBlocks(
  blocks: readonly ContentBlock[],
  options: ProjectBubbleOptions,
): ProjectedBubbleItem[] {
  if (options.style === 'legacy') {
    return blocks.map((block, index) => ({
      kind: 'block',
      key: options.getBlockKey(block, index),
      block,
      index,
    }));
  }

  const hiddenWrappers = findResultWrapperDividerIndices(blocks);
  const mergeCalls = options.style === 'inline' || options.style === 'process';
  const leaves: ProjectedLeafItem[] = [];
  const consumed = new Set<number>();

  for (let i = 0; i < blocks.length; i++) {
    if (hiddenWrappers.has(i) || consumed.has(i)) continue;
    const block = blocks[i];
    const key = options.getBlockKey(block, i);

    if (block.type === 'tool-call-summary') {
      leaves.push({
        kind: 'tool-summary',
        key,
        block,
        meta: extractSummaryMeta(block),
      });
      continue;
    }

    if (isToolRequestBlock(block)) {
      let matchedResult: ContentBlock | undefined;
      let matchedResultKey: string | undefined;

      if (mergeCalls) {
        const nextIdx = nextVisibleNonBlankIndex(blocks, i + 1, hiddenWrappers);
        if (nextIdx !== -1 && !consumed.has(nextIdx)) {
          const candidate = blocks[nextIdx];
          const reqName = block.tool_name || extractRequestSummary(block).name;
          if (candidate.type === 'tool-result' && candidate.tool_name === reqName) {
            matchedResult = candidate;
            matchedResultKey = options.getBlockKey(candidate, nextIdx);
            consumed.add(nextIdx);
          }
        }
      }

      const row = buildCallRowMeta(block, matchedResult, options.isStreaming);
      leaves.push({
        kind: 'tool-call',
        key,
        request: block,
        requestKey: key,
        result: matchedResult,
        resultKey: matchedResultKey,
        isPending: !matchedResult,
        status: row.status,
        row,
      });
      continue;
    }

    if (block.type === 'tool-result') {
      const row = buildCallRowMeta(undefined, block, options.isStreaming);
      leaves.push({
        kind: 'tool-call',
        key,
        result: block,
        resultKey: key,
        isPending: false,
        status: row.status,
        row,
      });
      continue;
    }

    leaves.push({
      kind: 'block',
      key,
      block,
      index: i,
    });
  }

  if (options.style === 'grouped') {
    return buildPanelGroups(leaves);
  }
  if (options.style === 'inline') {
    return buildInlineFamilyGroups(leaves);
  }
  return buildProcessTurnGroup(leaves, options.isStreaming);
}
