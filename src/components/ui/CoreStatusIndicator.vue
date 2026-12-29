<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { useNotificationStore, type HubOutboxStatusDto } from '../../core/stores/notification';
import { useSettingsStore } from '../../core/stores/settings';
import { useOverlayStore } from '../../core/stores/overlay';

const notificationStore = useNotificationStore();
const settingsStore = useSettingsStore();
const overlayStore = useOverlayStore();

const rootRef = ref<HTMLElement | null>(null);
const cardOpen = ref(false);

const hubStatus = computed(() => notificationStore.hubStatus);
const outboxStatus = computed(() => notificationStore.hubOutboxStatus);
const coreStatus = computed(() => notificationStore.vcpCoreStatus);
const logStatus = computed(() => notificationStore.vcpStatus);
const hasToolBoxUrl = computed(() => Boolean(settingsStore.settings?.server.url?.trim()));
const isHubMode = computed(() => !hubStatus.value.standaloneMode);
const outboxBusy = ref(false);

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

const outboxSummaryText = computed(() => {
  const parts: string[] = [];
  if (outboxActiveCount.value > 0) parts.push(`${outboxActiveCount.value} PENDING`);
  if (outboxFailedCount.value > 0) parts.push(`${outboxFailedCount.value} REJECTED`);
  return parts.length > 0 ? `OUTBOX: ${parts.join(' · ')}` : '';
});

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
  cardOpen.value = false;
  overlayStore.openHubSyncCenter();
};

const handleRetryOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_retry_rejected_outbox', {});
    notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    console.warn('[CoreStatusIndicator] Failed to retry rejected outbox:', err);
  } finally {
    outboxBusy.value = false;
  }
};

const handleClearOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_clear_rejected_outbox', {});
    notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    console.warn('[CoreStatusIndicator] Failed to clear rejected outbox:', err);
  } finally {
    outboxBusy.value = false;
  }
};

const statusConfig = computed(() => {
  const core = coreStatus.value.status;

  if (isHubMode.value) {
    // 默认 Hub 模式：Core Error (红) > HUB ONLINE (绿) > HUB SYNCING (黄) > LOCAL · READY/OFFLINE (灰)
    if (core === 'error') {
      return {
        color: 'bg-red-500',
        border: 'border-l-red-500',
        text: 'Core Error',
      };
    }
    if (hubStatus.value.state === 'online' && hubStatus.value.cdsReady) {
      return {
        color: 'bg-green-500',
        border: 'border-l-green-500',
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
        color: 'bg-yellow-500',
        border: 'border-l-yellow-500',
        text: 'HUB SYNCING',
      };
    }
    return {
      color: 'bg-gray-400',
      border: 'border-l-gray-400',
      text: hasToolBoxUrl.value ? 'LOCAL · READY' : 'LOCAL · OFFLINE',
    };
  }

  // 单机模式：纯本地直连状态，无 Hub 状态噪音
  if (logStatus.value.status !== 'connected') {
    return {
      color: 'bg-red-500',
      border: 'border-l-red-500',
      text: 'VCPLog 未连接',
    };
  }

  switch (core) {
    case 'ready':
      return {
        color: 'bg-green-500',
        border: 'border-l-green-500',
        text: 'Core Active',
      };
    case 'initializing':
    case 'connecting':
    case 'optimizing':
      return {
        color: 'bg-yellow-500',
        border: 'border-l-yellow-500',
        text: 'Booting...',
      };
    case 'error':
      return {
        color: 'bg-red-500',
        border: 'border-l-red-500',
        text: 'Core Error',
      };
    default:
      return {
        color: 'bg-gray-400',
        border: 'border-l-gray-400',
        text: 'Unknown',
      };
  }
});

const hubChannelSummary = computed(() => {
  const hub = hubStatus.value;
  if (hub.standaloneMode) {
    return {
      dot: 'bg-gray-400',
      label: '单机模式',
      detail: '已停用中枢连接与离线写队列',
    };
  }
  if (hub.state === 'online' && hub.cdsReady) {
    return {
      dot: 'bg-green-500',
      label: 'ONLINE · CDS READY',
      detail: `SEQ #${hub.lastAppliedSeq}`,
    };
  }
  if (hub.state === 'reconciling') {
    return {
      dot: 'bg-yellow-500',
      label: 'SYNCING',
      detail: `SEQ #${hub.lastAppliedSeq}`,
    };
  }
  return {
    dot: 'bg-gray-400',
    label: hub.cdsReady ? 'FALLBACK' : 'OFFLINE',
    detail: hub.lastError || (hub.configured ? '等待重连，已回退本地通道' : '未配置中枢地址或令牌'),
  };
});

