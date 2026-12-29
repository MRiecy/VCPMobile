<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import type { ConnectionFields } from '../editing/fieldSets';
import type { SettingsSaveResult } from '../editing/useSettingsEditSession';
import {
  useNotificationStore,
  type HubBulkProgress,
} from '../../../core/stores/notification';
import SettingsTextField from '../../../components/settings/SettingsTextField.vue';
import SettingsActionButton from '../../../components/settings/SettingsActionButton.vue';
import SettingsActionWithStatus from '../../../components/settings/SettingsActionWithStatus.vue';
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

interface HubConnectionTestResult {
  ok: boolean;
  healthOk: boolean;
  infoOk: boolean;
  protocolVersion: number | null;
  cdsReady: boolean | null;
  hubEpoch: string | null;
  latestSeq: number | null;
  capabilities: string[];
  latencyMs: number;
  message: string;
}

const notificationStore = useNotificationStore();

const testStatus = ref<{
  type: 'success' | 'error' | 'loading' | null;
  message: string;
}>({ type: null, message: '' });

const bulkActionBusy = ref(false);
const bulkActionError = ref('');

let disposed = false;
let testGeneration = 0;

const hubStatus = computed(() => notificationStore.hubStatus);
const bulkProgress = computed(() => hubStatus.value.bulk);
const isStandalone = computed(() => props.settings['hub.standaloneMode']);
const hubControlsDisabled = computed(() => Boolean(props.disabled) || isStandalone.value);
const isBulkRunning = computed(() => bulkProgress.value.status === 'running');
const isHubOnline = computed(
  () => !hubStatus.value.standaloneMode && hubStatus.value.state === 'online' && hubStatus.value.cdsReady,
);

const derivedEndpoints = computed<{ httpUrl: string; wsUrl: string } | { error: string } | null>(() => {
  const raw = props.settings['hub.url'].trim();
  if (!raw) return null;
  try {
    const parsed = new URL(raw);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return { error: '仅支持 http:// 或 https:// 中枢地址' };
    }
    if (parsed.search) {
      return { error: '中枢地址不可包含查询参数，请将令牌填写在下方令牌栏' };
    }
    const basePath = parsed.pathname.replace(/\/+$/, '');
    const normalizedPrefix = basePath ? `${basePath}/` : '/';
    const httpUrl = `${parsed.origin}${normalizedPrefix}hub/info`;
    const wsProtocol = parsed.protocol === 'https:' ? 'wss:' : 'ws:';
    const wsUrl = `${wsProtocol}//${parsed.host}${normalizedPrefix}ws-hub`;
    return { httpUrl, wsUrl };
  } catch {
    return { error: '请输入合法的 HTTP/HTTPS 根地址' };
  }
});

