<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { useNotificationStore } from '../../../core/stores/notification';
import { isAndroid, isIOS } from '../../../core/utils/platform';
import {
  buildDefaultPluginArgsJson,
  extractConfigSchemaFields,
  type ConfigSchemaFieldMeta,
  type FoldBlock,
  type InstalledPluginSummary,
  type ToolConfigStatus,
} from '../types';

const props = defineProps<{
  plugins: InstalledPluginSummary[];
  catalogLoading: boolean;
  catalogError: string;
  toolConfigStatus: ToolConfigStatus | null;
  toolConfigStatusLoading: boolean;
  toolConfigStatusError: string;
  authorizationMutationPending: boolean;
  mutationToolId: string | null;
  authorizationSwitchesDisabled: boolean;
  authorizationSwitchesDimmed: boolean;
  pluginLoading: Record<string, boolean>;
  pluginData: Record<string, string>;
  pluginFoldBlocks: Record<string, FoldBlock[]>;
  selectedFoldBlockIdx: Record<string, number>;
  isRootGranted: boolean | null;
}>();

const emit = defineEmits<{
  retryCatalog: [];
  toggleEnabled: [plugin: InstalledPluginSummary];
  executeTool: [plugin: InstalledPluginSummary, args?: unknown];
  selectFoldTab: [pluginName: string, index: number];
  createPlugin: [];
  editPlugin: [pluginName: string];
  pluginDeleted: [pluginName: string];
  pluginConfigUpdated: [pluginName: string];
  openApiReference: [];
  checkRoot: [];
  openRootManager: [];
  copy: [text: string, title?: string];
}>();

const notificationStore = useNotificationStore();

const searchQuery = ref('');
const expandedPluginName = ref<string | null>(null);
const selectedCommandIdx = reactive<Record<string, number>>({});
const debugArgsDraft = reactive<Record<string, string>>({});
const debugArgsError = reactive<Record<string, string>>({});
const configDrafts = reactive<Record<string, Record<string, unknown>>>({});
const configSaving = reactive<Record<string, boolean>>({});
const pendingDeleteName = ref<string | null>(null);
const deletingName = ref<string | null>(null);
const showPromptPreview = reactive<Record<string, boolean>>({});
const showManifestPreview = reactive<Record<string, boolean>>({});

const vcpMacroFor = (plugin: InstalledPluginSummary): string => `{{VCP${plugin.name}}}`;

const showToolConfigBanner = computed(
  () =>
    (props.toolConfigStatusLoading && props.toolConfigStatus === null) ||
    Boolean(props.toolConfigStatusError) ||
    props.toolConfigStatus?.state === 'uninitialized' ||
    props.toolConfigStatus?.state === 'recovered_disabled' ||
    props.toolConfigStatus?.state === 'persistence_error',
);

const showToolConfigLoading = computed(
  () => props.toolConfigStatusLoading && props.toolConfigStatus === null,
);

const onlyBuiltinCliPresent = computed(
  () =>
    !props.catalogLoading &&
    !props.catalogError &&
    !searchQuery.value.trim() &&
    props.plugins.length > 0 &&
    props.plugins.every((item) => item.source === 'builtin'),
);

const filteredPlugins = computed(() => {
  const query = searchQuery.value.trim().toLowerCase();
  if (!query) return props.plugins;
  return props.plugins.filter(
    (p) =>
      p.name.toLowerCase().includes(query) ||
      p.displayName.toLowerCase().includes(query) ||
      p.description.toLowerCase().includes(query) ||
      p.runtimeKind.toLowerCase().includes(query) ||
      p.placeholders.some((ph) => ph.placeholder.toLowerCase().includes(query)),
  );
});

const ensurePluginDraftsInitialized = (plugin: InstalledPluginSummary) => {
  if (selectedCommandIdx[plugin.name] === undefined) {
    selectedCommandIdx[plugin.name] = 0;
  }
  if (debugArgsDraft[plugin.name] === undefined) {
    debugArgsDraft[plugin.name] = buildDefaultPluginArgsJson(
      plugin,
      selectedCommandIdx[plugin.name] || 0,
    );
  }
  const fields = extractConfigSchemaFields(plugin.configSchema);
  if (fields.length > 0 && !configDrafts[plugin.name]) {
    const draft: Record<string, unknown> = {};
    for (const field of fields) {
      const existing = plugin.configValues[field.key];
      if (existing !== undefined) {
        draft[field.key] =
          field.type === 'json' && typeof existing === 'object'
            ? JSON.stringify(existing, null, 2)
            : existing;
      } else if (field.defaultValue !== undefined) {
        draft[field.key] =
          field.type === 'json' && typeof field.defaultValue === 'object'
            ? JSON.stringify(field.defaultValue, null, 2)
            : field.defaultValue;
      } else {
        draft[field.key] = field.type === 'boolean' ? false : '';
      }
    }
    configDrafts[plugin.name] = draft;
  }
};

