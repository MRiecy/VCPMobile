<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { Mic, MicOff, PhoneOff } from '@lucide/vue';
import { useThemeStore } from '../../../core/stores/theme';
import type { VoiceServiceView } from './voiceConversation';
import { useVoiceCallStore, type AudioMeterSample } from './voiceCallStore';
import VoiceInputPicker from './VoiceInputPicker.vue';

const props = defineProps<{
  microphoneState: 'off' | 'requesting' | 'on' | 'error';
  microphoneStarting?: boolean;
  serviceState?: VoiceServiceView['state'];
  serviceMessage?: string;
  partialText?: string;
  errorMessage?: string;
}>();

const emit = defineEmits<{
  toggleMicrophone: [];
  hangup: [];
}>();

const BAR_COUNT = 32;
const BAR_WIDTH = 3;
const BAR_GAP = 3;
const BAR_MIN_HEIGHT = 2;
const BAR_RADIUS = 1.5;
const WAVE_DRAW_WIDTH = BAR_COUNT * BAR_WIDTH + (BAR_COUNT - 1) * BAR_GAP;
const LIGHT_BAR_COLORS = Array.from({ length: BAR_COUNT }, (_, i) => `hsl(${160 + i * 4}, 75%, 43%)`);
const DARK_BAR_COLORS = Array.from({ length: BAR_COUNT }, (_, i) => `hsl(${160 + i * 4}, 80%, 65%)`);

const themeStore = useThemeStore();
const voiceCall = useVoiceCallStore();

const microphoneOn = computed(() => props.microphoneState === 'on');
const requestingMicrophone = computed(() => props.microphoneState === 'requesting');
const microphoneVisualOn = computed(() => microphoneOn.value || Boolean(props.microphoneStarting));
const slowStarting = ref(false);
let slowStartTimer: ReturnType<typeof setTimeout> | null = null;

const clearSlowStartTimer = () => {
  if (slowStartTimer !== null) {
    clearTimeout(slowStartTimer);
    slowStartTimer = null;
  }
};

watch(() => Boolean(props.microphoneStarting) && !microphoneOn.value, starting => {
  clearSlowStartTimer();
  if (!starting) {
    slowStarting.value = false;
    return;
  }
  slowStartTimer = setTimeout(() => {
    slowStartTimer = null;
    if (props.microphoneStarting && !microphoneOn.value) slowStarting.value = true;
  }, 350);
}, { immediate: true });

const status = computed(() => {
  // One presentation owner: errors stay visible, then transcript/service progress.
  // Capture transitions and VAD frames only affect the controls and waveform.
  if (props.errorMessage?.trim() || props.microphoneState === 'error') {
    return { text: props.errorMessage?.trim() || '麦克风暂不可用，请重试', error: true };
  }
  if (props.serviceState === 'error') {
    return { text: props.serviceMessage?.trim() || '语音服务暂不可用，请重试', error: true };
  }
  return {
    text: props.partialText || props.serviceMessage?.trim() || (microphoneOn.value ? '正在聆听' : slowStarting.value ? '正在开启麦克风…' : ''),
    error: false,
  };
});
const microphoneLabel = computed(() => requestingMicrophone.value
  ? '取消麦克风开启'
  : microphoneOn.value ? '关闭麦克风' : '开启麦克风');

// Non-reactive Canvas + rAF spectrum renderer: decouples 31.25Hz native meter
// frames from Vue VDOM diffing and aligns smoothing to the display refresh rate.
const waveHostRef = ref<HTMLElement | null>(null);
const waveCanvasRef = ref<HTMLCanvasElement | null>(null);
const targetBands = new Float32Array(BAR_COUNT);
const displayBands = new Float32Array(BAR_COUNT);
let targetLevel = 0;
let displayLevel = 0;
let displayOpacity = 0.3;
let canvasCssWidth = WAVE_DRAW_WIDTH;
let canvasCssHeight = 36;
let canvasDpr = 1;
let ctx: CanvasRenderingContext2D | null = null;
let rafId: number | null = null;
let lastFrameTime = 0;
let unsubscribeMeter: (() => void) | null = null;
let waveResizeObserver: ResizeObserver | null = null;
let reducedMotionQuery: MediaQueryList | null = null;
let reducedMotion = false;

