<script setup lang="ts">
import { computed, nextTick, ref, watch } from 'vue';
import {
  ChevronRight,
  Cloud,
  Radio,
  RefreshCw,
  RotateCcw,
  Server,
  Settings,
  Trash2,
} from '@lucide/vue';
import VcpSheet from './VcpSheet.vue';
import { useHubStore } from '../../core/stores/hubStore';
import { useNotificationStore } from '../../core/stores/notification';
import { useSettingsStore } from '../../core/stores/settings';
import { useOverlayStore } from '../../core/stores/overlay';

const props = defineProps<{
  errorTooltip?: string;
}>();

const hubStore = useHubStore();
const notificationStore = useNotificationStore();
const settingsStore = useSettingsStore();
const overlayStore = useOverlayStore();

const sheetOpen = ref(false);
const outboxBusy = ref(false);
const actionError = ref('');

const hubStatus = computed(() => hubStore.status);
const outboxStatus = computed(() => hubStore.outboxStatus);
const coreStatus = computed(() => notificationStore.vcpCoreStatus);
const logStatus = computed(() => notificationStore.vcpStatus);
const hasToolBoxUrl = computed(() => Boolean(settingsStore.settings?.server.url?.trim()));
const isHubMode = computed(() => hubStore.isHubMode);

const outboxActiveCount = computed(() => hubStore.outboxPendingCount);
const outboxFailedCount = computed(() => hubStore.outboxFailedCount);
const outboxTotalCount = computed(() => hubStore.outboxTotalCount);

const outboxPillBadge = computed<{ count: number; isError: boolean } | null>(() => {
  if (!isHubMode.value || outboxTotalCount.value === 0) return null;
  if (outboxFailedCount.value > 0) return { count: outboxFailedCount.value, isError: true };
  return { count: outboxActiveCount.value, isError: false };
});

const statusConfig = computed(() => {
  const core = coreStatus.value.status;

  if (isHubMode.value) {
    if (core === 'error') {
      return {
        dot: 'bg-red-500',
        ring: 'ring-red-500/20',
        text: 'CORE ERROR',
      };
    }
    if (hubStore.isOnline) {
      return {
        dot: 'bg-emerald-500',
        ring: 'ring-emerald-500/20',
        text: 'HUB ONLINE',
      };
    }
    // 兼并瞬态 reconciling/connecting：离线轮询重连时不再在本地/同步中之间闪烁
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      ring: 'ring-zinc-400/20',
      text: hasToolBoxUrl.value ? 'LOCAL' : 'OFFLINE',
    };
  }

  if (core === 'error') {
    return {
      dot: 'bg-red-500',
      ring: 'ring-red-500/20',
      text: 'CORE ERROR',
    };
  }

  if (logStatus.value.status !== 'connected') {
    return {
      dot: 'bg-red-500',
      ring: 'ring-red-500/20',
      text: 'LOG OFFLINE',
    };
  }

  if (core === 'ready') {
    return {
      dot: 'bg-emerald-500',
      ring: 'ring-emerald-500/20',
      text: 'CORE ACTIVE',
    };
  }

  return {
    dot: 'bg-zinc-400 dark:bg-zinc-500',
    ring: 'ring-zinc-400/20',
    text: 'OFFLINE',
  };
});

const hubRow = computed(() => {
  const hub = hubStatus.value;
  if (hubStore.isOnline) {
    return {
      dot: 'bg-emerald-500',
      statusText: 'ONLINE',
      statusClass: 'text-emerald-600 dark:text-emerald-400',
      note: '',
      isError: false,
    };
  }
  if (!hub.configured) {
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      statusText: 'UNCONFIGURED',
      statusClass: 'text-[var(--secondary-text)]',
      note: '尚未配置中枢地址或令牌',
      isError: false,
    };
  }
  return {
    dot: 'bg-zinc-400 dark:bg-zinc-500',
    statusText: 'OFFLINE',
    statusClass: 'text-[var(--secondary-text)]',
    note: hub.lastError || '',
    isError: Boolean(hub.lastError),
  };
});

