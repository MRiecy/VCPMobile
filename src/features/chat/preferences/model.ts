export const CHAT_PRESENTATION_MODES = ['bubble', 'panel', 'immersive'] as const;
export type ChatPresentationMode = (typeof CHAT_PRESENTATION_MODES)[number];

export interface ChatPresentationOption {
  value: ChatPresentationMode;
  label: string;
  title: string;
  description: string;
}

export const CHAT_PRESENTATION_OPTIONS: readonly ChatPresentationOption[] = [
  { value: 'bubble', label: '气泡', title: '气泡模式', description: '保留左右气泡、头像与紧凑内容宽度。' },
  { value: 'panel', label: '统一', title: '统一模式', description: '消息共用连续全宽表面，以细分隔线区分。' },
  { value: 'immersive', label: '刊物', title: '刊物模式', description: '隐藏头像，使用居中的长文阅读宽度。' },
];

export const TOOL_PRESENTATION_STYLES = ['inline', 'process', 'grouped', 'legacy'] as const;
export type ToolPresentationStyle = (typeof TOOL_PRESENTATION_STYLES)[number];

export interface ToolPresentationOption {
  value: ToolPresentationStyle;
  label: string;
  title: string;
  description: string;
}

export const TOOL_PRESENTATION_OPTIONS: readonly ToolPresentationOption[] = [
  { value: 'inline', label: '极简', title: '极简行', description: '单行合并请求与结果，同类连续调用自动归组。' },
  { value: 'process', label: '过程', title: '过程折叠', description: '回复完成后将整轮工具调用收为一条总栏，保留最终回答。' },
  { value: 'grouped', label: '面板', title: '列表面板', description: '保留独立请求与结果行，将连续工具收入细线面板。' },
  { value: 'legacy', label: '卡片', title: '经典卡片', description: '保留原有彩色工具请求与结果卡片样式。' },
];

export const TOOL_EXPANSION_MODES = ['attention', 'none', 'all'] as const;
export type ToolExpansionMode = (typeof TOOL_EXPANSION_MODES)[number];

export interface ToolExpansionOption {
  value: ToolExpansionMode;
  label: string;
  title: string;
  description: string;
}

export const TOOL_EXPANSION_OPTIONS: readonly ToolExpansionOption[] = [
  { value: 'attention', label: '异常', title: '失败与媒体', description: '常规调用默认收起；失败、待确认或含图片媒体时自动展开。' },
  { value: 'none', label: '收起', title: '全部收起', description: '所有工具调用默认收起，收起时仍显示状态与媒体入口。' },
  { value: 'all', label: '展开', title: '全部展开', description: '默认展开所有工具请求、结果与分组详情。' },
];

export interface ChatPreferences {
  readonly presentationMode: ChatPresentationMode;
  readonly smoothStreamingEnabled: boolean;
  readonly messageHapticsEnabled: boolean;
  readonly toolPresentation: ToolPresentationStyle;
  readonly toolExpansion: ToolExpansionMode;
}

export const CHAT_PREFERENCE_DEFAULTS: ChatPreferences = {
  presentationMode: 'bubble',
  smoothStreamingEnabled: false,
  messageHapticsEnabled: true,
  toolPresentation: 'inline',
  toolExpansion: 'attention',
};

export interface PresentationChangeResult {
  ok: boolean;
  changed: boolean;
  mode: ChatPresentationMode;
  error?: string;
}

export interface ToolPresentationChangeResult {
  ok: boolean;
  changed: boolean;
  style: ToolPresentationStyle;
  error?: string;
}

export interface ToolExpansionChangeResult {
  ok: boolean;
  changed: boolean;
  mode: ToolExpansionMode;
  error?: string;
}

export interface BooleanPreferenceChangeResult {
  ok: boolean;
  changed: boolean;
  enabled: boolean;
  error?: string;
}

export function normalizeChatPresentationMode(value: unknown): ChatPresentationMode {
  return CHAT_PRESENTATION_MODES.includes(value as ChatPresentationMode)
    ? value as ChatPresentationMode
    : CHAT_PREFERENCE_DEFAULTS.presentationMode;
}

export function normalizeToolPresentationStyle(value: unknown): ToolPresentationStyle {
  return TOOL_PRESENTATION_STYLES.includes(value as ToolPresentationStyle)
    ? value as ToolPresentationStyle
    : CHAT_PREFERENCE_DEFAULTS.toolPresentation;
}

export function normalizeToolExpansionMode(value: unknown): ToolExpansionMode {
  return TOOL_EXPANSION_MODES.includes(value as ToolExpansionMode)
    ? value as ToolExpansionMode
    : CHAT_PREFERENCE_DEFAULTS.toolExpansion;
}

export function normalizeChatBoolean(raw: string | null, fallback: boolean): boolean {
  return raw === 'true' ? true : raw === 'false' ? false : fallback;
}

/** JSON 导入只接受合法枚举/真实布尔值；localStorage 的字符串解码仍归 storage。 */
export function normalizeChatPreferencePatch(value: unknown): Partial<ChatPreferences> {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    return { ...CHAT_PREFERENCE_DEFAULTS };
  }
  const source = value as Record<string, unknown>;
  const patch: { -readonly [K in keyof ChatPreferences]?: ChatPreferences[K] } = {};
  for (const key of Object.keys(CHAT_PREFERENCE_DEFAULTS) as (keyof ChatPreferences)[]) {
    if (!Object.prototype.hasOwnProperty.call(source, key)) continue;
    if (key === 'presentationMode') {
      patch.presentationMode = normalizeChatPresentationMode(source[key]);
    } else if (key === 'toolPresentation') {
      patch.toolPresentation = normalizeToolPresentationStyle(source[key]);
    } else if (key === 'toolExpansion') {
      patch.toolExpansion = normalizeToolExpansionMode(source[key]);
    } else {
      const candidate = source[key];
      patch[key] = typeof candidate === 'boolean' ? candidate : CHAT_PREFERENCE_DEFAULTS[key];
    }
  }
  return patch;
}