const clampUnit = (value: number | undefined): number => (
  typeof value === 'number' && Number.isFinite(value)
    ? (value < 0 ? 0 : value > 1 ? 1 : value)
    : 0
);

const drawRoundedBar = (
  context: CanvasRenderingContext2D,
  x: number,
  y: number,
  width: number,
  height: number,
  radius: number,
) => {
  const r = Math.min(radius, width * 0.5, height * 0.5);
  context.beginPath();
  context.moveTo(x + r, y);
  context.lineTo(x + width - r, y);
  context.quadraticCurveTo(x + width, y, x + width, y + r);
  context.lineTo(x + width, y + height - r);
  context.quadraticCurveTo(x + width, y + height, x + width - r, y + height);
  context.lineTo(x + r, y + height);
  context.quadraticCurveTo(x, y + height, x, y + height - r);
  context.lineTo(x, y + r);
  context.quadraticCurveTo(x, y, x + r, y);
  context.closePath();
  context.fill();
};

const drawWave = () => {
  if (!ctx) return;
  const width = canvasCssWidth;
  const height = canvasCssHeight;
  ctx.clearRect(0, 0, width, height);
  ctx.globalAlpha = displayOpacity;
  const colors = themeStore.isDarkResolved ? DARK_BAR_COLORS : LIGHT_BAR_COLORS;
  const startX = Math.max(0, (width - WAVE_DRAW_WIDTH) * 0.5);
  const maxDynamic = Math.max(0, height - BAR_MIN_HEIGHT);
  for (let i = 0; i < BAR_COUNT; i += 1) {
    const barHeight = BAR_MIN_HEIGHT + displayBands[i] * maxDynamic;
    const x = startX + i * (BAR_WIDTH + BAR_GAP);
    const y = (height - barHeight) * 0.5;
    ctx.fillStyle = colors[i];
    drawRoundedBar(ctx, x, y, BAR_WIDTH, barHeight, BAR_RADIUS);
  }
  ctx.globalAlpha = 1;
};

const stopAnimation = () => {
  if (rafId !== null) {
    cancelAnimationFrame(rafId);
    rafId = null;
  }
  lastFrameTime = 0;
};

const stepWave = (now: number) => {
  rafId = null;
  const on = microphoneOn.value;
  const engaged = microphoneVisualOn.value;
  const goalLevel = on ? targetLevel : 0;
  const goalOpacity = engaged ? 0.65 + displayLevel * 0.35 : 0.3;

  if (reducedMotion || lastFrameTime === 0) {
    if (reducedMotion) {
      displayLevel = goalLevel;
      displayOpacity = engaged ? 0.65 + goalLevel * 0.35 : 0.3;
      for (let i = 0; i < BAR_COUNT; i += 1) {
        displayBands[i] = on ? targetBands[i] : 0;
      }
      drawWave();
      lastFrameTime = 0;
      return;
    }
    lastFrameTime = now;
  }

  const dt = Math.min(0.05, Math.max(0.001, (now - lastFrameTime) / 1000));
  lastFrameTime = now;
  const attack = 1 - Math.exp(-dt * 28);
  const release = 1 - Math.exp(-dt * 12);
  const opacityEase = 1 - Math.exp(-dt * 14);

  const levelDiff = goalLevel - displayLevel;
  displayLevel += levelDiff * (levelDiff > 0 ? attack : release);
  const nextGoalOpacity = engaged ? 0.65 + displayLevel * 0.35 : 0.3;
  const opacityDiff = nextGoalOpacity - displayOpacity;
  displayOpacity += opacityDiff * opacityEase;

  let maxDelta = Math.max(Math.abs(levelDiff), Math.abs(opacityDiff), Math.abs(goalOpacity - displayOpacity));
  for (let i = 0; i < BAR_COUNT; i += 1) {
    const goal = on ? targetBands[i] : 0;
    const diff = goal - displayBands[i];
    displayBands[i] += diff * (diff > 0 ? attack : release);
    const absDiff = Math.abs(goal - displayBands[i]);
    if (absDiff > maxDelta) maxDelta = absDiff;
  }

  drawWave();

  if (maxDelta > 0.002) {
    rafId = requestAnimationFrame(stepWave);
  } else {
    displayLevel = goalLevel;
    displayOpacity = engaged ? 0.65 + goalLevel * 0.35 : 0.3;
    for (let i = 0; i < BAR_COUNT; i += 1) {
      displayBands[i] = on ? targetBands[i] : 0;
    }
    drawWave();
    lastFrameTime = 0;
  }
};

