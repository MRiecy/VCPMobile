<script setup lang="ts">
import { nextTick, onUnmounted, ref, useId, watch } from "vue";
import { X } from "@lucide/vue";
import { useModalHistory } from "../../../core/composables/useModalHistory";
import { formatTurnTime, type TopicTurnIndexItem } from "../composables/useTopicTurnIndex";

const props = withDefaults(
  defineProps<{
    modelValue: boolean;
    turns: TopicTurnIndexItem[];
    totalTurns: number;
    truncated: boolean;
    fullySynced?: boolean;
    activeTurnIndex: number;
  }>(),
  {
    fullySynced: true,
  },
);

const emit = defineEmits<{
  (event: "update:modelValue", value: boolean): void;
  (event: "select", turn: TopicTurnIndexItem): void;
}>();

const { registerModal, unregisterModal } = useModalHistory();
const modalId = `TurnDirectorySheet:${useId()}`;
const surfaceRef = ref<HTMLElement | null>(null);
const listRef = ref<HTMLElement | null>(null);

watch(
  () => props.modelValue,
  async (open) => {
    if (open) {
      registerModal(
        modalId,
        () => emit("update:modelValue", false),
        () => surfaceRef.value,
      );
      await nextTick();
      const activeEl = listRef.value?.querySelector<HTMLElement>("[data-turn-active='true']");
      activeEl?.scrollIntoView({ block: "center", behavior: "instant" });
    } else {
      unregisterModal(modalId);
    }
  },
  { immediate: true },
);

onUnmounted(() => {
  unregisterModal(modalId);
});

const close = () => {
  emit("update:modelValue", false);
};

const handleSelect = (turn: TopicTurnIndexItem) => {
  emit("select", turn);
  close();
};
</script>

<template>
  <Teleport to="body">
    <Transition name="turn-sheet-fade">
      <div
        v-if="modelValue"
        class="vcp-viewport-surface fixed inset-0 bg-black/45 z-sheet"
        @click="close"
        @touchmove.prevent
      />
    </Transition>

    <Transition name="turn-sheet-slide">
      <div
        v-if="modelValue"
        ref="surfaceRef"
        v-guide="'turn-directory-sheet'"
        role="dialog"
        aria-modal="true"
        aria-label="对话轮次目录"
        class="vcp-viewport-bottom no-swipe fixed bottom-0 left-0 right-0 z-sheet max-h-[72vh] flex flex-col rounded-t-2xl border-t border-black/10 dark:border-white/10 shadow-2xl bg-[var(--vcp-panel-bg-97,var(--secondary-bg))]"
        style="
          padding-right: calc(var(--vcp-safe-right, 0px) + 12px);
          padding-bottom: calc(var(--vcp-safe-bottom, 24px) + 8px);
          padding-left: calc(var(--vcp-safe-left, 0px) + 12px);
        "
      >
        <div class="w-10 h-1 bg-black/15 dark:bg-white/20 rounded-full mx-auto mt-2.5 mb-2 shrink-0" />

        <div class="flex items-center justify-between px-2 pb-2.5 border-b border-black/8 dark:border-white/8 shrink-0">
          <div class="flex items-center gap-2 min-w-0">
            <span class="text-sm font-bold text-[var(--primary-text)]">对话目录</span>
            <span class="font-mono text-[11px] px-1.5 py-0.5 rounded bg-black/5 dark:bg-white/10 text-[var(--primary-text)] opacity-75">
              {{ totalTurns }} 轮
            </span>
            <span v-if="truncated" class="font-mono text-[10px] opacity-50 text-[var(--primary-text)] truncate">
              仅显示最近 {{ turns.length }} 轮
            </span>
            <span
              v-if="!props.fullySynced"
              data-testid="turn-directory-partial-badge"
              class="font-mono text-[10px] px-1.5 py-0.5 rounded border border-amber-500/35 text-amber-600 dark:text-amber-400 shrink-0"
            >
              部分缓存
            </span>
          </div>
          <button
            type="button"
            class="w-8 h-8 flex items-center justify-center rounded-lg text-[var(--primary-text)] opacity-70 active:opacity-40"
            aria-label="关闭目录"
            @click="close"
          >
            <X :size="17" />
          </button>
        </div>

        <div
          v-if="!props.fullySynced"
          data-testid="turn-directory-partial-hint"
          class="shrink-0 px-3 py-1.5 border-b border-black/8 dark:border-white/8 border-l-2 border-l-amber-500 font-mono text-[10px] text-[var(--secondary-text)]"
        >
          离线仅展示本机已缓存轮次，连接 VChat 中枢后自动补全完整目录
        </div>

        <div ref="listRef" class="flex-1 min-h-0 overflow-y-auto divide-y divide-black/5 dark:divide-white/5">
          <button
            v-for="(turn, index) in turns"
            :key="turn.msgId"
            type="button"
            :data-turn-active="index === activeTurnIndex ? 'true' : undefined"
            class="w-full text-left px-3 py-2.5 flex items-start gap-2.5 transition-opacity active:opacity-65 relative"
            :class="index === activeTurnIndex ? 'bg-black/[0.04] dark:bg-white/[0.06]' : ''"
            @click="handleSelect(turn)"
          >
            <span
              v-if="index === activeTurnIndex"
              class="absolute left-0 top-1.5 bottom-1.5 w-[2px] bg-[var(--primary-text)] rounded-r"
            />
            <span
              class="font-mono text-[11px] shrink-0 pt-0.5 min-w-[2.25rem] text-[var(--primary-text)]"
              :class="index === activeTurnIndex ? 'font-semibold opacity-95' : 'opacity-50'"
            >
              #{{ turn.turnIndex }}
            </span>
            <div class="flex-1 min-w-0">
              <div class="flex items-baseline justify-between gap-2">
                <p class="text-[13px] font-semibold text-[var(--primary-text)] truncate">
                  {{ turn.userPreview || "(空消息)" }}
                </p>
                <span class="font-mono text-[10px] text-[var(--primary-text)] opacity-45 shrink-0">
                  {{ formatTurnTime(turn.timestamp) }}
                </span>
              </div>
              <p
                v-if="turn.replyPreview"
                class="text-[11px] text-[var(--primary-text)] opacity-60 truncate mt-0.5"
              >
                {{ turn.replyPreview }}
              </p>
            </div>
          </button>
        </div>
      </div>
    </Transition>
  </Teleport>
</template>

<style scoped>
.turn-sheet-fade-enter-active,
.turn-sheet-fade-leave-active {
  transition: opacity 0.2s ease;
}
.turn-sheet-fade-enter-from,
.turn-sheet-fade-leave-to {
  opacity: 0;
}

.turn-sheet-slide-enter-active,
.turn-sheet-slide-leave-active {
  transition: transform 0.24s cubic-bezier(0.16, 1, 0.3, 1);
}
.turn-sheet-slide-enter-from,
.turn-sheet-slide-leave-to {
  transform: translateY(100%);
}
</style>
