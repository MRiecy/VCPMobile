<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { useNotificationStore, type HubOutboxStatusDto } from '../../core/stores/notification';
import { useSettingsStore } from '../../core/stores/settings';

const notificationStore = useNotificationStore();
const settingsStore = useSettingsStore();

const rootRef = ref<HTMLElement | null>(null);
const cardOpen = ref(false);

const hubStatus = computed(() => notificationStore.hubStatus);
const outboxStatus = computed(() => notificationStore.hubOutboxStatus);
const coreStatus = computed(() => notificationStore.vcpCoreStatus);
const logStatus = computed(() => notificationStore.vcpStatus);
const hasToolBoxUrl = computed(() => Boolean(settingsStore.settings?.server.url?.trim()));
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

const outboxSummaryText = computed(() => {
  const parts: string[] = [];
  if (outboxActiveCount.value > 0) parts.push(`${outboxActiveCount.value} PENDING`);
  if (outboxFailedCount.value > 0) parts.push(`${outboxFailedCount.value} REJECTED`);
  return parts.length > 0 ? `OUTBOX: ${parts.join(' · ')}` : '';
});

const refreshOutboxStatus = async () => {
  if (!hubStatus.value.enabled) return;
  try {
    const next = await invoke<HubOutboxStatusDto>('hub_get_outbox_status');
    notificationStore.updateHubOutboxStatus(next);
  } catch (err) {
    console.warn('[CoreStatusIndicator] Failed to read outbox status:', err);
  }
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

  if (hubStatus.value.enabled) {
    // 启用 Hub 时解除 VCPLog 红灯覆盖：Core Error (红) > HUB ONLINE (绿) > HUB SYNCING (黄) > LOCAL · READY/OFFLINE (灰)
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

  // 未启用 Hub 时保持旧有 VCPLog + Core 状态展示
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
  if (!hub.enabled) return { dot: 'bg-gray-400', label: '未启用', detail: '仅使用本地通道' };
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
    detail: hub.lastError || (hub.urlConfigured ? '等待重连，已回退本地通道' : '未配置中枢地址或令牌'),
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
  if (open && hubStatus.value.enabled) {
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
    </button>

    <!-- 原位展开实底双通道状态卡（禁用毛玻璃 / 禁用大阴影 / 语义层级 z-local） -->
    <div
      v-if="cardOpen"
      data-testid="dual-channel-status-card"
      role="region"
      aria-label="双通道连接状态"
      class="absolute left-0 top-full mt-2 w-64 max-w-[82vw] z-local rounded-xl border border-black/10 dark:border-white/15 border-l-2 bg-[var(--secondary-bg)] text-[var(--primary-text)] shadow-sm px-3 py-2.5 space-y-2 select-none"
      :class="statusConfig.border"
    >
      <div class="flex items-center justify-between text-[10px] font-mono uppercase tracking-wider opacity-60">
        <span>DUAL-CHANNEL STATUS</span>
        <span v-if="hubStatus.enabled && hubStatus.autoCacheHistory">AUTO-CACHE</span>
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
          v-if="hubStatus.enabled && outboxTotalCount > 0"
          data-testid="hub-outbox-row"
          class="flex items-center justify-between gap-2 pt-1"
        >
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
    </div>
  </div>
</template>