const directRow = computed(() => {
  const core = coreStatus.value.status;
  if (core === 'error') {
    return {
      dot: 'bg-red-500',
      statusText: 'ERROR',
      statusClass: 'text-red-600 dark:text-red-400',
      note: coreStatus.value.message || '本地核心引擎异常',
      isError: true,
    };
  }
  if (core === 'ready' && hasToolBoxUrl.value) {
    return {
      dot: 'bg-emerald-500',
      statusText: 'READY',
      statusClass: 'text-emerald-600 dark:text-emerald-400',
      note: '',
      isError: false,
    };
  }
  if (core === 'ready') {
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      statusText: 'CACHED',
      statusClass: 'text-[var(--secondary-text)]',
      note: '未配置服务器地址',
      isError: false,
    };
  }
  return {
    dot: 'bg-zinc-400 dark:bg-zinc-500',
    statusText: 'OFFLINE',
    statusClass: 'text-[var(--secondary-text)]',
    note: '',
    isError: false,
  };
});

const logRow = computed(() => {
  // 兼并瞬态 connecting，避免离线重连闪烁
  const connected = logStatus.value.status === 'connected';
  return {
    dot: connected ? 'bg-emerald-500' : 'bg-zinc-400 dark:bg-zinc-500',
    statusText: connected ? 'CONNECTED' : 'OFFLINE',
    statusClass: connected
      ? 'text-emerald-600 dark:text-emerald-400'
      : 'text-[var(--secondary-text)]',
  };
});

const bulkRunning = computed(() => sheetOpen.value && hubStore.isBulkRunning);
const bulkPercent = computed(() => (sheetOpen.value ? hubStore.bulkProgressPercent : 0));
const bulkSummaryText = computed(() =>
  sheetOpen.value && hubStore.isBulkRunning ? hubStore.bulkProgressText : '',
);

