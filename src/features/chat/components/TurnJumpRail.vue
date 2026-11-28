<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { List } from "@lucide/vue";
import { triggerNativeHaptic } from "../../../core/utils/nativeHaptics";
import { useChatPreferencesStore } from "../preferences/store";
import { formatTurnTime, type TopicTurnIndexItem } from "../composables/useTopicTurnIndex";
import TurnDirectorySheet from "./TurnDirectorySheet.vue";

const MAX_VISUAL_SLOTS = 32;
const IDLE_FADE_MS = 2500;
const CANCEL_DRIFT_LEFT_PX = 72;
const WAVE_RADIUS = 3.6;

const props = defineProps<{
  turns: TopicTurnIndexItem[];
  totalTurns: number;
  truncated: boolean;
  activeTurnIndex: number;
  scrollActivityToken: number;
  footerHeight: number;
  disabled?: boolean;
}>();

const emit = defineEmits<{
  (event: "jump", turn: TopicTurnIndexItem): void;
}>();

const chatPreferences = useChatPreferencesStore();
const trackRef = ref<HTMLElement | null>(null);

const isAwake = ref(false);
const isScrubbing = ref(false);
const isCancelled = ref(false);
const isDirectoryOpen = ref(false);
const scrubSlot = ref(0);
const previewTurnIdx = ref(0);
const cardTopPx = ref(0);

let fadeTimer: number | null = null;
let trackRectCache: DOMRect | null = null;
let activeTouchId: number | null = null;
let mouseDragging = false;
let lastTouchEndTime = 0;

const clearFadeTimer = () => {
  if (fadeTimer !== null) {
    window.clearTimeout(fadeTimer);
    fadeTimer = null;
  }
};

const scheduleFade = () => {
  clearFadeTimer();
  if (isScrubbing.value || isDirectoryOpen.value) return;
  fadeTimer = window.setTimeout(() => {
    fadeTimer = null;
    if (!isScrubbing.value && !isDirectoryOpen.value) {
      isAwake.value = false;
    }
  }, IDLE_FADE_MS);
};

watch(
  () => props.scrollActivityToken,
  (token) => {
    if (token <= 0 || props.disabled || props.turns.length < 2) return;
    isAwake.value = true;
    scheduleFade();
  },
);

watch(
  () => [props.disabled, props.turns.length] as const,
  ([disabled, len]) => {
    if (disabled || len < 2) {
      clearFadeTimer();
      isAwake.value = false;
      isScrubbing.value = false;
      isCancelled.value = false;
      isDirectoryOpen.value = false;
      activeTouchId = null;
      mouseDragging = false;
    }
  },
);

watch(isDirectoryOpen, (open) => {
  if (open) {
    clearFadeTimer();
    isAwake.value = true;
  } else if (isAwake.value) {
    scheduleFade();
  }
});

const isVisible = computed(
  () => !props.disabled && props.turns.length >= 2 && (isAwake.value || isScrubbing.value),
);

const slotCount = computed(() => Math.min(props.turns.length, MAX_VISUAL_SLOTS));

const activeSlot = computed(() => {
  if (props.turns.length <= 1 || props.activeTurnIndex < 0 || slotCount.value <= 1) return 0;
  const ratio = Math.min(1, Math.max(0, props.activeTurnIndex / (props.turns.length - 1)));
  return Math.round(ratio * (slotCount.value - 1));
});

const previewTurn = computed(() => {
  if (props.turns.length === 0) return null;
  const idx = Math.min(props.turns.length - 1, Math.max(0, previewTurnIdx.value));
  return props.turns[idx] ?? null;
});

const triggerSelectionHaptic = () => {
  if (!chatPreferences.messageHapticsEnabled) return;
  void triggerNativeHaptic({ type: "selection" });
};

const clamp = (value: number, min: number, max: number) => Math.min(max, Math.max(min, value));

const updateFromClientPoint = (clientX: number, clientY: number, isInitial: boolean) => {
  const track = trackRef.value;
  if (!track || props.turns.length < 2) return;
  const rect = trackRectCache ?? track.getBoundingClientRect();
  trackRectCache = rect;
  const height = Math.max(1, rect.height);
  const localY = clamp(clientY - rect.top, 0, height);
  const ratio = localY / height;

  scrubSlot.value = ratio * Math.max(1, slotCount.value - 1);
  const nextTurnIdx = Math.round(ratio * (props.turns.length - 1));
  if (isInitial || nextTurnIdx !== previewTurnIdx.value) {
    previewTurnIdx.value = nextTurnIdx;
    triggerSelectionHaptic();
  }

  // Keep preview card safely inside the rail band.
  cardTopPx.value = clamp(localY, 44, Math.max(44, height - 44));
  isCancelled.value = clientX < rect.left - CANCEL_DRIFT_LEFT_PX;
};

