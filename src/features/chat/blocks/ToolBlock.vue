<script setup lang="ts">
import { ref, watch, onUnmounted } from 'vue';
import { ChevronDown, ChevronUp, Settings, Maximize2, Copy, X } from '@lucide/vue';
import type { ContentBlock } from '../../../core/types/chat';
import { useNotificationStore } from '../../../core/stores/notification';
import { useModalHistory } from '../../../core/composables/useModalHistory';
import ToolResultDetails from './ToolResultDetails.vue';

const notificationStore = useNotificationStore();

const props = withDefaults(
  defineProps<{
    type: 'tool-use' | 'jev-tool-use' | 'tool-result';
    content?: string;
    block: ContentBlock;
    defaultExpanded?: boolean;
  }>(),
  {
    defaultExpanded: false,
  }
);
const emit = defineEmits<{ contentMounted: [] }>();

const isExpanded = ref(props.defaultExpanded);
const hasExpanded = ref(props.defaultExpanded);
let hasManualExpansion = false;

// The parent's tool key owns interaction identity. Reused stable/final blocks
// retain this subtree; a new tool identity starts with an unmounted body.
watch(isExpanded, (expanded) => {
  if (expanded) hasExpanded.value = true;
}, { flush: 'sync' });
watch(hasExpanded, () => {
  emit('contentMounted');
}, { flush: 'post' });

watch(
  () => props.defaultExpanded,
  (newVal) => {
    if (!hasManualExpansion) isExpanded.value = newVal;
  }
);

const isFullScreen = ref(false);
const surfaceRef = ref<HTMLElement | null>(null);

const { registerModal, unregisterModal } = useModalHistory();
const modalId = `ToolBlockFullScreen_${Math.random().toString(36).substring(2, 9)}`;

watch(isFullScreen, (newVal) => {
  if (newVal) {
    registerModal(modalId, () => {
      isFullScreen.value = false;
    }, () => surfaceRef.value);
  } else {
    unregisterModal(modalId);
  }
});

const copyAllDetails = () => {
  const detailsText = props.block.details
    ?.map((item: any) => `${item.key}: ${item.value}`)
    .join('\n') || '';
  const footerText = props.block.footer ? `\n\n${props.block.footer}` : '';
  const fullText = `${detailsText}${footerText}`;
  if (!fullText) return;
  navigator.clipboard.writeText(fullText)
    .then(() => {
      notificationStore.addNotification({
        type: "success",
        title: "复制全部成功",
        message: "所有工具返回结果已复制到剪贴板",
        toastOnly: true
      });
    })
    .catch((err) => {
      console.error('[ToolBlock] Copy all failed:', err);
    });
};
onUnmounted(() => {
  unregisterModal(modalId);
});

const toggleExpand = () => {
  hasManualExpansion = true;
  isExpanded.value = !isExpanded.value;
};
</script>

<template>
  <div class="vcp-tool-block my-2 rounded-xl transition-all duration-300 overflow-hidden" :class="[
    type === 'tool-result' ? 'is-tool-result tool-bubble' : 'is-tool-use',
    { 'is-jev-tool-use': type === 'jev-tool-use' },
    isExpanded ? 'shadow-md' : 'shadow-sm'
  ]">
    <!-- Header -->
    <div class="tool-header-content flex items-center justify-between p-3 cursor-pointer select-none" data-longpress-native
      @click="toggleExpand">
      <div class="flex items-center gap-2 min-w-0">
        <div class="tool-icon-container p-1.5 rounded-lg shrink-0">
          <Settings v-if="type !== 'tool-result'" :size="14" />
          <span v-else class="text-lg leading-none">📊</span>
        </div>
        <div class="min-w-0">
          <span class="tool-label text-[10px] font-bold block leading-none flex items-center gap-1"
            :class="{ 'mb-1': type !== 'jev-tool-use' || block.tool_name }">
            {{ type === 'jev-tool-use' ? 'JEVToolUse' : type === 'tool-use' ? 'VCP-ToolUse' : 'VCP-ToolResult' }}
          </span>
          <span v-if="type !== 'jev-tool-use' || block.tool_name" class="tool-name text-xs font-bold font-mono break-words [overflow-wrap:anywhere]">
            {{ block.tool_name || 'Unknown Tool' }}
          </span>
        </div>
      </div>

      <div class="flex items-center gap-2 shrink-0">
        <span v-if="block.status" class="tool-status text-[10px] px-1.5 py-0.5 rounded font-bold">
          {{ block.status }}
        </span>
        <button 
          v-if="isExpanded && type === 'tool-result'"
          @click.stop="isFullScreen = true"
          class="p-1 rounded-lg hover:bg-black/5 dark:hover:bg-white/5 active:scale-90 transition-transform opacity-60 hover:opacity-100 flex items-center justify-center mr-0.5"
        >
          <Maximize2 :size="13" />
        </button>
        <component :is="isExpanded ? ChevronUp : ChevronDown" :size="16" class="opacity-50" />
      </div>
    </div>

    <!-- Content -->
    <div v-show="isExpanded"
      class="tool-header-content border-t border-black/10 dark:border-white/10 p-3 animate-slide-down tool-content-scrollable vcp-scrollable">
      <template v-if="hasExpanded && type !== 'tool-result'">
        <pre class="text-[11px] font-mono whitespace-pre-wrap break-words [overflow-wrap:anywhere]">{{ content }}</pre>
      </template>
      <template v-else-if="hasExpanded">
        <ToolResultDetails :block="block" compact />
      </template>
    </div>
  </div>

  <!-- Fullscreen Viewer Drawer -->
  <Teleport to="body">
    <Transition name="fade-slide">
      <div v-if="isFullScreen" 
        ref="surfaceRef" role="dialog" aria-modal="true" aria-label="工具详情"
        class="vcp-viewport-surface vcp-fullscreen-tool-panel fixed inset-0 z-viewer flex flex-col"
        :class="[type === 'tool-result' ? 'is-tool-result' : '']"
      >
        <!-- Fullscreen Header -->
        <div class="vcp-fullscreen-header flex items-center justify-between pb-3 mb-4 border-b">
          <div class="flex items-center gap-2">
            <span class="text-lg leading-none">📊</span>
            <div>
              <span class="text-[10px] font-bold block opacity-60 leading-none mb-1">
                {{ block.tool_name || 'Unknown Tool' }} - 详细结果
              </span>
              <span class="text-xs font-mono font-bold">全屏浏览</span>
            </div>
          </div>
          <div class="flex items-center gap-2">
            <button 
              @click="copyAllDetails"
              class="px-2.5 py-1.5 text-xs rounded-lg bg-black/5 dark:bg-white/5 hover:bg-black/10 dark:hover:bg-white/10 active:scale-95 transition-all opacity-80 hover:opacity-100 flex items-center gap-1.5 font-bold"
            >
              <Copy :size="12" />
              <span>复制全部</span>
            </button>
            <button 
              @click="isFullScreen = false"
              class="p-1.5 rounded-lg hover:bg-black/5 dark:hover:bg-white/5 active:scale-90 transition-transform opacity-70 hover:opacity-100 flex items-center justify-center"
            >
              <X :size="16" />
            </button>
          </div>
        </div>

        <!-- Fullscreen Scrollable Content -->
        <div class="flex-1 overflow-y-auto vcp-scrollable pr-1">
          <ToolResultDetails :block="block" :compact="false" />
        </div>
      </div>
    </Transition>
  </Teleport>
</template>