const scheduleWaveFrame = () => {
  if (!ctx || rafId !== null) return;
  rafId = requestAnimationFrame(stepWave);
};

const syncCanvasMetrics = (width?: number, height?: number) => {
  const canvas = waveCanvasRef.value;
  const host = waveHostRef.value;
  if (!canvas || !host) return;
  const nextWidth = Math.max(WAVE_DRAW_WIDTH, Math.round(width ?? host.clientWidth ?? WAVE_DRAW_WIDTH));
  const nextHeight = Math.max(16, Math.round(height ?? host.clientHeight ?? 36));
  const nextDpr = Math.min(window.devicePixelRatio || 1, 3);
  if (
    canvas.width === Math.round(nextWidth * nextDpr)
    && canvas.height === Math.round(nextHeight * nextDpr)
    && canvasDpr === nextDpr
  ) {
    return;
  }
  canvasCssWidth = nextWidth;
  canvasCssHeight = nextHeight;
  canvasDpr = nextDpr;
  canvas.width = Math.round(nextWidth * nextDpr);
  canvas.height = Math.round(nextHeight * nextDpr);
  if (ctx) {
    ctx.setTransform(nextDpr, 0, 0, nextDpr, 0, 0);
    drawWave();
  }
};

const applyMeterSample = (sample: AudioMeterSample) => {
  targetLevel = clampUnit(sample.level);
  for (let i = 0; i < BAR_COUNT; i += 1) {
    targetBands[i] = clampUnit(sample.bands[i]);
  }
  if (microphoneOn.value) scheduleWaveFrame();
};

const onReducedMotionChange = (event: MediaQueryListEvent) => {
  reducedMotion = event.matches;
};

watch([microphoneOn, microphoneVisualOn], ([on]) => {
  if (!on) {
    targetLevel = 0;
    targetBands.fill(0);
  }
  scheduleWaveFrame();
});

watch(() => themeStore.isDarkResolved, () => {
  drawWave();
});

onMounted(() => {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    reducedMotionQuery = window.matchMedia('(prefers-reduced-motion: reduce)');
    reducedMotion = reducedMotionQuery.matches;
    reducedMotionQuery.addEventListener('change', onReducedMotionChange);
  }
  const canvas = waveCanvasRef.value;
  if (canvas) {
    ctx = canvas.getContext('2d');
    displayOpacity = microphoneVisualOn.value ? 0.65 : 0.3;
    syncCanvasMetrics();
    drawWave();
  }
  if (waveHostRef.value && typeof ResizeObserver !== 'undefined') {
    waveResizeObserver = new ResizeObserver(entries => {
      const box = entries[0]?.contentRect;
      if (box) syncCanvasMetrics(box.width, box.height);
    });
    waveResizeObserver.observe(waveHostRef.value);
  }
  unsubscribeMeter = voiceCall.subscribeAudioMeter(applyMeterSample);
});

onBeforeUnmount(() => {
  clearSlowStartTimer();
  stopAnimation();
  unsubscribeMeter?.();
  unsubscribeMeter = null;
  waveResizeObserver?.disconnect();
  waveResizeObserver = null;
  reducedMotionQuery?.removeEventListener('change', onReducedMotionChange);
  reducedMotionQuery = null;
  ctx = null;
});
</script>

