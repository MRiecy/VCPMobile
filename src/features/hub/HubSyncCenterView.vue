<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue';
import { ChevronLeft, RefreshCw, RotateCcw, Trash2 } from '@lucide/vue';
import SlidePage from '../../components/ui/SlidePage.vue';
import SettingsSwitch from '../../components/settings/SettingsSwitch.vue';
import { useHubStore } from '../../core/stores/hubStore';
import { useOverlayStore } from '../../core/stores/overlay';
import type { HubCacheSummary } from '../../core/hub/contracts';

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

const hubStore = useHubStore();
const overlayStore = useOverlayStore();

const cacheSummary = ref<HubCacheSummary | null>(null);
const summaryLoading = ref(false);
const syncNowBusy = ref(false);
const bulkActionBusy = ref(false);
const outboxBusy = ref(false);
const standaloneBusy = ref(false);
const actionError = ref('');

let disposed = false;

const hubStatus = computed(() => hubStore.status);
const outboxStatus = computed(() => hubStore.outboxStatus);
const bulkProgress = computed(() => hubStore.bulkProgress);

const isStandalone = computed(() => hubStore.isStandalone);
const isHubOnline = computed(() => hubStore.isOnline);
const isBulkRunning = computed(() => hubStore.isBulkRunning);

const outboxPendingCount = computed(() => hubStore.outboxPendingCount);
const outboxRejectedCount = computed(() => hubStore.outboxFailedCount);
const outboxTotalCount = computed(() => hubStore.outboxTotalCount);
const bulkProgressPercent = computed(() => hubStore.bulkProgressPercent);
const bulkStatusLine = computed(() => hubStore.bulkProgressText);

const OP_TYPE_LABELS: Record<string, string> = {
  'turn.append': '同步对话回合',
  'message.patch': '编辑消息',
  'message.delete': '删除消息',
  'messages.truncate_after': '截断后续消息',
  'topic.create': '新建话题',
  'topic.patch': '更新话题',
  'topic.delete': '删除话题',
  'topic.branch': '分支话题',
  'topic.archive': '归档话题',
  'topic.unarchive': '取消归档',
  'owner.create': '新建助手或群组',
  'owner.patch': '更新助手或群组',
  'owner.delete': '删除助手或群组',
  'avatar.upload': '上传头像',
  'attachment.upload': '上传附件',
  'attachment.set_hidden': '变更附件显隐',
  'attachment.delete': '删除附件',
};

const formatOpLabel = (opType: string) => OP_TYPE_LABELS[opType] ?? opType;

const overviewState = computed(() => {
  if (isStandalone.value) {
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      ring: 'ring-zinc-400/20',
      title: '单机模式',
      subtitle: '已停用 VChat Hub 同步，数据仅保存在本机',
    };
  }
  if (outboxRejectedCount.value > 0) {
    return {
      dot: 'bg-red-500',
      ring: 'ring-red-500/20',
      title: `存在 ${outboxRejectedCount.value} 项同步冲突`,
      subtitle: '请重试或清除冲突记录以恢复完整队列',
    };
  }
  if (isBulkRunning.value) {
    return {
      dot: 'bg-[var(--highlight-text)]',
      ring: 'ring-[var(--vcp-highlight-border-30)]',
      title: '正在补全本机历史',
      subtitle: bulkStatusLine.value || '后台增量缓存文本记录，支持断点续传',
    };
  }
  if (isHubOnline.value && outboxPendingCount.value > 0) {
    return {
      dot: 'bg-amber-500',
      ring: 'ring-amber-500/20',
      title: `正在同步 ${outboxPendingCount.value} 项变更`,
      subtitle: '在线自动提交本地写队列',
    };
  }
  if (isHubOnline.value) {
    return {
      dot: 'bg-emerald-500',
      ring: 'ring-emerald-500/20',
      title: '已与 VChat Hub 同步',
      subtitle: '在线自动对齐 · 附件按需下载',
    };
  }
  if (!hubStatus.value.configured) {
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      ring: 'ring-zinc-400/20',
      title: '未配置 VChat Hub',
      subtitle: '当前仅读写本机缓存数据',
    };
  }
  return {
    dot: 'bg-zinc-400 dark:bg-zinc-500',
    ring: 'ring-zinc-400/20',
    title: '离线 · 本机缓存模式',
    subtitle: hubStatus.value.lastError || '恢复连接后将自动追平最新数据',
  };
});

