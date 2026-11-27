<script setup lang="ts">
import { onUnmounted } from 'vue';
import { Copy } from '@lucide/vue';
import type { ContentBlock } from '../../../core/types/chat';
import { marked } from 'marked';
import { useNotificationStore } from '../../../core/stores/notification';
import { filterTrustedRichHtml, withCodeBlockClass } from '../../../core/utils/astRenderer';
import { isToolImageValue } from '../tool-presentation/metadata';

marked.setOptions({
  gfm: true,
  breaks: true,
});

withDefaults(
  defineProps<{
    block: ContentBlock;
    compact?: boolean;
  }>(),
  {
    compact: true,
  },
);

const notificationStore = useNotificationStore();
const parsedMarkdownCache = new Map<string, string>();
const MAX_MARKDOWN_CACHE_SIZE = 50;

const renderMarkdown = (text: string): string => {
  if (!text) return '';
  if (parsedMarkdownCache.has(text)) {
    return parsedMarkdownCache.get(text)!;
  }
  try {
    const rendered = filterTrustedRichHtml(withCodeBlockClass(marked.parse(text) as string));
    if (parsedMarkdownCache.size >= MAX_MARKDOWN_CACHE_SIZE) {
      const firstKey = parsedMarkdownCache.keys().next().value;
      if (firstKey !== undefined) {
        parsedMarkdownCache.delete(firstKey);
      }
    }
    parsedMarkdownCache.set(text, rendered);
    return rendered;
  } catch (e) {
    console.error('[ToolResultDetails] marked parse failed:', e);
    return filterTrustedRichHtml(text);
  }
};

const copyDetailValue = (key: string, value: string) => {
  if (!value) return;
  navigator.clipboard.writeText(value)
    .then(() => {
      notificationStore.addNotification({
        type: 'success',
        title: '复制成功',
        message: `${key} 已复制到剪贴板`,
        toastOnly: true,
      });
    })
    .catch((err) => {
      console.error('[ToolResultDetails] Copy failed:', err);
    });
};

onUnmounted(() => {
  parsedMarkdownCache.clear();
});
</script>

<template>
  <div :class="compact ? 'space-y-3' : 'space-y-4'">
    <div
      v-for="(item, index) in block.details"
      :key="item.key"
      class="flex flex-col"
      :class="[
        compact ? 'text-xs' : '',
        index > 0
          ? (compact
            ? 'border-t border-black/5 dark:border-white/5 pt-3 mt-3'
            : 'border-t border-black/5 dark:border-white/5 pt-4 mt-4')
          : '',
      ]"
    >
      <div class="flex items-center justify-between" :class="compact ? 'mb-1.5' : 'mb-2'">
        <span
          class="detail-key font-bold font-mono"
          :class="compact ? 'text-[11px] opacity-80' : 'text-xs opacity-90'"
        >
          {{ item.key }}:
        </span>
        <button
          v-if="item.value"
          type="button"
          class="rounded hover:bg-black/5 dark:hover:bg-white/5 active:scale-95 transition-all flex items-center justify-center gap-1"
          :class="compact ? 'p-1 opacity-60 hover:opacity-100 text-[10px]' : 'px-2 py-1 opacity-70 hover:opacity-100 text-[11px]'"
          @click="copyDetailValue(item.key, item.value)"
        >
          <Copy :size="compact ? 10 : 11" />
          <span>复制</span>
        </button>
      </div>
      <div class="min-w-0" :data-message-content="compact ? '' : undefined">
        <template v-if="item.value && isToolImageValue(item.key, item.value)">
          <a :href="item.value" target="_blank" rel="noopener noreferrer" class="block">
            <img :src="item.value" class="max-w-full rounded-lg" loading="lazy" alt="Generated Image" />
          </a>
        </template>
        <!-- eslint-disable-next-line vue/no-v-html -- renderMarkdown filters both parsed output and parse-error fallback through filterTrustedRichHtml. -->
        <div v-else class="vcp-markdown-block select-text" :class="compact ? 'text-xs opacity-90 compact-markdown' : 'text-sm opacity-95'" v-html="renderMarkdown(item.value || '')" />
      </div>
    </div>
    <!-- eslint-disable-next-line vue/no-v-html -- Footer uses the same guarded renderMarkdown boundary as tool details. -->
    <div v-if="block.footer" :data-message-content="compact ? '' : undefined" class="border-t border-black/10 dark:border-white/10 text-xs opacity-70 vcp-markdown-block select-text" :class="compact ? 'mt-2.5 pt-2.5 compact-markdown' : 'mt-4 pt-4'" v-html="renderMarkdown(block.footer)" />
  </div>
</template>
