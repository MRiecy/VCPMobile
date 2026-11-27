<script setup lang="ts">
import { computed, inject, useSlots } from 'vue';

const props = defineProps<{
  title: string;
  description?: string;
  icon?: any;
  clickable?: boolean;
  danger?: boolean;
  disabled?: boolean;
  value?: string;
}>();

const emit = defineEmits<{
  (e: 'click', event: MouseEvent): void;
}>();

const slots = useSlots();
const canvas = inject<boolean>('vcp-settings-canvas', false);
const hasStackedLayout = computed(() => Boolean(props.description && props.value !== undefined));
</script>

<template>
  <component :is="canvas && clickable ? 'button' : 'div'" :type="canvas && clickable ? 'button' : undefined"
    :disabled="canvas && clickable ? disabled : undefined"
    class="settings-row flex py-3.5 px-1 transition-all duration-200" :class="[
    hasStackedLayout ? 'settings-row--stacked flex-col items-stretch' : 'items-center justify-between',
    { 'settings-row--described': !!description },
    clickable && !disabled ? 'cursor-pointer active:scale-[0.98] active:bg-black/5 dark:active:bg-white/5 rounded-xl' : '',
    disabled ? 'opacity-40 pointer-events-none' : ''
  ]" @click="clickable && !disabled && emit('click', $event)">
    <div :class="hasStackedLayout ? 'settings-row-head flex items-center justify-between w-full min-w-0' : 'contents'">
      <div class="settings-row-leading flex items-center gap-3 min-w-0 flex-1">
        <div v-if="icon" class="settings-row-icon shrink-0 opacity-60">
          <component :is="icon" :size="18" />
        </div>
        <div class="settings-row-copy flex flex-col min-w-0">
          <span class="settings-row-title text-[14px] font-semibold truncate inline-flex items-center gap-1.5" :class="danger ? 'text-red-500' : 'text-primary-text'">
            {{ title }}
            <slot name="title-suffix" />
          </span>
          <span v-if="description && !hasStackedLayout" class="settings-row-description text-[11px] leading-tight text-[var(--secondary-text)] opacity-80 mt-0.5">
            {{ description }}
          </span>
        </div>
      </div>

      <div class="settings-row-action flex items-center gap-2 shrink-0 ml-4">
        <span v-if="value !== undefined" class="settings-row-value text-[14px] leading-5 font-normal text-primary-text whitespace-nowrap">{{ value }}</span>
        <slot name="action"></slot>
        <div v-if="clickable && !slots.action" class="opacity-20">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"
            stroke-linecap="round" stroke-linejoin="round">
            <path d="m9 18 6-6-6-6" />
          </svg>
        </div>
      </div>
    </div>

    <span v-if="description && hasStackedLayout" class="settings-row-description text-[11px] leading-tight text-[var(--secondary-text)] opacity-80 mt-0.5">
      {{ description }}
    </span>
  </component>
</template>
