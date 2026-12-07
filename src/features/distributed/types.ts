export type HostApiDomain = 'app' | 'device' | 'android';

export type HostApiTier = 'l0_sandbox' | 'l1_system' | 'l2_root';

export interface HostApiParamSpec {
  name: string;
  type: string;
  required: boolean;
  description: string;
  defaultValue?: unknown;
}

export interface HostApiCatalogEntry {
  id: string;
  domain: HostApiDomain;
  category: string;
  title: string;
  summary: string;
  tier: HostApiTier;
  platforms: string[];
  permissions: string[];
  params: HostApiParamSpec[];
  returnsSchema: unknown;
  jsExample: string;
  cliExample: string;
}

export interface HostApiCallRequest {
  method: string;
  params?: unknown;
  callerPlugin?: string;
}

export interface HostApiError {
  code: string;
  message: string;
}

export interface HostApiCallResponse {
  ok: boolean;
  data?: unknown;
  error?: HostApiError;
  durationMs: number;
}

export type AndroidTakeoverTarget =
  | 'accessibility'
  | 'notification_listener'
  | 'root_manager';

export interface ServiceConnectionStatus {
  enabled: boolean;
  connected: boolean;
  error?: string;
}

export interface ShizukuTakeoverStatus {
  installed?: boolean;
  versionName?: string | null;
  daemonRunning?: boolean;
  bridgePath?: string | null;
  available?: boolean;
  running?: boolean;
  authorized?: boolean;
  granted?: boolean;
  reason?: string | null;
}

export interface RootTakeoverStatus {
  isRoot: boolean;
}

export interface AndroidTakeoverStatus {
  supported?: boolean;
  platform?: string;
  notification?: boolean | null;
  notificationListener?: boolean | ServiceConnectionStatus | null;
  accessibility?: boolean | ServiceConnectionStatus | null;
  shizuku?: boolean | ShizukuTakeoverStatus | null;
  root?: boolean | RootTakeoverStatus | null;
  isRoot?: boolean | null;
}

export interface PluginPlaceholderSpec {
  placeholder: string;
  description: string;
}

export interface PluginParameterSpec {
  name: string;
  type: string;
  required: boolean;
  description: string;
  default?: unknown;
}

export interface PluginInvocationCommand {
  commandIdentifier: string;
  description: string;
  example: string;
  parameters?: PluginParameterSpec[];
}

export interface InstalledPluginSummary {
  name: string;
  displayName: string;
  version: string;
  description: string;
  author: string;
  pluginType: 'synchronous' | 'asynchronous' | 'static' | string;
  runtimeKind: string;
  protocol: string;
  source: 'builtin' | 'user';
  enabled: boolean;
  publishable: boolean;
  unavailableReason?: string;
  placeholders: PluginPlaceholderSpec[];
  commands: PluginInvocationCommand[];
  permissions: string[];
  configSchema: Record<string, unknown>;
  configValues: Record<string, unknown>;
  editable: boolean;
  vcpPrompt?: string;
  manifestJson?: string;
  /** Legacy compatibility hint if backend/test fixture passes requiresRoot */
  requiresRoot?: boolean;
}

export interface PluginSourceFiles {
  manifestJson: string;
  scriptFilename: string;
  scriptContent: string;
  configValues: Record<string, unknown>;
}

export interface UpsertUserPluginRequest {
  manifestJson: string;
  scriptFilename: string;
  scriptContent: string;
  configValues: Record<string, unknown>;
}

export interface ToolConfigStatus {
  state: 'uninitialized' | 'ready' | 'recovered_disabled' | 'persistence_error';
  message?: string | null;
}

export interface FoldBlock {
  threshold: number;
  desc: string;
  content: string;
}

export interface ConfigSchemaFieldMeta {
  key: string;
  type: 'string' | 'number' | 'integer' | 'boolean' | 'json';
  description: string;
  defaultValue?: unknown;
  secret?: boolean;
}

