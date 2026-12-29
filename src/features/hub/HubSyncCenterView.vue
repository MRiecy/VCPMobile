<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { ChevronLeft, ChevronRight, RefreshCw, Settings } from '@lucide/vue';
import SlidePage from '../../components/ui/SlidePage.vue';
import SettingsSwitch from '../../components/settings/SettingsSwitch.vue';
import {
  useNotificationStore,
  type HubBulkProgress,
  type HubCacheSummary,
  type HubOutboxStatusDto,
} from '../../core/stores/notification';
import { useSettingsStore } from '../../core/stores/settings';
import { useOverlayStore } from '../../core/stores/overlay';

const props = withDefaults(
  defineProps<{
    isOpen?: boolean;
    zIndex?: number;
  }>(),
  {
    isOpen: false,
    zIndex: 50,
  },
);

const emit = defineEmits<{
  close: [];
}>();

const notificationStore = useNotificationStore();
const settingsStore = useSettingsStore();
const overlayStore = useOverlayStore();

const cacheSummary = ref<HubCacheSummary | null>(null);
const summaryLoading = ref(false);
const syncNowBusy = ref(false);
const bulkActionBusy = ref(false);
const outboxBusy = ref(false);
const autoCacheBusy = ref(false);
const actionError = ref('');

let disposed = false;

const hubStatus = computed(() => notificationStore.hubStatus);
const outboxStatus = computed(() => notificationStore.hubOutboxStatus);
const bulkProgress = computed(() => hubStatus.value.bulk);

const isStandalone = computed(() => hubStatus.value.standaloneMode);
const isHubOnline = computed(
  () => !isStandalone.value && hubStatus.value.state === 'online' && hubStatus.value.cdsReady,
);
const isBulkRunning = computed(() => bulkProgress.value.status === 'running');

const outboxPendingCount = computed(
  () =>
    outboxStatus.value.pendingCount
    + outboxStatus.value.inflightCount
    + outboxStatus.value.retryWaitCount,
);
const outboxRejectedCount = computed(
  () => outboxStatus.value.rejectedCount + outboxStatus.value.deadLetterCount,
);

const connectionBadge = computed(() => {
  const hub = hubStatus.value;
  if (hub.standaloneMode) {
    return {
      dot: 'bg-gray-400',
      accent: 'border-l-gray-400',
      label: '单机模式',
      detail: '已停用 VChat 中枢连接与离线写队列',
    };
  }
  if (hub.state === 'online' && hub.cdsReady) {
    return {
      dot: 'bg-green-500',
      accent: 'border-l-green-500',
      label: 'HUB ONLINE',
      detail: '中枢在线 · 实时目录与流式通道已就绪',
    };
  }
  if (hub.state === 'reconciling') {
    return {
      dot: 'bg-yellow-500',
      accent: 'border-l-yellow-500',
      label: 'HUB SYNCING',
      detail: '正在与桌面中枢追平目录与变更水位',
    };
  }
  if (!hub.configured) {
    return {
      dot: 'bg-gray-400',
      accent: 'border-l-gray-400',
      label: 'LOCAL FALLBACK',
      detail: '尚未配置中枢地址或访问令牌，本地变更已记入写队列',
    };
  }
  return {
    dot: 'bg-gray-400',
    accent: 'border-l-gray-400',
    label: 'LOCAL FALLBACK',
    detail: hub.lastError || '桌面中枢离线，已自动回退本地直连',
  };
});

const bulkProgressPercent = computed(() => {
  const p = bulkProgress.value;
  if (p.totalTopics <= 0) return 0;
  return Math.min(100, Math.round((p.completedTopics / p.totalTopics) * 100));
});

