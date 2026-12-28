<script setup lang="ts">
import { ref, useId } from 'vue';
import { BarChart3, ChevronDown, Monitor, Quote, Workflow } from '@lucide/vue';
import type { ContentBlock } from '../../../core/types/chat';

const props = defineProps<{
  block: Extract<ContentBlock, { type: 'desktop-fold' }>;
}>();

const expanded = ref(false);
const contentId = useId();

const IconComponent = () => {
  switch (props.block.kind) {
    case 'vcp-chart':
      return BarChart3;
    case 'flowlock':
      return Workflow;
    case 'topic-river':
      return Quote;
    default:
      return Monitor;
  }
};
</script>

<template>
  <div class="desktop-fold-block my-1.5 border-l-2 border-black/20 dark:border-white/20 pl-2.5">
    <button
      type="button"
      class="desktop-fold-toggle"
      data-longpress-native
      :aria-expanded="expanded"
      :aria-controls="contentId"
      @click.stop="expanded = !expanded"
    >
      <component :is="IconComponent()" :size="14" class="shrink-0 opacity-70" aria-hidden="true" />
      <span class="font-medium shrink-0">{{ block.title }}</span>
      <span
        v-if="block.summary"
        class="font-mono text-[11px] opacity-60 truncate min-w-0"
      >{{ block.summary }}</span>
      <span v-if="!block.is_complete" class="text-[11px] opacity-55 shrink-0">未闭合</span>
      <ChevronDown
        :size="14"
        class="desktop-fold-chevron shrink-0"
        :class="{ 'is-expanded': expanded }"
        aria-hidden="true"
      />
    </button>
    <pre
      v-show="expanded"
      :id="contentId"
      class="desktop-fold-content font-mono text-[11px]"
      data-message-content
      data-longpress-native
    >{{ block.content }}</pre>
  </div>
</template>

<style scoped>
.desktop-fold-block {
  color: color-mix(in srgb, currentColor 78%, transparent);
  font-size: 12px;
}

.desktop-fold-toggle {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  min-height: 36px;
  padding: 2px 0;
  color: inherit;
  text-align: left;
}

.desktop-fold-toggle:active {
  opacity: 0.65;
}

.desktop-fold-chevron {
  margin-left: auto;
  opacity: 0.5;
  transition: transform 160ms ease;
}

.desktop-fold-chevron.is-expanded {
  transform: rotate(180deg);
}

.desktop-fold-content {
  margin: 2px 0 6px;
  padding: 6px 8px;
  border-radius: 6px;
  background: color-mix(in srgb, currentColor 6%, transparent);
  line-height: 1.5;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  max-height: 240px;
  overflow-y: auto;
  -webkit-user-select: text;
  user-select: text;
}

@media (prefers-reduced-motion: reduce) {
  .desktop-fold-chevron {
    transition: none;
  }
}
</style>
