<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { saveImageToGallery } from 'tauri-plugin-vcp-mobile';
import { exportSvg, IMAGE_EXPORT_MAX_BYTES, prepareSvgVectorMarkup, readBoundedImageBlob, withImageExportQueue } from '../../core/utils/renderedImageExport';
import { Download, Minus, Plus, RotateCcw, X } from "@lucide/vue";
import { useModalHistory } from "../../core/composables/useModalHistory";
import { useImageZoomPan } from "../../core/composables/useImageZoomPan";
import { useNotificationStore } from "../../core/stores/notification";
import { useOverlayStore } from "../../core/stores/overlay";
import {
  useRenderedImageViewer,
  openRenderedImageViewer,
} from "../../core/composables/useRenderedImageViewer";

interface SandboxImageMessage {
  source?: string;
  type?: string;
  nonce?: string;
  requestId?: string;
  error?: string;
  image?: {
    src?: string;
    bytes?: ArrayBuffer;
    mime?: string;
    alt?: string;
    title?: string;
    fileName?: string;
    sourceLabel?: string;
  };
}

const { state, closeRenderedImageViewer } = useRenderedImageViewer();
const notificationStore = useNotificationStore();
const overlayStore = useOverlayStore();
const { registerModal, unregisterModal } = useModalHistory();

const containerRef = ref<HTMLElement | null>(null);
const imageRef = ref<HTMLImageElement | null>(null);
const surfaceRef = ref<HTMLElement | null>(null);
const displaySrc = ref('');
const preparationError = ref('');
const isPreparing = ref(false);
interface PreparedImage { path: string; displayPath: string; displayOwned?: boolean; mime: string; size: number; width: number; height: number; svgMarkup?: string }
interface ImageLease { image: PreparedImage; temporaryPath?: string; svgMarkup?: string; vectorObjectUrl?: string; users: number }
let currentLease: ImageLease | null = null;
let preparationController: AbortController | null = null;

function parseAndNormalizeSvg(rawMarkup: string) {
  const svg = new DOMParser().parseFromString(rawMarkup, 'image/svg+xml').documentElement;
  if (svg.localName !== 'svg' || svg.querySelector('parsererror')) throw new Error('SVG 图片格式无效');
  const { markup, width, height } = prepareSvgVectorMarkup(svg as unknown as SVGSVGElement);
  const objectUrl = URL.createObjectURL(new Blob([markup], { type: 'image/svg+xml;charset=utf-8' }));
  return { markup, width, height, objectUrl };
}

async function releaseLease(lease: ImageLease) {
  if (--lease.users !== 0) return;
  if (lease.vectorObjectUrl) URL.revokeObjectURL(lease.vectorObjectUrl);
  if (lease.image.path) {
    const displayPath = lease.image.displayOwned === false ? '' : lease.image.displayPath;
    await invoke('release_rendered_image', { path: lease.image.path, displayPath }).catch(console.warn);
  }
  if (lease.temporaryPath) await invoke('release_temporary_export', { path: lease.temporaryPath }).catch(console.warn);
}

