<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from 'vue';
import {
  ChevronRight,
  Copy,
  FileText,
  Globe,
  Image as ImageIcon,
  ListChecks,
  Maximize2,
  Pencil,
  Search,
  Terminal,
  Wrench,
  X,
} from '@lucide/vue';
import type { ToolPresentationStyle } from '../preferences/model';
import type { ProjectedToolCall, ProjectedToolSummary } from './projector';
import { TOOL_STATUS_LABELS, type ToolActionKind } from './metadata';
import { useNotificationStore } from '../../../core/stores/notification';
import { useModalHistory } from '../../../core/composables/useModalHistory';
import ToolResultDetails from '../blocks/ToolResultDetails.vue';

const props = withDefaults(
  defineProps<{
    item: ProjectedToolCall | ProjectedToolSummary;
    styleMode: Exclude<ToolPresentationStyle, 'legacy'>;
    isStreaming: boolean;
    expanded: boolean;
    inGroup?: boolean;
  }>(),
  {
    inGroup: false,
  },
);

const emit = defineEmits<{
  toggle: [key: string];
  contentMounted: [];
}>();

const notificationStore = useNotificationStore();
const hasMountedBody = ref(props.expanded);

watch(
  () => props.expanded,
  (expanded) => {
    if (expanded) hasMountedBody.value = true;
  },
  { flush: 'sync' },
);
watch(
  hasMountedBody,
  () => {
    emit('contentMounted');
  },
  { flush: 'post' },
);

const isFullScreen = ref(false);
const surfaceRef = ref<HTMLElement | null>(null);
const { registerModal, unregisterModal } = useModalHistory();
const modalId = `ToolRowFullScreen_${Math.random().toString(36).substring(2, 9)}`;

watch(isFullScreen, (newVal) => {
  if (newVal) {
    registerModal(modalId, () => {
      isFullScreen.value = false;
    }, () => surfaceRef.value);
  } else {
    unregisterModal(modalId);
  }
});

onUnmounted(() => {
  unregisterModal(modalId);
});

const iconComponent = computed(() => {
  if (props.item.kind === 'tool-summary') return ListChecks;
  const map: Record<ToolActionKind, typeof Wrench> = {
    read: FileText,
    search: Search,
    edit: Pencil,
    command: Terminal,
    web: Globe,
    media: ImageIcon,
    plan: ListChecks,
    other: Wrench,
  };
  return map[props.item.row.kind] || Wrench;
});

const shouldShimmer = computed(
  () => props.isStreaming && props.item.kind === 'tool-call' && props.item.isPending,
);

const resultBlock = computed(() =>
  props.item.kind === 'tool-call' ? props.item.result : undefined,
);

const copyAllDetails = () => {
  const result = resultBlock.value;
  if (!result) return;
  const detailsText = result.details
    ?.map((item) => `${item.key}: ${item.value}`)
    .join('\n') || '';
  const footerText = result.footer ? `\n\n${result.footer}` : '';
  const fullText = `${detailsText}${footerText}`;
  if (!fullText) return;
  navigator.clipboard.writeText(fullText)
    .then(() => {
      notificationStore.addNotification({
        type: 'success',
        title: '复制全部成功',
        message: '所有工具返回结果已复制到剪贴板',
        toastOnly: true,
      });
    })
    .catch((err) => {
      console.error('[ToolPresentationRow] Copy all failed:', err);
    });
};

const summaryStatusLabels: Record<string, string> = {
  success: '成功',
  failure: '失败',
  timeout: '超时',
  rejected: '拒绝',
  cancelled: '取消',
  skipped: '跳过',
  unknown: '未知',
};
</script>