const triggerTooltip = computed(
  () => props.errorTooltip || coreStatus.value.message || statusConfig.value.text,
);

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
    await hubStore.retryRejectedOutbox();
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
    await hubStore.clearRejectedOutbox();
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
      void hubStore.refreshOutboxStatus();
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
      :subtitle="!isHubMode ? '单机模式' : undefined"
      modal-id-prefix="ConnectionStatusSheet"
    >
      <div data-testid="dual-channel-status-card" class="select-none">
        <p
          v-if="actionError"
          role="alert"
          class="mb-2 relative pl-3 pr-2 py-2 bg-red-500/8 text-[11px] font-mono text-red-600 dark:text-red-400 break-words"
        >
          <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500" aria-hidden="true" />
          {{ actionError }}
        </p>

        <!-- 极简线性状态表：常态单行零废话，仅异常或全量同步时展开附注 -->
        <div class="divide-y divide-black/6 dark:divide-white/8">
          <!-- VChat Hub（仅 Hub 模式显示） -->
          <div v-if="isHubMode" class="px-2 py-3 space-y-1.5">
            <div class="flex items-center justify-between gap-3">
              <div class="flex items-center gap-2.5 min-w-0">
                <Cloud :size="16" class="shrink-0 opacity-60" aria-hidden="true" />
                <span class="text-[13px] font-medium text-[var(--primary-text)] truncate">VChat Hub</span>
              </div>
              <div class="w-24 shrink-0 flex items-center justify-start gap-1.5 font-mono text-[11px] font-semibold tracking-tight" :class="hubRow.statusClass">
                <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="hubRow.dot" aria-hidden="true" />
                <span class="truncate">{{ hubRow.statusText }}</span>
              </div>
            </div>

            <div v-if="bulkRunning" class="pl-[26px] space-y-1">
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
            <p
              v-else-if="hubRow.note"
              class="pl-[26px] text-[11px] leading-snug break-words"
              :class="hubRow.isError ? 'font-mono text-red-500/85 dark:text-red-400/85' : 'text-[var(--secondary-text)] opacity-75'"
            >
              {{ hubRow.note }}
            </p>
          </div>

          <!-- VCPToolBox -->
          <div class="px-2 py-3 space-y-1">
            <div class="flex items-center justify-between gap-3">
              <div class="flex items-center gap-2.5 min-w-0">
                <Server :size="16" class="shrink-0 opacity-60" aria-hidden="true" />
                <span class="text-[13px] font-medium text-[var(--primary-text)] truncate">VCPToolBox</span>
              </div>
              <div class="w-24 shrink-0 flex items-center justify-start gap-1.5 font-mono text-[11px] font-semibold tracking-tight" :class="directRow.statusClass">
                <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="directRow.dot" aria-hidden="true" />
                <span class="truncate">{{ directRow.statusText }}</span>
              </div>
            </div>
            <p
              v-if="directRow.note"
              class="pl-[26px] text-[11px] leading-snug break-words"
              :class="directRow.isError ? 'font-mono text-red-500 dark:text-red-400' : 'text-[var(--secondary-text)] opacity-75'"
            >
              {{ directRow.note }}
            </p>
          </div>

          <!-- VCPLog 日志通道 -->
          <div class="px-2 py-3">
            <div class="flex items-center justify-between gap-3">
              <div class="flex items-center gap-2.5 min-w-0">
                <Radio :size="16" class="shrink-0 opacity-60" aria-hidden="true" />
                <span class="text-[13px] font-medium text-[var(--primary-text)] truncate">VCPLog</span>
              </div>
              <div class="w-24 shrink-0 flex items-center justify-start gap-1.5 font-mono text-[11px] font-semibold tracking-tight" :class="logRow.statusClass">
                <span class="w-1.5 h-1.5 rounded-full shrink-0" :class="logRow.dot" aria-hidden="true" />
                <span class="truncate">{{ logRow.statusText }}</span>
              </div>
            </div>
          </div>

          <!-- 待同步写队列（仅在 Hub 模式存在待发或冲突变更时出现） -->
          <div v-if="isHubMode && outboxTotalCount > 0" data-testid="hub-outbox-row" class="px-2 py-3 space-y-2">
            <div class="flex items-center justify-between gap-2">
              <div class="text-[12.5px] font-medium text-[var(--primary-text)] tabular-nums">
                <span v-if="outboxActiveCount > 0" class="text-[var(--secondary-text)]">待同步 {{ outboxActiveCount }}</span>
                <span v-if="outboxActiveCount > 0 && outboxFailedCount > 0" class="mx-1.5 opacity-35">·</span>
                <span v-if="outboxFailedCount > 0" class="text-red-500 dark:text-red-400 font-semibold">
                  冲突 {{ outboxFailedCount }}
                </span>
              </div>

              <div v-if="outboxFailedCount > 0" class="flex items-center gap-1.5 shrink-0">
                <button
                  type="button"
                  :disabled="outboxBusy"
                  class="min-h-8 px-2.5 rounded-lg border border-black/12 dark:border-white/15 bg-black/4 dark:bg-white/6 text-[11px] font-semibold text-[var(--primary-text)] inline-flex items-center gap-1 active:opacity-65 disabled:opacity-40 cursor-pointer"
                  @click="handleRetryOutbox"
                >
                  <RotateCcw :size="12" aria-hidden="true" />
                  <span>重试</span>
                </button>
                <button
                  type="button"
                  :disabled="outboxBusy"
                  class="min-h-8 px-2.5 rounded-lg border border-black/10 dark:border-white/12 bg-transparent text-[11px] font-semibold text-[var(--secondary-text)] inline-flex items-center gap-1 active:opacity-65 disabled:opacity-40 cursor-pointer"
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
              class="max-h-32 overflow-y-auto divide-y divide-black/6 dark:divide-white/8 border-t border-black/6 dark:border-white/8 pt-1"
            >
              <div
                v-for="item in outboxStatus.rejectedItems"
                :key="item.opId"
                class="relative pl-3 py-1.5 font-mono text-[10.5px] leading-snug"
              >
                <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500/80" aria-hidden="true" />
                <div class="truncate font-semibold text-red-500 dark:text-red-400">{{ item.opType }}</div>
                <div v-if="item.lastError" class="text-[10px] text-[var(--secondary-text)] break-words mt-0.5">
                  {{ item.lastError }}
                </div>
              </div>
            </div>
          </div>
        </div>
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
