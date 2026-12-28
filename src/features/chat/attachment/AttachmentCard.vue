<script setup lang="ts">
import { computed } from 'vue';
import {
  Eye,
  EyeOff,
  File as FileIcon,
  FileCode,
  FileText,
  Film,
  Image as ImageIcon,
  MonitorOff,
  Music,
  Play,
  X,
} from '@lucide/vue';
import type { Attachment } from '../../../core/types/chat';
import {
  classifyAttachment,
  formatFileSize,
  getAttachmentBadge,
  truncateFileName,
} from './attachmentMeta';
import { useAttachmentThumb } from './useAttachmentThumb';

const props = withDefaults(
  defineProps<{
    file: Attachment;
    variant?: 'staged' | 'message';
    showRemove?: boolean;
    showHideToggle?: boolean;
    interactive?: boolean;
  }>(),
  {
    variant: 'message',
    showRemove: false,
    showHideToggle: false,
    interactive: true,
  },
);

const emit = defineEmits<{
  (e: 'remove'): void;
  (e: 'toggle-hidden'): void;
  (e: 'select'): void;
}>();

const kind = computed(() => classifyAttachment(props.file.type, props.file.name));
const isDesktopOnly = computed(() => props.file.status === 'desktop_only');
const isHidden = computed(() => props.file.hiddenInContext === true);
const isLoading = computed(() => props.file.status === 'loading');
const isProcessing = computed(() => props.file.status === 'processing');
const isPending = computed(() => isLoading.value || isProcessing.value);
const canShowHideToggle = computed(() => props.showHideToggle && !isPending.value);

const { thumbSrc, handleThumbError } = useAttachmentThumb(
  () => props.file,
  () => kind.value,
);

const useMediaCard = computed(() => {
  if (isDesktopOnly.value) return false;
  if (kind.value === 'image') return true;
  return kind.value === 'video' && thumbSrc.value !== '';
});

const displayName = computed(() =>
  truncateFileName(props.file.name || '未命名附件', props.variant === 'staged' ? 18 : 24),
);

const progressLabel = computed(() => {
  if (isProcessing.value) return '处理中';
  if (props.file.progress !== undefined) return `${props.file.progress}%`;
  if (props.file.transferredBytes !== undefined) {
    return `${(props.file.transferredBytes / 1024 / 1024).toFixed(1)} MiB`;
  }
  return '准备中';
});

const metaLine = computed(() => {
  if (isPending.value) return progressLabel.value;
  const base = isDesktopOnly.value
    ? '桌面专用 · 未同步'
    : `${getAttachmentBadge(kind.value, props.file.name)} · ${formatFileSize(props.file.size)}`;
  return isHidden.value ? `已隐藏上下文 · ${base}` : base;
});

const iconClass = computed(() => {
  if (isDesktopOnly.value) return 'text-gray-400';
  switch (kind.value) {
    case 'video': return 'text-blue-500';
    case 'audio': return 'text-purple-500';
    case 'document': return 'text-orange-500';
    case 'code': return 'text-emerald-500';
    case 'text': return 'text-sky-500';
    default: return 'text-gray-500';
  }
});

const FileTypeIcon = computed(() => {
  if (isDesktopOnly.value) return MonitorOff;
  switch (kind.value) {
    case 'image': return ImageIcon;
    case 'video': return Film;
    case 'audio': return Music;
    case 'code': return FileCode;
    case 'document':
    case 'text':
      return FileText;
    default: return FileIcon;
  }
});

const canSelect = computed(() => props.interactive && !isPending.value && !isDesktopOnly.value);

const handleCardClick = () => {
  if (canSelect.value) emit('select');
};
</script>

