<script setup lang="ts">
import { computed, nextTick, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import {
  ChevronRight,
  Cloud,
  Cpu,
  RefreshCw,
  RotateCcw,
  Settings,
  Trash2,
} from '@lucide/vue';
import VcpSheet from './VcpSheet.vue';
import { useNotificationStore, type HubOutboxStatusDto } from '../../core/stores/notification';
import { useSettingsStore } from '../../core/stores/settings';
import { useOverlayStore } from '../../core/stores/overlay';

const props = defineProps<{
  errorTooltip?: string;
}>();

const notificationStore = useNotificationStore();
const settingsStore = useSettingsStore();
const overlayStore = useOverlayStore();

const sheetOpen = ref(false);
const outboxBusy = ref(false);
const actionError = ref('');

const hubStatus = computed(() => notificationStore.hubStatus);
const outboxStatus = computed(() => notificationStore.hubOutboxStatus);
const coreStatus = computed(() => notificationStore.vcpCoreStatus);
const logStatus = computed(() => notificationStore.vcpStatus);
const hasToolBoxUrl = computed(() => Boolean(settingsStore.settings?.server.url?.trim()));
const isHubMode = computed(() => !hubStatus.value.standaloneMode);

const outboxActiveCount = computed(
  () =>
    outboxStatus.value.pendingCount
    + outboxStatus.value.inflightCount
    + outboxStatus.value.retryWaitCount,
);
const outboxFailedCount = computed(
  () => outboxStatus.value.rejectedCount + outboxStatus.value.deadLetterCount,
);
const outboxTotalCount = computed(() => outboxActiveCount.value + outboxFailedCount.value);

const outboxPillBadge = computed<{ count: number; isError: boolean } | null>(() => {
  if (!isHubMode.value || outboxTotalCount.value === 0) return null;
  if (outboxFailedCount.value > 0) return { count: outboxFailedCount.value, isError: true };
  return { count: outboxActiveCount.value, isError: false };
});

const outboxMetaText = computed(() => {
  const parts: string[] = [];
  if (outboxActiveCount.value > 0) parts.push(`PENDING ${outboxActiveCount.value}`);
  if (outboxFailedCount.value > 0) parts.push(`REJECTED ${outboxFailedCount.value}`);
  return parts.join(' · ');
});

const statusConfig = computed(() => {
  const core = coreStatus.value.status;

  if (isHubMode.value) {
    if (core === 'error') {
      return {
        dot: 'bg-red-500',
        ring: 'ring-red-500/20',
        badge: 'bg-red-500/12 text-red-600 dark:text-red-400',
        text: 'CORE ERROR',
      };
    }
    if (hubStatus.value.state === 'online' && hubStatus.value.cdsReady) {
      return {
        dot: 'bg-emerald-500',
        ring: 'ring-emerald-500/20',
        badge: 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400',
        text: 'HUB ONLINE',
      };
    }
    if (
      hubStatus.value.state === 'reconciling'
      || core === 'initializing'
      || core === 'connecting'
      || core === 'optimizing'
    ) {
      return {
        dot: 'bg-amber-500',
        ring: 'ring-amber-500/20',
        badge: 'bg-amber-500/12 text-amber-600 dark:text-amber-400',
        text: 'SYNCING',
      };
    }
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      ring: 'ring-zinc-400/20',
      badge: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
      text: hasToolBoxUrl.value ? 'LOCAL' : 'OFFLINE',
    };
  }

  if (core === 'error') {
    return {
      dot: 'bg-red-500',
      ring: 'ring-red-500/20',
      badge: 'bg-red-500/12 text-red-600 dark:text-red-400',
      text: 'CORE ERROR',
    };
  }

  if (logStatus.value.status !== 'connected') {
    return {
      dot: 'bg-red-500',
      ring: 'ring-red-500/20',
      badge: 'bg-red-500/12 text-red-600 dark:text-red-400',
      text: 'LOG OFFLINE',
    };
  }

  switch (core) {
    case 'ready':
      return {
        dot: 'bg-emerald-500',
        ring: 'ring-emerald-500/20',
        badge: 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400',
        text: 'CORE ACTIVE',
      };
    case 'initializing':
    case 'connecting':
    case 'optimizing':
      return {
        dot: 'bg-amber-500',
        ring: 'ring-amber-500/20',
        badge: 'bg-amber-500/12 text-amber-600 dark:text-amber-400',
        text: 'BOOTING',
      };
    default:
      return {
        dot: 'bg-zinc-400 dark:bg-zinc-500',
        ring: 'ring-zinc-400/20',
        badge: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
        text: 'OFFLINE',
      };
  }
});

