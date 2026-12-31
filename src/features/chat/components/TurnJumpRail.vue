<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { triggerNativeHaptic } from "../../../core/utils/nativeHaptics";
import { useThemeStore } from "../../../core/stores/theme";
import { useChatPreferencesStore } from "../preferences/store";
import { formatTurnTime, type TopicTurnIndexItem } from "../composables/useTopicTurnIndex";
import {
  turnJumpRailDemoLifted,
  turnJumpRailDemoMode,
  turnJumpRailDemoProgress,
  turnJumpRailDirectoryOpen,
  turnJumpRailDisabled,
  turnJumpRailForceAwake,
  turnJumpRailTurnCount,
} from "../turnJumpRailController";
import TurnDirectorySheet from "./TurnDirectorySheet.vue";

const BAR_PITCH_PX = 9;
const TRACK_PADDING_Y_PX = 12;
const MIN_VISUAL_SLOTS = 10;
const MAX_VISUAL_SLOTS = 36;
const DEFAULT_VISUAL_SLOTS = 36;
const IDLE_FADE_MS = 2500;
const CANCEL_DRIFT_LEFT_PX = 72;
const WAVE_RADIUS = 2.8;

const props = withDefaults(
  defineProps<{
    turns: TopicTurnIndexItem[];
    totalTurns: number;
    truncated: boolean;
    fullySynced?: boolean;
    activeTurnIndex: number;
    scrollActivityToken: number;
    footerHeight: number;
    disabled?: boolean;
  }>(),
  {
    fullySynced: true,
    disabled: false,
  },
);

const emit = defineEmits<{
  (event: "jump", turn: TopicTurnIndexItem): void;
}>();

const themeStore = useThemeStore();
const chatPreferences = useChatPreferencesStore();
const bandRef = ref<HTMLElement | null>(null);
const trackRef = ref<HTMLElement | null>(null);
const bandHeightPx = ref(0);

const isAwake = ref(false);
const isScrubbing = ref(false);
const isCancelled = ref(false);
const isDirectoryOpen = turnJumpRailDirectoryOpen;
const scrubSlot = ref(0);
const previewTurnIdx = ref(0);
const cardTopPx = ref(48);

let fadeTimer: number | null = null;
let demoRafId: number | null = null;
let demoHoldTimer: number | null = null;
let demoToken = 0;
let bandObserver: ResizeObserver | null = null;
let trackRectCache: DOMRect | null = null;
let bandRectCache: DOMRect | null = null;
let activeTouchId: number | null = null;
let mouseDragging = false;
let lastTouchEndTime = 0;

const clamp = (value: number, min: number, max: number) => Math.min(max, Math.max(min, value));

const disconnectBandObserver = () => {
  bandObserver?.disconnect();
  bandObserver = null;
};

watch(bandRef, (el) => {
  disconnectBandObserver();
  if (!el) {
    bandHeightPx.value = 0;
    return;
  }
  const measure = () => {
    const height = el.getBoundingClientRect().height;
    if (height > 0) bandHeightPx.value = height;
  };
  measure();
  if (typeof ResizeObserver !== "undefined") {
    bandObserver = new ResizeObserver(measure);
    bandObserver.observe(el);
  }
});

const stopDemoAnimation = () => {
  demoToken += 1;
  if (demoRafId !== null) {
    window.cancelAnimationFrame(demoRafId);
    demoRafId = null;
  }
  if (demoHoldTimer !== null) {
    window.clearTimeout(demoHoldTimer);
    demoHoldTimer = null;
  }
};

const clearFadeTimer = () => {
  if (fadeTimer !== null) {
    window.clearTimeout(fadeTimer);
    fadeTimer = null;
  }
};

