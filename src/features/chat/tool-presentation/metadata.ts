import type { ContentBlock } from '../../../core/types/chat';
import type { ToolExpansionMode } from '../preferences/model';

export type ToolSemanticStatus =
  | 'success'
  | 'failed'
  | 'running'
  | 'waiting'
  | 'stopped'
  | 'unknown';

export type ToolActionKind =
  | 'read'
  | 'search'
  | 'edit'
  | 'command'
  | 'web'
  | 'media'
  | 'plan'
  | 'other';

export interface ToolRequestMeta {
  name: string;
  command: string;
  action: string;
  resource: string;
  target: string;
  kind: ToolActionKind;
  batchCount: number;
}

export interface ToolResultMeta {
  name: string;
  status: ToolSemanticStatus;
  preview: string;
  errorPreview: string;
  diffAdd?: number;
  diffDel?: number;
  hasRichMedia: boolean;
}

export interface ToolCallRowMeta {
  kind: ToolActionKind;
  verb: string;
  target: string;
  status: ToolSemanticStatus | 'request';
  statusLabel: string;
  errorPreview: string;
  diffAdd?: number;
  diffDel?: number;
  hasRichMedia: boolean;
  isProblem: boolean;
  isWaiting: boolean;
}

export interface ToolSummaryMeta {
  totalCount: number;
  summaryText: string;
  hasFailure: boolean;
}

export const TOOL_STATUS_LABELS: Record<ToolSemanticStatus | 'request' | 'summary', string> = {
  success: '成功',
  failed: '失败',
  running: '执行中',
  waiting: '待确认',
  stopped: '已停止',
  unknown: '状态未知',
  request: '请求',
  summary: '摘要',
};

const PROBLEM_STATUS_LABELS: Partial<Record<ToolSemanticStatus, string>> = {
  failed: '执行失败',
  waiting: '待确认',
  stopped: '已停止',
  unknown: '状态未知',
};

const COMMAND_LABELS: Record<string, string> = {
  GetCode: '读取源码',
  EditCode: '修改代码',
  CreateFile: '创建文件',
  ReadFile: '读取文件',
  UpdateTodos: '更新待办',
  ExecutePowerShell: '执行 PowerShell 命令',
  ListWorkspaces: '列出工作区',
  get_page_info: '读取页面信息',
};

const COMMAND_KINDS: Record<string, ToolActionKind> = {
  GetCode: 'read',
  ReadCode: 'read',
  ReadFile: 'read',
  Outline: 'read',
  ListWorkspaces: 'read',
  ListProjects: 'read',
  GetProject: 'read',
  GetNodeDiff: 'read',
  repo_get: 'read',
  repo_list_files: 'read',
  repo_list_branches: 'read',
  repo_list_commits: 'read',
  repo_list_releases: 'read',
  issue_list: 'read',
  issue_get: 'read',
  pr_list: 'read',
  pr_get: 'read',
  pr_get_diff: 'read',
  user_get_me: 'read',
  SearchProjects: 'search',
  FindSymbol: 'search',
  Trace: 'search',
  SearchHistory: 'search',
  repo_search_code: 'search',
  issue_search: 'search',
  user_search: 'search',
  EditCode: 'edit',
  CreateFile: 'edit',
  RemoveFile: 'edit',
  MoveFile: 'edit',
  MoveCode: 'edit',
  CopyCode: 'edit',
  ResolveEdit: 'edit',
  Rollback: 'edit',
  UpdateTodos: 'plan',
  SubmitReport: 'plan',
  ExecutePowerShell: 'command',
  StartInteractive: 'command',
  SendInteractiveKey: 'command',
  PasteInteractiveText: 'command',
  RunInteractiveSequence: 'command',
  QueryVisible: 'command',
  InterruptPowerShell: 'command',
  EndInteractive: 'command',
  get_page_info: 'web',
};

// [默认动词, 进行中, 已完成]
const KIND_WORDS: Partial<Record<ToolActionKind, readonly [string, string, string]>> = {
  read: ['读取', '正在读取', '已读取'],
  search: ['搜索', '正在搜索', '已搜索'],
  edit: ['编辑', '正在编辑', '已编辑'],
  command: ['执行', '正在执行', '已执行'],
  web: ['浏览', '正在浏览', '已浏览'],
  media: ['生成', '正在生成', '已生成'],
  plan: ['更新计划', '正在更新计划', '已更新计划'],
};

const TARGET_FIELDS = [
  'powershell',
  'text',
  'keys',
  'path',
  'paths',
  'filePath',
  'file',
  'glob',
  'query',
  'url',
  'prompt',
] as const;