interface RawToolCandidate extends Partial<InstalledPluginSummary> {
  display_name?: string;
  category?: 'oneshot' | 'interactive' | 'streaming' | string;
  placeholder?: string;
  requires_root?: boolean;
}

function isPlainRecord(val: unknown): val is Record<string, unknown> {
  return Boolean(val) && typeof val === 'object' && !Array.isArray(val);
}

export function normalizePluginCatalog(raw: unknown): InstalledPluginSummary[] {
  if (!Array.isArray(raw)) {
    throw new Error('工具目录格式无效');
  }

  const plugins = raw.map((entry): InstalledPluginSummary => {
    if (!isPlainRecord(entry) || typeof entry.name !== 'string' || !entry.name.trim()) {
      throw new Error('工具目录包含无效条目');
    }
    const pluginName = entry.name.trim();
    const candidate = entry as RawToolCandidate;
    const rawPlaceholders = Array.isArray(candidate.placeholders)
      ? candidate.placeholders.filter(
          (item): item is PluginPlaceholderSpec =>
            isPlainRecord(item) && typeof item.placeholder === 'string' && item.placeholder.trim().length > 0,
        )
      : candidate.placeholder
        ? [{ placeholder: candidate.placeholder, description: candidate.description || '' }]
        : [];

    const rawCommands = Array.isArray(candidate.commands)
      ? candidate.commands
          .filter(
            (cmd): cmd is PluginInvocationCommand =>
              isPlainRecord(cmd) && typeof cmd.commandIdentifier === 'string',
          )
          .map((cmd) => ({
            commandIdentifier: cmd.commandIdentifier,
            description: typeof cmd.description === 'string' ? cmd.description : '',
            example: typeof cmd.example === 'string' ? cmd.example : '',
            parameters: Array.isArray(cmd.parameters) ? cmd.parameters : [],
          }))
      : [];

    const legacyCategory = candidate.category;
    const pluginType =
      typeof candidate.pluginType === 'string' && candidate.pluginType.trim()
        ? candidate.pluginType
        : legacyCategory === 'streaming'
          ? 'static'
          : legacyCategory === 'interactive'
            ? 'asynchronous'
            : 'synchronous';

    const source: 'builtin' | 'user' = candidate.source === 'user' ? 'user' : 'builtin';
    const permissions = Array.isArray(candidate.permissions)
      ? candidate.permissions.filter((p): p is string => typeof p === 'string')
      : [];
    const requiresRoot =
      candidate.requiresRoot === true ||
      candidate.requires_root === true ||
      permissions.some((p) => p.startsWith('android.root'));

    const displayName =
      (typeof candidate.displayName === 'string' && candidate.displayName.trim()) ||
      (typeof candidate.display_name === 'string' && candidate.display_name.trim()) ||
      pluginName;
    const description = typeof candidate.description === 'string' ? candidate.description : '';

    let vcpPrompt =
      typeof candidate.vcpPrompt === 'string' && candidate.vcpPrompt.trim()
        ? candidate.vcpPrompt
        : undefined;
    if (!vcpPrompt && (pluginType !== 'static' || rawCommands.length > 0)) {
      const blocks: string[] = [`### 工具: ${displayName} (\`${pluginName}\`)`];
      if (description.trim()) {
        blocks.push(description.trim());
      }
      for (const cmd of rawCommands) {
        if (cmd.description.trim()) {
          blocks.push(cmd.description.trim());
        }
        if (cmd.example.trim()) {
          blocks.push(`示例:\n${cmd.example.trim()}`);
        }
      }
      if (rawCommands.length === 0 && pluginType !== 'static') {
        blocks.push(
          `调用示例:\n<<<[TOOL_REQUEST]>>>\ntool_name:「始」${pluginName}「末」\n<<<[END_TOOL_REQUEST]>>>`,
        );
      }
      vcpPrompt = blocks.join('\n\n');
    }

    const manifestJson =
      typeof candidate.manifestJson === 'string' && candidate.manifestJson.trim()
        ? candidate.manifestJson
        : undefined;

    return {
      name: pluginName,
      displayName,
      version: typeof candidate.version === 'string' && candidate.version.trim() ? candidate.version : '1.0.0',
      description,
      author: typeof candidate.author === 'string' && candidate.author.trim() ? candidate.author : 'VCP',
      pluginType,
      runtimeKind:
        typeof candidate.runtimeKind === 'string' && candidate.runtimeKind.trim()
          ? candidate.runtimeKind
          : 'builtin',
      protocol:
        typeof candidate.protocol === 'string' && candidate.protocol.trim()
          ? candidate.protocol
          : 'direct',
      source,
      enabled: candidate.enabled === true,
      publishable: candidate.publishable !== false,
      unavailableReason:
        typeof candidate.unavailableReason === 'string' && candidate.unavailableReason.trim()
          ? candidate.unavailableReason
          : undefined,
      placeholders: rawPlaceholders,
      commands: rawCommands,
      permissions,
      configSchema: isPlainRecord(candidate.configSchema) ? candidate.configSchema : {},
      configValues: isPlainRecord(candidate.configValues) ? candidate.configValues : {},
      editable: candidate.editable === true || source === 'user',
      vcpPrompt,
      manifestJson,
      requiresRoot,
    };
  });

  return plugins.sort((left, right) => {
    if (left.source !== right.source) {
      return left.source === 'builtin' ? -1 : 1;
    }
    return left.name.localeCompare(right.name, 'en');
  });
}

