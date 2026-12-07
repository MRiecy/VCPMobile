<script setup lang="ts">
import { onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import type { ChatEndpointMode } from '../../../core/stores/settings';
import type { ConnectionFields } from '../editing/fieldSets';
import type { SettingsSaveResult } from '../editing/useSettingsEditSession';
import SettingsTextField from '../../../components/settings/SettingsTextField.vue';
import SettingsActionWithStatus from '../../../components/settings/SettingsActionWithStatus.vue';
import SettingsInlineStatus from '../../../components/settings/SettingsInlineStatus.vue';
import SettingsRow from '../../../components/settings/SettingsRow.vue';
import SettingsSwitch from '../../../components/settings/SettingsSwitch.vue';

const props = defineProps<{
  settings: Readonly<ConnectionFields>;
  active: boolean;
  disabled?: boolean;
  commit: () => Promise<SettingsSaveResult>;
}>();

const emit = defineEmits<{
  (e: 'edit', patch: Partial<ConnectionFields>): void;
  (e: 'blur'): void;
}>();

type ProbeStatusType = 'success' | 'error' | 'info';

interface ProbeRow {
  label: string;
  type: ProbeStatusType;
  message: string;
}

const checkLoading = ref(false);
const checkError = ref('');
const checkRows = ref<ProbeRow[]>([]);

const endpointModes: ReadonlyArray<{
  value: ChatEndpointMode;
  title: string;
  description: string;
}> = [
  { value: 'standard', title: '标准 Chat', description: '兼容 VCPToolBox 标准路由与 NewAPI / OpenAI 上游' },
  { value: 'vcpTools', title: 'VCP 增强 Chat', description: '使用 ChatVCP 路由，显示 VCP 工具执行过程' },
  { value: 'raw', title: '原始 URL', description: '完整端点原样请求，不补全或替换路径' },
];

interface ChatEndpointPreview {
  finalUrl: string;
  modelDiscoveryUrl: string | null;
}

interface HumanToolEndpointPreview {
  finalUrl: string;
  derivedFromMain: boolean;
  legacyCompat: boolean;
}

const endpointPreview = ref<ChatEndpointPreview | null>(null);
const endpointPreviewError = ref('');
const humanToolPreview = ref<HumanToolEndpointPreview | null>(null);
const humanToolPreviewError = ref('');
let previewTimer: ReturnType<typeof setTimeout> | null = null;
let humanToolPreviewTimer: ReturnType<typeof setTimeout> | null = null;
let previewGeneration = 0;
let humanToolPreviewGeneration = 0;
let testGeneration = 0;
let disposed = false;

const scheduleEndpointPreview = () => {
  if (previewTimer) clearTimeout(previewTimer);
  const generation = ++previewGeneration;
  const vcpUrl = props.settings['server.url'];
  const chatEndpointMode = props.settings['server.endpointMode'];
  if (!props.active || disposed) return;
  endpointPreviewError.value = '';
  if (!vcpUrl) {
    endpointPreview.value = null;
    return;
  }

  previewTimer = setTimeout(async () => {
    try {
      const preview = await invoke<ChatEndpointPreview>('preview_chat_endpoint', {
        vcpUrl,
        chatEndpointMode,
      });
      if (generation !== previewGeneration) return;
      endpointPreview.value = preview;
    } catch (error) {
      if (generation !== previewGeneration) return;
      endpointPreview.value = null;
      endpointPreviewError.value = String(error);
    }
  }, 120);
};

const scheduleHumanToolPreview = () => {
  if (humanToolPreviewTimer) clearTimeout(humanToolPreviewTimer);
  const generation = ++humanToolPreviewGeneration;
  const vcpUrl = props.settings['server.url'];
  const chatEndpointMode = props.settings['server.endpointMode'];
  const humanToolUrl = props.settings['server.humanToolUrl'];
  const humanToolLegacyCompat = props.settings['server.humanToolLegacyCompat'];
  if (!props.active || disposed) return;
  humanToolPreviewError.value = '';
  if (!vcpUrl && (humanToolLegacyCompat || !humanToolUrl)) {
    humanToolPreview.value = null;
    return;
  }

  humanToolPreviewTimer = setTimeout(async () => {
    try {
      const preview = await invoke<HumanToolEndpointPreview>('preview_human_tool_endpoint', {
        vcpUrl,
        chatEndpointMode,
        humanToolUrl,
        humanToolLegacyCompat,
      });
      if (generation !== humanToolPreviewGeneration) return;
      humanToolPreview.value = preview;
    } catch (error) {
      if (generation !== humanToolPreviewGeneration) return;
      humanToolPreview.value = null;
      humanToolPreviewError.value = String(error);
    }
  }, 120);
};

watch(
  [() => props.settings['server.url'], () => props.settings['server.endpointMode'], () => props.active],
  scheduleEndpointPreview,
  { immediate: true },
);

watch(
  [
    () => props.settings['server.url'],
    () => props.settings['server.endpointMode'],
    () => props.settings['server.humanToolUrl'],
    () => props.settings['server.humanToolLegacyCompat'],
    () => props.active,
  ],
  scheduleHumanToolPreview,
  { immediate: true },
);

onUnmounted(() => {
  disposed = true;
  if (previewTimer) clearTimeout(previewTimer);
  if (humanToolPreviewTimer) clearTimeout(humanToolPreviewTimer);
  previewGeneration += 1;
  humanToolPreviewGeneration += 1;
  testGeneration += 1;
});

watch(
  [
    () => props.settings['server.url'],
    () => props.settings['server.apiKey'],
    () => props.settings['server.endpointMode'],
    () => props.settings['server.humanToolUrl'],
    () => props.settings['server.humanToolToken'],
    () => props.settings['server.humanToolLegacyCompat'],
    () => props.active,
  ],
  () => {
    testGeneration += 1;
    checkLoading.value = false;
    checkError.value = '';
    checkRows.value = [];
  },
  { flush: 'sync' },
);

interface VcpConnectionTestResult {
  success: boolean;
  status: number;
  modelCount: number;
  models: unknown;
  modelDiscoveryAvailable: boolean;
}

interface HumanToolTestResult {
  success: boolean;
  status: number;
  message: string;
  resolvedUrl: string;
}

const toggleHumanToolLegacyCompat = (enabled: boolean) => {
  emit('edit', { 'server.humanToolLegacyCompat': enabled });
  emit('blur');
};

const checkConnections = async () => {
  if (disposed || !props.active || props.disabled || checkLoading.value) return;
  const generation = ++testGeneration;
  checkLoading.value = true;
  checkError.value = '';
  checkRows.value = [];

  try {
    const saved = await props.commit();
    if (disposed || !props.active || generation !== testGeneration) return;
    if (!saved.ok) {
      checkError.value = saved.error;
      return;
    }

    const { server } = saved.snapshot;
    const chatProbe = async (): Promise<ProbeRow> => {
      if (!server.url.trim()) {
        return { label: 'Chat', type: 'error', message: '未填写服务器地址' };
      }
      try {
        const res = await invoke<VcpConnectionTestResult>('test_vcp_connection', {
          vcpUrl: server.url,
          vcpApiKey: server.apiKey,
          chatEndpointMode: server.endpointMode,
        });
        if (!res.modelDiscoveryAvailable) {
          return { label: 'Chat', type: 'info', message: '原始地址已跳过模型探测' };
        }
        if (res.success) {
          return { label: 'Chat', type: 'success', message: `已连通 · ${res.modelCount} 个模型` };
        }
        return { label: 'Chat', type: 'error', message: `验证失败 (HTTP ${res.status})` };
      } catch (error: unknown) {
        return { label: 'Chat', type: 'error', message: String(error) };
      }
    };

    const humanToolProbe = async (): Promise<ProbeRow> => {
      if (!server.humanToolLegacyCompat && !server.humanToolToken.trim()) {
        return { label: 'HumanTool', type: 'info', message: '未配置独立令牌' };
      }
      try {
        const res = await invoke<HumanToolTestResult>('test_human_tool_connection', {
          vcpUrl: server.url,
          vcpApiKey: server.apiKey,
          chatEndpointMode: server.endpointMode,
          humanToolUrl: server.humanToolUrl,
          humanToolToken: server.humanToolToken,
          humanToolLegacyCompat: server.humanToolLegacyCompat,
        });
        if (res.success) {
          const suffix = server.humanToolLegacyCompat ? '旧版兼容' : '令牌有效';
          return { label: 'HumanTool', type: 'success', message: `已连通 · ${suffix}` };
        }
        return { label: 'HumanTool', type: 'error', message: res.message };
      } catch (error: unknown) {
        return { label: 'HumanTool', type: 'error', message: String(error) };
      }
    };

    const rows = await Promise.all([chatProbe(), humanToolProbe()]);
    if (disposed || !props.active || generation !== testGeneration) return;
    checkRows.value = rows;
  } catch (error: unknown) {
    if (disposed || !props.active || generation !== testGeneration) return;
    checkError.value = String(error);
  } finally {
    if (!disposed && generation === testGeneration) {
      checkLoading.value = false;
    }
  }
};
</script>

<template>
  <div class="space-y-5 px-1">
    <SettingsTextField :model-value="settings['server.url']" :disabled="disabled"
      @update:model-value="emit('edit', { 'server.url': $event })" label="Chat 服务器 URL (HTTP/HTTPS)"
      @blur="emit('blur')"
      placeholder="https://vcp-endpoint.com" />

    <fieldset class="border-t border-black/5 dark:border-white/5 pt-3">
      <legend class="text-[11px] font-black uppercase tracking-[0.12em] opacity-50 px-0">Chat 请求入口</legend>
      <div class="mt-2 divide-y divide-black/5 dark:divide-white/5" role="radiogroup" aria-label="Chat 请求入口">
        <button
          v-for="option in endpointModes"
          :key="option.value"
          type="button"
          role="radio"
          :disabled="disabled"
          :aria-checked="settings['server.endpointMode'] === option.value"
          class="relative w-full py-3 pl-3 pr-2 text-left transition-colors active:bg-black/5 dark:active:bg-white/5"
          @click="emit('edit', { 'server.endpointMode': option.value })"
          @blur="emit('blur')"
        >
          <span class="absolute left-0 top-2 bottom-2 w-0.5 bg-blue-500 transition-opacity"
            :class="settings['server.endpointMode'] === option.value ? 'opacity-100' : 'opacity-0'"></span>
          <span class="flex items-center justify-between gap-3">
            <span class="min-w-0">
              <span class="block text-sm font-semibold">{{ option.title }}</span>
              <span class="mt-0.5 block text-[11px] leading-4 opacity-50">{{ option.description }}</span>
            </span>
            <span class="h-3.5 w-3.5 shrink-0 rounded-full border"
              :class="settings['server.endpointMode'] === option.value
                ? 'border-blue-500 bg-blue-500'
                : 'border-black/20 dark:border-white/25'"></span>
          </span>
        </button>
      </div>
    </fieldset>

    <div class="border-l-2 border-blue-500/70 bg-black/[0.025] dark:bg-white/[0.025] px-3 py-2.5">
      <div class="text-[10px] font-black uppercase tracking-[0.12em] opacity-45">最终请求 URL</div>
      <code v-if="endpointPreview" class="mt-1 block break-all text-[11px] leading-4 opacity-80">
        {{ endpointPreview.finalUrl }}
      </code>
      <p v-else-if="endpointPreviewError" class="mt-1 break-all text-[11px] leading-4 text-red-500">
        {{ endpointPreviewError }}
      </p>
      <p v-else class="mt-1 text-[11px] opacity-35">输入服务器地址后由 Rust 解析并显示</p>
      <p v-if="endpointPreview && !endpointPreview.modelDiscoveryUrl" class="mt-1 text-[10px] leading-4 opacity-45">
        此原始地址不提供可安全推导的模型发现端点
      </p>
    </div>

    <SettingsTextField :model-value="settings['server.apiKey']" :disabled="disabled"
      @blur="emit('blur')"
      @update:model-value="emit('edit', { 'server.apiKey': $event })" is-secure label="API Key" placeholder="输入 API Key" />

    <div class="border-t border-black/5 dark:border-white/5 pt-3 space-y-3.5">
      <SettingsRow
        title="兼容旧版 HumanTool"
        description="复用主地址与 API Key"
        :disabled="disabled"
      >
        <template #action>
          <SettingsSwitch
            :model-value="settings['server.humanToolLegacyCompat']"
            :disabled="disabled"
            aria-label="兼容旧版 HumanTool"
            @update:model-value="toggleHumanToolLegacyCompat"
          />
        </template>
      </SettingsRow>

      <template v-if="!settings['server.humanToolLegacyCompat']">
        <SettingsTextField
          :model-value="settings['server.humanToolToken']"
          :disabled="disabled"
          @blur="emit('blur')"
          @update:model-value="emit('edit', { 'server.humanToolToken': $event })"
          is-secure
          mono
          label="HumanTool 令牌"
          placeholder="输入独立令牌（非主 API Key）"
        />

        <SettingsTextField
          :model-value="settings['server.humanToolUrl']"
          :disabled="disabled"
          @blur="emit('blur')"
          @update:model-value="emit('edit', { 'server.humanToolUrl': $event })"
          mono
          label="HumanTool 地址（可选）"
          placeholder="留空自动推导，反代可填独立 URL"
        />
      </template>

      <div class="border-l-2 border-blue-500/70 bg-black/[0.025] dark:bg-white/[0.025] px-3 py-2">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[10px] font-black uppercase tracking-[0.12em] opacity-45">HumanTool URL</span>
          <span v-if="humanToolPreview" class="text-[10px] font-mono opacity-55">
            {{ humanToolPreview.legacyCompat ? '旧版兼容' : (humanToolPreview.derivedFromMain ? '自动推导' : '自定义') }}
          </span>
        </div>
        <code v-if="humanToolPreview" class="mt-1 block break-all text-[11px] leading-4 opacity-80">
          {{ humanToolPreview.finalUrl }}
        </code>
        <p v-else-if="humanToolPreviewError" class="mt-1 break-all text-[11px] leading-4 text-red-500">
          {{ humanToolPreviewError }}
        </p>
        <p v-else class="mt-1 text-[11px] opacity-35">输入地址后自动解析</p>
      </div>
    </div>

    <div class="border-t border-black/5 dark:border-white/5 pt-2"></div>

    <div class="space-y-1.5">
      <SettingsTextField :model-value="settings['log.url']" :disabled="disabled"
        @blur="emit('blur')"
        @update:model-value="emit('edit', { 'log.url': $event })" label="VCP WebSocket 服务器 URL" placeholder="ws://localhost:6005"
        mono />
      <p class="px-1 text-[11px] leading-4 opacity-60">使用 ws:// 或 wss:// 服务器基础地址，鉴权 Key 在下方单独填写。</p>
    </div>
    <div class="space-y-1.5">
      <SettingsTextField :model-value="settings['log.key']" :disabled="disabled"
        @blur="emit('blur')"
        @update:model-value="emit('edit', { 'log.key': $event })" is-secure label="VCP WebSocket 鉴权 Key"
        placeholder="输入 WebSocket Key" mono />
      <p class="px-1 text-[11px] leading-4 opacity-60">Key 使用无空白的可打印 ASCII 字符；不支持会改变地址含义的特殊符号。</p>
    </div>

    <SettingsActionWithStatus
      button-variant="primary"
      button-label="检查连接"
      :button-loading="checkLoading"
      :button-disabled="disabled"
      :status-type="checkLoading ? 'loading' : (checkError ? 'error' : (checkRows.length ? 'info' : null))"
      :status-message="checkLoading ? '正在检测连接...' : checkError"
      status-multiline
      @action-click="checkConnections"
    >
      <template v-if="checkRows.length && !checkLoading && !checkError" #status>
        <div class="space-y-1.5 border-l-2 border-black/10 dark:border-white/10 pl-2.5 py-0.5">
          <div v-for="row in checkRows" :key="row.label" class="flex items-start gap-2">
            <span class="w-16 shrink-0 font-mono text-[10px] font-bold opacity-55 leading-relaxed">{{ row.label }}</span>
            <SettingsInlineStatus :type="row.type" :message="row.message" multiline class="min-w-0 flex-1" />
          </div>
        </div>
      </template>
    </SettingsActionWithStatus>
  </div>
</template>