const togglePluginDetails = (plugin: InstalledPluginSummary) => {
  if (expandedPluginName.value === plugin.name) {
    expandedPluginName.value = null;
    pendingDeleteName.value = null;
    return;
  }
  ensurePluginDraftsInitialized(plugin);
  pendingDeleteName.value = null;
  expandedPluginName.value = plugin.name;
};

const selectCommandForDebug = (plugin: InstalledPluginSummary, idx: number) => {
  selectedCommandIdx[plugin.name] = idx;
  debugArgsDraft[plugin.name] = buildDefaultPluginArgsJson(plugin, idx);
  debugArgsError[plugin.name] = '';
};

const schemaFieldsFor = (plugin: InstalledPluginSummary): ConfigSchemaFieldMeta[] =>
  extractConfigSchemaFields(plugin.configSchema);

const handleSavePluginConfig = async (plugin: InstalledPluginSummary) => {
  const draft = configDrafts[plugin.name];
  if (!draft || configSaving[plugin.name]) return;

  const fields = schemaFieldsFor(plugin);
  const normalizedValues: Record<string, unknown> = {};
  for (const field of fields) {
    const rawVal = draft[field.key];
    if (field.type === 'boolean') {
      normalizedValues[field.key] = Boolean(rawVal);
    } else if (field.type === 'integer') {
      const num = Number.parseInt(String(rawVal ?? '0'), 10);
      if (Number.isNaN(num)) {
        notificationStore.addNotification({
          type: 'warning',
          title: '配置格式无效',
          message: `字段 ${field.key} 需要整数值。`,
          toastOnly: true,
        });
        return;
      }
      normalizedValues[field.key] = num;
    } else if (field.type === 'number') {
      const num = Number(rawVal ?? 0);
      if (Number.isNaN(num)) {
        notificationStore.addNotification({
          type: 'warning',
          title: '配置格式无效',
          message: `字段 ${field.key} 需要数值。`,
          toastOnly: true,
        });
        return;
      }
      normalizedValues[field.key] = num;
    } else if (field.type === 'json') {
      try {
        normalizedValues[field.key] =
          typeof rawVal === 'string' && rawVal.trim() ? JSON.parse(rawVal) : {};
      } catch {
        notificationStore.addNotification({
          type: 'warning',
          title: '配置 JSON 无效',
          message: `字段 ${field.key} 不是合法 JSON。`,
          toastOnly: true,
        });
        return;
      }
    } else {
      normalizedValues[field.key] = String(rawVal ?? '');
    }
  }

  configSaving[plugin.name] = true;
  try {
    await invoke('update_plugin_config', {
      name: plugin.name,
      configValues: normalizedValues,
    });
    notificationStore.addNotification({
      type: 'success',
      title: '插件配置已保存',
      message: `${plugin.displayName} 配置已持久化。`,
      toastOnly: true,
    });
    emit('pluginConfigUpdated', plugin.name);
  } catch (e: unknown) {
    notificationStore.addNotification({
      type: 'error',
      title: '保存插件配置失败',
      message: String(e),
      toastOnly: true,
    });
  } finally {
    configSaving[plugin.name] = false;
  }
};

const handleConfirmDelete = async (plugin: InstalledPluginSummary) => {
  if (deletingName.value) return;
  deletingName.value = plugin.name;
  try {
    await invoke('delete_user_plugin', { name: plugin.name });
    notificationStore.addNotification({
      type: 'success',
      title: '插件已卸载',
      message: `${plugin.displayName} (${plugin.name}) 已从本地移除。`,
      toastOnly: true,
    });
    pendingDeleteName.value = null;
    if (expandedPluginName.value === plugin.name) {
      expandedPluginName.value = null;
    }
    emit('pluginDeleted', plugin.name);
  } catch (e: unknown) {
    notificationStore.addNotification({
      type: 'error',
      title: '删除插件失败',
      message: String(e),
      toastOnly: true,
    });
  } finally {
    deletingName.value = null;
  }
};

const handleExecuteDebug = (plugin: InstalledPluginSummary) => {
  debugArgsError[plugin.name] = '';
  if (plugin.pluginType === 'static' && plugin.commands.length === 0) {
    emit('executeTool', plugin);
    return;
  }
  const rawJson = (debugArgsDraft[plugin.name] ?? '').trim();
  if (!rawJson || rawJson === '{}') {
    emit('executeTool', plugin, rawJson === '{}' ? {} : undefined);
    return;
  }
  try {
    const parsed = JSON.parse(rawJson);
    emit('executeTool', plugin, parsed);
  } catch (e: unknown) {
    debugArgsError[plugin.name] =
      e instanceof Error ? `JSON 参数解析失败: ${e.message}` : 'JSON 参数格式错误';
  }
};