const localChannelSummary = computed(() => {
  const core = coreStatus.value.status;
  const log = logStatus.value.status;
  const dot = core === 'error'
    ? 'bg-red-500'
    : core === 'ready'
      ? (log === 'connected' || hasToolBoxUrl.value ? 'bg-green-500' : 'bg-gray-400')
      : 'bg-yellow-500';
  const coreText = core === 'ready' ? 'CORE READY' : core === 'error' ? 'CORE ERROR' : 'BOOTING';
  const logText = log === 'connected' ? 'VCPLog 已连' : log === 'connecting' ? 'VCPLog 重连中' : 'VCPLog 未连';
  return {
    dot,
    label: `${coreText} · ${hasToolBoxUrl.value ? '直连可用' : '离线缓存'}`,
    detail: logText,
  };
});

const bulkLine = computed(() => {
  const bulk = hubStatus.value.bulk;
  if (!bulk || bulk.status !== 'running') return '';
  return `全量缓存中 ${bulk.completedTopics}/${bulk.totalTopics} 话题 · ${bulk.syncedMessages} 条`;
});

const toggleCard = () => {
  cardOpen.value = !cardOpen.value;
};

const handleDocumentPointerDown = (event: Event) => {
  if (!cardOpen.value) return;
  const target = event.target;
  if (target instanceof Node && rootRef.value?.contains(target)) return;
  cardOpen.value = false;
};

const handleKeydown = (event: KeyboardEvent) => {
  if (event.key === 'Escape' && cardOpen.value) {
    cardOpen.value = false;
  }
};

watch(cardOpen, (open) => {
  if (open && isHubMode.value) {
    void refreshOutboxStatus();
  }
  if (typeof document === 'undefined') return;
  if (open) {
    document.addEventListener('pointerdown', handleDocumentPointerDown, true);
    document.addEventListener('keydown', handleKeydown);
  } else {
    document.removeEventListener('pointerdown', handleDocumentPointerDown, true);
    document.removeEventListener('keydown', handleKeydown);
  }
});

onUnmounted(() => {
  if (typeof document === 'undefined') return;
  document.removeEventListener('pointerdown', handleDocumentPointerDown, true);
  document.removeEventListener('keydown', handleKeydown);
});
</script>