const RESULT_TEXT_KEYS = ['返回内容', '内容', 'Result', '返回结果', 'output'];

const MARKED_FIELD_RE =
  /(?:^|\n)\s*([a-zA-Z0-9_]+)\s*:\s*[「{]始(?:escape|exp)?[」}]([\s\S]*?)[「{]末(?:escape|exp)?[」}]/gi;

export function isToolImageValue(key: string, value: string): boolean {
  const imageKeys = ['可访问URL', '返回内容', 'url', 'image'];
  if (!imageKeys.includes(key)) return false;
  const isHttpImage =
    /^https?:\/\/[^\s]+$/i.test(value) && /\.(jpeg|jpg|png|gif|webp)([?&#]|$)/i.test(value);
  const isBase64Image = /^data:image\/(png|jpeg|jpg|gif|webp);base64,/i.test(value);
  return isHttpImage || isBase64Image;
}

export function normalizeToolStatus(raw?: string): ToolSemanticStatus {
  const status = String(raw || '')
    .trim()
    .replace(/^(?:✅|❌|⚠️|\s)+/u, '')
    .toLowerCase();
  if (['success', 'succeeded', '成功'].includes(status)) return 'success';
  if (['failed', 'failure', 'error', '失败', '错误'].includes(status)) return 'failed';
  if (['running', 'in_progress', '执行中'].includes(status)) return 'running';
  if (['pendingapproval', 'pending_approval', '待确认'].includes(status)) return 'waiting';
  if (['stopped', 'cancelled', 'canceled', '已停止', '已取消'].includes(status)) return 'stopped';
  return 'unknown';
}

function firstLine(value: string, limit = 160): string {
  const line =
    String(value || '')
      .split('\n')
      .map((s) => s.trim())
      .find((s) => s && !/^(```|~~~)/.test(s)) || '';
  return line.length > limit ? `${line.slice(0, limit - 1)}…` : line;
}

export function kindFromToolName(name: string): ToolActionKind {
  if (/search/i.test(name)) return 'search';
  if (/chrome|browser|web|fetch|url/i.test(name)) return 'web';
  if (/flux|image|draw|comfy/i.test(name)) return 'media';
  return 'other';
}

function extractMarkedFields(raw: string): Map<string, string> {
  const fields = new Map<string, string>();
  MARKED_FIELD_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = MARKED_FIELD_RE.exec(raw))) {
    const key = match[1].toLowerCase();
    if (!fields.has(key)) {
      fields.set(key, match[2].trim());
    }
  }
  return fields;
}

function countBatchIndices(fields: Map<string, string>): number {
  const indices = new Set<number>();
  for (const key of fields.keys()) {
    if (key === 'tool_name') continue;
    const suffix = key.match(/^[a-z_]+?(\d+)$/);
    if (suffix) {
      indices.add(Number(suffix[1]));
    }
  }
  return indices.size >= 2 ? indices.size : 1;
}

export function extractRequestSummary(block: ContentBlock): ToolRequestMeta {
  const raw = block.content || '';
  const fields = extractMarkedFields(raw);
  const name = block.tool_name?.trim() || fields.get('tool_name') || '工具';
  const batchCount = countBatchIndices(fields);
  const command = (fields.get('command') || fields.get('command1') || '').slice(0, 120);
  const resource = fields.get('path') || fields.get('filepath') || fields.get('path1') || '';
  const knownAction = command && Object.prototype.hasOwnProperty.call(COMMAND_LABELS, command) ? COMMAND_LABELS[command] : undefined;
  const kind = command && Object.prototype.hasOwnProperty.call(COMMAND_KINDS, command) ? COMMAND_KINDS[command] : kindFromToolName(name);
  const targetRaw =
    TARGET_FIELDS.map((key) => fields.get(key.toLowerCase()) || fields.get(`${key.toLowerCase()}1`)).find(Boolean) ||
    '';
  const target = firstLine(targetRaw, 180);
  const actionBase = knownAction || (command ? `${name} · ${command}` : name);
  const action = batchCount > 1 ? `${actionBase} · ${batchCount} 项` : actionBase;

  return {
    name,
    command,
    action,
    resource: resource || (knownAction ? name : ''),
    target,
    kind,
    batchCount,
  };
}

export function extractResultMeta(block: ContentBlock): ToolResultMeta {
  const name = block.tool_name?.trim() || '工具';
  const status = normalizeToolStatus(block.status);
  const details = block.details ?? [];

  let previewSource = '';
  for (const key of RESULT_TEXT_KEYS) {
    const matched = details.find((d) => d.key.trim() === key && d.value.trim());
    if (matched) {
      previewSource = matched.value;
      break;
    }
  }
  if (!previewSource) {
    previewSource = details.find((d) => d.value.trim())?.value || block.footer || '';
  }

  const preview = firstLine(previewSource, 160);
  const errorPreview = status === 'failed' ? preview : '';

  let diffAdd: number | undefined;
  let diffDel: number | undefined;
  if (status === 'success') {
    const diffMatch = preview.match(/\+(\d+)\s*[−-]\s*(\d+)/);
    if (diffMatch) {
      diffAdd = Number(diffMatch[1]);
      diffDel = Number(diffMatch[2]);
    }
  }

  const hasRichMedia = details.some((item) => {
    if (!item.value) return false;
    if (isToolImageValue(item.key, item.value)) return true;
    return /!\[[^\]]*\]\([^)]+\)|<\s*(?:img|audio|video|iframe)\b/i.test(item.value);
  });

  return {
    name,
    status,
    preview,
    errorPreview,
    diffAdd,
    diffDel,
    hasRichMedia,
  };
}

export function buildCallRowMeta(
  request: ContentBlock | undefined,
  result: ContentBlock | undefined,
  isStreaming: boolean,
): ToolCallRowMeta {
  const reqMeta = request ? extractRequestSummary(request) : null;
  const resMeta = result ? extractResultMeta(result) : null;
  const kind = reqMeta?.kind ?? kindFromToolName(resMeta?.name || '');
  const status: ToolSemanticStatus | 'request' = resMeta ? resMeta.status : 'request';
  const words = KIND_WORDS[kind];

  let verb: string;
  if (!reqMeta) {
    verb = resMeta?.name || '工具';
  } else if (!words) {
    verb = reqMeta.name;
  } else if (resMeta) {
    verb = words[2];
  } else if (isStreaming) {
    verb = words[1];
  } else {
    verb = words[0];
  }

  if (reqMeta && reqMeta.batchCount > 1 && !resMeta && words) {
    verb = `${verb} ${reqMeta.batchCount} 项`;
  }

  const target = reqMeta
    ? reqMeta.target || reqMeta.resource || (!words ? reqMeta.command : '') || (reqMeta.batchCount > 1 ? `${reqMeta.batchCount} 项批量请求` : '')
    : resMeta?.preview || '';

  const errorPreview = resMeta?.errorPreview || '';
  const statusLabel =
    status === 'request'
      ? ''
      : PROBLEM_STATUS_LABELS[status] || '';

  return {
    kind,
    verb,
    target: errorPreview || target,
    status,
    statusLabel,
    errorPreview,
    diffAdd: kind === 'edit' ? resMeta?.diffAdd : undefined,
    diffDel: kind === 'edit' ? resMeta?.diffDel : undefined,
    hasRichMedia: resMeta?.hasRichMedia ?? false,
    isProblem: status === 'failed' || status === 'waiting' || status === 'stopped' || status === 'unknown',
    isWaiting: status === 'waiting',
  };
}

export function extractSummaryMeta(block: ContentBlock): ToolSummaryMeta {
  const items = block.items ?? [];
  if (!items.length) {
    return {
      totalCount: 0,
      summaryText: firstLine(block.raw_content || '无摘要内容', 120),
      hasFailure: false,
    };
  }
  const statusLabelMap: Record<string, string> = {
    success: '成功',
    failure: '失败',
    timeout: '超时',
    rejected: '拒绝',
    cancelled: '取消',
    skipped: '跳过',
    unknown: '未知',
  };
  const problems = new Map<string, number>();
  let hasFailure = false;
  for (const item of items) {
    if (item.status === 'success') continue;
    if (['failure', 'rejected', 'timeout'].includes(item.status)) {
      hasFailure = true;
    }
    const label = statusLabelMap[item.status] || '未知';
    problems.set(label, (problems.get(label) || 0) + 1);
  }
  const summaryText = [
    `${items.length} 个工具`,
    ...[...problems.entries()].map(([label, count]) => `${count} 个${label}`),
  ].join('，');
  return {
    totalCount: items.length,
    summaryText,
    hasFailure,
  };
}

export function shouldExpandByDefault(
  expansion: ToolExpansionMode,
  status: ToolSemanticStatus | 'request' | 'summary',
  hasRichMedia: boolean,
): boolean {
  if (expansion === 'all') return true;
  if (expansion === 'none') return false;
  return status === 'failed' || status === 'waiting' || hasRichMedia;
}