const scheduleFade = () => {
  clearFadeTimer();
  if (isScrubbing.value || isDirectoryOpen.value || turnJumpRailForceAwake.value) return;
  fadeTimer = window.setTimeout(() => {
    fadeTimer = null;
    if (!isScrubbing.value && !isDirectoryOpen.value && !turnJumpRailForceAwake.value) {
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
    turnJumpRailDisabled.value = !!disabled;
    turnJumpRailTurnCount.value = len;
    if (disabled || len < 2) {
      clearFadeTimer();
      stopDemoAnimation();
      isAwake.value = false;
      isScrubbing.value = false;
      isCancelled.value = false;
      isDirectoryOpen.value = false;
      turnJumpRailDemoProgress.value = null;
      turnJumpRailDemoLifted.value = false;
      activeTouchId = null;
      mouseDragging = false;
    }
  },
  { immediate: true },
);

watch(
  turnJumpRailForceAwake,
  (awake) => {
    if (awake) {
      clearFadeTimer();
      isAwake.value = true;
    } else if (isAwake.value) {
      scheduleFade();
    }
  },
  { immediate: true },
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
  () =>
    !props.disabled &&
    props.turns.length >= 2 &&
    (isAwake.value || isScrubbing.value || turnJumpRailForceAwake.value),
);

const maxSlotsForBand = computed(() =>
  bandHeightPx.value > 0
    ? clamp(Math.floor((bandHeightPx.value - 64) / BAR_PITCH_PX), MIN_VISUAL_SLOTS, MAX_VISUAL_SLOTS)
    : DEFAULT_VISUAL_SLOTS,
);

const slotCount = computed(() => Math.min(props.turns.length, maxSlotsForBand.value));

const activeSlot = computed(() => {
  if (props.turns.length <= 1 || props.activeTurnIndex < 0 || slotCount.value <= 1) return 0;
  const ratio = clamp(props.activeTurnIndex / (props.turns.length - 1), 0, 1);
  return Math.round(ratio * (slotCount.value - 1));
});

const previewTurn = computed(() => {
  if (props.turns.length === 0) return null;
  const idx = clamp(previewTurnIdx.value, 0, props.turns.length - 1);
  return props.turns[idx] ?? null;
});

const displayTurnIndex = computed(() => {
  if (isScrubbing.value && previewTurn.value) return previewTurn.value.turnIndex;
  if (props.activeTurnIndex >= 0 && props.turns[props.activeTurnIndex]) {
    return props.turns[props.activeTurnIndex].turnIndex;
  }
  return props.turns[0]?.turnIndex ?? 1;
});

const triggerSelectionHaptic = () => {
  if (!chatPreferences.messageHapticsEnabled) return;
  void triggerNativeHaptic({ type: "selection" });
};

const updateFromClientPoint = (clientX: number, clientY: number, isInitial: boolean) => {
  const track = trackRef.value;
  if (!track || props.turns.length < 2) return;
  const rect = trackRectCache ?? track.getBoundingClientRect();
  trackRectCache = rect;

  const effectiveSpan = Math.max(1, rect.height - TRACK_PADDING_Y_PX * 2);
  const localY = clamp(clientY - rect.top - TRACK_PADDING_Y_PX, 0, effectiveSpan);
  const ratio = localY / effectiveSpan;

  scrubSlot.value = ratio * Math.max(1, slotCount.value - 1);
  const nextTurnIdx = Math.round(ratio * (props.turns.length - 1));
  if (isInitial || nextTurnIdx !== previewTurnIdx.value) {
    previewTurnIdx.value = nextTurnIdx;
    triggerSelectionHaptic();
  }

  const bandRect = bandRectCache ?? bandRef.value?.getBoundingClientRect() ?? null;
  if (bandRect) bandRectCache = bandRect;
  if (bandRect && bandRect.height > 0) {
    cardTopPx.value = clamp(clientY - bandRect.top, 48, Math.max(48, bandRect.height - 48));
  } else {
    cardTopPx.value = clamp(clientY - rect.top, 48, Math.max(48, rect.height - 48));
  }
  isCancelled.value = clientX < rect.left - CANCEL_DRIFT_LEFT_PX;
};

const finishScrub = (commit: boolean) => {
  const turn = commit && !isCancelled.value ? previewTurn.value : null;
  isScrubbing.value = false;
  isCancelled.value = false;
  trackRectCache = null;
  bandRectCache = null;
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
  bandRectCache = bandRef.value?.getBoundingClientRect() ?? null;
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
  bandRectCache = bandRef.value?.getBoundingClientRect() ?? null;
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
    const scaleX = 0.32 + wave * 0.68;
    const isPeak = Math.round(scrubSlot.value) === slotIndex;
    const scaleY = isPeak ? 1.25 : 1;
    const opacity = isPeak ? 0.98 : Number((0.38 + wave * 0.5).toFixed(2));
    return {
      transform: `scaleX(${scaleX.toFixed(3)}) scaleY(${scaleY})`,
      opacity: String(opacity),
    };
  }

  const isActive = slotIndex === activeSlot.value;
  return {
    transform: `scaleX(${isActive ? 0.54 : 0.36})`,
    opacity: isActive ? "0.96" : "0.42",
  };
};

const openDirectory = (e: MouseEvent) => {
  e.stopPropagation();
  isDirectoryOpen.value = true;
};

const prefersReducedMotion = () =>
  typeof window !== "undefined" &&
  typeof window.matchMedia === "function" &&
  window.matchMedia("(prefers-reduced-motion: reduce)").matches;

const measureEffectiveSpan = () => {
  const height = trackRef.value?.getBoundingClientRect().height ?? 0;
  const fallbackHeight = Math.max(80, slotCount.value * BAR_PITCH_PX + TRACK_PADDING_Y_PX * 2);
  const effective = (height > 0 ? height : fallbackHeight) - TRACK_PADDING_Y_PX * 2;
  return Math.max(40, effective);
};

const applyDemoRatio = (rawRatio: number) => {
  if (props.disabled || props.turns.length < 2) return;
  const ratio = clamp(rawRatio, 0, 1);
  turnJumpRailDemoProgress.value = ratio;
  isAwake.value = true;
  isScrubbing.value = true;
  isCancelled.value = false;
  scrubSlot.value = ratio * Math.max(1, slotCount.value - 1);
  previewTurnIdx.value = Math.round(ratio * (props.turns.length - 1));

  const trackRect = trackRef.value?.getBoundingClientRect();
  const bandRect = bandRef.value?.getBoundingClientRect();
  if (trackRect && trackRect.height > 0) {
    const effectiveSpan = Math.max(1, trackRect.height - TRACK_PADDING_Y_PX * 2);
    const clientY = trackRect.top + TRACK_PADDING_Y_PX + ratio * effectiveSpan;
    if (bandRect && bandRect.height > 0) {
      cardTopPx.value = clamp(clientY - bandRect.top, 48, Math.max(48, bandRect.height - 48));
    } else {
      cardTopPx.value = clamp(clientY - trackRect.top, 48, Math.max(48, trackRect.height - 48));
    }
  }
};

watch(
  turnJumpRailDemoMode,
  (mode) => {
    stopDemoAnimation();
    if (mode === "none" || props.disabled || props.turns.length < 2) {
      isScrubbing.value = false;
      turnJumpRailDemoProgress.value = null;
      turnJumpRailDemoLifted.value = false;
      return;
    }

    const token = demoToken;
    const span = measureEffectiveSpan();
    turnJumpRailDemoLifted.value = false;

    if (mode === "scrub-loop") {
      if (prefersReducedMotion()) {
        applyDemoRatio(0.5);
        return;
      }
      const halfMs = clamp((span / 95) * 1000, 900, 1600);
      const startTime = performance.now();
      applyDemoRatio(0.85);
      const tick = (now: number) => {
        if (token !== demoToken) return;
        const elapsed = now - startTime;
        const ratio = 0.5 + 0.35 * Math.cos((elapsed / halfMs) * Math.PI);
        applyDemoRatio(ratio);
        demoRafId = window.requestAnimationFrame(tick);
      };
      demoRafId = window.requestAnimationFrame(tick);
      return;
    }

    const startRatio = clamp(turnJumpRailDemoProgress.value ?? 0.65, 0.1, 1);
    const completeJumpToTop = () => {
      if (token !== demoToken || props.disabled || props.turns.length < 2) return;
      turnJumpRailDemoLifted.value = true;
      isScrubbing.value = false;
      const firstTurn = props.turns[0];
      if (firstTurn) {
        emit("jump", firstTurn);
      }
    };

    if (prefersReducedMotion()) {
      applyDemoRatio(0);
      demoHoldTimer = window.setTimeout(() => {
        demoHoldTimer = null;
        completeJumpToTop();
      }, 120);
      return;
    }

    const duration = clamp(((startRatio * span) / 130) * 1000, 450, 950);
    const startTime = performance.now();
    applyDemoRatio(startRatio);
    const tick = (now: number) => {
      if (token !== demoToken) return;
      const t = clamp((now - startTime) / duration, 0, 1);
      const eased = 1 - (1 - t) ** 3;
      applyDemoRatio(startRatio * (1 - eased));
      if (t < 1) {
        demoRafId = window.requestAnimationFrame(tick);
        return;
      }
      demoRafId = null;
      demoHoldTimer = window.setTimeout(() => {
        demoHoldTimer = null;
        completeJumpToTop();
      }, 220);
    };
    demoRafId = window.requestAnimationFrame(tick);
  },
  { immediate: true },
);

onUnmounted(() => {
  clearFadeTimer();
  stopDemoAnimation();
  disconnectBandObserver();
  turnJumpRailTurnCount.value = 0;
  turnJumpRailDisabled.value = true;
  isDirectoryOpen.value = false;
  window.removeEventListener("mousemove", handleWindowMouseMove);
  window.removeEventListener("mouseup", handleWindowMouseUp);
});
</script>

<template>
  <div
    v-if="!disabled && turns.length >= 2"
    ref="bandRef"
    :data-theme="themeStore.isDarkResolved ? 'dark' : 'light'"
    class="turn-jump-rail no-swipe absolute z-local flex flex-col justify-center items-end select-none transition-opacity duration-250"
    :class="isVisible ? 'opacity-100 pointer-events-auto' : 'opacity-0 pointer-events-none'"
    :style="{
      top: '10%',
      bottom: `${footerHeight + 68}px`,
      right: 'calc(var(--vcp-safe-right, 0px) + 14px)',
    }"
    data-longpress-native
    aria-label="快捷跳转轨道"
  >
    <!-- 方案 C+：无框同源微线条目录符 + 单数字 Monospace 序号（轻点展开对话目录） -->
    <button
      v-guide="'turn-jump-rail-dir-button'"
      type="button"
      class="turn-dir-trigger mb-2 shrink-0 min-w-[32px] py-1 flex flex-col items-end gap-1.5 bg-transparent border-0 active:opacity-50 transition-opacity"
      :class="isVisible && !isScrubbing ? 'pointer-events-auto' : 'pointer-events-none'"
      aria-label="打开对话目录"
      @click="openDirectory"
      @touchstart.stop
    >
      <span class="flex flex-col items-end gap-[2.5px]" aria-hidden="true">
        <span class="turn-dir-line block h-[1.5px] w-[12px] rounded-full" />
        <span class="turn-dir-line block h-[1.5px] w-[15px] rounded-full" />
        <span class="turn-dir-line block h-[1.5px] w-[9px] rounded-full" />
      </span>
      <span
        class="turn-dir-index font-mono text-[10px] leading-none tabular-nums"
        :class="isScrubbing ? 'opacity-95 font-semibold' : 'opacity-70'"
      >
        {{ displayTurnIndex }}
      </span>
    </button>

    <!-- 固定间距、自适应垂直居中平铺的波浪刻度横条触控轨 -->
    <div
      ref="trackRef"
      v-guide="'turn-jump-rail-track'"
      class="turn-wave-track relative flex flex-col items-end gap-[7px] py-3 w-8 cursor-ns-resize"
      :style="{ touchAction: isVisible ? 'none' : 'auto' }"
      role="slider"
      aria-label="拖动选择对话轮次"
      :aria-valuemin="1"
      :aria-valuemax="turns.length"
      :aria-valuenow="displayTurnIndex"
      @touchstart="handleTouchStart"
      @touchmove="handleTouchMove"
      @touchend="handleTouchEnd"
      @touchcancel="handleTouchEnd"
      @mousedown="handleMouseDown"
    >
      <span
        v-for="slot in slotCount"
        :key="slot"
        class="turn-wave-bar block h-[2px] w-[28px] rounded-full origin-right"
        :style="getWaveSlotStyle(slot - 1)"
      />
    </div>

    <!-- 擦滑预览浮卡（实色高对比，严格禁用毛玻璃） -->
    <Transition name="turn-card-fade">
      <div
        v-if="isScrubbing && previewTurn"
        class="turn-preview-card pointer-events-none absolute right-[44px] w-[min(256px,calc(100vw-76px))] rounded-xl border border-black/10 dark:border-white/10 bg-[var(--vcp-panel-bg-97,var(--secondary-bg))] px-3 py-2.5 shadow-xl"
        :style="{ top: `${cardTopPx}px`, transform: 'translateY(-50%)' }"
        role="status"
        aria-live="polite"
      >
        <p class="text-[13px] font-semibold leading-snug text-[var(--primary-text)] line-clamp-2 break-words">
          {{ previewTurn.userPreview || "(空消息)" }}
        </p>
        <p
          v-if="previewTurn.replyPreview"
          class="text-[12px] leading-snug text-[var(--primary-text)] opacity-65 line-clamp-2 break-words mt-1"
        >
          {{ previewTurn.replyPreview }}
        </p>
        <div class="flex items-center justify-between gap-2 mt-2 pt-1.5 border-t border-black/5 dark:border-white/5 font-mono text-[10px]">
          <span :class="isCancelled ? 'text-red-500 font-semibold' : 'text-[var(--primary-text)] opacity-60'">
            {{
              isCancelled
                ? "松手取消"
                : props.fullySynced
                  ? `${previewTurn.turnIndex} of ${totalTurns}`
                  : `${previewTurn.turnIndex} of ${totalTurns} · 部分缓存`
            }}
          </span>
          <span class="text-[var(--primary-text)] opacity-50 shrink-0">
            {{ formatTurnTime(previewTurn.timestamp) }}
          </span>
        </div>
      </div>
    </Transition>

    <TurnDirectorySheet
      v-model="isDirectoryOpen"
      :turns="turns"
      :total-turns="totalTurns"
      :truncated="truncated"
      :fully-synced="props.fullySynced"
      :active-turn-index="activeTurnIndex"
      @select="(turn) => emit('jump', turn)"
    />
  </div>
</template>

<style scoped>
.turn-wave-bar,
.turn-dir-line {
  background-color: #1e293b;
}

.turn-wave-bar {
  transition: transform 80ms ease-out, opacity 80ms ease-out;
}

.turn-dir-line {
  opacity: 0.72;
}

.turn-dir-index {
  color: #1e293b;
}

.turn-jump-rail[data-theme="dark"] .turn-wave-bar,
.turn-jump-rail[data-theme="dark"] .turn-dir-line {
  background-color: #f1f5f9;
}

.turn-jump-rail[data-theme="dark"] .turn-dir-index {
  color: #f1f5f9;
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
  .turn-dir-trigger,
  .turn-wave-bar,
  .turn-card-fade-enter-active,
  .turn-card-fade-leave-active {
    transition-duration: 0ms;
  }
}
</style>