const emptyOutputHint = (plugin: InstalledPluginSummary): string => {
  if (plugin.pluginType === 'static') {
    return plugin.enabled ? '尚未读取样本' : '授权后可读取样本';
  }
  return plugin.enabled ? '点击“执行调试”在本地沙箱运行插件' : '授权后可读取样本与执行调试';
};

watch(
  () => props.plugins,
  (list) => {
    if (expandedPluginName.value) {
      const current = list.find((item) => item.name === expandedPluginName.value);
      if (current) {
        ensurePluginDraftsInitialized(current);
      }
    }
  },
);
</script>

<template>
  <div class="flex flex-col flex-1 min-h-0">
    <!-- Top Action Toolbar -->
    <div class="px-4 py-2.5 shrink-0 border-b border-black/5 dark:border-white/5 flex items-center gap-2">
      <div class="relative flex-1 min-w-0">
        <input
          v-model="searchQuery"
          type="text"
          placeholder="搜索插件 ID、名称或占位符"
          class="w-full h-9 bg-black/5 dark:bg-white/5 border border-black/10 dark:border-white/10 rounded-lg px-3 pr-12 text-xs text-primary-text placeholder-opacity-40 focus:outline-none focus:border-[var(--highlight-text)]/50 font-sans"
        />
        <button
          v-if="searchQuery"
          type="button"
          aria-label="清除工具搜索"
          class="absolute right-2.5 top-1/2 -translate-y-1/2 opacity-45 hover:opacity-80 text-[9px] uppercase font-mono font-bold tracking-wider px-1 py-0.5 transition-opacity"
          @click="searchQuery = ''"
        >
          Clear
        </button>
      </div>

      <button
        type="button"
        data-plugin-create
        class="h-9 px-3 shrink-0 rounded-lg text-white text-[11px] font-bold transition-opacity hover:opacity-90"
        style="background-color: var(--highlight-text)"
        @click="emit('createPlugin')"
      >
        + 新建插件
      </button>

      <button
        type="button"
        data-tool-catalog-retry
        class="h-9 px-2.5 shrink-0 rounded-lg border border-black/10 dark:border-white/10 bg-black/3 dark:bg-white/3 text-[11px] font-bold text-primary-text/80 hover:bg-black/6 dark:hover:bg-white/6 transition-colors disabled:opacity-35"
        :disabled="props.catalogLoading || props.authorizationMutationPending"
        @click="emit('retryCatalog')"
      >
        {{ props.catalogLoading ? '扫描中' : '刷新' }}
      </button>
    </div>

    <!-- Error / Recovery Alerts -->
    <div
      v-if="props.catalogError"
      data-tool-catalog-error
      role="alert"
      class="mx-4 mt-2 shrink-0 border-l-2 border-red-500 pl-2 text-[10px] text-red-500"
    >
      {{ props.catalogError }}
    </div>
    <div
      v-if="showToolConfigBanner"
      data-tool-config-status
      :role="showToolConfigLoading ? 'status' : 'alert'"
      class="mx-4 mt-2 shrink-0 border-l-2 border-amber-500 pl-2 text-[10px] leading-relaxed opacity-75"
    >
      {{
        showToolConfigLoading
          ? '正在读取授权策略；目录可独立浏览。'
          : props.toolConfigStatusError ||
            (props.toolConfigStatus?.state === 'uninitialized'
              ? '授权策略仍在加载；当前仅可浏览目录。'
              : '授权策略已安全恢复为全关，请逐项重新确认。')
      }}
    </div>

    <!-- Scrollable Linear Plugin List -->
    <div
      class="flex-1 min-h-0 overflow-y-auto no-rubber-band px-4 py-2.5 pb-[calc(var(--vcp-safe-bottom,48px)+16px)] space-y-1.5"
    >
      <!-- Minimalist Authoring Guidance when only official builtin plugin exists -->
      <div
        v-if="onlyBuiltinCliPresent"
        class="border-l-2 border-blue-500/60 bg-black/2 dark:bg-white/2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 rounded-lg px-3 py-2.5 flex flex-col gap-1.5"
      >
        <div class="flex items-center justify-between gap-2">
          <span class="text-[11px] font-bold text-primary-text">可编程插件宿主工作台</span>
          <span class="text-[9px] font-mono opacity-45">QUICKJS · PROOT STDIO</span>
        </div>
        <p class="text-[10.5px] opacity-65 leading-relaxed">
          系统仅默认内置 <code class="font-mono">VCPMobileCLI</code> 基础包。你可点击“+ 新建插件”或查阅“API 手册”，使用 JS <code class="font-mono">await vcp.call(...)</code> 与 PRoot 脚本自由组装设备接管与业务插件。
        </p>
        <div class="flex items-center gap-3 pt-0.5 text-[10.5px] font-bold">
          <button
            type="button"
            class="text-[var(--highlight-text)] hover:underline"
            @click="emit('createPlugin')"
          >
            创建首个自定义插件 →
          </button>
          <button
            type="button"
            class="opacity-70 hover:opacity-100 hover:underline"
            @click="emit('openApiReference')"
          >
            查阅 Host API 手册 →
          </button>
        </div>
      </div>

      <p
        v-if="props.catalogLoading && props.plugins.length === 0"
        role="status"
        class="py-8 text-center text-[10px] font-mono opacity-45"
      >
        SCANNING LOCAL PLUGIN HOST…
      </p>
      <p
        v-else-if="!props.catalogError && filteredPlugins.length === 0"
        class="py-8 text-center text-[10px] opacity-45"
      >
        {{ searchQuery ? '没有匹配的插件' : '本机未安装任何插件' }}
      </p>

      <!-- Plugin Rows -->
      <div
        v-for="plugin in filteredPlugins"
        :key="plugin.name"
        :data-tool-row="plugin.name"
        class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 rounded-lg overflow-hidden transition-colors"
        :class="
          plugin.enabled
            ? 'border-l-blue-500 bg-blue-500/4'
            : expandedPluginName === plugin.name
              ? 'border-l-blue-500/50 bg-black/3 dark:bg-white/3'
              : 'border-l-transparent bg-black/2 dark:bg-white/2'
        "
      >
        <!-- Row Header -->
        <div class="px-3 py-2.5 flex items-center gap-2.5 select-none">
          <button
            type="button"
            :data-tool-details="plugin.name"
            :aria-expanded="expandedPluginName === plugin.name"
            :aria-controls="`distributed-tool-details-${plugin.name}`"
            class="flex min-w-0 flex-1 flex-col gap-0.5 text-left"
            @click="togglePluginDetails(plugin)"
          >
            <div class="flex items-center gap-1.5 flex-wrap min-w-0">
              <span class="text-xs font-bold text-primary-text truncate">
                {{ plugin.displayName }}
              </span>
              <span
                v-if="plugin.displayName !== plugin.name"
                class="text-[10px] font-mono opacity-55 truncate"
              >
                {{ plugin.name }}
              </span>
              <span class="px-1.5 py-0.2 rounded text-[8.5px] font-mono uppercase bg-black/6 dark:bg-white/8 opacity-75 shrink-0">
                {{ plugin.pluginType }}
              </span>
              <span class="px-1.5 py-0.2 rounded text-[8.5px] font-mono uppercase opacity-50 border border-black/10 dark:border-white/10 shrink-0">
                {{ plugin.runtimeKind }}
              </span>
              <span
                v-if="plugin.source === 'user'"
                class="px-1.5 py-0.2 rounded text-[8.5px] font-mono font-bold bg-blue-500/10 text-blue-600 dark:text-blue-400 border border-blue-500/20 shrink-0"
              >
                USER
              </span>
              <span
                v-if="plugin.unavailableReason"
                class="px-1.5 py-0.2 rounded text-[8.5px] font-mono font-bold bg-amber-500/10 text-amber-600 dark:text-amber-400 border border-amber-500/20 shrink-0"
              >
                UNAVAILABLE
              </span>
            </div>
            <span class="text-[10.5px] opacity-55 line-clamp-1">
              {{ plugin.description || '无描述' }}
            </span>
          </button>

          <div class="flex shrink-0 items-center gap-2">
            <button
              type="button"
              role="switch"
              :data-tool-switch="plugin.name"
              :aria-label="`${plugin.displayName} 分布式与本地授权`"
              :aria-checked="plugin.enabled"
              :aria-busy="props.mutationToolId === plugin.name"
              :disabled="props.authorizationSwitchesDisabled"
              class="w-9 h-5 rounded-full p-0.5 transition-colors duration-200 flex items-center shrink-0 disabled:cursor-not-allowed"
              :class="[
                plugin.enabled
                  ? 'bg-blue-500/65 border border-blue-500/35'
                  : 'bg-black/15 dark:bg-white/15 border border-black/5 dark:border-white/5',
                { 'opacity-35': props.authorizationSwitchesDimmed },
              ]"
              @click.stop="emit('toggleEnabled', plugin)"
            >
              <span
                aria-hidden="true"
                class="w-4 h-4 rounded-full bg-white dark:bg-black transition-transform duration-200"
                :class="plugin.enabled ? 'translate-x-4' : 'translate-x-0'"
              />
            </button>

            <button
              type="button"
              aria-label="展开或收起插件详情"
              class="w-5 h-5 flex items-center justify-center opacity-40 hover:opacity-75 transition-opacity shrink-0"
              @click="togglePluginDetails(plugin)"
            >
              <svg
                aria-hidden="true"
                class="transition-transform duration-200"
                :class="expandedPluginName === plugin.name ? 'rotate-180' : ''"
                width="15"
                height="15"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2.5"
              >
                <path d="m6 9 6 6 6-6" />
              </svg>
            </button>
          </div>
        </div>

        <!-- Expanded Workbench Content -->
        <div
          v-if="expandedPluginName === plugin.name"
          :id="`distributed-tool-details-${plugin.name}`"
          class="border-t border-black/6 dark:border-white/6 p-3 bg-black/3 dark:bg-white/3 space-y-3"
        >
          <!-- Metadata & Source Toolbar -->
          <div class="flex flex-col gap-2 border-b border-black/5 dark:border-white/5 pb-2.5">
            <div class="flex items-center justify-between gap-2 flex-wrap">
              <span class="font-mono text-[9.5px] opacity-50">
                ID: {{ plugin.name }} · v{{ plugin.version }} · {{ plugin.protocol }} · by {{ plugin.author }}
              </span>

              <div class="flex items-center gap-1.5">
                <button
                  v-if="plugin.manifestJson"
                  type="button"
                  :data-plugin-manifest="plugin.name"
                  class="px-2 py-1 rounded border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
                  @click.stop="showManifestPreview[plugin.name] = !showManifestPreview[plugin.name]"
                >
                  {{ showManifestPreview[plugin.name] ? '收起 Manifest' : 'Manifest 定义' }}
                </button>
                <template v-if="plugin.editable">
                  <button
                    type="button"
                    :data-plugin-edit="plugin.name"
                    class="px-2 py-1 rounded border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
                    @click.stop="emit('editPlugin', plugin.name)"
                  >
                    编辑源码
                  </button>
                  <button
                    v-if="pendingDeleteName !== plugin.name"
                    type="button"
                    :data-plugin-delete="plugin.name"
                    class="px-2 py-1 rounded border border-red-500/25 bg-red-500/10 text-red-500 text-[10px] font-bold hover:bg-red-500/20 transition-colors"
                    @click.stop="pendingDeleteName = plugin.name"
                  >
                    卸载
                  </button>
                </template>
              </div>
            </div>

            <!-- Inline Two-Step Delete Confirmation -->
            <div
              v-if="pendingDeleteName === plugin.name"
              class="border-l-2 border-red-500 bg-red-500/8 px-2.5 py-2 rounded flex items-center justify-between gap-2 text-[10.5px]"
            >
              <span class="text-red-500 font-bold">确认永久删除 {{ plugin.name }}？</span>
              <div class="flex items-center gap-1.5 shrink-0">
                <button
                  type="button"
                  class="px-2 py-0.5 rounded border border-black/10 dark:border-white/10 text-[10px] font-bold"
                  @click.stop="pendingDeleteName = null"
                >
                  取消
                </button>
                <button
                  type="button"
                  :data-plugin-delete-confirm="plugin.name"
                  :disabled="deletingName === plugin.name"
                  class="px-2 py-0.5 rounded bg-red-500 text-white text-[10px] font-bold disabled:opacity-45"
                  @click.stop="handleConfirmDelete(plugin)"
                >
                  {{ deletingName === plugin.name ? '删除中' : '确认删除' }}
                </button>
              </div>
            </div>

            <p class="text-[11px] opacity-75 leading-relaxed text-primary-text">
              {{ plugin.description || '未提供功能说明。' }}
            </p>

            <p
              v-if="plugin.unavailableReason"
              class="border-l-2 border-amber-500 pl-2 text-[10px] text-amber-600 dark:text-amber-400 leading-relaxed"
            >
              {{ plugin.unavailableReason }}
            </p>
            <p
              v-else-if="isIOS && plugin.name === 'VCPMobileCLI'"
              class="border-l-2 border-amber-500 pl-2 text-[10px] text-amber-600 dark:text-amber-400 leading-relaxed"
            >
              Android CLI 未迁移到 iOS，此工具不会在 iOS 节点发布或执行。
            </p>

            <!-- Declared Host API Permissions -->
            <div v-if="plugin.permissions.length > 0" class="flex items-center gap-1 flex-wrap pt-0.5">
              <span class="text-[9px] font-mono uppercase opacity-45 mr-1">PERMS:</span>
              <span
                v-for="perm in plugin.permissions"
                :key="perm"
                class="px-1.5 py-0.5 rounded bg-black/5 dark:bg-white/6 border border-black/8 dark:border-white/8 font-mono text-[9.5px] opacity-80"
              >
                {{ perm }}
              </span>
            </div>

            <!-- Raw plugin-manifest.json Viewer (available for built-in VCPMobileCLI and user plugins) -->
            <div
              v-if="plugin.manifestJson && showManifestPreview[plugin.name]"
              class="relative rounded-lg bg-black/5 dark:bg-black/45 border border-black/8 dark:border-white/8 p-2.5 mt-1"
            >
              <div class="flex items-center justify-between pb-1.5 mb-1.5 border-b border-black/6 dark:border-white/6">
                <span class="font-mono text-[9.5px] font-bold opacity-60">plugin-manifest.json</span>
                <button
                  type="button"
                  class="px-1.5 py-0.5 rounded bg-black/8 dark:bg-white/10 text-[9px] font-mono opacity-75 hover:opacity-100"
                  @click.stop="emit('copy', plugin.manifestJson, 'Manifest JSON 已复制')"
                >
                  COPY JSON
                </button>
              </div>
              <pre class="text-[10px] font-mono text-primary-text/90 whitespace-pre-wrap break-all max-h-60 overflow-y-auto leading-relaxed">{{ plugin.manifestJson }}</pre>
            </div>
          </div>

          <!-- Root Warning Banner (when plugin requires root) -->
          <div
            v-if="props.isRootGranted !== true && plugin.permissions.some((p) => p.startsWith('android.root'))"
            class="border-l-2 border-amber-500 bg-amber-500/8 px-2.5 py-2 rounded flex items-center justify-between gap-2 text-[10px]"
          >
            <span class="text-amber-700 dark:text-amber-400">
              {{
                !isAndroid
                  ? '此插件包含仅支持 Android 的 Root 权限调用'
                  : props.isRootGranted === false
                    ? '未获得 Root 授权，涉及 android.root.* 的调用将受限'
                    : '此插件声明了 Root 级能力，尚未执行 Root 状态检测'
              }}
            </span>
            <button
              type="button"
              class="px-2 py-0.5 rounded bg-amber-500/20 text-amber-800 dark:text-amber-300 text-[9.5px] font-bold shrink-0"
              @click.stop="props.isRootGranted === false ? emit('openRootManager') : emit('checkRoot')"
            >
              {{ !isAndroid ? '说明' : props.isRootGranted === false ? '跳转授权' : '检测 Root' }}
            </button>
          </div>

          <!-- Placeholder Macros & Transparent Prompt Definition -->
          <div
            v-if="plugin.vcpPrompt || plugin.placeholders.length > 0"
            class="space-y-2 border-b border-black/5 dark:border-white/5 pb-2.5"
          >
            <div class="flex items-center justify-between gap-2 flex-wrap">
              <span class="text-[9.5px] font-mono uppercase font-bold opacity-50">
                提示词调用宏与展开定义 / Prompt & Macros
              </span>
              <div v-if="plugin.vcpPrompt" class="flex items-center gap-1.5">
                <button
                  type="button"
                  :data-plugin-prompt-toggle="plugin.name"
                  class="px-2 py-0.5 rounded border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[9.5px] font-bold hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
                  @click.stop="showPromptPreview[plugin.name] = !showPromptPreview[plugin.name]"
                >
                  {{ showPromptPreview[plugin.name] ? '收起提示词定义' : '查看提示词定义' }}
                </button>
                <button
                  type="button"
                  :data-plugin-prompt-copy="plugin.name"
                  class="px-2 py-0.5 rounded border border-blue-500/30 bg-blue-500/10 text-blue-600 dark:text-blue-400 text-[9.5px] font-bold hover:bg-blue-500/18 transition-colors"
                  @click.stop="emit('copy', plugin.vcpPrompt, '工具提示词全文已复制')"
                >
                  复制提示词全文
                </button>
              </div>
            </div>

            <div class="space-y-1">
              <!-- Tool VCP Macro ({{VCP<PluginName>}}) -->
              <button
                v-if="plugin.vcpPrompt"
                type="button"
                class="w-full text-left px-2.5 py-1.5 rounded-md bg-black/4 dark:bg-white/4 border border-black/8 dark:border-white/8 hover:border-[var(--highlight-text)]/40 flex items-center justify-between gap-2 transition-colors"
                @click.stop="emit('copy', vcpMacroFor(plugin), '插件调用占位符已复制')"
              >
                <div class="flex flex-col min-w-0">
                  <span class="font-mono text-[10.5px] font-bold text-[var(--highlight-text)] truncate">
                    {{ vcpMacroFor(plugin) }}
                  </span>
                  <span class="text-[9.5px] opacity-55 truncate">
                    写在 Agent 提示词或规则文本中自动展开下方工具定义；也可直接复制提示词全文自行删改
                  </span>
                </div>
                <span class="text-[9px] font-mono opacity-45 shrink-0">COPY</span>
              </button>

              <!-- Static Placeholders -->
              <button
                v-for="ph in plugin.placeholders"
                :key="ph.placeholder"
                type="button"
                class="w-full text-left px-2.5 py-1.5 rounded-md bg-black/4 dark:bg-white/4 border border-black/8 dark:border-white/8 hover:border-[var(--highlight-text)]/40 flex items-center justify-between gap-2 transition-colors"
                @click.stop="emit('copy', ph.placeholder, '占位符宏已复制')"
              >
                <div class="flex flex-col min-w-0">
                  <span class="font-mono text-[10.5px] font-bold text-[var(--highlight-text)] truncate">
                    {{ ph.placeholder }}
                  </span>
                  <span v-if="ph.description" class="text-[9.5px] opacity-55 truncate">
                    {{ ph.description }}
                  </span>
                </div>
                <span class="text-[9px] font-mono opacity-45 shrink-0">COPY</span>
              </button>
            </div>

            <!-- Transparent Expanded Prompt Definition -->
            <div
              v-if="plugin.vcpPrompt && showPromptPreview[plugin.name]"
              class="rounded-lg bg-black/5 dark:bg-black/45 border border-black/8 dark:border-white/8 p-2.5"
            >
              <div class="flex items-center justify-between pb-1.5 mb-1.5 border-b border-black/6 dark:border-white/6">
                <span class="font-mono text-[9.5px] opacity-60">
                  {{ vcpMacroFor(plugin) }} 展开后的完整提示词说明
                </span>
                <button
                  type="button"
                  class="px-1.5 py-0.5 rounded bg-black/8 dark:bg-white/10 text-[9px] font-mono opacity-75 hover:opacity-100"
                  @click.stop="emit('copy', plugin.vcpPrompt, '工具提示词全文已复制')"
                >
                  COPY
                </button>
              </div>
              <pre class="text-[10px] font-mono text-primary-text/90 whitespace-pre-wrap break-words max-h-64 overflow-y-auto leading-relaxed">{{ plugin.vcpPrompt }}</pre>
            </div>
          </div>

          <!-- Dynamic configSchema Key-Value Editor -->
          <div
            v-if="schemaFieldsFor(plugin).length > 0 && configDrafts[plugin.name]"
            class="space-y-2 border-b border-black/5 dark:border-white/5 pb-2.5"
          >
            <div class="flex items-center justify-between">
              <span class="text-[9.5px] font-mono uppercase font-bold opacity-50">
                插件参数配置 / configSchema
              </span>
              <button
                type="button"
                :data-plugin-save-config="plugin.name"
                :disabled="configSaving[plugin.name]"
                class="px-2.5 py-1 rounded text-[10px] font-bold text-white transition-opacity disabled:opacity-40"
                style="background-color: var(--highlight-text)"
                @click.stop="handleSavePluginConfig(plugin)"
              >
                {{ configSaving[plugin.name] ? '保存中...' : '保存配置' }}
              </button>
            </div>

            <div class="space-y-2">
              <div
                v-for="field in schemaFieldsFor(plugin)"
                :key="field.key"
                class="flex flex-col gap-1"
              >
                <div class="flex items-center justify-between gap-2">
                  <span class="font-mono text-[10.5px] font-bold">
                    {{ field.key }}
                    <span class="opacity-45 font-normal">({{ field.type }})</span>
                  </span>
                  <input
                    v-if="field.type === 'boolean'"
                    v-model="configDrafts[plugin.name][field.key]"
                    type="checkbox"
                    class="w-4 h-4 accent-blue-500 cursor-pointer"
                  />
                </div>
                <span v-if="field.description" class="text-[9.5px] opacity-55">
                  {{ field.description }}
                </span>
                <textarea
                  v-if="field.type === 'json'"
                  v-model="configDrafts[plugin.name][field.key] as string"
                  rows="3"
                  spellcheck="false"
                  class="w-full rounded-md bg-black/5 dark:bg-black/35 border border-black/10 dark:border-white/10 p-2 font-mono text-[10.5px] focus:outline-none focus:border-[var(--highlight-text)]/50"
                />
                <input
                  v-else-if="field.type !== 'boolean'"
                  v-model="configDrafts[plugin.name][field.key]"
                  :type="field.secret ? 'password' : field.type === 'number' || field.type === 'integer' ? 'number' : 'text'"
                  spellcheck="false"
                  class="w-full h-8 px-2.5 rounded-md bg-black/5 dark:bg-black/35 border border-black/10 dark:border-white/10 font-mono text-[11px] focus:outline-none focus:border-[var(--highlight-text)]/50"
                />
              </div>
            </div>
          </div>

          <!-- Interactive JSON Args Test Runner & Telemetry Output -->
          <div class="space-y-2">
            <div class="flex items-center justify-between gap-2">
              <span class="text-[9.5px] font-mono uppercase font-bold opacity-50">
                {{
                  plugin.pluginType === 'static' && plugin.commands.length === 0
                    ? '静态遥测采样 / Poll Snapshot'
                    : '交互式沙箱调试 / JSON Args Runner'
                }}
              </span>
              <button
                type="button"
                :data-tool-read="plugin.name"
                :disabled="
                  !plugin.enabled ||
                  props.pluginLoading[plugin.name] ||
                  props.authorizationMutationPending
                "
                class="px-2.5 py-1 rounded-md bg-black/8 dark:bg-white/10 border border-black/10 dark:border-white/10 text-[10px] font-bold transition-opacity disabled:opacity-35 disabled:cursor-not-allowed"
                @click.stop="handleExecuteDebug(plugin)"
              >
                {{
                  props.pluginLoading[plugin.name]
                    ? '执行中…'
                    : !plugin.enabled
                      ? '授权后可执行'
                      : plugin.pluginType === 'static' && plugin.commands.length === 0
                        ? '读取样本'
                        : '执行调试'
                }}
              </button>
            </div>

            <!-- Command Switcher Pills -->
            <div
              v-if="plugin.commands.length > 0"
              class="flex items-center gap-1.5 flex-wrap"
            >
              <button
                v-for="(cmd, cmdIdx) in plugin.commands"
                :key="cmd.commandIdentifier"
                type="button"
                class="px-2 py-0.5 rounded text-[9.5px] font-mono border transition-colors"
                :class="
                  (selectedCommandIdx[plugin.name] || 0) === cmdIdx
                    ? 'bg-blue-500/12 text-blue-600 dark:text-blue-400 border-blue-500/30 font-bold'
                    : 'bg-black/4 dark:bg-white/4 border-transparent opacity-65 hover:opacity-100'
                "
                @click.stop="selectCommandForDebug(plugin, cmdIdx)"
              >
                {{ cmd.commandIdentifier }}
              </button>
            </div>

            <!-- JSON Args Input (shown for non-static or command-bearing plugins) -->
            <div
              v-if="plugin.pluginType !== 'static' || plugin.commands.length > 0"
              class="space-y-1"
            >
              <textarea
                v-model="debugArgsDraft[plugin.name]"
                :data-tool-args="plugin.name"
                rows="3"
                spellcheck="false"
                autocapitalize="off"
                placeholder='{"command": "..."}'
                class="w-full rounded-md bg-black/4 dark:bg-black/35 border border-black/10 dark:border-white/10 p-2.5 font-mono text-[10.5px] leading-relaxed text-primary-text focus:outline-none focus:border-[var(--highlight-text)]/50 resize-y"
              />
              <p v-if="debugArgsError[plugin.name]" class="text-[10px] font-mono text-red-500">
                {{ debugArgsError[plugin.name] }}
              </p>
            </div>

            <!-- Loading Spinner -->
            <div
              v-if="props.pluginLoading[plugin.name]"
              class="flex items-center justify-center py-5 opacity-45 text-xs gap-2"
            >
              <svg class="animate-spin h-3.5 w-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3">
                <circle class="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" stroke-width="4" />
                <path class="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4z" />
              </svg>
              <span class="font-mono text-[10px]">EXECUTING IN SANDBOX...</span>
            </div>

            <!-- Execution / Sample Output -->
            <div v-else class="space-y-1.5">
              <!-- [===vcp_fold] Tabs -->
              <div
                v-if="
                  props.pluginFoldBlocks[plugin.name] &&
                  props.pluginFoldBlocks[plugin.name].length > 0
                "
                class="flex flex-wrap gap-1.5 pb-1 border-b border-black/5 dark:border-white/5"
              >
                <button
                  v-for="(block, index) in props.pluginFoldBlocks[plugin.name]"
                  :key="index"
                  type="button"
                  class="px-2 py-0.5 text-[9.5px] font-mono font-bold rounded border transition-colors"
                  :class="
                    props.selectedFoldBlockIdx[plugin.name] === index
                      ? 'border-blue-500/35 bg-blue-500/12 text-blue-600 dark:text-blue-400'
                      : 'bg-black/4 dark:bg-white/4 border-transparent opacity-60 hover:opacity-100'
                  "
                  @click.stop="emit('selectFoldTab', plugin.name, index)"
                >
                  {{ block.desc }} ({{ block.threshold }})
                </button>
              </div>

              <div class="relative rounded-lg bg-black/4 dark:bg-black/40 border border-black/6 dark:border-white/6 p-3">
                <button
                  v-if="props.pluginData[plugin.name]"
                  type="button"
                  class="absolute top-2 right-2 px-1.5 py-0.5 rounded bg-black/8 dark:bg-white/10 text-[9px] font-mono opacity-65 hover:opacity-100"
                  @click.stop="emit('copy', props.pluginData[plugin.name], '调试输出已复制')"
                >
                  COPY
                </button>
                <pre
                  class="text-[10px] font-mono text-primary-text/90 whitespace-pre-wrap leading-relaxed break-all pr-10"
                >{{ props.pluginData[plugin.name] || emptyOutputHint(plugin) }}</pre>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
[data-tool-row] button {
  -webkit-tap-highlight-color: transparent;
}
</style>