const sheetSubtitle = computed(() => {
  if (!isHubMode.value) {
    return coreStatus.value.message || 'STANDALONE DIRECT ENGINE';
  }
  const hub = hubStatus.value;
  if (!hub.configured) {
    return 'HUB UNCONFIGURED';
  }
  const parts = [`SEQ #${hub.lastAppliedSeq}`];
  if (hub.hubEpoch) {
    parts.push(`EPOCH ${hub.hubEpoch.slice(0, 8)}`);
  }
  return parts.join(' · ');
});

const hubChannelSummary = computed(() => {
  const hub = hubStatus.value;
  if (hub.standaloneMode) {
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      accent: '',
      tag: 'DISABLED',
      tagClass: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
      detail: '已停用 VChat 中枢连接与离线写队列',
      meta: '',
    };
  }
  if (hub.state === 'online' && hub.cdsReady) {
    return {
      dot: 'bg-emerald-500',
      accent: 'bg-emerald-500',
      tag: 'ONLINE',
      tagClass: 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400',
      detail: '实时目录、流式推送与同步通道均已就绪',
      meta: `CDS READY · SEQ #${hub.lastAppliedSeq}`,
    };
  }
  if (hub.state === 'reconciling') {
    return {
      dot: 'bg-amber-500',
      accent: 'bg-amber-500',
      tag: 'SYNCING',
      tagClass: 'bg-amber-500/12 text-amber-600 dark:text-amber-400',
      detail: '正在与桌面中枢追平目录与变更水位',
      meta: `SEQ #${hub.lastAppliedSeq}`,
    };
  }
  if (!hub.configured) {
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      accent: '',
      tag: 'UNCONFIGURED',
      tagClass: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
      detail: '尚未配置中枢地址或访问令牌',
      meta: '',
    };
  }
  return {
    dot: 'bg-zinc-400 dark:bg-zinc-500',
    accent: '',
    tag: hub.cdsReady ? 'FALLBACK' : 'OFFLINE',
    tagClass: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
    detail: hub.lastError || '等待中枢重连，已自动回退本地通道',
    meta: hub.lastAppliedSeq > 0 ? `LAST SEQ #${hub.lastAppliedSeq}` : '',
  };
});

const localChannelSummary = computed(() => {
  const core = coreStatus.value.status;
  const log = logStatus.value.status;
  const logText = log === 'connected'
    ? 'VCPLog 已连接'
    : log === 'connecting'
      ? 'VCPLog 重连中'
      : 'VCPLog 未连接';

  if (core === 'error') {
    return {
      dot: 'bg-red-500',
      accent: 'bg-red-500',
      tag: 'ERROR',
      tagClass: 'bg-red-500/12 text-red-600 dark:text-red-400',
      detail: coreStatus.value.message || '本地核心引擎异常',
      meta: logText,
    };
  }
  if (core === 'ready') {
    const directReady = log === 'connected' || hasToolBoxUrl.value;
    return {
      dot: directReady ? 'bg-emerald-500' : 'bg-zinc-400 dark:bg-zinc-500',
      accent: directReady ? 'bg-emerald-500' : '',
      tag: directReady ? 'READY' : 'CACHED',
      tagClass: directReady
        ? 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400'
        : 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
      detail: hasToolBoxUrl.value ? '本地核心就绪，ToolBox 直连通道可用' : '本地核心就绪，当前仅使用离线缓存',
      meta: logText,
    };
  }
  return {
    dot: 'bg-amber-500',
    accent: 'bg-amber-500',
    tag: 'BOOTING',
    tagClass: 'bg-amber-500/12 text-amber-600 dark:text-amber-400',
    detail: coreStatus.value.message || '本地核心引擎正在初始化',
    meta: logText,
  };
});

const bulkRunning = computed(() => hubStatus.value.bulk?.status === 'running');
const bulkPercent = computed(() => {
  const bulk = hubStatus.value.bulk;
  if (!bulk || bulk.totalTopics <= 0) return 0;
  return Math.min(100, Math.round((bulk.completedTopics / bulk.totalTopics) * 100));
});
const bulkSummaryText = computed(() => {
  const bulk = hubStatus.value.bulk;
  if (!bulk || bulk.status !== 'running') return '';
  return `全量缓存中 ${bulk.completedTopics}/${bulk.totalTopics} 话题 · ${bulk.syncedMessages} 条`;
});