watch(() => state.revision, async () => {
  preparationController?.abort();
  const previous = currentLease;
  currentLease = null;
  displaySrc.value = '';
  if (previous) void releaseLease(previous);
  preparationError.value = '';
  isPreparing.value = false;
  if (!state.isOpen || !state.src) return;
  const controller = new AbortController();
  preparationController = controller;
  const revision = state.revision;
  let source = state.src;
  let temporaryPath: string | undefined;
  let prepared: PreparedImage | undefined;
  isPreparing.value = true;
  try {
    if (/^(blob:|data:)/i.test(source)) {
      const blob = await readBoundedImageBlob(source, controller.signal);
      if (blob.type.split(';')[0] === 'image/svg+xml') {
        const normalized = parseAndNormalizeSvg(await blob.text());
        if (controller.signal.aborted || state.revision !== revision) {
          URL.revokeObjectURL(normalized.objectUrl);
          return;
        }
        currentLease = {
          image: {
            path: '',
            displayPath: '',
            displayOwned: false,
            mime: 'image/svg+xml',
            size: new Blob([normalized.markup]).size,
            width: normalized.width,
            height: normalized.height,
          },
          svgMarkup: normalized.markup,
          vectorObjectUrl: normalized.objectUrl,
          users: 1,
        };
        displaySrc.value = normalized.objectUrl;
        return;
      }
      const bytes = new Uint8Array(await blob.arrayBuffer());
      if (controller.signal.aborted) return;
      const temporary = await invoke<{path: string}>('store_temporary_export', {
        fileBytes: Array.from(bytes), originalName: state.fileName || 'rendered-image',
      });
      temporaryPath = source = temporary.path;
    }
    if (controller.signal.aborted) return;
    prepared = await invoke<PreparedImage>('prepare_rendered_image', { source });
    if (prepared.svgMarkup && !controller.signal.aborted) {
      const vector = prepared;
      prepared = undefined;
      let objectUrl = '';
      try {
        const normalized = parseAndNormalizeSvg(vector.svgMarkup!);
        objectUrl = normalized.objectUrl;
        if (controller.signal.aborted || state.revision !== revision) {
          URL.revokeObjectURL(objectUrl);
          return;
        }
        currentLease = {
          image: {
            path: '',
            displayPath: '',
            displayOwned: false,
            mime: 'image/svg+xml',
            size: new Blob([normalized.markup]).size,
            width: normalized.width,
            height: normalized.height,
          },
          svgMarkup: normalized.markup,
          vectorObjectUrl: objectUrl,
          users: 1,
        };
        displaySrc.value = objectUrl;
        objectUrl = '';
        return;
      } catch (err) {
        if (objectUrl) URL.revokeObjectURL(objectUrl);
        throw err;
      } finally {
        const vectorDisplayPath = vector.displayOwned === false ? '' : vector.displayPath;
        await invoke('release_rendered_image', { path: vector.path, displayPath: vectorDisplayPath }).catch(console.warn);
      }
    }
    if (controller.signal.aborted || state.revision !== revision) return;
    currentLease = { image: prepared, temporaryPath, users: 1 };
    displaySrc.value = convertFileSrc(prepared.displayPath);
    // The lease now owns both resources, including the retained original for saving.
    prepared = undefined;
    temporaryPath = undefined;
  } catch (error) {
    if (!controller.signal.aborted) preparationError.value = String(error);
  } finally {
    if (prepared) {
      const displayPath = prepared.displayOwned === false ? '' : prepared.displayPath;
      await invoke('release_rendered_image', { path: prepared.path, displayPath }).catch(console.warn);
    }
    if (temporaryPath) await invoke('release_temporary_export', { path: temporaryPath }).catch(console.warn);
    if (preparationController === controller) isPreparing.value = false;
  }
}, { immediate: true });

const {
  zoom,
  imageStyle,
  resetView,
  resetGestureState,
  zoomIn,
  zoomOut,
  handleDoubleClick,
  handleTouchStart,
  handleTouchMove,
  handleTouchEnd,
} = useImageZoomPan(containerRef, imageRef);

const isSaving = ref(false);
const modalId = "RenderedImageViewer";

const displayTitle = computed(
  () => state.title || state.alt || state.fileName || "AI 渲染图片",
);