<template>
  <section class="voice-call-controls no-swipe" aria-label="语音控制">
    <div ref="waveHostRef" class="voice-waveform" aria-hidden="true">
      <canvas ref="waveCanvasRef" class="voice-waveform-canvas"></canvas>
    </div>

    <div class="voice-control-status" role="status" aria-live="polite" aria-atomic="true">
      <p class="voice-service-status" :class="{ 'is-error': status.error }" :title="status.text">
        {{ status.text }}
      </p>
    </div>

    <div class="voice-control-actions">
      <div class="voice-control-action">
        <button
          type="button"
          class="voice-control-button voice-microphone-button"
          :class="{ 'is-on': microphoneVisualOn }"
          :aria-label="microphoneLabel"
          :aria-pressed="microphoneOn"
          @click="emit('toggleMicrophone')"
        >
          <Mic v-if="microphoneVisualOn" :size="24" :stroke-width="1.8" aria-hidden="true" />
          <MicOff v-else :size="24" :stroke-width="1.8" aria-hidden="true" />
        </button>
        <VoiceInputPicker />
      </div>

      <div class="voice-control-action">
        <button type="button" class="voice-control-button voice-hangup-button" aria-label="挂断并退出语音模式"
          @click="emit('hangup')">
          <PhoneOff :size="24" :stroke-width="1.8" aria-hidden="true" />
        </button>
        <span class="voice-control-label">挂断</span>
      </div>
    </div>
  </section>
</template>

<style scoped>
.voice-call-controls {
  display: flex;
  flex-direction: column;
  align-items: center;
  width: 100%;
  min-width: 0;
  padding: 8px 0 10px;
  color: var(--primary-text);
}

.voice-waveform {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  height: 36px;
  pointer-events: none;
  contain: layout size style paint;
}

.voice-waveform-canvas {
  display: block;
  width: 100%;
  height: 100%;
}

.voice-control-status {
  width: 100%;
  max-width: 420px;
  padding: 4px 8px 0;
  text-align: center;
}

.voice-service-status {
  margin: 0;
  height: 16px;
  font-size: 11px;
  line-height: 16px;
  opacity: 0.6;
  white-space: nowrap;
  text-overflow: ellipsis;
  overflow: hidden;
}

.voice-service-status.is-error {
  color: #ef4444;
  opacity: 1;
}

.voice-control-actions {
  display: flex;
  justify-content: space-between;
  width: 184px;
  max-width: 100%;
  padding-top: 12px;
}

.voice-control-action {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 5px;
}

.voice-control-button {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 56px;
  height: 56px;
  border: 0;
  border-radius: 16px;
  cursor: pointer;
  touch-action: manipulation;
  transition: opacity 120ms ease, background-color 120ms ease;
}

.voice-control-button:active {
  opacity: 0.7;
}

.voice-control-button:focus-visible {
  outline: 2px solid var(--highlight-text, var(--primary-text));
  outline-offset: 4px;
}

.voice-control-button:disabled {
  cursor: default;
  opacity: 0.45;
}

.voice-microphone-button {
  color: var(--primary-text);
  background-color: var(--secondary-bg);
}

.voice-microphone-button.is-on {
  color: var(--primary-bg);
  background-color: var(--primary-text);
}

.voice-hangup-button {
  color: #fff;
  background-color: #dc2626;
}

.voice-control-label {
  display: grid;
  min-height: 44px;
  place-items: center;
  font-size: 12px;
  line-height: 18px;
  opacity: 0.8;
}

@media (max-height: 520px) {
  .voice-call-controls {
    padding-top: 4px;
    padding-bottom: 4px;
  }

  .voice-waveform {
    height: 20px;
  }

  .voice-control-actions {
    padding-top: 6px;
  }
}

@media (prefers-reduced-motion: reduce) {
  .voice-control-button {
    transition: none;
  }
}
</style>
