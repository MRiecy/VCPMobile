<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { ChevronRight, FolderSearch, Image as ImageIcon, Terminal } from '@lucide/vue';
import type { ProjectedToolGroup } from './projector';

const props = defineProps<{
  group: ProjectedToolGroup;
  expanded: boolean;
}>();

const emit = defineEmits<{
  toggle: [key: string];
  openRichMedia: [group: ProjectedToolGroup];
  contentMounted: [];
}>();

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

const leadingIcon = computed(() => {
  if (props.group.iconKind === 'command') return Terminal;
  if (props.group.iconKind === 'read' || props.group.iconKind === 'search') return FolderSearch;
  return null;
});
</script>

<template>
  <section
    class="vcp-tool-process"
    :class="[
      `is-${group.variant}`,
      { 'is-expanded': expanded, 'has-problem': group.hasProblem },
    ]"
    :data-variant="group.variant"
    data-vcp-block-type="tool-process"
  >
    <button
      type="button"
      class="vcp-tool-process-toggle"
      :aria-expanded="expanded"
      data-longpress-native
      @click="emit('toggle', group.key)"
    >
      <component :is="leadingIcon" v-if="leadingIcon" :size="15" class="vcp-tool-row-icon shrink-0" aria-hidden="true" />
      <span class="vcp-tool-process-title">{{ group.title }}</span>
      <span v-if="group.stats" class="vcp-tool-process-stats">{{ group.stats }}</span>
      <ChevronRight :size="14" class="vcp-tool-row-chevron shrink-0" aria-hidden="true" />
    </button>

    <div v-if="hasMountedBody" v-show="expanded" class="vcp-tool-process-body">
      <slot />
    </div>

    <button
      v-if="group.hasRichMedia && !expanded"
      type="button"
      class="vcp-tool-process-artifact"
      data-longpress-native
      @click="emit('openRichMedia', group)"
    >
      <ImageIcon :size="13" aria-hidden="true" />
      <span>图片 / 媒体结果 · 查看</span>
    </button>
  </section>
</template>
