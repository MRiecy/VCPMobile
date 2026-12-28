<script setup lang="ts">
import type { ContentBlock } from '../../../core/types/chat';
import DesktopFoldBlock from '../blocks/DesktopFoldBlock.vue';
import DiaryBlock from '../blocks/DiaryBlock.vue';
import HtmlPreviewBlock from '../blocks/HtmlPreviewBlock.vue';
import ThoughtBlock from '../blocks/ThoughtBlock.vue';
import ToolBlock from '../blocks/ToolBlock.vue';
import ToolSummaryBlock from '../blocks/ToolSummaryBlock.vue';
import VoiceGuidanceBlock from '../blocks/VoiceGuidanceBlock.vue';

defineProps<{
  block: ContentBlock;
  messageId: string;
  isStreaming: boolean;
  isActiveStream: boolean;
  toolDefaultExpanded: boolean;
  guidanceExpanded: boolean;
  isInlineHtml: boolean;
  inlineHtml: string;
}>();

const emit = defineEmits<{
  'update:guidanceExpanded': [expanded: boolean];
  contentMounted: [];
}>();
</script>

<template>
  <DiaryBlock
    v-if="block.type === 'diary' || block.type === 'diary-update'"
    :block="block"
    :message-id="messageId"
  />

  <!-- eslint-disable vue/no-v-html -- Generated AST escapes fields and filters URLs; embedded HTML uses the shared guard. Divider/button markup uses parser roles and escaped text. -->
  <div
    v-else-if="isInlineHtml"
    data-message-content
    v-html="inlineHtml"
  />
  <!-- eslint-enable vue/no-v-html -->

  <ToolBlock
    v-else-if="block.type === 'tool-use' || block.type === 'jev-tool-use' || block.type === 'tool-result'"
    :type="block.type"
    :content="block.content"
    :block="block"
    :default-expanded="toolDefaultExpanded"
    @content-mounted="emit('contentMounted')"
  />

  <ThoughtBlock
    v-else-if="block.type === 'thought'"
    :block="block"
    :message-id="messageId"
    :default-expanded="isActiveStream"
  />

  <VoiceGuidanceBlock
    v-else-if="block.type === 'voice-guidance'"
    :block="block"
    :expanded="guidanceExpanded"
    @update:expanded="emit('update:guidanceExpanded', $event)"
  />

  <HtmlPreviewBlock
    v-else-if="block.type === 'html-preview'"
    :content="block.content || ''"
    :highlighted-content="block.highlighted_content"
    :message-id="messageId"
    :is-streaming="isStreaming"
  />

  <ToolSummaryBlock
    v-else-if="block.type === 'tool-call-summary'"
    :block="block"
  />

  <DesktopFoldBlock
    v-else-if="block.type === 'desktop-fold'"
    :block="block"
  />
</template>