const finishScrub = (commit: boolean) => {
  const turn = commit && !isCancelled.value ? previewTurn.value : null;
  isScrubbing.value = false;
  isCancelled.value = false;
  trackRectCache = null;
  activeTouchId = null;
  mouseDragging = false;
  scheduleFade();
  if (turn) {
    emit("jump", turn);
  }
};

const handleTouchStart = (e: TouchEvent) => {
  if (!isVisible.value || e.touches.length === 0) return;
  e.stopPropagation();
  const touch = e.touches[0];
  activeTouchId = touch.identifier;
  clearFadeTimer();
  isAwake.value = true;
  isScrubbing.value = true;
  trackRectCache = trackRef.value?.getBoundingClientRect() ?? null;
  updateFromClientPoint(touch.clientX, touch.clientY, true);
};

const handleTouchMove = (e: TouchEvent) => {
  if (!isScrubbing.value || activeTouchId === null) return;
  e.stopPropagation();
  if (e.cancelable) e.preventDefault();
  const touch = Array.from(e.touches).find((t) => t.identifier === activeTouchId) ?? e.touches[0];
  if (!touch) return;
  updateFromClientPoint(touch.clientX, touch.clientY, false);
};

const handleTouchEnd = (e: TouchEvent) => {
  if (!isScrubbing.value || activeTouchId === null) return;
  e.stopPropagation();
  lastTouchEndTime = Date.now();
  const changed = Array.from(e.changedTouches).find((t) => t.identifier === activeTouchId);
  if (changed && e.type !== "touchcancel") {
    updateFromClientPoint(changed.clientX, changed.clientY, false);
  }
  finishScrub(e.type !== "touchcancel");
};

const handleWindowMouseMove = (e: MouseEvent) => {
  if (!mouseDragging) return;
  updateFromClientPoint(e.clientX, e.clientY, false);
};

const handleWindowMouseUp = (e: MouseEvent) => {
  if (!mouseDragging) return;
  window.removeEventListener("mousemove", handleWindowMouseMove);
  window.removeEventListener("mouseup", handleWindowMouseUp);
  updateFromClientPoint(e.clientX, e.clientY, false);
  finishScrub(true);
};

const handleMouseDown = (e: MouseEvent) => {
  if (!isVisible.value || e.button !== 0) return;
  if (Date.now() - lastTouchEndTime < 500) return;
  e.stopPropagation();
  e.preventDefault();
  mouseDragging = true;
  clearFadeTimer();
  isAwake.value = true;
  isScrubbing.value = true;
  trackRectCache = trackRef.value?.getBoundingClientRect() ?? null;
  updateFromClientPoint(e.clientX, e.clientY, true);
  window.addEventListener("mousemove", handleWindowMouseMove);
  window.addEventListener("mouseup", handleWindowMouseUp);
};

const getWaveSlotStyle = (slotIndex: number) => {
  if (isScrubbing.value) {
    const distance = Math.abs(slotIndex - scrubSlot.value);
    const wave = distance < WAVE_RADIUS
      ? Math.cos((distance / WAVE_RADIUS) * (Math.PI / 2)) ** 2
      : 0;
    const scaleX = 0.28 + wave * 0.72;
    const isPeak = Math.round(scrubSlot.value) === slotIndex;
    return {
      transform: `scaleX(${scaleX.toFixed(3)})`,
      opacity: isPeak ? "1" : (0.34 + wave * 0.56).toFixed(2),
    };
  }

  const distance = Math.abs(slotIndex - activeSlot.value);
  const scaleX = distance === 0 ? 0.64 : distance === 1 ? 0.42 : 0.28;
  const opacity = distance === 0 ? "0.95" : distance === 1 ? "0.55" : "0.35";
  return {
    transform: `scaleX(${scaleX})`,
    opacity,
  };
};

const isPeakSlot = (slotIndex: number) => {
  if (isScrubbing.value) return Math.round(scrubSlot.value) === slotIndex;
  return activeSlot.value === slotIndex;
};

const openDirectory = (e: MouseEvent) => {
  e.stopPropagation();
  isDirectoryOpen.value = true;
};

onUnmounted(() => {
  clearFadeTimer();
  window.removeEventListener("mousemove", handleWindowMouseMove);
  window.removeEventListener("mouseup", handleWindowMouseUp);
});
</script>