<template>
  <div ref="rootRef" class="relative inline-flex items-center">
    <button
      type="button"
      class="flex items-center gap-1.5 select-none bg-transparent border-0 p-0 text-left cursor-pointer active:opacity-70 transition-opacity"
      :title="coreStatus.message"
      :aria-label="statusConfig.text"
      :aria-expanded="cardOpen"
      @click="toggleCard"
    >
      <!-- 所有状态使用静态 6px 语义圆点与等宽文字，无常驻脉冲，零 backdrop-blur -->
      <span
        data-testid="core-status-dot"
        aria-hidden="true"
        class="w-1.5 h-1.5 shrink-0 rounded-full transition-colors duration-300"
        :class="statusConfig.color"
      ></span>
      <span class="text-[9px] opacity-50 uppercase font-mono tracking-tighter">
        {{ statusConfig.text }}
      </span>
      <span
        v-if="outboxPillBadge"
        data-testid="core-status-outbox-badge"
        class="inline-flex items-center gap-1 text-[9px] font-mono tabular-nums font-bold"
        :class="outboxPillBadge.isError ? 'text-red-500 dark:text-red-400' : 'text-amber-600 dark:text-amber-400'"
      >
        <span
          aria-hidden="true"
          class="w-1 h-1 rounded-full shrink-0"
          :class="outboxPillBadge.isError ? 'bg-red-500' : 'bg-amber-500'"
        ></span>
        <span>· {{ outboxPillBadge.count }}</span>
      </span>
    </button>

    <!-- 原位展开实底双通道状态卡（禁用毛玻璃 / 禁用大阴影 / 语义层级 z-local） -->
    <div
      v-if="cardOpen"
      data-testid="dual-channel-status-card"
      role="region"
      aria-label="双通道连接状态"
      class="absolute left-0 top-full mt-2 w-68 max-w-[84vw] z-local rounded-xl border border-black/10 dark:border-white/15 border-l-2 bg-[var(--secondary-bg)] text-[var(--primary-text)] shadow-sm px-3 py-2.5 space-y-2 select-none"
      :class="statusConfig.border"
    >
      <div class="flex items-center justify-between gap-2 text-[10px] font-mono uppercase tracking-wider opacity-60">
        <span>{{ isHubMode ? 'DUAL-CHANNEL STATUS' : 'LOCAL STANDALONE' }}</span>
        <span v-if="isHubMode && hubStatus.autoCacheHistory">AUTO-CACHE</span>
      </div>

      <div class="space-y-1 border-t border-black/5 dark:border-white/10 pt-2">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[11px] font-semibold">VChat 中枢</span>
          <span class="flex items-center gap-1.5 text-[10px] font-mono opacity-80">
            <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="hubChannelSummary.dot"></span>
            <span>{{ hubChannelSummary.label }}</span>
          </span>
        </div>
        <p class="text-[10px] font-mono opacity-55 truncate tabular-nums">
          {{ hubChannelSummary.detail }}
        </p>
        <p v-if="bulkLine" class="text-[10px] font-mono text-amber-600 dark:text-amber-400 truncate tabular-nums">
          {{ bulkLine }}
        </p>
        <div
          v-if="isHubMode && outboxTotalCount > 0"
          data-testid="hub-outbox-row"
          class="space-y-1.5 pt-1"
        >
          <div class="flex items-center justify-between gap-2">
            <span
              class="text-[10px] font-mono truncate tabular-nums"
              :class="outboxFailedCount > 0 ? 'text-red-500 dark:text-red-400' : 'opacity-65'"
            >
              {{ outboxSummaryText }}
            </span>
            <div v-if="outboxFailedCount > 0" class="flex items-center gap-1 shrink-0">
              <button
                type="button"
                :disabled="outboxBusy"
                class="px-1.5 py-0.5 rounded font-mono text-[9px] border border-black/10 dark:border-white/15 bg-transparent text-[var(--primary-text)] active:opacity-60 disabled:opacity-40 cursor-pointer"
                @click="handleRetryOutbox"
              >
                重试
              </button>
              <button
                type="button"
                :disabled="outboxBusy"
                class="px-1.5 py-0.5 rounded font-mono text-[9px] border border-black/10 dark:border-white/15 bg-transparent text-[var(--secondary-text)] active:opacity-60 disabled:opacity-40 cursor-pointer"
                @click="handleClearOutbox"
              >
                清除
              </button>
            </div>
          </div>

          <div
            v-if="outboxStatus.rejectedItems.length > 0"
            data-testid="hub-outbox-rejected-list"
            class="max-h-24 overflow-y-auto space-y-1 border-t border-black/5 dark:border-white/10 pt-1"
          >
            <div
              v-for="item in outboxStatus.rejectedItems"
              :key="item.opId"
              class="pl-2 border-l-2 border-l-red-500/70 text-[9.5px] font-mono leading-tight"
            >
              <div class="truncate text-red-500 dark:text-red-400">{{ item.opType }}</div>
              <div v-if="item.lastError" class="truncate opacity-60">{{ item.lastError }}</div>
            </div>
          </div>
        </div>
      </div>

      <div class="space-y-1 border-t border-black/5 dark:border-white/10 pt-2">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[11px] font-semibold">本地直连</span>
          <span class="flex items-center gap-1.5 text-[10px] font-mono opacity-80">
            <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="localChannelSummary.dot"></span>
            <span>{{ localChannelSummary.label }}</span>
          </span>
        </div>
        <p class="text-[10px] font-mono opacity-55 truncate">
          {{ localChannelSummary.detail }}
        </p>
      </div>

      <div v-if="isHubMode" class="border-t border-black/5 dark:border-white/10 pt-2 flex justify-end">
        <button
          type="button"
          class="px-2 py-0.5 rounded font-mono text-[10px] text-[var(--primary-text)] border border-black/10 dark:border-white/15 bg-transparent active:opacity-60 cursor-pointer"
          @click="openSyncCenter"
        >
          打开同步中心
        </button>
      </div>
    </div>
  </div>
</template>