<template>
  <div
    class="vcp-attachment-card relative isolate shrink-0 rounded-lg border border-black/10 dark:border-white/10 bg-black/5 dark:bg-white/5 overflow-hidden select-none transition-opacity"
    :class="[
      useMediaCard
        ? ['vcp-attachment-card--media', variant === 'staged' ? 'w-14 h-14' : 'w-20 h-20']
        : [
            'vcp-attachment-card--file flex items-center',
            variant === 'staged' ? 'h-14 min-w-[144px] max-w-[216px]' : 'min-h-[48px] min-w-[152px] max-w-[240px]',
            isHidden
              ? 'border-l-2 border-l-amber-500/80'
              : isDesktopOnly
                ? 'border-l-2 border-l-gray-400/75'
                : '',
          ],
      canSelect ? 'cursor-pointer active:opacity-80' : 'cursor-default',
    ]"
    @click="handleCardClick"
  >
    <!-- 媒体预览卡（图片 / 有封面缩略图的视频） -->
    <template v-if="useMediaCard">
      <img
        v-if="thumbSrc"
        :key="thumbSrc"
        :src="thumbSrc"
        :alt="file.name"
        class="w-full h-full object-cover block transition-opacity"
        :class="isHidden ? 'opacity-45 grayscale' : ''"
        loading="lazy"
        @error="handleThumbError"
      />
      <div v-else class="w-full h-full flex items-center justify-center opacity-45">
        <ImageIcon :size="18" />
      </div>

      <!-- 左上角上下文显隐开关（小眼睛） -->
      <button
        v-if="canShowHideToggle"
        type="button"
        data-longpress-native
        :aria-label="isHidden ? '恢复附件进入上下文' : '从上下文隐藏此附件'"
        :aria-pressed="isHidden"
        class="vcp-attachment-visibility absolute top-0.5 left-0.5 z-[2] w-5 h-5 rounded-full flex items-center justify-center border border-white/20 active:opacity-75 transition-opacity"
        :class="isHidden ? 'bg-amber-600/90 text-white' : 'bg-black/55 text-white/90'"
        @click.stop="emit('toggle-hidden')"
      >
        <EyeOff v-if="isHidden" :size="11" :stroke-width="2.4" />
        <Eye v-else :size="11" :stroke-width="2.4" />
      </button>

      <!-- 视频角标 -->
      <span
        v-if="kind === 'video' && !isPending"
        aria-hidden="true"
        class="absolute bottom-1 left-1 z-[1] w-5 h-5 rounded-full bg-black/65 text-white flex items-center justify-center pointer-events-none"
      >
        <Play :size="10" class="fill-current translate-x-[0.5px]" />
      </span>

      <!-- 单一加载/处理遮罩 -->
      <div
        v-if="isPending"
        class="absolute inset-0 z-[1] bg-black/60 flex flex-col items-center justify-center gap-0.5 px-1 pointer-events-none"
      >
        <div class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
        <span class="text-[9px] text-white font-mono font-semibold tabular-nums leading-none">
          {{ progressLabel }}
        </span>
      </div>

      <!-- 内嵌关闭按钮（严禁负偏移越界与 z-20 穿透） -->
      <button
        v-if="showRemove"
        type="button"
        aria-label="移除附件"
        class="vcp-attachment-remove absolute top-0.5 right-0.5 z-[2] w-5 h-5 rounded-full bg-black/65 text-white flex items-center justify-center border border-white/20 active:opacity-75 transition-opacity"
        @click.stop="emit('remove')"
      >
        <X :size="11" :stroke-width="2.5" />
      </button>
    </template>

    <!-- 线性文件卡（文档 / 代码 / 音频 / 无封面视频 / 其他 / 桌面专用 / 选取中占位） -->
    <template v-else>
      <!-- 左上角上下文显隐开关（小眼睛） -->
      <button
        v-if="canShowHideToggle"
        type="button"
        data-longpress-native
        :aria-label="isHidden ? '恢复附件进入上下文' : '从上下文隐藏此附件'"
        :aria-pressed="isHidden"
        class="vcp-attachment-visibility absolute top-1 left-1 z-[2] w-5 h-5 rounded flex items-center justify-center active:opacity-75 transition-opacity"
        :class="isHidden
          ? 'text-amber-600 dark:text-amber-400 bg-amber-500/15'
          : 'text-[var(--primary-text)] opacity-50 hover:opacity-100'"
        @click.stop="emit('toggle-hidden')"
      >
        <EyeOff v-if="isHidden" :size="12" :stroke-width="2.2" />
        <Eye v-else :size="12" :stroke-width="2.2" />
      </button>

      <div
        class="flex items-center gap-2.5 py-1.5 min-w-0 flex-1 transition-opacity"
        :class="[
          canShowHideToggle ? 'pl-7' : 'pl-2.5',
          showRemove ? 'pr-1' : 'pr-2.5',
          isHidden ? 'opacity-55' : '',
        ]"
      >
        <div class="w-5 h-5 shrink-0 flex items-center justify-center">
          <div
            v-if="isPending"
            class="w-4 h-4 border-2 border-current/25 border-t-current rounded-full animate-spin opacity-75"
          />
          <component :is="FileTypeIcon" v-else :size="18" :class="iconClass" />
        </div>

        <div class="flex flex-col min-w-0 flex-1">
          <span class="text-xs font-medium truncate text-[var(--primary-text)] leading-tight" :title="file.name">
            {{ displayName }}
          </span>
          <span class="text-[10px] font-mono opacity-55 truncate leading-tight mt-0.5 tabular-nums">
            {{ metaLine }}
          </span>
        </div>
      </div>

      <!-- 右侧内联删除按钮：独立列、不被裁剪、无层叠冲突 -->
      <button
        v-if="showRemove"
        type="button"
        aria-label="移除附件"
        class="vcp-attachment-remove shrink-0 self-stretch w-8 flex items-center justify-center text-[var(--primary-text)] opacity-55 hover:opacity-100 active:opacity-100 border-l border-black/5 dark:border-white/10 transition-opacity"
        @click.stop="emit('remove')"
      >
        <X :size="14" :stroke-width="2.2" />
      </button>
    </template>
  </div>
</template>