const bulkStatusLine = computed(() => {
  const p = bulkProgress.value;
  if (p.status === 'running') {
    return `补全中 ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
  }
  if (p.status === 'completed') {
    return `上次全量同步完成 · ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
  }
  if (p.status === 'cancelled') {
    return `已暂停（支持断点续传） · ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
  }
  if (p.status === 'error') {
    return `缓存中断：${p.lastError || '未知错误'}`;
  }
  return '';
});

const autoCacheHistory = computed(
  () => settingsStore.settings?.hub.autoCacheHistory ?? hubStatus.value.autoCacheHistory,
);

const refreshCacheSummary = async () => {
  if (disposed || summaryLoading.value) return;
  summaryLoading.value = true;
  try {
    const summary = await invoke<HubCacheSummary>('hub_get_cache_summary');
    if (!disposed) cacheSummary.value = summary;
  } catch (err) {
    console.warn('[HubSyncCenter] Failed to load cache summary:', err);
  } finally {
    if (!disposed) summaryLoading.value = false;
  }
};

const refreshOutboxStatus = async () => {
  if (disposed || isStandalone.value) return;
  try {
    const status = await invoke<HubOutboxStatusDto>('hub_get_outbox_status');
    if (!disposed) notificationStore.updateHubOutboxStatus(status);
  } catch (err) {
    console.warn('[HubSyncCenter] Failed to load outbox status:', err);
  }
};

const refreshBulkProgress = async () => {
  if (disposed || isStandalone.value) return;
  try {
    const progress = await invoke<HubBulkProgress>('hub_get_bulk_progress');
    if (!disposed && progress) notificationStore.updateHubBulkProgress(progress);
  } catch {
    // Non-fatal; events continue driving progress.
  }
};

const hydrate = () => {
  actionError.value = '';
  void refreshCacheSummary();
  if (!isStandalone.value) {
    void refreshOutboxStatus();
    void refreshBulkProgress();
  }
};

watch(
  () => props.isOpen,
  (open) => {
    if (open) hydrate();
  },
  { immediate: true },
);

watch(
  () => bulkProgress.value.status,
  (status, prev) => {
    if (!props.isOpen) return;
    if (status !== prev && (status === 'completed' || status === 'cancelled' || status === 'error')) {
      void refreshCacheSummary();
    }
  },
);

watch(
  () => hubStatus.value.lastAppliedSeq,
  () => {
    if (props.isOpen) {
      void refreshCacheSummary();
    }
  },
);

onUnmounted(() => {
  disposed = true;
});

const handleSyncNow = async () => {
  if (syncNowBusy.value || !isHubOnline.value) return;
  syncNowBusy.value = true;
  actionError.value = '';
  try {
    const progress = await invoke<HubBulkProgress>('hub_sync_now');
    if (!disposed) {
      notificationStore.updateHubBulkProgress(progress);
      void refreshOutboxStatus();
      void refreshCacheSummary();
    }
  } catch (err) {
    if (!disposed) {
      actionError.value = err instanceof Error ? err.message : String(err);
    }
  } finally {
    if (!disposed) syncNowBusy.value = false;
  }
};

const handleToggleBulkCache = async () => {
  if (bulkActionBusy.value) return;
  if (!isBulkRunning.value && !isHubOnline.value) return;
  bulkActionBusy.value = true;
  actionError.value = '';
  try {
    const progress = await invoke<HubBulkProgress>(
      isBulkRunning.value ? 'hub_cancel_bulk_cache' : 'hub_start_bulk_cache',
    );
    if (!disposed) {
      notificationStore.updateHubBulkProgress(progress);
      if (progress.status !== 'running') {
        void refreshCacheSummary();
      }
    }
  } catch (err) {
    if (!disposed) {
      actionError.value = err instanceof Error ? err.message : String(err);
    }
  } finally {
    if (!disposed) bulkActionBusy.value = false;
  }
};

const handleToggleAutoCache = async (enabled: boolean) => {
  if (autoCacheBusy.value || isStandalone.value) return;
  autoCacheBusy.value = true;
  actionError.value = '';
  try {
    if (!settingsStore.snapshot) {
      await settingsStore.fetchSettings();
    }
    await settingsStore.updateFields({ 'hub.autoCacheHistory': enabled });
  } catch (err) {
    if (!disposed) {
      actionError.value = err instanceof Error ? err.message : String(err);
    }
  } finally {
    if (!disposed) autoCacheBusy.value = false;
  }
};

const handleRetryOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  actionError.value = '';
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_retry_rejected_outbox', {});
    if (!disposed) notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    if (!disposed) actionError.value = err instanceof Error ? err.message : String(err);
  } finally {
    if (!disposed) outboxBusy.value = false;
  }
};

const handleClearOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  actionError.value = '';
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_clear_rejected_outbox', {});
    if (!disposed) notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    if (!disposed) actionError.value = err instanceof Error ? err.message : String(err);
  } finally {
    if (!disposed) outboxBusy.value = false;
  }
};

const openConnectionSettings = () => {
  overlayStore.openSettings('connection');
};
</script>

<template>
  <SlidePage :is-open="props.isOpen" :z-index="props.zIndex">
    <div
      data-testid="hub-sync-center"
      class="flex flex-col h-full w-full bg-[var(--primary-bg)] text-[var(--primary-text)] pointer-events-auto select-none"
    >
      <!-- 顶部固定栏（高密度线性，零毛玻璃） -->
      <header class="shrink-0 flex items-center justify-between gap-3 px-4 pb-3 pt-[calc(var(--vcp-safe-top,24px)+10px)] border-b border-black/10 dark:border-white/10 bg-[var(--secondary-bg)]">
        <div class="flex items-center gap-2 min-w-0">
          <button
            type="button"
            aria-label="返回"
            class="w-9 h-9 -ml-1.5 flex items-center justify-center rounded-lg text-[var(--primary-text)] opacity-80 active:opacity-50 transition-opacity bg-transparent border-0 cursor-pointer"
            @click="emit('close')"
          >
            <ChevronLeft :size="20" />
          </button>
          <div class="flex flex-col min-w-0">
            <h1 class="text-[15px] font-bold tracking-tight truncate">同步中心</h1>
            <span class="text-[10px] font-mono uppercase tracking-wider opacity-50">VChat Hub Sync</span>
          </div>
        </div>

        <button
          type="button"
          :disabled="syncNowBusy || !isHubOnline"
          class="px-3 py-1.5 rounded-lg text-[11px] font-bold flex items-center gap-1.5 bg-blue-500 text-white disabled:opacity-40 active:opacity-80 transition-opacity border-0 cursor-pointer shrink-0"
          @click="handleSyncNow"
        >
          <RefreshCw :size="13" :class="{ 'animate-spin': syncNowBusy || isBulkRunning }" />
          <span>{{ syncNowBusy ? '同步中...' : '立即同步' }}</span>
        </button>
      </header>

      <!-- 主滚动内容区（纯线性分割，无重卡片 / 无厚投影 / 无 backdrop-blur） -->
      <div class="flex-1 min-h-0 overflow-y-auto no-rubber-band px-4 py-4 pb-[calc(var(--vcp-safe-bottom,32px)+24px)] space-y-5">
        <p
          v-if="actionError"
          role="alert"
          class="px-3 py-2 border-l-2 border-l-red-500 bg-red-500/8 text-[11px] font-mono text-red-500 break-words"
        >
          {{ actionError }}
        </p>

        <!-- 1. 连接与水位状态 -->
        <section class="space-y-2.5">
          <div class="flex items-center justify-between text-[10px] font-mono uppercase tracking-[0.14em] opacity-50">
            <span>CONNECTION</span>
            <span class="tabular-nums">SEQ #{{ hubStatus.lastAppliedSeq }}</span>
          </div>

          <div
            class="border border-black/10 dark:border-white/10 border-l-2 rounded-lg bg-[var(--secondary-bg)] px-3.5 py-3 space-y-2"
            :class="connectionBadge.accent"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex items-center gap-2 min-w-0">
                <span class="w-2 h-2 rounded-full shrink-0" :class="connectionBadge.dot"></span>
                <span class="font-mono text-[12px] font-bold tracking-tight truncate">
                  {{ connectionBadge.label }}
                </span>
              </div>
              <span class="font-mono text-[10px] opacity-60 shrink-0">
                CDS: {{ isStandalone ? 'OFF' : (hubStatus.cdsReady ? 'READY' : 'WAIT') }}
              </span>
            </div>

            <p class="text-[11px] opacity-65 leading-relaxed break-words">
              {{ connectionBadge.detail }}
            </p>

            <div
              v-if="!isStandalone && hubStatus.hubEpoch"
              class="pt-1.5 border-t border-black/5 dark:border-white/10 flex items-center justify-between text-[10px] font-mono opacity-50 tabular-nums"
            >
              <span>EPOCH</span>
              <span class="truncate max-w-[68%]">{{ hubStatus.hubEpoch }}</span>
            </div>
          </div>
        </section>

        <!-- 2. 全量 / 增量历史缓存 -->
        <section class="space-y-2.5">
          <div class="flex items-center justify-between text-[10px] font-mono uppercase tracking-[0.14em] opacity-50">
            <span>HISTORY CACHE</span>
            <span v-if="cacheSummary" class="tabular-nums">
              {{ cacheSummary.fullyCachedTopics }}/{{ cacheSummary.totalActiveTopics }}
            </span>
          </div>

          <div class="border border-black/10 dark:border-white/10 rounded-lg bg-[var(--secondary-bg)] divide-y divide-black/5 dark:divide-white/10">
            <div class="px-3.5 py-3 space-y-2.5">
              <div class="flex items-center justify-between gap-3">
                <div class="min-w-0">
                  <div class="text-[12.5px] font-semibold">本机历史文本缓存</div>
                  <p class="mt-0.5 text-[11px] font-mono opacity-65 tabular-nums">
                    <template v-if="cacheSummary">
                      已完整缓存 {{ cacheSummary.fullyCachedTopics }} / {{ cacheSummary.totalActiveTopics }} 话题 · {{ cacheSummary.cachedMessages }} 条消息
                    </template>
                    <template v-else-if="summaryLoading">
                      正在统计本机缓存...
                    </template>
                    <template v-else>
                      暂无缓存统计
                    </template>
                  </p>
                  <p
                    v-if="cacheSummary && cacheSummary.pendingTopics > 0"
                    class="mt-0.5 text-[10px] font-mono text-amber-600 dark:text-amber-400 tabular-nums"
                  >
                    待补全 {{ cacheSummary.pendingTopics }} 个话题（支持断点续传）
                  </p>
                </div>

                <button
                  type="button"
                  :disabled="bulkActionBusy || (!isBulkRunning && !isHubOnline)"
                  class="px-2.5 py-1.5 rounded-md font-mono text-[10.5px] font-bold border transition-opacity active:opacity-70 disabled:opacity-40 cursor-pointer shrink-0"
                  :class="isBulkRunning
                    ? 'border-red-500/40 text-red-500 bg-transparent'
                    : 'border-black/15 dark:border-white/15 text-[var(--primary-text)] bg-transparent'"
                  @click="handleToggleBulkCache"
                >
                  {{ isBulkRunning ? '取消' : '补全全部历史' }}
                </button>
              </div>

              <!-- 2px 线性进度条 -->
              <div v-if="isBulkRunning" class="space-y-1">
                <div class="h-0.5 w-full bg-black/10 dark:bg-white/10 overflow-hidden">
                  <div
                    class="h-full bg-blue-500 transition-[width] duration-200"
                    :style="{ width: `${bulkProgressPercent}%` }"
                  ></div>
                </div>
              </div>

              <p
                v-if="bulkStatusLine"
                class="text-[10.5px] font-mono tabular-nums pl-2.5 border-l-2"
                :class="bulkProgress.status === 'error'
                  ? 'border-l-red-500 text-red-500'
                  : bulkProgress.status === 'running'
                    ? 'border-l-blue-500 opacity-85'
                    : 'border-l-gray-400 opacity-60'"
              >
                {{ bulkStatusLine }}
              </p>
            </div>

            <div class="px-3.5 py-3 flex items-center justify-between gap-3">
              <div class="min-w-0">
                <div class="text-[12.5px] font-semibold">自动后台全量镜像</div>
                <p class="mt-0.5 text-[10.5px] opacity-55 leading-snug">
                  开启后在线自动后台拉齐全部纯文本历史（关闭则按需懒拉；附件始终按需下载）
                </p>
              </div>
              <SettingsSwitch
                :model-value="autoCacheHistory"
                :disabled="isStandalone || autoCacheBusy"
                aria-label="自动后台全量镜像"
                class="shrink-0"
                @update:model-value="handleToggleAutoCache"
              />
            </div>
          </div>
        </section>

        <!-- 3. 本地写队列 (Outbox) -->
        <section class="space-y-2.5">
          <div class="flex items-center justify-between text-[10px] font-mono uppercase tracking-[0.14em] opacity-50">
            <span>OUTBOX QUEUE</span>
            <span class="tabular-nums">
              PENDING {{ outboxPendingCount }} · REJECTED {{ outboxRejectedCount }}
            </span>
          </div>

          <div class="border border-black/10 dark:border-white/10 rounded-lg bg-[var(--secondary-bg)] divide-y divide-black/5 dark:divide-white/10">
            <div class="px-3.5 py-3 flex items-center justify-between gap-2">
              <div class="text-[11px] font-mono tabular-nums opacity-75">
                <template v-if="isStandalone">
                  单机模式不启用写队列
                </template>
                <template v-else-if="outboxPendingCount === 0 && outboxRejectedCount === 0">
                  队列已清空 · 无待发或冲突变更
                </template>
                <template v-else>
                  <span>待发 {{ outboxPendingCount }}</span>
                  <span v-if="outboxStatus.inflightCount > 0" class="opacity-65">
                    （发送中 {{ outboxStatus.inflightCount }}）
                  </span>
                  <span v-if="outboxRejectedCount > 0" class="ml-2 text-red-500 dark:text-red-400">
                    冲突 {{ outboxRejectedCount }}
                  </span>
                </template>
              </div>

              <div v-if="!isStandalone && outboxRejectedCount > 0" class="flex items-center gap-1.5 shrink-0">
                <button
                  type="button"
                  :disabled="outboxBusy"
                  class="px-2 py-1 rounded font-mono text-[10px] font-bold border border-black/15 dark:border-white/15 bg-transparent text-[var(--primary-text)] active:opacity-60 disabled:opacity-40 cursor-pointer"
                  @click="handleRetryOutbox"
                >
                  全部重试
                </button>
                <button
                  type="button"
                  :disabled="outboxBusy"
                  class="px-2 py-1 rounded font-mono text-[10px] border border-black/15 dark:border-white/15 bg-transparent text-[var(--secondary-text)] active:opacity-60 disabled:opacity-40 cursor-pointer"
                  @click="handleClearOutbox"
                >
                  清除冲突
                </button>
              </div>
            </div>

            <div
              v-if="!isStandalone && outboxStatus.rejectedItems.length > 0"
              class="max-h-56 overflow-y-auto divide-y divide-black/5 dark:divide-white/10"
            >
              <div
                v-for="item in outboxStatus.rejectedItems"
                :key="item.opId"
                class="px-3.5 py-2.5 border-l-2 border-l-red-500 space-y-0.5"
              >
                <div class="flex items-center justify-between gap-2 font-mono text-[10.5px]">
                  <span class="font-bold text-red-500 dark:text-red-400 truncate">{{ item.opType }}</span>
                  <span class="opacity-50 truncate max-w-[55%]">{{ item.topicId || item.scopeKey }}</span>
                </div>
                <p v-if="item.lastError" class="text-[10.5px] font-mono opacity-65 break-words leading-snug">
                  {{ item.lastError }}
                </p>
              </div>
            </div>
          </div>
        </section>

        <!-- 4. 底部跳转设置入口 -->
        <section>
          <button
            type="button"
            class="w-full px-3.5 py-3 rounded-lg border border-black/10 dark:border-white/10 bg-[var(--secondary-bg)] flex items-center justify-between gap-3 text-left active:opacity-70 transition-opacity cursor-pointer"
            @click="openConnectionSettings"
          >
            <div class="flex items-center gap-2.5 min-w-0">
              <Settings :size="15" class="opacity-65 shrink-0" />
              <div class="min-w-0">
                <div class="text-[12.5px] font-semibold">连接与中枢设置</div>
                <p class="text-[10.5px] opacity-55 truncate">
                  配置中枢地址、令牌、连通性测试或切换单机模式
                </p>
              </div>
            </div>
            <ChevronRight :size="16" class="opacity-45 shrink-0" />
          </button>
        </section>
      </div>
    </div>
  </SlidePage>
</template>