export function normalizeToolConfigStatus(raw: unknown): ToolConfigStatus {
  if (!isPlainRecord(raw)) {
    throw new Error('工具授权状态格式无效');
  }
  const state = raw.state;
  if (
    typeof state !== 'string' ||
    !['uninitialized', 'ready', 'recovered_disabled', 'persistence_error'].includes(state)
  ) {
    throw new Error('工具授权状态值无效');
  }
  return {
    state: state as ToolConfigStatus['state'],
    message: typeof raw.message === 'string' ? raw.message : null,
  };
}

export function parseFoldBlocks(raw: string): FoldBlock[] {
  if (!raw.includes('[===vcp_fold:')) return [];

  const blockRegex =
    /\[===vcp_fold:\s*([\d.]+)(?:\s*::desc:\s*([^\]]+))?===\]\n?([\s\S]*?)(?=\n?\[===vcp_fold:|$)/g;
  const blocks: FoldBlock[] = [];
  let match: RegExpExecArray | null;

  while ((match = blockRegex.exec(raw)) !== null) {
    const threshold = parseFloat(match[1]);
    const rawDesc = match[2] || '';
    const content = match[3].trim();
    const desc = rawDesc.trim() || `层级 ${threshold}`;
    blocks.push({ threshold, desc, content });
  }

  return blocks;
}

export function extractConfigSchemaFields(
  schema: Record<string, unknown>,
): ConfigSchemaFieldMeta[] {
  const source =
    isPlainRecord(schema.properties) && Object.keys(schema.properties).length > 0
      ? (schema.properties as Record<string, unknown>)
      : schema;

  return Object.entries(source).map(([key, spec]) => {
    if (!isPlainRecord(spec)) {
      const inferredType =
        typeof spec === 'boolean'
          ? 'boolean'
          : typeof spec === 'number'
            ? 'number'
            : 'string';
      return {
        key,
        type: inferredType,
        description: '',
        defaultValue: spec,
      };
    }

    const rawType = typeof spec.type === 'string' ? spec.type.toLowerCase() : 'string';
    const normalizedType: ConfigSchemaFieldMeta['type'] =
      rawType === 'boolean'
        ? 'boolean'
        : rawType === 'integer'
          ? 'integer'
          : rawType === 'number'
            ? 'number'
            : rawType === 'object' || rawType === 'array'
              ? 'json'
              : 'string';

    return {
      key,
      type: normalizedType,
      description: typeof spec.description === 'string' ? spec.description : '',
      defaultValue: spec.default,
      secret: spec.secret === true || /key|token|secret|password/i.test(key),
    };
  });
}