function normalizeFileName(raw: string): string {
  // eslint-disable-next-line no-control-regex -- Replace control characters that cannot belong in exported file names.
  const name = raw.trim().replace(/[\\/:*?"<>|\u0000-\u001f]/g, "_");
  return name || "vcp-image";
}

function guessFileName(): string {
  const preferred = state.fileName || state.title || state.alt;
  if (preferred) return normalizeFileName(preferred);

  if (!state.src.startsWith("data:") && !state.src.startsWith("blob:")) {
    try {
      const parsed = new URL(state.src);
      const segment = parsed.pathname.split("/").filter(Boolean).pop();
      if (segment) return normalizeFileName(decodeURIComponent(segment));
    } catch (e) {
      // 容错：解析 URL 失败时回退到时间戳命名，记录 debug 日志
      console.debug('[RenderedImageViewer] Failed to parse URL for file name:', e);
    }
  }

  return `vcp-image-${Date.now()}`;
}

async function saveImage(): Promise<void> {
  const lease = currentLease;
  if (!lease || isSaving.value) return;
  const confirmed = await overlayStore.showConfirm({
    title: "保存到相册",
    message: `将图片「${displayTitle.value}」保存到系统相册，确认继续？`,
  });
  if (!confirmed || currentLease !== lease) return;
  lease.users++;
  isSaving.value = true;
  const requestedName = guessFileName();
  const fileName = lease.image.mime === 'image/png' && /\.svg$/i.test(requestedName) ? requestedName.replace(/\.svg$/i, '.png') : requestedName;

  try {
    if (lease.svgMarkup) {
      const svg = new DOMParser().parseFromString(lease.svgMarkup, 'image/svg+xml').documentElement;
      if (svg.localName !== 'svg' || svg.querySelector('parsererror')) throw new Error('SVG 图片格式无效');
      const blob = await exportSvg(svg as unknown as SVGSVGElement);
      const bytes = new Uint8Array(await blob.arrayBuffer());
      const pngFileName = /\.svg$/i.test(requestedName)
        ? requestedName.replace(/\.svg$/i, '.png')
        : (/\.png$/i.test(requestedName) ? requestedName : `${requestedName}.png`);
      const temporary = await invoke<{ path: string }>('store_temporary_export', {
        fileBytes: Array.from(bytes),
        originalName: pngFileName,
      });
      try {
        await saveImageToGallery(temporary.path, pngFileName);
      } finally {
        await invoke('release_temporary_export', { path: temporary.path }).catch(console.warn);
      }
    } else {
      await saveImageToGallery(lease.image.path, fileName);
    }

    notificationStore.addNotification({
      type: "success",
      title: "保存成功",
      message: "图片已保存到相册",
      toastOnly: true,
    });
  } catch (error) {
    console.error("[RenderedImageViewer] Save image failed:", error);
    notificationStore.addNotification({
      type: "error",
      title: "保存失败",
      message: String(error),
      toastOnly: true,
    });
  } finally {
    await releaseLease(lease);
    isSaving.value = false;
  }
}

function close(): void {
  closeRenderedImageViewer();
}

function trustedSandboxFrame(
  event: MessageEvent<SandboxImageMessage>,
): HTMLIFrameElement | null {
  if (event.origin !== "null" || !event.source) return null;

  const frames = document.querySelectorAll<HTMLIFrameElement>(
    "iframe[data-vcp-image-nonce]",
  );
  for (const frame of frames) {
    if (frame.contentWindow === event.source) {
      return frame;
    }
  }
  return null;
}

interface SandboxExportSlot {
  frame: HTMLIFrameElement;
  granted: boolean;
  controller: AbortController;
  finish: () => void;
}
const sandboxSlots = new Map<string, SandboxExportSlot>();

function requestSandboxSlot(frame: HTMLIFrameElement, nonce: string, requestId: string) {
  if (!requestId || requestId.length > 100 || [...sandboxSlots.values()].some(slot => slot.frame === frame)) return;
  const key = `${nonce}:${requestId}`;
  const controller = new AbortController();
  let complete!: () => void;
  const completion = new Promise<void>(resolve => { complete = resolve; });
  const slot: SandboxExportSlot = { frame, granted: false, controller, finish: complete };
  const timer = setTimeout(() => {
    if (!slot.granted) { controller.abort(); complete(); }
    else frame.contentWindow?.postMessage({ source: 'vcp-mobile', type: 'rendered-image-cancel', nonce, requestId }, '*');
    // A granted toBlob has no cancellation API; its terminal reply releases the slot.
  }, 30000);
  const observer = new MutationObserver(() => {
    if (!frame.isConnected || frame.dataset.vcpImageNonce !== nonce) { controller.abort(); complete(); }
  });
  observer.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['data-vcp-image-nonce'] });
  sandboxSlots.set(key, slot);
  void withImageExportQueue(async () => {
    if (!frame.isConnected || frame.dataset.vcpImageNonce !== nonce) return;
    slot.granted = true;
    frame.contentWindow?.postMessage({ source: 'vcp-mobile', type: 'rendered-image-grant', nonce, requestId }, '*');
    await completion;
  }, controller.signal).catch(() => {}).finally(() => {
    clearTimeout(timer);
    observer.disconnect();
    sandboxSlots.delete(key);
  });
}