<template>
  <div
    class="vcp-tool-presented"
    :class="{
      'is-expanded': expanded,
      'is-in-group': inGroup,
      'is-failed': item.kind === 'tool-call' && item.status === 'failed',
      'is-waiting': item.kind === 'tool-call' && item.status === 'waiting',
    }"
    :data-vcp-tool-style="styleMode"
    :data-vcp-tool-state="item.kind === 'tool-call' ? item.status : 'summary'"
  >
    <button
      type="button"
      class="vcp-tool-row-toggle"
      :aria-expanded="expanded"
      data-longpress-native
      @click="emit('toggle', item.key)"
    >
      <component :is="iconComponent" :size="15" class="vcp-tool-row-icon shrink-0" aria-hidden="true" />
      <template v-if="item.kind === 'tool-call'">
        <span
          class="vcp-tool-row-title"
          :class="{ 'vcp-tool-verb-shimmer': shouldShimmer }"
        >{{ item.row.verb }}</span>
        <span
          v-if="item.row.target"
          class="vcp-tool-row-resource"
          :class="{ 'is-error': item.status === 'failed' }"
        >{{ item.row.target }}</span>
        <span
          v-if="item.row.diffAdd !== undefined && item.row.diffDel !== undefined"
          class="vcp-tool-row-diff font-mono"
        >
          <span class="vcp-tool-row-diff-add">+{{ item.row.diffAdd }}</span>
          <span> </span>
          <span class="vcp-tool-row-diff-del">-{{ item.row.diffDel }}</span>
        </span>
        <span
          v-if="item.row.statusLabel && (!item.row.errorPreview || styleMode === 'inline')"
          class="vcp-tool-row-state"
        >{{ item.row.statusLabel }}</span>
        <span
          v-else-if="styleMode === 'grouped' && item.status !== 'request'"
          class="vcp-tool-row-state"
        >{{ TOOL_STATUS_LABELS[item.status] }}</span>
      </template>
      <template v-else>
        <span class="vcp-tool-row-title">调用摘要</span>
        <span v-if="item.meta.summaryText" class="vcp-tool-row-resource">{{ item.meta.summaryText }}</span>
      </template>
      <ChevronRight :size="14" class="vcp-tool-row-chevron shrink-0" aria-hidden="true" />
    </button>

    <div
      v-if="hasMountedBody"
      v-show="expanded"
      class="vcp-tool-presented-body vcp-scrollable"
      :class="{ 'is-failed': item.kind === 'tool-call' && item.status === 'failed' }"
    >
      <template v-if="item.kind === 'tool-call'">
        <div v-if="item.request" class="vcp-tool-presented-section">
          <div v-if="item.result" class="vcp-tool-presented-section-label">请求参数</div>
          <pre class="vcp-tool-presented-pre font-mono">{{ item.request.content }}</pre>
        </div>

        <div v-if="item.result" class="vcp-tool-presented-section">
          <div class="vcp-tool-presented-section-head">
            <span class="vcp-tool-presented-section-label">
              {{ item.request ? '输出' : (item.result.tool_name || '输出') }}
              <span v-if="item.result.status" class="vcp-tool-presented-status-pill">
                {{ item.result.status }}
              </span>
            </span>
            <button
              type="button"
              class="vcp-tool-presented-fullscreen-btn"
              aria-label="全屏浏览工具结果"
              @click.stop="isFullScreen = true"
            >
              <Maximize2 :size="13" />
              <span>全屏</span>
            </button>
          </div>
          <ToolResultDetails :block="item.result" compact />
        </div>
      </template>

      <template v-else>
        <div v-if="item.block.items && item.block.items.length > 0" class="vcp-tool-call-summary-list">
          <span
            v-for="(chip, index) in item.block.items"
            :key="index"
            class="vcp-tool-call-summary-chip"
            :class="`status-${chip.status}`"
          >
            <span class="vcp-tool-call-summary-tool">{{ chip.tool_name }}</span>
            <span class="vcp-tool-call-summary-status">{{ summaryStatusLabels[chip.status] || '未知' }}</span>
          </span>
        </div>
        <div v-else class="text-xs opacity-75">
          {{ item.block.raw_content || '无摘要内容' }}
        </div>
      </template>
    </div>
  </div>

  <!-- Fullscreen Viewer Drawer -->
  <Teleport to="body">
    <Transition name="fade-slide">
      <div
        v-if="isFullScreen && resultBlock"
        ref="surfaceRef"
        role="dialog"
        aria-modal="true"
        aria-label="工具详情"
        class="vcp-viewport-surface vcp-fullscreen-tool-panel is-tool-result fixed inset-0 z-viewer flex flex-col"
      >
        <div class="vcp-fullscreen-header flex items-center justify-between pb-3 mb-4 border-b">
          <div class="flex items-center gap-2">
            <span class="text-lg leading-none">📊</span>
            <div>
              <span class="text-[10px] font-bold block opacity-60 leading-none mb-1">
                {{ resultBlock.tool_name || 'Unknown Tool' }} - 详细结果
              </span>
              <span class="text-xs font-mono font-bold">全屏浏览</span>
            </div>
          </div>
          <div class="flex items-center gap-2">
            <button
              type="button"
              class="px-2.5 py-1.5 text-xs rounded-lg bg-black/5 dark:bg-white/5 hover:bg-black/10 dark:hover:bg-white/10 active:scale-95 transition-all opacity-80 hover:opacity-100 flex items-center gap-1.5 font-bold"
              @click="copyAllDetails"
            >
              <Copy :size="12" />
              <span>复制全部</span>
            </button>
            <button
              type="button"
              class="p-1.5 rounded-lg hover:bg-black/5 dark:hover:bg-white/5 active:scale-90 transition-transform opacity-70 hover:opacity-100 flex items-center justify-center"
              @click="isFullScreen = false"
            >
              <X :size="16" />
            </button>
          </div>
        </div>

        <div class="flex-1 overflow-y-auto vcp-scrollable pr-1">
          <ToolResultDetails :block="resultBlock" :compact="false" />
        </div>
      </div>
    </Transition>
  </Teleport>
</template>