function placeholderForParamType(typeName: string): unknown {
  const lowered = typeName.toLowerCase();
  if (lowered.includes('bool')) return false;
  if (lowered.includes('int') || lowered.includes('num') || lowered.includes('float') || lowered.includes('u64')) {
    return 0;
  }
  if (lowered.includes('array') || lowered.endsWith('[]')) return [];
  if (lowered.includes('object') || lowered.includes('map') || lowered.includes('json')) return {};
  return '';
}

export function buildDefaultPluginArgsJson(
  plugin: InstalledPluginSummary,
  commandIndex = 0,
): string {
  const cmd = plugin.commands[commandIndex];
  if (!cmd) {
    return '{}';
  }
  const obj: Record<string, unknown> = {};
  if (plugin.commands.length > 1 || cmd.commandIdentifier) {
    obj.command = cmd.commandIdentifier;
  }
  for (const param of cmd.parameters || []) {
    if (param.default !== undefined) {
      obj[param.name] = param.default;
    } else if (param.required) {
      obj[param.name] = placeholderForParamType(param.type);
    }
  }
  return JSON.stringify(obj, null, 2);
}

export function buildDefaultApiParamsJson(entry: HostApiCatalogEntry): string {
  if (!entry.params || entry.params.length === 0) {
    return '{}';
  }
  const obj: Record<string, unknown> = {};
  for (const param of entry.params) {
    if (param.defaultValue !== undefined) {
      obj[param.name] = param.defaultValue;
    } else if (param.required) {
      obj[param.name] = placeholderForParamType(param.type);
    }
  }
  return JSON.stringify(obj, null, 2);
}

export interface PluginStarterTemplate {
  id: 'js_sync_tool' | 'js_static_placeholder' | 'proot_stdio_tool';
  label: string;
  badge: string;
  androidOnly?: boolean;
  summary: string;
  scriptFilename: string;
  manifestJson: string;
  scriptContent: string;
}

