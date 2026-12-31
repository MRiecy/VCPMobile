<script setup lang="ts">
import { computed } from "vue";

const props = withDefaults(defineProps<{
  active?: boolean;
  disabled?: boolean;
  dataGenerating?: string | boolean;
  variant?: "avatar" | "icon";
}>(), {
  active: false,
  disabled: false,
  dataGenerating: undefined,
  variant: "avatar",
});

const shapeClass = computed(() =>
  props.variant === "icon" ? "rounded-xl" : "rounded-full",
);
</script>

<template>
  <div
    class="vcp-avatar-wave-slot relative"
    :class="[
      shapeClass,
      variant === 'icon'
        ? 'is-icon-variant border border-black/5 dark:border-white/10'
        : 'is-avatar-variant',
      {
        'is-active': active,
        'is-generating': active,
      },
    ]"
    :data-wave-active="active ? 'true' : 'false'"
    :data-generating="dataGenerating !== undefined ? String(dataGenerating) : (active ? 'true' : 'false')"
  >
    <!-- 表面容器（头像态微缩调暗；图标态平滑退隐，避免描边与声波重叠） -->
    <div
      v-if="$slots.default"
      class="vcp-avatar-wave-surface w-full h-full overflow-hidden"
      :class="[
        shapeClass,
        variant === 'icon' ? 'flex items-center justify-center' : '',
      ]"
    >
      <slot />
    </div>

    <!-- 精致音波指示器动效覆盖层（一次性入场定格，零持续 GPU 消耗） -->
    <div
      v-if="!disabled"
      class="vcp-avatar-wave-indicator vcp-message-avatar-indicator vcp-sidebar-avatar-indicator absolute inset-0 overflow-hidden flex items-center justify-center pointer-events-none"
      :class="[
        shapeClass,
        variant === 'icon' ? 'text-[var(--highlight-text)]' : 'text-white',
      ]"
      aria-hidden="true"
    >
      <div
        :class="variant === 'icon' ? 'icon-sheen-mask' : 'vignette-mask'"
        class="absolute inset-0"
      ></div>
      <svg class="relative z-10 w-[60%] h-[60%]" viewBox="0 0 24 24" fill="none">
        <line
          class="axis-line"
          x1="2.5"
          y1="12"
          x2="21.5"
          y2="12"
          stroke="currentColor"
          stroke-opacity="0.34"
          stroke-width="0.9"
          stroke-linecap="round"
        />
        <g transform="rotate(7 12 12)">
          <rect class="interlace-up st-2" x="4.8" y="9.2" width="1.65" height="5.6" rx="0.82" fill="currentColor" fill-opacity="0.68" />
          <rect class="interlace-down st-1" x="8.1" y="6.0" width="1.85" height="12.0" rx="0.92" fill="currentColor" fill-opacity="0.9" />
          <rect class="interlace-up st-0" x="11.6" y="3.4" width="2.0" height="17.2" rx="1.0" fill="currentColor" />
          <rect class="interlace-down st-1" x="15.3" y="7.4" width="1.8" height="9.2" rx="0.9" fill="currentColor" fill-opacity="0.85" />
          <circle class="interlace-dot st-2" cx="19.3" cy="12" r="1.25" fill="currentColor" fill-opacity="0.72" />
        </g>
      </svg>
    </div>
  </div>
</template>

<style scoped>
.vcp-avatar-wave-slot.is-avatar-variant .vcp-avatar-wave-surface {
  transition:
    transform 0.44s cubic-bezier(0.22, 1, 0.36, 1),
    filter 0.44s cubic-bezier(0.22, 1, 0.36, 1);
}

.vcp-avatar-wave-slot.is-avatar-variant.is-active .vcp-avatar-wave-surface,
.vcp-avatar-wave-slot.is-avatar-variant.is-generating .vcp-avatar-wave-surface,
.vcp-avatar-wave-slot.is-avatar-variant.is-narrating .vcp-avatar-wave-surface {
  filter: brightness(0.63) saturate(0.82) contrast(1.06);
  transform: scale(0.96);
}

.vcp-avatar-wave-slot.is-icon-variant {
  background-color: var(--vcp-highlight-bg-10);
  color: var(--highlight-text);
  transition:
    background-color 0.36s ease,
    border-color 0.36s ease,
    box-shadow 0.36s ease;
}