function handleSandboxMessage(event: MessageEvent<SandboxImageMessage>): void {
  const data = event.data;
  if (
    !data ||
    typeof data !== "object" ||
    data.source !== "vcp-mobile" ||
    !['rendered-image-click', 'rendered-image-error', 'rendered-image-request'].includes(data.type || '')
  )
    return;
  const frame = trustedSandboxFrame(event);
  if (!frame || !data.nonce || frame.dataset.vcpImageNonce !== data.nonce) {
    return;
  }
  if (data.type === 'rendered-image-request') {
    requestSandboxSlot(frame, data.nonce, data.requestId || '');
    return;
  }
  const slot = sandboxSlots.get(`${data.nonce}:${data.requestId}`);
  if (!slot || slot.frame !== frame) return;
  slot.finish();
  if (!slot.granted) slot.controller.abort();
  if (!slot.granted || slot.controller.signal.aborted) return;
  if (data.type === 'rendered-image-error') {
    notificationStore.addNotification({ type: 'error', title: '图片预览失败', message: String(data.error || '无法取得当前预览图片').slice(0, 500), toastOnly: true });
    return;
  }
  const image = data.image;
  if (!image) return;
  let src = image.src || '';
  let ownedObjectUrl = false;
  if (image.bytes instanceof ArrayBuffer) {
    if (!image.bytes.byteLength || image.bytes.byteLength > IMAGE_EXPORT_MAX_BYTES || !/^image\//i.test(image.mime || '')) return;
    src = URL.createObjectURL(new Blob([image.bytes], { type: image.mime }));
    ownedObjectUrl = true;
  } else {
    // A blob belongs to its opaque document and must arrive as bounded bytes.
    if (!/^(https?:\/\/|asset:|file:)/i.test(src)) return;
  }
  openRenderedImageViewer({
    src,
    ownedObjectUrl,
    alt: image.alt,
    title: image.title,
    fileName: image.fileName,
    sourceLabel: image.sourceLabel || "HTML 预览图片",
  });
  frame.contentWindow?.postMessage({ source: 'vcp-mobile', type: 'rendered-image-received', nonce: data.nonce, requestId: data.requestId }, '*');
}

watch(
  () => state.isOpen,
  (isOpen) => {
    if (isOpen) {
      resetGestureState();
      registerModal(modalId, close, () => surfaceRef.value);
    } else {
      unregisterModal(modalId);
      resetGestureState();
    }
  },
);

onMounted(() => {
  window.addEventListener("message", handleSandboxMessage);
});

onUnmounted(() => {
  for (const slot of sandboxSlots.values()) { slot.controller.abort(); slot.finish(); }
  preparationController?.abort();
  if (currentLease) void releaseLease(currentLease);
  currentLease = null;
  closeRenderedImageViewer();
  window.removeEventListener("message", handleSandboxMessage);
  unregisterModal(modalId);
});
</script>

<template>
  <Teleport to="body">
    <Transition name="rendered-image-viewer">
      <div
        v-if="state.isOpen"
        ref="surfaceRef"
        class="rendered-image-viewer vcp-viewport-surface vcp-safe-inline fixed inset-0 flex flex-col bg-[#f5f6f8] text-gray-900 dark:bg-[#05070a] dark:text-white pointer-events-auto select-none z-viewer"
        @click.self="close"
      >
        <div
          class="flex items-center justify-between gap-3 px-4 pt-[calc(var(--vcp-safe-top,24px)+8px)] pb-3 bg-white/95 dark:bg-black/55 border-b border-black/10 dark:border-white/10 shrink-0"
        >
          <div class="min-w-0">
            <div class="text-sm font-semibold truncate">{{ displayTitle }}</div>
            <div
              class="text-[10px] text-gray-500 dark:text-white/45 uppercase tracking-widest truncate"
            >
              {{ state.sourceLabel }}
            </div>
          </div>

          <div class="flex items-center gap-1 shrink-0">
            <button
              class="p-2 rounded-full text-gray-600 hover:text-gray-900 active:bg-black/5 dark:text-white/75 dark:hover:text-white dark:active:bg-white/10 active:scale-95 transition disabled:opacity-40"
              :disabled="zoom <= 1"
              @click="zoomOut"
            >
              <Minus :size="19" />
            </button>
            <button
              class="p-2 rounded-full text-gray-600 hover:text-gray-900 active:bg-black/5 dark:text-white/75 dark:hover:text-white dark:active:bg-white/10 active:scale-95 transition disabled:opacity-40"
              @click="zoomIn"
            >
              <Plus :size="19" />
            </button>
            <button
              class="p-2 rounded-full text-gray-600 hover:text-gray-900 active:bg-black/5 dark:text-white/75 dark:hover:text-white dark:active:bg-white/10 active:scale-95 transition disabled:opacity-40"
              @click="resetView"
            >
              <RotateCcw :size="19" />
            </button>
            <button
              class="p-2 rounded-full text-gray-600 hover:text-gray-900 active:bg-black/5 dark:text-white/75 dark:hover:text-white dark:active:bg-white/10 active:scale-95 transition disabled:opacity-40"
              :disabled="isSaving || isPreparing || !displaySrc"
              @click="saveImage"
            >
              <Download :size="20" />
            </button>
            <button
              class="p-2 -mr-2 rounded-full text-gray-600 hover:text-gray-900 active:bg-black/5 dark:text-white/75 dark:hover:text-white dark:active:bg-white/10 active:scale-95 transition disabled:opacity-40"
              @click="close"
            >
              <X :size="24" />
            </button>
          </div>
        </div>

        <div
          ref="containerRef"
          class="relative flex-1 overflow-hidden flex items-center justify-center px-2 py-4 pb-[calc(var(--vcp-safe-bottom,48px)+16px)]"
          @touchstart="handleTouchStart"
          @touchmove="handleTouchMove"
          @touchend="handleTouchEnd"
          @touchcancel="handleTouchEnd"
          @dblclick="handleDoubleClick"
        >
          <div v-if="isPreparing" class="text-sm text-gray-500 dark:text-white/60">正在准备图片…</div>
          <div v-else-if="preparationError" class="text-sm text-red-600 dark:text-red-300 break-all p-4">{{ preparationError }}</div>
          <img
            v-else-if="displaySrc"
            ref="imageRef"
            :src="displaySrc"
            :alt="state.alt || displayTitle"
            class="max-w-full max-h-full object-contain rendered-image-viewer__image"
            :style="imageStyle"
            draggable="false"
          />
        </div>
      </div>
    </Transition>
  </Teleport>
</template>

<style scoped>
.rendered-image-viewer-enter-active,
.rendered-image-viewer-leave-active {
  transition:
    opacity 0.2s ease,
    transform 0.2s ease;
}

.rendered-image-viewer-enter-from,
.rendered-image-viewer-leave-to {
  opacity: 0;
  transform: scale(1.02);
}

.rendered-image-viewer__image {
  transform-origin: center center;
  will-change: transform;
  touch-action: none;
}
</style>