export const PLUGIN_STARTER_TEMPLATES: PluginStarterTemplate[] = [
  {
    id: 'js_sync_tool',
    label: 'JS 同步工具插件',
    badge: 'QUICKJS · DIRECT',
    summary: '在嵌入式 JS 沙箱中通过 await vcp.call(...) 组合宿主业务与设备 API。',
    scriptFilename: 'index.js',
    manifestJson: JSON.stringify(
      {
        manifestVersion: '1.0.0',
        name: 'DeviceQuickInspect',
        version: '1.0.0',
        displayName: '设备快速巡检',
        description: '组合电池与网络状态 API，向模型或远端节点返回结构化设备快照。',
        author: 'User',
        pluginType: 'synchronous',
        entryPoint: {
          type: 'js',
          command: 'index.js',
        },
        communication: {
          protocol: 'direct',
          timeout: 15000,
        },
        permissions: ['device.battery.get', 'device.network.get'],
        configSchema: {
          includeNetwork: {
            type: 'boolean',
            default: true,
            description: '是否附带实时网络状态',
          },
        },
        capabilities: {
          systemPromptPlaceholders: [],
          invocationCommands: [
            {
              commandIdentifier: 'inspect',
              description: '读取本机电池与网络巡检摘要',
              example: '{"command":"inspect","tag":"check"}',
              parameters: [
                {
                  name: 'tag',
                  type: 'string',
                  required: false,
                  description: '巡检上下文标签',
                  default: 'manual',
                },
              ],
            },
          ],
        },
      },
      null,
      2,
    ),
    scriptContent: `// JS 同步工具插件入口：接收调用参数 args 与宿主配置 vcp.config
async function execute(args) {
  const battery = await vcp.call("device.battery.get", {});
  const includeNet = vcp.config?.includeNetwork !== false;
  const network = includeNet
    ? await vcp.call("device.network.get", {})
    : null;

  return {
    tag: args?.tag ?? "manual",
    timestamp: new Date().toISOString(),
    battery,
    network,
  };
}

if (typeof module !== "undefined") {
  module.exports = { execute };
}
`,
  },
  {
    id: 'js_static_placeholder',
    label: 'JS 静态占位符遥测插件',
    badge: 'STATIC · VCP_FOLD',
    summary: '周期性执行 poll() 生成带 [===vcp_fold] 多级折叠协议的系统提示词占位符宏。',
    scriptFilename: 'index.js',
    manifestJson: JSON.stringify(
      {
        manifestVersion: '1.0.0',
        name: 'FoldedDeviceTelemetry',
        version: '1.0.0',
        displayName: '多级折叠设备遥测',
        description: '定期刷新本机状态占位符宏，支持按上下文相关度自动切换折叠粒度。',
        author: 'User',
        pluginType: 'static',
        entryPoint: {
          type: 'js',
          command: 'index.js',
        },
        communication: {
          protocol: 'direct',
          timeout: 10000,
          pollIntervalSecs: 30,
        },
        permissions: ['device.battery.get', 'device.info.get'],
        capabilities: {
          systemPromptPlaceholders: [
            {
              placeholder: '{{CustomMobileTelemetry}}',
              description: '注入多级折叠的本机电池与系统概览',
            },
          ],
          invocationCommands: [],
        },
      },
      null,
      2,
    ),
    scriptContent: `// JS 静态占位符入口：poll() 返回字符串，支持 [===vcp_fold] 多级折叠协议
async function poll() {
  const battery = await vcp.call("device.battery.get", {});
  const level = battery?.level != null ? \`\${battery.level}%\` : "N/A";
  const status = battery?.status ?? "unknown";

  return [
    "[===vcp_fold: 0.0 ::desc: 极简状态===]",
    \`设备电量 \${level} (\${status})\`,
    "[===vcp_fold: 0.6 ::desc: 详细遥测===]",
    JSON.stringify({ battery, sampledAt: new Date().toISOString() }, null, 2),
  ].join("\\n");
}

if (typeof module !== "undefined") {
  module.exports = { poll };
}
`,
  },
  {
    id: 'proot_stdio_tool',
    label: 'Android PRoot Python/Shell stdio 插件',
    badge: 'ANDROID · STDIO',
    androidOnly: true,
    summary: '在 Android 本地 PRoot 容器中通过标准输入/输出 JSON 协议运行 Python 或 Shell 脚本。',
    scriptFilename: 'main.py',
    manifestJson: JSON.stringify(
      {
        manifestVersion: '1.0.0',
        name: 'ProotPythonWorker',
        version: '1.0.0',
        displayName: 'PRoot Python 计算节点',
        description: '基于 Android PRoot 容器的 VCP 标准 stdio 插件，从 stdin 读取 JSON 并输出结构化结果。',
        author: 'User',
        pluginType: 'synchronous',
        entryPoint: {
          type: 'python',
          command: 'python3 main.py',
        },
        communication: {
          protocol: 'stdio',
          timeout: 30000,
        },
        permissions: [],
        capabilities: {
          systemPromptPlaceholders: [],
          invocationCommands: [
            {
              commandIdentifier: 'eval_stats',
              description: '在本地 Python 环境中计算数值序列统计摘要',
              example: '{"command":"eval_stats","values":[12,18,24,30]}',
              parameters: [
                {
                  name: 'values',
                  type: 'array',
                  required: true,
                  description: '待统计的数值列表',
                  default: [12, 18, 24, 30],
                },
              ],
            },
          ],
        },
      },
      null,
      2,
    ),
    scriptContent: `#!/usr/bin/env python3
import json
import sys


def main() -> None:
    raw = sys.stdin.read().strip()
    payload = json.loads(raw) if raw else {}
    raw_values = payload.get("values", [])
    if isinstance(raw_values, str):
        raw_values = json.loads(raw_values)

    nums = [float(x) for x in raw_values]
    count = len(nums)
    summary = {
        "count": count,
        "sum": sum(nums) if count else 0.0,
        "mean": (sum(nums) / count) if count else 0.0,
    }
    sys.stdout.write(
        json.dumps({"status": "success", "result": summary}, ensure_ascii=False)
    )


if __name__ == "__main__":
    main()
`,
  },
];