<template>
  <div
    v-if="!disabled && turns.length >= 2"
    class="turn-jump-rail no-swipe absolute right-1.5 z-local flex flex-col items-end select-none transition-opacity duration-250"
    :class="isVisible ? 'opacity-100 pointer-events-auto' : 'opacity-0 pointer-events-none'"
    :style="{
      top: '10%',
      bottom: `${footerHeight + 68}px`,
      right: 'calc(var(--vcp-safe-right, 0px) + 6px)',
    }"
    data-longpress-native
    aria-label="快捷跳转轨道"
  >
    <!-- 顶部目录触发按钮（唤醒且非拖动时显示） -->
    <button
      type="button"
      class="w-6 h-6 mb-1.5 shrink-0 flex items-center justify-center rounded-lg border border-black/10 dark:border-white/10 bg-[var(--vcp-panel-bg-97,var(--secondary-bg))] text-primary-text shadow-sm active:opacity-60 transition-opacity"
      :class="isVisible && !isScrubbing ? 'opacity-85 pointer-events-auto' : 'opacity-0 pointer-events-none'"
      aria-label="打开对话目录"
      @click="openDirectory"
      @touchstart.stop
    >
      <List :size="13" />
    </button>

    <!-- 短波浪式刻度横条触控轨 -->
    <div
      ref="trackRef"
      class="turn-wave-track relative flex-1 min-h-[120px] w-8 flex flex-col justify-between items-end py-1 cursor-ns-resize"
      :style="{ touchAction: isVisible ? 'none' : 'auto' }"
      role="slider"
      aria-label="拖动选择对话轮次"
      :aria-valuemin="1"
      :aria-valuemax="turns.length"
      :aria-valuenow="(previewTurn?.turnIndex ?? (activeTurnIndex >= 0 ? turns[activeTurnIndex]?.turnIndex : 1)) || 1"
      @touchstart="handleTouchStart"
      @touchmove="handleTouchMove"
      @touchend="handleTouchEnd"
      @touchcancel="handleTouchEnd"
      @mousedown="handleMouseDown"
    >
      <span
        v-for="slot in slotCount"
        :key="slot"
        class="turn-wave-bar block h-[2px] w-[22px] rounded-full origin-right"
        :class="isPeakSlot(slot - 1) ? 'bg-primary' : 'bg-primary-text'"
        :style="getWaveSlotStyle(slot - 1)"
      />

      <!-- 擦滑预览浮卡（实色高对比，严格禁用毛玻璃） -->
      <Transition name="turn-card-fade">
        <div
          v-if="isScrubbing && previewTurn"
          class="turn-preview-card pointer-events-none absolute right-10 w-[min(256px,calc(100vw-68px))] rounded-xl border border-black/10 dark:border-white/10 bg-[var(--vcp-panel-bg-97,var(--secondary-bg))] px-3 py-2.5 shadow-xl"
          :style="{ top: `${cardTopPx}px`, transform: 'translateY(-50%)' }"
          role="status"
          aria-live="polite"
        >
          <p class="text-[13px] font-semibold leading-snug text-primary-text line-clamp-2 break-words">
            {{ previewTurn.userPreview || "(空消息)" }}
          </p>
          <p
            v-if="previewTurn.replyPreview"
            class="text-[12px] leading-snug text-primary-text opacity-65 line-clamp-2 break-words mt-1"
          >
            {{ previewTurn.replyPreview }}
          </p>
          <div class="flex items-center justify-between mt-2 pt-1.5 border-t border-black/5 dark:border-white/5 font-mono text-[10px]">
            <span :class="isCancelled ? 'text-red-500 font-semibold' : 'text-primary-text opacity-60'">
              {{ isCancelled ? "松手取消" : `${previewTurn.turnIndex} of ${totalTurns}` }}
            </span>
            <span class="text-primary-text opacity-50">
              {{ formatTurnTime(previewTurn.timestamp) }}
            </span>
          </div>
        </div>
      </Transition>
    </div>

    <TurnDirectorySheet
      v-model="isDirectoryOpen"
      :turns="turns"
      :total-turns="totalTurns"
      :truncated="truncated"
      :active-turn-index="activeTurnIndex"
      @select="(turn) => emit('jump', turn)"
    />
  </div>
</template>

<style scoped>
.turn-wave-bar {
  transition: transform 80ms ease-out, opacity 80ms ease-out;
}

.turn-card-fade-enter-active,
.turn-card-fade-leave-active {
  transition: opacity 120ms ease;
}

.turn-card-fade-enter-from,
.turn-card-fade-leave-to {
  opacity: 0;
}

@media (prefers-reduced-motion: reduce) {
  .turn-jump-rail,
  .turn-wave-bar,
  .turn-card-fade-enter-active,
  .turn-card-fade-leave-active {
    transition-duration: 0ms;
  }
}
</style>