const cacheCoveragePercent = computed(() => {
  if (isBulkRunning.value) return bulkProgressPercent.value;
  const summary = cacheSummary.value;
  if (!summary) return 0;
  if (summary.totalActiveTopics <= 0) return 100;
  return Math.min(
    100,
    Math.round((summary.fullyCachedTopics / summary.totalActiveTopics) * 100),
  );
});

const cachedTopicsMetric = computed(() => {
  if (!cacheSummary.value) return summaryLoading.value ? '—' : '0/0';
  return `${cacheSummary.value.fullyCachedTopics}/${cacheSummary.value.totalActiveTopics}`;
});

const cachedMessagesMetric = computed(() => {
  if (!cacheSummary.value) return summaryLoading.value ? '—' : '0';
  return cacheSummary.value.cachedMessages.toLocaleString();
});

const outboxMetric = computed(() => {
  if (isStandalone.value) return '—';
  return String(outboxTotalCount.value);
});

const outboxMetricClass = computed(() => {
  if (isStandalone.value || outboxTotalCount.value === 0) return 'text-[var(--primary-text)]';
  if (outboxRejectedCount.value > 0) return 'text-red-500 dark:text-red-400';
  return 'text-amber-600 dark:text-amber-400';
});

const showManualBulkAction = computed(() => {
  if (isStandalone.value) return false;
  if (isBulkRunning.value) return true;
  if (!isHubOnline.value) return false;
  return (cacheSummary.value?.pendingTopics ?? 0) > 0 || bulkProgress.value.status === 'error';
});

const footerMetaLine = computed(() => {
  if (isStandalone.value) return 'STANDALONE · LOCAL ONLY';
  const parts = [
    `SEQ #${hubStatus.value.lastAppliedSeq}`,
    `CDS ${hubStatus.value.cdsReady ? 'READY' : 'WAIT'}`,
  ];
  if (hubStatus.value.hubEpoch) {
    parts.push(`EPOCH ${hubStatus.value.hubEpoch.slice(0, 8)}`);
  }
  return parts.join(' · ');
});

const refreshCacheSummary = async () => {
  if (disposed || summaryLoading.value) return;
  summaryLoading.value = true;
  try {
    const summary = await hubStore.getCacheSummary();
    if (!disposed) cacheSummary.value = summary;
  } catch (err) {
    console.warn('[HubSyncCenter] Failed to load cache summary:', err);
  } finally {
    if (!disposed) summaryLoading.value = false;
  }
};