const bulkProgressLine = computed(() => {
  const p = bulkProgress.value;
  if (p.status === 'running') {
    return `${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
  }
  if (p.status === 'completed') {
    return `已完成 · ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
  }
  if (p.status === 'cancelled') {
    return `已取消（支持断点续传） · ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
  }
  if (p.status === 'error') {
    return `缓存中断：${p.lastError || '未知错误'}`;
  }
  return '';
});

const hydrateBulkProgress = async () => {
  if (disposed || !props.active) return;
  try {
    const progress = await invoke<HubBulkProgress>('hub_get_bulk_progress');
    if (!disposed && progress) {
      notificationStore.updateHubBulkProgress(progress);
    }
  } catch {
    // Non-fatal: status events continue driving live progress.
  }
};

watch(
  () => props.active,
  (active) => {
    if (active) {
      void hydrateBulkProgress();
    } else {
      testGeneration += 1;
    }
  },
  { immediate: true },
);

watch(
  [() => props.settings['hub.url'], () => props.settings['hub.token']],
  () => {
    testGeneration += 1;
    testStatus.value = { type: null, message: '' };
  },
  { flush: 'sync' },
);

onUnmounted(() => {
  disposed = true;
  testGeneration += 1;
});

const toggleStandaloneMode = (standalone: boolean) => {
  emit('edit', { 'hub.standaloneMode': standalone });
  emit('blur');
};

const toggleAutoCache = (enabled: boolean) => {
  emit('edit', { 'hub.autoCacheHistory': enabled });
  emit('blur');
};

const testHubConnection = async () => {
  if (disposed || !props.active || hubControlsDisabled.value || testStatus.value.type === 'loading') return;
  const generation = ++testGeneration;
  testStatus.value = { type: 'loading', message: '正在探测 /hub/health 与 /hub/info...' };
  try {
    const saved = await props.commit();
    if (disposed || !props.active || generation !== testGeneration) return;
    if (!saved.ok) {
      testStatus.value = { type: 'error', message: saved.error };
      return;
    }
    const url = props.settings['hub.url'].trim();
    const token = props.settings['hub.token'].trim();
    const result = await invoke<HubConnectionTestResult>('hub_test_connection', {
      url,
      token,
    });
    if (disposed || !props.active || generation !== testGeneration) return;
    testStatus.value = {
      type: result.ok ? 'success' : 'error',
      message: `${result.message} (${result.latencyMs}ms)`,
    };
  } catch (error) {
    if (disposed || !props.active || generation !== testGeneration) return;
    testStatus.value = { type: 'error', message: String(error) };
  }
};

const toggleBulkCache = async () => {
  if (disposed || !props.active || hubControlsDisabled.value || bulkActionBusy.value) return;
  bulkActionBusy.value = true;
  bulkActionError.value = '';
  try {
    if (isBulkRunning.value) {
      const progress = await invoke<HubBulkProgress>('hub_cancel_bulk_cache');
      if (!disposed) notificationStore.updateHubBulkProgress(progress);
      return;
    }
    const saved = await props.commit();
    if (disposed || !props.active) return;
    if (!saved.ok) {
      bulkActionError.value = saved.error;
      return;
    }
    const progress = await invoke<HubBulkProgress>('hub_start_bulk_cache');
    if (!disposed) notificationStore.updateHubBulkProgress(progress);
  } catch (error) {
    if (!disposed) bulkActionError.value = String(error);
  } finally {
    bulkActionBusy.value = false;
  }
};
</script>

<template>
  <div class="space-y-5 px-1">
    <SettingsRow
      title="单机模式"
      description="默认启用 VChat 中枢架构；开启单机模式后将彻底停用中枢连接与离线写队列，仅以纯本地模式直连 VCP 服务器"
    >
      <template #action>
        <SettingsSwitch
          :model-value="settings['hub.standaloneMode']"
          :disabled="disabled"
          aria-label="单机模式"
          @update:model-value="toggleStandaloneMode"
        />
      </template>
    </SettingsRow>

    <div
      class="space-y-5 transition-opacity"
      :class="{ 'opacity-45': isStandalone }"
    >
      <p
        v-if="isStandalone"
        class="text-[11px] font-mono pl-2.5 border-l-2 border-l-gray-400 opacity-80"
      >
        单机模式已开启：VChat 中枢连接、后台缓存与离线写队列均已停用
      </p>

      <SettingsTextField
        :model-value="settings['hub.url']"
        :disabled="hubControlsDisabled"
        label="中枢根地址 (HTTP/HTTPS)"
        placeholder="http://192.168.x.x:5976 或 https://host/vcp"
        mono
        @update:model-value="emit('edit', { 'hub.url': $event })"
        @blur="emit('blur')"
      />

      <div
        v-if="derivedEndpoints"
        class="border-l-2 pl-3 py-1 space-y-1 font-mono text-[10px] break-all"
        :class="'error' in derivedEndpoints
          ? 'border-l-red-500 text-red-500'
          : 'border-l-black/20 dark:border-l-white/20 opacity-65'"
      >
        <template v-if="'error' in derivedEndpoints">
          <p>{{ derivedEndpoints.error }}</p>
        </template>
        <template v-else>
          <p>HTTP: {{ derivedEndpoints.httpUrl }}</p>
          <p>WS: {{ derivedEndpoints.wsUrl }}</p>
        </template>
      </div>

      <SettingsTextField
        :model-value="settings['hub.token']"
        :disabled="hubControlsDisabled"
        is-secure
        label="中枢访问令牌 (Bearer Token)"
        placeholder="输入桌面 VChat 设置中的 Mobile Hub Token"
        mono
        @update:model-value="emit('edit', { 'hub.token': $event })"
        @blur="emit('blur')"
      />

      <SettingsActionWithStatus
        title="连通性探测"
        description="依次验证 /hub/health 存活与 /hub/info Bearer 鉴权"
        button-variant="secondary"
        button-size="sm"
        button-label="TEST"
        :button-loading="testStatus.type === 'loading'"
        :button-disabled="hubControlsDisabled"
        :status-type="testStatus.type"
        :status-message="testStatus.message"
        @action-click="testHubConnection"
      />

      <div class="border-t border-black/5 dark:border-white/5 pt-4 space-y-4">
        <SettingsRow
          title="自动后台缓存全部文本历史"
          description="关闭为按需懒拉；开启后静默全量镜像纯文本历史并后台追平（附件仍按需下载）"
        >
          <template #action>
            <SettingsSwitch
              :model-value="settings['hub.autoCacheHistory']"
              :disabled="hubControlsDisabled"
              @update:model-value="toggleAutoCache"
            />
          </template>
        </SettingsRow>

        <div class="space-y-2">
          <SettingsRow
            title="立即缓存全部历史"
            description="通过单连接 zstd 流按话题断点续传缓存全库纯文本历史"
          >
            <template #action>
              <SettingsActionButton
                :variant="isBulkRunning ? 'danger' : 'secondary'"
                size="sm"
                :disabled="hubControlsDisabled || (!isBulkRunning && !isHubOnline)"
                :loading="bulkActionBusy"
                @click="toggleBulkCache"
              >
                {{ isBulkRunning ? '取消缓存' : '立即缓存' }}
              </SettingsActionButton>
            </template>
          </SettingsRow>

          <p
            v-if="!isStandalone && !isHubOnline && !isBulkRunning"
            class="text-[10px] font-mono opacity-45"
          >
            中枢在线后可启动全量历史缓存
          </p>
          <p
            v-if="bulkProgressLine"
            data-testid="hub-bulk-progress-line"
            class="text-[11px] font-mono tabular-nums pl-2.5 border-l-2"
            :class="bulkProgress.status === 'error'
              ? 'border-l-red-500 text-red-500'
              : bulkProgress.status === 'running'
                ? 'border-l-blue-500 opacity-85'
                : 'border-l-gray-400 opacity-65'"
          >
            {{ bulkProgressLine }}
          </p>
          <p v-if="bulkActionError" class="text-[11px] font-mono text-red-500 break-words">
            {{ bulkActionError }}
          </p>
        </div>
      </div>
    </div>
  </div>
</template>
