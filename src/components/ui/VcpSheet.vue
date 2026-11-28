<script setup lang="ts">
import { onUnmounted, ref, useId, watch } from 'vue';
import { X } from '@lucide/vue';
import { useModalHistory } from '../../core/composables/useModalHistory';

const props = defineProps<{
  modelValue: boolean;
  title: string;
  subtitle?: string;
  eyebrow?: string;
  closeDisabled?: boolean;
  modalIdPrefix?: string;
}>();

const emit = defineEmits<{
  (e: 'update:modelValue', value: boolean): void;
}>();

const { registerModal, unregisterModal } = useModalHistory();
const modalId = `${props.modalIdPrefix || 'VcpSheet'}:${useId()}`;
const surfaceRef = ref<HTMLElement | null>(null);

watch(
  () => props.modelValue,
  (open) => {
    if (open) {
      registerModal(
        modalId,
        () => {
          if (props.closeDisabled) return false;
          emit('update:modelValue', false);
          return true;
        },
        () => surfaceRef.value,
        undefined,
        () => !props.closeDisabled,
      );
    } else {
      unregisterModal(modalId);
    }
  },
  { immediate: true },
);

onUnmounted(() => {
  unregisterModal(modalId);
});

const requestClose = () => {
  if (props.closeDisabled) return;
  emit('update:modelValue', false);
};
</script>

<template>
  <Teleport to="body">
    <Transition name="vcp-sheet-fade">
      <div
        v-if="modelValue"
        class="vcp-viewport-surface fixed inset-0 bg-black/45 z-sheet"
        @click="requestClose"
        @touchmove.prevent
      />
    </Transition>

    <Transition name="vcp-sheet-slide">
      <section
        v-if="modelValue"
        ref="surfaceRef"
        :data-vcp-modal-id="modalId"
        role="dialog"
        aria-modal="true"
        :aria-label="title"
        class="vcp-viewport-bottom no-swipe fixed bottom-0 left-0 right-0 z-sheet max-h-[82vh] flex flex-col rounded-t-2xl border-t border-black/10 dark:border-white/10 shadow-2xl bg-[var(--vcp-panel-bg-97,var(--secondary-bg))] text-[var(--primary-text)]"
        style="
          padding-right: calc(var(--vcp-safe-right, 0px) + 12px);
          padding-bottom: calc(var(--vcp-safe-bottom, 24px) + 12px);
          padding-left: calc(var(--vcp-safe-left, 0px) + 12px);
        "
        @click.stop
      >
        <div
          class="w-10 h-1 bg-black/15 dark:bg-white/20 rounded-full mx-auto mt-2.5 mb-2 shrink-0"
          aria-hidden="true"
        />

        <header class="flex items-start justify-between gap-3 px-2 pb-3 border-b border-black/8 dark:border-white/8 shrink-0">
          <div class="min-w-0 flex-1">
            <p
              v-if="eyebrow"
              class="font-mono text-[9px] font-bold uppercase tracking-[0.14em] text-[var(--secondary-text)] opacity-75 mb-0.5"
            >
              {{ eyebrow }}
            </p>
            <div class="flex items-center gap-2 min-w-0">
              <h2 class="text-sm font-bold truncate">{{ title }}</h2>
              <slot name="header-meta" />
            </div>
            <p
              v-if="subtitle"
              class="mt-0.5 text-[11px] text-[var(--secondary-text)] truncate font-mono"
            >
              {{ subtitle }}
            </p>
          </div>

          <button
            type="button"
            class="w-9 h-9 -mr-1 flex items-center justify-center rounded-lg text-[var(--primary-text)] opacity-70 transition-opacity active:opacity-40 shrink-0"
            :class="closeDisabled ? 'opacity-30 cursor-not-allowed' : ''"
            :disabled="closeDisabled"
            aria-label="关闭面板"
            @click="requestClose"
          >
            <X :size="17" />
          </button>
        </header>

        <div class="vcp-scrollable flex-1 min-h-0 overflow-y-auto overscroll-contain px-1 py-2">
          <slot />
        </div>

        <footer
          v-if="$slots.footer"
          class="pt-2.5 px-1 border-t border-black/8 dark:border-white/8 shrink-0"
        >
          <slot name="footer" />
        </footer>
      </section>
    </Transition>
  </Teleport>
</template>

<style scoped>
.vcp-sheet-fade-enter-active,
.vcp-sheet-fade-leave-active {
  transition: opacity 0.2s ease;
}
.vcp-sheet-fade-enter-from,
.vcp-sheet-fade-leave-to {
  opacity: 0;
}

.vcp-sheet-slide-enter-active,
.vcp-sheet-slide-leave-active {
  transition: transform 0.24s cubic-bezier(0.16, 1, 0.3, 1);
}
.vcp-sheet-slide-enter-from,
.vcp-sheet-slide-leave-to {
  transform: translateY(100%);
}

@media (prefers-reduced-motion: reduce) {
  .vcp-sheet-fade-enter-active,
  .vcp-sheet-fade-leave-active,
  .vcp-sheet-slide-enter-active,
  .vcp-sheet-slide-leave-active {
    transition: none;
  }
}
</style>