.vcp-avatar-wave-slot.is-icon-variant.is-active,
.vcp-avatar-wave-slot.is-icon-variant.is-generating {
  background-color: var(--vcp-highlight-bg-15);
  border-color: var(--vcp-highlight-border-40);
  box-shadow: inset 0 0 10px var(--vcp-highlight-shadow);
}

.vcp-avatar-wave-slot.is-icon-variant .vcp-avatar-wave-surface {
  transition:
    transform 0.34s cubic-bezier(0.22, 1, 0.36, 1),
    opacity 0.24s ease;
}

.vcp-avatar-wave-slot.is-icon-variant.is-active .vcp-avatar-wave-surface,
.vcp-avatar-wave-slot.is-icon-variant.is-generating .vcp-avatar-wave-surface {
  opacity: 0;
  transform: scale(0.76);
}

.vignette-mask {
  opacity: 0;
  background: radial-gradient(
    circle at 50% 50%,
    rgba(0, 0, 0, 0.6) 0%,
    rgba(0, 0, 0, 0.24) 64%,
    transparent 100%
  );
  transition: opacity 0.38s ease;
}

.icon-sheen-mask {
  opacity: 0;
  background: radial-gradient(
    circle at 50% 50%,
    var(--vcp-highlight-bg-15) 0%,
    transparent 76%
  );
  transition: opacity 0.36s ease;
}

.vcp-avatar-wave-slot.is-active .vignette-mask,
.vcp-avatar-wave-slot.is-generating .vignette-mask,
.vcp-avatar-wave-slot.is-narrating .vignette-mask,
.vcp-avatar-wave-slot.is-active .icon-sheen-mask,
.vcp-avatar-wave-slot.is-generating .icon-sheen-mask {
  opacity: 1;
}

.axis-line {
  transform-origin: 55% 50%;
  transform: scaleX(0);
  opacity: 0;
  transition:
    transform 0.42s cubic-bezier(0.16, 1, 0.3, 1),
    opacity 0.3s ease;
}

.vcp-avatar-wave-slot.is-active .axis-line,
.vcp-avatar-wave-slot.is-generating .axis-line,
.vcp-avatar-wave-slot.is-narrating .axis-line {
  transform: scaleX(1);
  opacity: 1;
}

.interlace-up {
  transform-origin: center center;
  transform: translateY(6.5px) scaleY(0.18);
  opacity: 0;
  transition:
    transform 0.46s cubic-bezier(0.22, 1, 0.36, 1),
    opacity 0.32s ease;
}

.interlace-down {
  transform-origin: center center;
  transform: translateY(-6.5px) scaleY(0.18);
  opacity: 0;
  transition:
    transform 0.46s cubic-bezier(0.22, 1, 0.36, 1),
    opacity 0.32s ease;
}

.interlace-dot {
  transform-origin: center center;
  transform: translateY(4.5px) scale(0.2);
  opacity: 0;
  transition:
    transform 0.46s cubic-bezier(0.34, 1.56, 0.64, 1),
    opacity 0.32s ease;
}

.vcp-avatar-wave-slot.is-active .interlace-up,
.vcp-avatar-wave-slot.is-active .interlace-down,
.vcp-avatar-wave-slot.is-generating .interlace-up,
.vcp-avatar-wave-slot.is-generating .interlace-down,
.vcp-avatar-wave-slot.is-narrating .interlace-up,
.vcp-avatar-wave-slot.is-narrating .interlace-down {
  transform: translateY(0) scaleY(1);
  opacity: 1;
}

.vcp-avatar-wave-slot.is-active .interlace-dot,
.vcp-avatar-wave-slot.is-generating .interlace-dot,
.vcp-avatar-wave-slot.is-narrating .interlace-dot {
  transform: translateY(0) scale(1);
  opacity: 1;
}

.st-0 {
  transition-delay: 0s;
}

.st-1 {
  transition-delay: 0.04s;
}

.st-2 {
  transition-delay: 0.085s;
}

@media (prefers-reduced-motion: reduce) {
  .vcp-avatar-wave-slot.is-icon-variant,
  .vcp-avatar-wave-surface,
  .vignette-mask,
  .icon-sheen-mask,
  .axis-line,
  .interlace-up,
  .interlace-down,
  .interlace-dot {
    transition: none !important;
  }
}
</style>