const triggerTooltip = computed(
  () => props.errorTooltip || coreStatus.value.message || statusConfig.value.text,
);

const refreshOutboxStatus = async () => {
  if (!isHubMode.value) return;
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_get_outbox_status');
    notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    console.warn('[CoreStatusIndicator] Failed to read outbox status:', err);
  }
};

const openSyncCenter = () => {
  sheetOpen.value = false;
  void nextTick(() => {
    overlayStore.openHubSyncCenter();
  });
};

const openConnectionSettings = () => {
  sheetOpen.value = false;
  void nextTick(() => {
    overlayStore.openSettings('connection');
  });
};

const handleRetryOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  actionError.value = '';
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_retry_rejected_outbox', {});
    notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    actionError.value = err instanceof Error ? err.message : String(err);
  } finally {
    outboxBusy.value = false;
  }
};

const handleClearOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  actionError.value = '';
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_clear_rejected_outbox', {});
    notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    actionError.value = err instanceof Error ? err.message : String(err);
  } finally {
    outboxBusy.value = false;
  }
};

watch(sheetOpen, (open) => {
  if (open) {
    actionError.value = '';
    if (isHubMode.value) {
      void refreshOutboxStatus();
    }
  }
});
</script>

<template>
  <div class="min-w-0 flex items-center">
    <button
      type="button"
      class="group flex flex-col items-start justify-center min-w-0 max-w-full min-h-10 -ml-1.5 pl-1.5 pr-2 py-0.5 rounded-xl bg-transparent border-0 text-left select-none cursor-pointer transition-colors hover:bg-black/4 dark:hover:bg-white/6 active:bg-black/8 dark:active:bg-white/10"
      :title="triggerTooltip"
      :aria-label="`连接状态：${statusConfig.text}，点击查看详情`"
      :aria-expanded="sheetOpen"
      aria-haspopup="dialog"
      @click="sheetOpen = true"
    >
      <slot />

      <div class="flex items-center gap-1.5 min-w-0 max-w-full" :class="$slots.default ? 'mt-0.5' : ''">
        <!-- 静态 6px 精密状态灯 + 柔和语义环，零常驻刷新 -->
        <span
          data-testid="core-status-dot"
          aria-hidden="true"
          class="w-1.5 h-1.5 shrink-0 rounded-full ring-2 transition-colors duration-300"
          :class="[statusConfig.dot, statusConfig.ring]"
        />
        <span class="font-mono text-[10px] font-semibold uppercase tracking-[0.04em] leading-none text-[var(--secondary-text)] opacity-80 truncate">
          {{ statusConfig.text }}
        </span>
        <span
          v-if="outboxPillBadge"
          data-testid="core-status-outbox-badge"
          class="inline-flex items-center px-1 py-[1px] rounded font-mono text-[9px] font-bold tabular-nums leading-none shrink-0"
          :class="outboxPillBadge.isError
            ? 'bg-red-500/15 text-red-600 dark:text-red-400'
            : 'bg-amber-500/15 text-amber-600 dark:text-amber-400'"
        >
          {{ outboxPillBadge.isError ? `!${outboxPillBadge.count}` : outboxPillBadge.count }}
        </span>
        <ChevronRight
          :size="11"
          class="shrink-0 text-[var(--secondary-text)] opacity-45 transition-transform duration-150 group-active:translate-x-0.5"
          aria-hidden="true"
        />
      </div>
    </button>

    <VcpSheet
      v-model="sheetOpen"
      title="连接状态"
      :eyebrow="isHubMode ? 'DUAL-CHANNEL' : 'STANDALONE'"
      :subtitle="sheetSubtitle"
      modal-id-prefix="ConnectionStatusSheet"
    >
      <template #header-meta>
        <span
          class="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-md font-mono text-[10px] font-bold tracking-tight shrink-0"
          :class="statusConfig.badge"
        >
          <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="statusConfig.dot" aria-hidden="true" />
          <span>{{ statusConfig.text }}</span>
        </span>
      </template>

      <div data-testid="dual-channel-status-card" class="space-y-4 py-1 select-none">
        <p
          v-if="actionError"
          role="alert"
          class="relative pl-3 pr-2 py-2 bg-red-500/8 text-[11px] font-mono text-red-600 dark:text-red-400 break-words"
        >
          <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500" aria-hidden="true" />
          {{ actionError }}
        </p>

        <!-- 1. 双通道状态 -->
        <section aria-labelledby="connection-channels-heading">
          <div class="flex items-center justify-between px-2 pb-1.5">
            <h3
              id="connection-channels-heading"
              class="font-mono text-[10px] font-bold uppercase tracking-[0.14em] text-[var(--secondary-text)]"
            >
              Channels
            </h3>
          </div>

          <div class="divide-y divide-black/6 dark:divide-white/8 border-y border-black/8 dark:border-white/8">
            <!-- VChat 中枢通道 -->
            <div class="relative px-3 py-3 flex items-start gap-3">
              <span
                v-if="hubChannelSummary.accent"
                class="absolute left-0 top-2 bottom-2 w-[2px] rounded-r"
                :class="hubChannelSummary.accent"
                aria-hidden="true"
              />
              <Cloud :size="17" class="shrink-0 mt-0.5 opacity-70" aria-hidden="true" />
              <div class="min-w-0 flex-1 space-y-1">
                <div class="flex items-center justify-between gap-2">
                  <span class="text-[13px] font-semibold text-[var(--primary-text)]">VChat 中枢</span>
                  <span
                    class="inline-flex items-center gap-1.5 px-1.5 py-0.5 rounded font-mono text-[10px] font-bold tracking-tight shrink-0"
                    :class="hubChannelSummary.tagClass"
                  >
                    <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="hubChannelSummary.dot" aria-hidden="true" />
                    <span>{{ hubChannelSummary.tag }}</span>
                  </span>
                </div>
                <p class="text-[11px] text-[var(--secondary-text)] leading-snug break-words">
                  {{ hubChannelSummary.detail }}
                </p>
                <p
                  v-if="hubChannelSummary.meta"
                  class="font-mono text-[10px] text-[var(--secondary-text)] opacity-75 tabular-nums truncate"
                >
                  {{ hubChannelSummary.meta }}
                </p>

                <div v-if="bulkRunning" class="pt-1 space-y-1">
                  <div class="h-0.5 w-full bg-black/10 dark:bg-white/10 overflow-hidden rounded-full">
                    <div
                      class="h-full bg-[var(--highlight-text)] transition-[width] duration-200"
                      :style="{ width: `${bulkPercent}%` }"
                    />
                  </div>
                  <p class="font-mono text-[10px] text-[var(--highlight-text)] tabular-nums truncate">
                    {{ bulkSummaryText }}
                  </p>
                </div>
              </div>
            </div>

            <!-- 本地引擎与直连通道 -->
            <div class="relative px-3 py-3 flex items-start gap-3">
              <span
                v-if="localChannelSummary.accent"
                class="absolute left-0 top-2 bottom-2 w-[2px] rounded-r"
                :class="localChannelSummary.accent"
                aria-hidden="true"
              />
              <Cpu :size="17" class="shrink-0 mt-0.5 opacity-70" aria-hidden="true" />
              <div class="min-w-0 flex-1 space-y-1">
                <div class="flex items-center justify-between gap-2">
                  <span class="text-[13px] font-semibold text-[var(--primary-text)]">本地引擎与直连</span>
                  <span
                    class="inline-flex items-center gap-1.5 px-1.5 py-0.5 rounded font-mono text-[10px] font-bold tracking-tight shrink-0"
                    :class="localChannelSummary.tagClass"
                  >
                    <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="localChannelSummary.dot" aria-hidden="true" />
                    <span>{{ localChannelSummary.tag }}</span>
                  </span>
                </div>
                <p class="text-[11px] text-[var(--secondary-text)] leading-snug break-words">
                  {{ localChannelSummary.detail }}
                </p>
                <p class="font-mono text-[10px] text-[var(--secondary-text)] opacity-75 truncate">
                  {{ localChannelSummary.meta }}
                </p>
              </div>
            </div>
          </div>
        </section>

        <!-- 2. 离线写队列（仅在 Hub 模式存在待发或冲突变更时出现） -->
        <section
          v-if="isHubMode && outboxTotalCount > 0"
          data-testid="hub-outbox-row"
          aria-labelledby="connection-outbox-heading"
        >
          <div class="flex items-center justify-between px-2 pb-1.5 gap-2">
            <h3
              id="connection-outbox-heading"
              class="font-mono text-[10px] font-bold uppercase tracking-[0.14em] text-[var(--secondary-text)]"
            >
              Outbox Queue
            </h3>
            <span
              class="font-mono text-[10px] font-bold tabular-nums"
              :class="outboxFailedCount > 0 ? 'text-red-500 dark:text-red-400' : 'text-amber-600 dark:text-amber-400'"
            >
              {{ outboxMetaText }}
            </span>
          </div>

          <div class="divide-y divide-black/6 dark:divide-white/8 border-y border-black/8 dark:border-white/8">
            <div class="px-3 py-2.5 flex items-center justify-between gap-2">
              <div class="text-[12px] text-[var(--secondary-text)] tabular-nums">
                <span v-if="outboxActiveCount > 0">待同步 {{ outboxActiveCount }} 项</span>
                <span v-if="outboxActiveCount > 0 && outboxFailedCount > 0" class="mx-1.5 opacity-40">·</span>
                <span v-if="outboxFailedCount > 0" class="text-red-500 dark:text-red-400 font-semibold">
                  冲突 {{ outboxFailedCount }} 项
                </span>
              </div>

              <div v-if="outboxFailedCount > 0" class="flex items-center gap-2 shrink-0">
                <button
                  type="button"
                  :disabled="outboxBusy"
                  class="min-h-9 px-2.5 rounded-lg border border-black/12 dark:border-white/15 bg-black/4 dark:bg-white/6 text-[11px] font-semibold text-[var(--primary-text)] inline-flex items-center gap-1 active:opacity-65 disabled:opacity-40 cursor-pointer"
                  @click="handleRetryOutbox"
                >
                  <RotateCcw :size="12" aria-hidden="true" />
                  <span>重试</span>
                </button>
                <button
                  type="button"
                  :disabled="outboxBusy"
                  class="min-h-9 px-2.5 rounded-lg border border-black/10 dark:border-white/12 bg-transparent text-[11px] font-semibold text-[var(--secondary-text)] inline-flex items-center gap-1 active:opacity-65 disabled:opacity-40 cursor-pointer"
                  @click="handleClearOutbox"
                >
                  <Trash2 :size="12" aria-hidden="true" />
                  <span>清除</span>
                </button>
              </div>
            </div>

            <div
              v-if="outboxStatus.rejectedItems.length > 0"
              data-testid="hub-outbox-rejected-list"
              class="max-h-36 overflow-y-auto divide-y divide-black/6 dark:divide-white/8"
            >
              <div
                v-for="item in outboxStatus.rejectedItems"
                :key="item.opId"
                class="relative pl-3.5 pr-3 py-2 font-mono text-[10.5px] leading-snug"
              >
                <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500/80" aria-hidden="true" />
                <div class="truncate font-semibold text-red-500 dark:text-red-400">{{ item.opType }}</div>
                <div v-if="item.lastError" class="text-[10px] text-[var(--secondary-text)] break-words mt-0.5">
                  {{ item.lastError }}
                </div>
              </div>
            </div>
          </div>
        </section>
      </div>

      <template #footer>
        <div :class="isHubMode ? 'grid grid-cols-2 gap-2.5' : 'flex'">
          <button
            type="button"
            class="min-h-11 px-3 rounded-xl text-[13px] font-bold flex items-center justify-center gap-2 transition-opacity active:opacity-70 cursor-pointer"
            :class="isHubMode
              ? 'border border-black/10 dark:border-white/15 bg-black/5 dark:bg-white/8 text-[var(--primary-text)]'
              : 'w-full border border-[var(--highlight-text)] bg-[var(--vcp-highlight-bg-10)] text-[var(--highlight-text)]'"
            @click="openConnectionSettings"
          >
            <Settings :size="15" class="shrink-0" aria-hidden="true" />
            <span>{{ isHubMode ? '连接设置' : '连接与中枢设置' }}</span>
          </button>

          <button
            v-if="isHubMode"
            type="button"
            class="min-h-11 px-3 rounded-xl border border-[var(--highlight-text)] bg-[var(--vcp-highlight-bg-10)] text-[var(--highlight-text)] text-[13px] font-bold flex items-center justify-center gap-2 transition-opacity active:opacity-70 cursor-pointer"
            @click="openSyncCenter"
          >
            <RefreshCw :size="15" class="shrink-0" aria-hidden="true" />
            <span>同步中心</span>
          </button>
        </div>
      </template>
    </VcpSheet>
  </div>
</template>