const hydrate = () => {
  actionError.value = '';
  void refreshCacheSummary();
  if (!isStandalone.value) {
    void hubStore.refreshOutboxStatus();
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

const handleManualRefresh = async () => {
  if (syncNowBusy.value || isStandalone.value) return;
  syncNowBusy.value = true;
  actionError.value = '';
  try {
    if (isHubOnline.value) {
      await hubStore.syncNow();
    }
    if (!disposed) {
      await Promise.all([
        refreshCacheSummary(),
        hubStore.refreshOutboxStatus(),
      ]);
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
    const progress = isBulkRunning.value
      ? await hubStore.cancelBulkCache()
      : await hubStore.startBulkCache();
    if (!disposed && progress.status !== 'running') {
      void refreshCacheSummary();
    }
  } catch (err) {
    if (!disposed) {
      actionError.value = err instanceof Error ? err.message : String(err);
    }
  } finally {
    if (!disposed) bulkActionBusy.value = false;
  }
};

const handleRetryOutbox = async () => {
  if (outboxBusy.value) return;
  outboxBusy.value = true;
  actionError.value = '';
  try {
    await hubStore.retryRejectedOutbox();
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
    await hubStore.clearRejectedOutbox();
  } catch (err) {
    if (!disposed) actionError.value = err instanceof Error ? err.message : String(err);
  } finally {
    if (!disposed) outboxBusy.value = false;
  }
};

const handleToggleStandalone = async (nextStandalone: boolean) => {
  if (standaloneBusy.value) return;
  actionError.value = '';
  if (!nextStandalone) {
    emit('close');
    overlayStore.openSettings('identity');
    return;
  }
  const confirmed = await overlayStore.showConfirm({
    title: '切换至单机模式？',
    message: '开启单机模式将退出 VChat 登录并停用中枢与云配置同步，本机已有缓存与配置会保留。',
    isDanger: true,
  });
  if (!confirmed || disposed) return;
  standaloneBusy.value = true;
  try {
    await hubStore.switchToStandalone();
    if (!disposed) {
      await refreshCacheSummary();
    }
  } catch (err) {
    if (!disposed) actionError.value = err instanceof Error ? err.message : String(err);
  } finally {
    if (!disposed) standaloneBusy.value = false;
  }
};
</script>

<template>
  <SlidePage :is-open="props.isOpen" :z-index="props.zIndex">
    <div
      data-testid="hub-sync-center"
      class="flex flex-col h-full w-full bg-[var(--primary-bg)] text-[var(--primary-text)] pointer-events-auto select-none"
    >
      <!-- 顶部栏：对称极简，右侧仅保留克制的手动刷新图标 -->
      <header class="shrink-0 flex items-center justify-between gap-3 px-4 pb-3 pt-[calc(var(--vcp-safe-top,24px)+10px)] border-b border-black/8 dark:border-white/8 bg-[var(--secondary-bg)]">
        <div class="flex items-center gap-2 min-w-0">
          <button
            type="button"
            aria-label="返回"
            class="w-9 h-9 -ml-1.5 flex items-center justify-center rounded-lg text-[var(--primary-text)] opacity-80 active:opacity-45 transition-opacity bg-transparent border-0 cursor-pointer shrink-0"
            @click="emit('close')"
          >
            <ChevronLeft :size="20" />
          </button>
          <h1 class="text-[15px] font-bold tracking-tight truncate">同步中心</h1>
        </div>

        <button
          v-if="!isStandalone"
          type="button"
          :disabled="syncNowBusy"
          aria-label="刷新并检查同步状态"
          title="刷新并检查同步"
          class="w-9 h-9 -mr-1.5 flex items-center justify-center rounded-lg text-[var(--primary-text)] opacity-70 active:opacity-40 disabled:opacity-35 transition-opacity bg-transparent border-0 cursor-pointer shrink-0"
          @click="handleManualRefresh"
        >
          <RefreshCw :size="17" :class="{ 'animate-spin': syncNowBusy || isBulkRunning }" />
        </button>
      </header>

      <!-- 主内容区：纯线性高密度排布，零重卡片 / 零毛玻璃 -->
      <div class="flex-1 min-h-0 overflow-y-auto no-rubber-band flex flex-col px-4 pt-5 pb-[calc(var(--vcp-safe-bottom,28px)+18px)]">
        <p
          v-if="actionError"
          role="alert"
          class="mb-4 relative pl-3 pr-2 py-2 bg-red-500/8 text-[11px] font-mono text-red-600 dark:text-red-400 break-words"
        >
          <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500" aria-hidden="true" />
          {{ actionError }}
        </p>

        <!-- 1. 同步状态总览 -->
        <section class="pb-5 space-y-1.5">
          <div class="flex items-center gap-2.5">
            <span
              class="w-2 h-2 rounded-full ring-2 shrink-0 transition-colors duration-300"
              :class="[overviewState.dot, overviewState.ring]"
              aria-hidden="true"
            />
            <h2 class="text-[16px] font-bold tracking-tight text-[var(--primary-text)]">
              {{ overviewState.title }}
            </h2>
          </div>
          <p class="pl-[18px] text-[12px] text-[var(--secondary-text)] leading-relaxed break-words">
            {{ overviewState.subtitle }}
          </p>
        </section>

        <!-- 1.5. 单机模式开关（防误触二次确认） -->
        <section class="py-3.5 border-t border-black/8 dark:border-white/8 flex items-center justify-between gap-4">
          <div class="min-w-0">
            <div class="text-[13px] font-semibold text-[var(--primary-text)]">单机模式</div>
            <p class="text-[11.5px] text-[var(--secondary-text)] leading-snug mt-0.5">
              {{ isStandalone ? '当前未登录 VChat，关闭可前往登录账号' : '开启后将断开 VChat 中枢并保留本机数据' }}
            </p>
          </div>
          <SettingsSwitch
            :model-value="isStandalone"
            :loading="standaloneBusy"
            @update:model-value="handleToggleStandalone"
          />
        </section>

        <!-- 2. 核心指标带（3 列线性分割） -->
        <section class="grid grid-cols-3 border-y border-black/8 dark:border-white/8 divide-x divide-black/8 dark:divide-white/8 bg-[var(--secondary-bg)]/60 -mx-4 px-1">
          <div class="py-3.5 px-3 text-center space-y-1">
            <div class="font-mono text-[17px] font-bold tabular-nums leading-none text-[var(--primary-text)]">
              {{ cachedTopicsMetric }}
            </div>
            <div class="text-[10.5px] text-[var(--secondary-text)]">已缓存话题</div>
          </div>

          <div class="py-3.5 px-3 text-center space-y-1">
            <div class="font-mono text-[17px] font-bold tabular-nums leading-none text-[var(--primary-text)]">
              {{ cachedMessagesMetric }}
            </div>
            <div class="text-[10.5px] text-[var(--secondary-text)]">本机消息</div>
          </div>

          <div class="py-3.5 px-3 text-center space-y-1">
            <div
              class="font-mono text-[17px] font-bold tabular-nums leading-none"
              :class="outboxMetricClass"
            >
              {{ outboxMetric }}
            </div>
            <div class="text-[10.5px] text-[var(--secondary-text)]">待同步队列</div>
          </div>
        </section>

        <!-- 3. 本机历史文本缓存覆盖率（仅中断/待补全时按需出现操作按钮） -->
        <section class="py-4 border-b border-black/8 dark:border-white/8 space-y-2.5">
          <div class="flex items-center justify-between gap-2">
            <span class="text-[13px] font-semibold text-[var(--primary-text)]">本机历史缓存</span>
            <span class="font-mono text-[12px] font-semibold tabular-nums text-[var(--secondary-text)]">
              {{ cacheSummary || isBulkRunning ? `${cacheCoveragePercent}%` : '—' }}
            </span>
          </div>

          <div class="h-0.5 w-full rounded-full bg-black/8 dark:bg-white/10 overflow-hidden">
            <div
              class="h-full bg-[var(--highlight-text)] transition-[width] duration-300"
              :style="{ width: `${cacheCoveragePercent}%` }"
            />
          </div>

          <div class="flex items-center justify-between gap-3 pt-0.5">
            <p
              class="text-[11.5px] leading-snug min-w-0 flex-1"
              :class="bulkProgress.status === 'error'
                ? 'font-mono text-red-500 dark:text-red-400'
                : 'text-[var(--secondary-text)]'"
            >
              <template v-if="isBulkRunning">
                {{ bulkStatusLine }}
              </template>
              <template v-else-if="bulkProgress.status === 'error'">
                {{ bulkStatusLine }}
              </template>
              <template v-else-if="cacheSummary && cacheSummary.pendingTopics > 0">
                尚有 {{ cacheSummary.pendingTopics }} 个话题待补全（支持断点续传）
              </template>
              <template v-else-if="cacheSummary">
                全部活跃话题文本已缓存至本机
              </template>
              <template v-else-if="summaryLoading">
                正在统计本机缓存...
              </template>
              <template v-else>
                暂无缓存记录
              </template>
            </p>

            <button
              v-if="showManualBulkAction"
              type="button"
              :disabled="bulkActionBusy"
              class="min-h-8 px-2.5 rounded-lg text-[11px] font-semibold border transition-opacity active:opacity-65 disabled:opacity-40 cursor-pointer shrink-0"
              :class="isBulkRunning
                ? 'border-red-500/35 text-red-500 dark:text-red-400 bg-transparent'
                : 'border-[var(--vcp-highlight-border-40)] bg-[var(--vcp-highlight-bg-10)] text-[var(--highlight-text)]'"
              @click="handleToggleBulkCache"
            >
              {{ isBulkRunning ? '暂停' : (bulkProgress.status === 'error' ? '重试补全' : '继续补全') }}
            </button>
          </div>
        </section>

        <!-- 4. 离线写队列（常态单行极简收拢，有待发或冲突时自动展开） -->
        <section class="py-4 border-b border-black/8 dark:border-white/8 space-y-3">
          <div class="flex items-center justify-between gap-2">
            <span class="text-[13px] font-semibold text-[var(--primary-text)]">离线写队列</span>

            <span
              v-if="isStandalone"
              class="text-[11.5px] text-[var(--secondary-text)] opacity-70"
            >
              单机模式未启用
            </span>
            <span
              v-else-if="outboxTotalCount === 0"
              class="text-[11.5px] text-[var(--secondary-text)] opacity-75"
            >
              无待同步变更
            </span>
            <div v-else class="flex items-center gap-1.5 font-mono text-[11px] tabular-nums">
              <span v-if="outboxPendingCount > 0" class="text-amber-600 dark:text-amber-400 font-semibold">
                待同步 {{ outboxPendingCount }}
              </span>
              <span v-if="outboxPendingCount > 0 && outboxRejectedCount > 0" class="opacity-35">·</span>
              <span v-if="outboxRejectedCount > 0" class="text-red-500 dark:text-red-400 font-semibold">
                冲突 {{ outboxRejectedCount }}
              </span>
            </div>
          </div>

          <template v-if="!isStandalone && outboxTotalCount > 0">
            <div
              v-if="outboxRejectedCount > 0"
              class="flex items-center justify-end gap-2"
            >
              <button
                type="button"
                :disabled="outboxBusy"
                class="min-h-9 px-3 rounded-lg border border-black/12 dark:border-white/15 bg-black/4 dark:bg-white/6 text-[11.5px] font-semibold text-[var(--primary-text)] inline-flex items-center gap-1.5 active:opacity-65 disabled:opacity-40 cursor-pointer"
                @click="handleRetryOutbox"
              >
                <RotateCcw :size="12" aria-hidden="true" />
                <span>全部重试</span>
              </button>
              <button
                type="button"
                :disabled="outboxBusy"
                class="min-h-9 px-3 rounded-lg border border-black/10 dark:border-white/12 bg-transparent text-[11.5px] font-semibold text-[var(--secondary-text)] inline-flex items-center gap-1.5 active:opacity-65 disabled:opacity-40 cursor-pointer"
                @click="handleClearOutbox"
              >
                <Trash2 :size="12" aria-hidden="true" />
                <span>清除冲突</span>
              </button>
            </div>

            <div
              v-if="outboxStatus.rejectedItems.length > 0"
              class="max-h-60 overflow-y-auto divide-y divide-black/6 dark:divide-white/8 border-t border-black/6 dark:border-white/8 pt-1"
            >
              <div
                v-for="item in outboxStatus.rejectedItems"
                :key="item.opId"
                class="relative pl-3 py-2.5 space-y-0.5"
              >
                <span class="absolute left-0 top-2 bottom-2 w-[2px] rounded-r bg-red-500/80" aria-hidden="true" />
                <div class="flex items-center justify-between gap-2">
                  <span class="text-[12px] font-semibold text-red-500 dark:text-red-400 truncate">
                    {{ formatOpLabel(item.opType) }}
                  </span>
                  <span class="font-mono text-[10px] text-[var(--secondary-text)] opacity-60 truncate max-w-[50%]">
                    {{ item.topicId || item.scopeKey }}
                  </span>
                </div>
                <p
                  v-if="item.lastError"
                  class="font-mono text-[10.5px] text-[var(--secondary-text)] break-words leading-snug"
                >
                  {{ item.lastError }}
                </p>
              </div>
            </div>
          </template>
        </section>

        <!-- 5. 页底极淡底层同步注脚（排障可见，不抢视觉） -->
        <footer class="mt-auto pt-6 text-center">
          <p class="font-mono text-[10px] text-[var(--secondary-text)] opacity-45 tabular-nums tracking-tight truncate">
            {{ footerMetaLine }}
          </p>
        </footer>
      </div>
    </div>
  </SlidePage>
</template>
