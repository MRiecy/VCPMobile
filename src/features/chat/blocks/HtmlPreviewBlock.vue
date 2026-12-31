<script setup lang="ts">
import { ref, watch, computed, onUnmounted } from 'vue';
import { useThemeStore } from '../../../core/stores/theme';
import { useModalHistory } from '../../../core/composables/useModalHistory';
import { openRenderedImageViewer } from '../../../core/composables/useRenderedImageViewer';
import { useNotificationStore } from '../../../core/stores/notification';
import { sandboxImageBridge } from '../../../core/utils/sandboxImageBridge';

const SVG_DOC_RE = /^(?:<\?xml[\s\S]*?\?>\s*)?(?:<!--[\s\S]*?-->\s*)*<svg(?:\s[^>]*)?>[\s\S]*<\/svg>\s*$/i;
const SVG_ANIMATED_RE = /<(?:animate|animateTransform|animateMotion|set)\b|@keyframes|\banimation\s*:/i;

function parseSvgAspectRatio(source: string): number | null {
  const openTag = /<svg\b[^>]*>/i.exec(source)?.[0];
  if (!openTag) return null;
  const vb = /\bviewBox\s*=\s*["']\s*[-\d.]+[\s,]+[-\d.]+[\s,]+([\d.]+)[\s,]+([\d.]+)\s*["']/i.exec(openTag);
  if (vb) {
    const w = Number(vb[1]);
    const h = Number(vb[2]);
    if (Number.isFinite(w) && Number.isFinite(h) && w > 0 && h > 0) {
      return Math.min(5, Math.max(0.45, w / h));
    }
  }
  const wAttr = /\bwidth\s*=\s*["']?\s*([\d.]+)\s*(?:px)?\s*["'\s/>]/i.exec(openTag);
  const hAttr = /\bheight\s*=\s*["']?\s*([\d.]+)\s*(?:px)?\s*["'\s/>]/i.exec(openTag);
  if (wAttr && hAttr) {
    const w = Number(wAttr[1]);
    const h = Number(hAttr[1]);
    if (Number.isFinite(w) && Number.isFinite(h) && w > 0 && h > 0) {
      return Math.min(5, Math.max(0.45, w / h));
    }
  }
  return null;
}

function normalizeSvgForStage(source: string): { markup: string; hasExplicitWidth: boolean } {
  const stripped = source.trim().replace(/^<\?xml[\s\S]*?\?>\s*/i, '');
  const withXmlns = /<svg\b[^>]*\sxmlns\s*=/i.test(stripped)
    ? stripped
    : stripped.replace(/<svg\b/i, '<svg xmlns="http://www.w3.org/2000/svg"');
  const openTag = /<svg\b[^>]*>/i.exec(withXmlns)?.[0] || '';
  const hasExplicitWidth = /\bwidth\s*=/i.test(openTag);
  return { markup: withXmlns, hasExplicitWidth };
}

const props = withDefaults(defineProps<{
  content: string;
  messageId: string;
  highlightedContent?: string;
  isStreaming?: boolean;
}>(), {
  isStreaming: false,
});

const themeStore = useThemeStore();
const notificationStore = useNotificationStore();
const isSvgDocument = computed(() => SVG_DOC_RE.test(props.content.trim()));
const hasSvgAnimation = computed(() => isSvgDocument.value && SVG_ANIMATED_RE.test(props.content));
const svgAspectRatio = computed(() => (isSvgDocument.value ? parseSvgAspectRatio(props.content) : null));
const blockLabel = computed(() => (isSvgDocument.value ? 'svg' : 'html'));

const userManuallySwitchedMode = ref(false);
const isPreviewing = ref(isSvgDocument.value && !props.isStreaming);
const isSvgPaused = ref(false);
const copied = ref(false);
let copiedTimer: ReturnType<typeof setTimeout> | null = null;
const isFullScreen = ref(false);
const fullScreenTab = ref<'code' | 'preview'>(isPreviewing.value ? 'preview' : 'code');
const inlineFrame = ref<HTMLIFrameElement | null>(null);
const fullScreenFrame = ref<HTMLIFrameElement | null>(null);
const surfaceRef = ref<HTMLElement | null>(null);
const frameGeneration = ref(0);

watch(
  () => props.isStreaming,
  (streaming) => {
    if (streaming) {
      isPreviewing.value = false;
      isFullScreen.value = false;
      fullScreenTab.value = 'code';
      isSvgPaused.value = false;
      return;
    }
    if (isSvgDocument.value && !userManuallySwitchedMode.value) {
      isPreviewing.value = true;
    }
  },
  { immediate: true },
);

watch(isSvgDocument, (svg) => {
  if (svg && !props.isStreaming && !userManuallySwitchedMode.value) {
    isPreviewing.value = true;
  }
});

const { registerModal, unregisterModal } = useModalHistory();
const modalId = `HtmlPreviewBlockFullScreen_${Math.random().toString(36).substring(2, 9)}`;
const instanceNonce = crypto.randomUUID();
const imageNonce = computed(() => `${instanceNonce}-${frameGeneration.value}`);

watch(isFullScreen, (newVal) => {
  if (newVal) {
    registerModal(modalId, () => {
      isFullScreen.value = false;
    }, () => surfaceRef.value);
  } else {
    unregisterModal(modalId);
  }
});

// 代码预览转义处理 (优先使用后端预渲染 syntect 高亮，无值时回退为安全 HTML 转义)
const highlightedCode = computed(() => {
  if (props.highlightedContent) {
    return props.highlightedContent;
  }
  return props.content
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#039;');
});

// 复制功能
const copyCode = async () => {
  if (props.isStreaming) return;
  try {
    if (!navigator.clipboard?.writeText) {
      throw new Error('当前环境无法访问剪贴板');
    }
    await navigator.clipboard.writeText(props.content);
    copied.value = true;
    if (copiedTimer) clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => {
      copied.value = false;
      copiedTimer = null;
    }, 1600);
  } catch (err) {
    console.error('[HTML Block] Copy failed', err);
    notificationStore.addNotification({
      type: 'error',
      title: '复制失败',
      message: err instanceof Error ? err.message : String(err),
      toastOnly: true,
    });
  }
};

const setPreviewMode = (preview: boolean) => {
  userManuallySwitchedMode.value = true;
  isPreviewing.value = preview;
};

const setFullScreenTab = (tab: 'code' | 'preview') => {
  userManuallySwitchedMode.value = true;
  fullScreenTab.value = tab;
};

const toggleSvgPause = () => {
  if (!isSvgDocument.value || !isPreviewing.value || props.isStreaming) return;
  const nextPaused = !isSvgPaused.value;
  isSvgPaused.value = nextPaused;
  const iframe = isFullScreen.value ? fullScreenFrame.value : inlineFrame.value;
  iframe?.contentWindow?.postMessage(
    {
      source: 'vcp-mobile',
      type: 'svg-toggle-pause',
      nonce: imageNonce.value,
      paused: nextPaused,
    },
    '*',
  );
};

const openSvgInViewer = () => {
  if (!isSvgDocument.value || props.isStreaming) return;
  const { markup } = normalizeSvgForStage(props.content);
  const src = URL.createObjectURL(new Blob([markup], { type: 'image/svg+xml;charset=utf-8' }));
  openRenderedImageViewer({
    src,
    ownedObjectUrl: true,
    fileName: 'vcp-svg.svg',
    sourceLabel: 'SVG 矢量图',
  });
};

const inlinePreviewStyle = computed(() => {
  if (!isPreviewing.value) return undefined;
  if (!isSvgDocument.value) return undefined;
  if (svgAspectRatio.value) {
    return {
      aspectRatio: String(svgAspectRatio.value),
      minHeight: '140px',
      maxHeight: '380px',
    };
  }
  return { height: '260px' };
});

// 构造沙箱 HTML
// 统一门禁基线（见 plan/vcpmobile-widget-system-research/01 §6.1）：
// 不做内容清洗——iframe sandbox + opaque origin 才是真边界，保留 <script> 的 DOMPurify 形同虚设。
const sandboxHtml = computed(() => {
  const content = props.content;
  const isDark = themeStore.isDarkResolved;

  if (isSvgDocument.value) {
    const { markup, hasExplicitWidth } = normalizeSvgForStage(content);
    const widthRule = hasExplicitWidth ? 'width: auto;' : 'width: 100%;';
    const pauseBridge = `
      window.addEventListener('message', function (event) {
        if (event.source !== window.parent || event.data?.source !== 'vcp-mobile' || event.data?.type !== 'svg-toggle-pause' || event.data?.nonce !== ${JSON.stringify(imageNonce.value)}) return;
        const paused = Boolean(event.data.paused);
        document.documentElement.classList.toggle('vcp-svg-paused', paused);
        document.querySelectorAll('svg').forEach(function (el) {
          try { if (paused) el.pauseAnimations?.(); else el.unpauseAnimations?.(); } catch (_) {}
        });
      });
    `;
    return `<!DOCTYPE html><html><head><style>
      html, body { margin: 0; padding: 0; width: 100%; height: 100%; background: transparent !important; color: ${isDark ? '#d1d5db' : '#374151'}; overflow: hidden; }
      .vcp-svg-stage { width: 100%; height: 100%; padding: 12px; box-sizing: border-box; display: flex; align-items: center; justify-content: center; }
      .vcp-svg-stage > svg { display: block; ${widthRule} max-width: 100%; max-height: 100%; height: auto; }
      html.vcp-svg-paused, html.vcp-svg-paused * { animation-play-state: paused !important; }
    </style><` + `script>${sandboxImageBridge(imageNonce.value)}${pauseBridge}<` + `/script></head><body><div class="vcp-svg-stage">${markup}</div></body></html>`;
  }

  const vcpInjections = `
    <style>
      ::-webkit-scrollbar { width: 5px !important; height: 5px !important; }
      ::-webkit-scrollbar-track { background: transparent !important; }
      ::-webkit-scrollbar-thumb { background: ${isDark ? 'rgba(255,255,255,0.1)' : 'rgba(0,0,0,0.1)'} !important; border-radius: 10px !important; }
      html, body { 
        background-color: transparent !important; 
        color: ${isDark ? '#d1d5db' : '#374151'}; 
      }
      body { margin: 0; padding: 16px; box-sizing: border-box; min-height: 100%; }
      canvas, img, video, iframe { max-width: 100% !important; }
    </style>
    <` + `script>
      ${sandboxImageBridge(imageNonce.value)}
    <` + `/script>
  `;

  if (/<head[^>]*>/i.test(content)) {
    return content.replace(/<head[^>]*>/i, `$&${vcpInjections}`);
  } else {
    return `<!DOCTYPE html><html><head>${vcpInjections}</head>${content}</html>`;
  }
});

const openFullScreen = () => {
  if (props.isStreaming) return;
  isSvgPaused.value = false;
  isFullScreen.value = true;
  fullScreenTab.value = isPreviewing.value ? 'preview' : 'code';
};

const refreshPreview = () => {
  if (props.isStreaming) return;
  isSvgPaused.value = false;
  const iframe = isFullScreen.value ? fullScreenFrame.value : inlineFrame.value;
  if (iframe) frameGeneration.value++;
};
watch([() => props.content, () => props.messageId, () => themeStore.isDarkResolved], () => {
  isSvgPaused.value = false;
  frameGeneration.value++;
});

// 同步普通视图与全屏视图的状态
watch(isPreviewing, (val) => {
  isSvgPaused.value = false;
  if (isFullScreen.value) {
    fullScreenTab.value = val ? 'preview' : 'code';
  }
});

watch(fullScreenTab, (val) => {
  isPreviewing.value = val === 'preview';
});

onUnmounted(() => {
  if (copiedTimer) clearTimeout(copiedTimer);
  frameGeneration.value++;
  unregisterModal(modalId);
});
</script>

<template>
  <div class="html-preview-block mb-4 rounded-2xl border overflow-hidden transition-all duration-300"
    :class="themeStore.isDarkResolved ? 'border-white/10 bg-[#0d1117]/80' : 'border-black/5 bg-white/90'">
    
    <!-- 全屏页面 (Kimi 风格沙箱) -->
    <Teleport to="body">
      <Transition
        enter-active-class="transition duration-300 ease-out"
        enter-from-class="translate-y-10 opacity-0"
        enter-to-class="translate-y-0 opacity-100"
        leave-active-class="transition duration-200 ease-in"
        leave-from-class="translate-y-0 opacity-100"
        leave-to-class="translate-y-10 opacity-0"
      >
        <div v-if="isFullScreen" ref="surfaceRef" class="vcp-viewport-surface vcp-safe-inline fixed inset-0 z-editor flex flex-col pb-[var(--vcp-safe-bottom,0px)]"
          :class="themeStore.isDarkResolved ? 'bg-[#0d1117]' : 'bg-[#f6f8fa] text-gray-900'">
          
          <!-- 全屏 Header -->
          <div class="h-14 flex items-center justify-between px-4 border-b pt-[var(--vcp-safe-top,0px)] box-content"
            :class="themeStore.isDarkResolved ? 'border-white/5 bg-[#0d1117]' : 'border-black/5 bg-white'">
            <div class="flex items-center gap-4">
              <button @click="isFullScreen = false" class="p-2 -ml-2 active:scale-90 transition-transform">
                <div class="i-ph:caret-left-bold w-5 h-5" :class="themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-600'"></div>
              </button>
              <div class="flex flex-col">
                <span class="text-sm font-bold uppercase tracking-wider" :class="themeStore.isDarkResolved ? 'text-gray-200' : 'text-gray-800'">{{ blockLabel }}</span>
              </div>
            </div>

            <div class="flex items-center gap-1.5 shrink-0">
              <div class="flex items-center gap-0.5">
                <button v-if="fullScreenTab === 'preview' && hasSvgAnimation" :disabled="isStreaming" @click="toggleSvgPause" class="p-1.5 active:scale-90 transition-transform disabled:opacity-30" :aria-label="isSvgPaused ? '继续播放动画' : '暂停动画'">
                  <div :class="isSvgPaused ? 'i-ph:play-bold' : 'i-ph:pause-bold'" class="w-4.5 h-4.5 text-gray-400"></div>
                </button>
                <button v-if="fullScreenTab === 'preview' && isSvgDocument" :disabled="isStreaming" @click="openSvgInViewer" class="p-1.5 active:scale-90 transition-transform disabled:opacity-30" aria-label="缩放与导出图片">
                  <div class="i-ph:download-simple-bold w-4.5 h-4.5 text-gray-400"></div>
                </button>
                <button v-if="fullScreenTab === 'preview'" :disabled="isStreaming" @click="refreshPreview" class="p-1.5 active:rotate-180 transition-transform duration-500 disabled:opacity-30">
                  <div class="i-ph:arrow-clockwise-bold w-4.5 h-4.5 text-gray-400"></div>
                </button>
                <button v-else :disabled="isStreaming" @click="copyCode" class="p-1.5 active:scale-90 transition-transform disabled:opacity-30" aria-label="复制源码">
                  <div :class="copied ? 'i-ph:check-bold text-emerald-500' : 'i-ph:copy-bold text-gray-400'" class="w-4.5 h-4.5"></div>
                </button>
              </div>
              
              <div v-if="!isStreaming" class="flex p-0.8 rounded-xl border transition-colors duration-300 shrink-0" :class="themeStore.isDarkResolved ? 'bg-white/5 border-white/5' : 'bg-black/5 border-black/5'">
                <button @click="setFullScreenTab('code')"
                  :class="[fullScreenTab === 'code' ? (themeStore.isDarkResolved ? 'bg-white/10 text-white shadow-md border-white/5' : 'bg-white text-gray-900 shadow-sm border-black/5') : (themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-500')]"
                  class="px-3 py-1 text-[11px] font-bold rounded-lg transition-all border border-transparent whitespace-nowrap">代码</button>
                <button @click="setFullScreenTab('preview')"
                  :class="[fullScreenTab === 'preview' ? (themeStore.isDarkResolved ? 'bg-white/10 text-white shadow-md border-white/5' : 'bg-white text-gray-900 shadow-sm border-black/5') : (themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-500')]"
                  class="px-3 py-1 text-[11px] font-bold rounded-lg transition-all border border-transparent whitespace-nowrap">预览</button>
              </div>
            </div>
          </div>

          <!-- 全屏内容区 -->
          <div class="flex-1 overflow-hidden relative" :class="themeStore.isDarkResolved ? 'bg-[#0d1117]' : 'bg-white'">
            <div v-show="fullScreenTab === 'code'" 
              class="absolute inset-0 overflow-auto p-4 text-xs font-mono leading-relaxed vcp-scrollable"
              :class="[
                themeStore.isDarkResolved 
                  ? 'bg-[#0d1117] text-[#c9d1d9]' 
                  : 'bg-[#f6f8fa] text-[#24292e]'
              ]">
              <!-- eslint-disable vue/no-v-html -- Code view accepts Rust syntect-generated markup or HTML-escaped source; executable preview stays in its iframe. -->
              <div v-if="highlightedContent" class="vcp-html-highlighted-wrapper" v-html="highlightedCode"></div>
              <pre v-else><code class="hljs" v-html="highlightedCode"></code></pre>
              <!-- eslint-enable vue/no-v-html -->
            </div>
            <iframe 
              v-if="fullScreenTab === 'preview'"
              ref="fullScreenFrame"
              :key="frameGeneration"
              class="vcp-fullscreen-iframe w-full h-full border-none"
              sandbox="allow-scripts"
              loading="lazy"
              :srcdoc="sandboxHtml"
              :data-vcp-image-nonce="imageNonce"
            ></iframe>
          </div>
        </div>
      </Transition>
    </Teleport>

    <!-- 普通视图 Header (紧凑平衡，适配手机气泡宽度) -->
    <div class="h-11 flex items-center justify-between gap-2 px-3 border-b relative z-10 box-content transition-colors duration-300"
      :class="themeStore.isDarkResolved ? 'bg-[#161b22] border-white/5' : 'bg-[#f6f8fa] border-black/5'">
      <div class="flex items-center gap-1.5 shrink-0">
        <div
          class="w-4 h-4 shrink-0"
          :class="isSvgDocument ? 'i-ph:polygon-bold text-sky-500' : 'i-ph:code-block-bold text-emerald-500'"
        ></div>
        <span class="text-xs font-bold uppercase tracking-wider" :class="themeStore.isDarkResolved ? 'text-gray-200' : 'text-gray-800'">{{ blockLabel }}</span>
      </div>
      
      <div class="flex items-center gap-1.5 shrink-0">
        <!-- 功能按钮组：统一 16px 图标与紧凑间距 -->
        <div class="flex items-center gap-0.5">
          <button v-if="isPreviewing && hasSvgAnimation" :disabled="isStreaming" @click.stop="toggleSvgPause"
            class="p-1.5 active:scale-90 transition-transform opacity-65 hover:opacity-100 disabled:opacity-30"
            :aria-label="isSvgPaused ? '继续播放动画' : '暂停动画'">
            <div :class="[isSvgPaused ? 'i-ph:play-bold' : 'i-ph:pause-bold', themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-600']" class="w-4 h-4"></div>
          </button>
          <button v-if="isPreviewing && isSvgDocument" :disabled="isStreaming" @click.stop="openSvgInViewer"
            class="p-1.5 active:scale-90 transition-transform opacity-65 hover:opacity-100 disabled:opacity-30"
            aria-label="缩放与导出图片">
            <div class="i-ph:download-simple-bold w-4 h-4" :class="themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-600'"></div>
          </button>
          <button v-if="isPreviewing" :disabled="isStreaming" @click.stop="refreshPreview"
            class="p-1.5 active:rotate-180 transition-transform duration-500 opacity-65 hover:opacity-100 disabled:opacity-30">
            <div class="i-ph:arrow-clockwise-bold w-4 h-4" :class="themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-600'"></div>
          </button>
          <button v-else :disabled="isStreaming" @click.stop="copyCode"
            class="p-1.5 active:scale-90 transition-transform opacity-65 hover:opacity-100 disabled:opacity-30"
            aria-label="复制源码">
            <div
              :class="copied ? 'i-ph:check-bold text-emerald-500' : ['i-ph:copy-bold', themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-600']"
              class="w-4 h-4"
            ></div>
          </button>

          <button :disabled="isStreaming" @click.stop="openFullScreen"
            class="p-1.5 active:scale-90 transition-transform opacity-65 hover:opacity-100 disabled:opacity-30">
            <div class="i-ph:arrows-out-bold w-4 h-4" :class="themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-600'"></div>
          </button>
        </div>

        <div v-if="!isStreaming" class="flex p-0.5 rounded-xl border transition-colors duration-300 shrink-0"
          :class="themeStore.isDarkResolved ? 'bg-white/5 border-white/5' : 'bg-black/5 border-black/5'">
          <button @click.stop="setPreviewMode(false)"
            :class="[!isPreviewing ? (themeStore.isDarkResolved ? 'bg-white/10 text-white shadow-md border-white/5' : 'bg-white text-gray-900 shadow-sm border-black/5') : (themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-500')]"
            class="px-2.5 py-1 text-[10px] font-bold rounded-lg transition-all border border-transparent whitespace-nowrap">代码</button>
          <button @click.stop="setPreviewMode(true)"
            :class="[isPreviewing ? (themeStore.isDarkResolved ? 'bg-white/10 text-white shadow-md border-white/5' : 'bg-white text-gray-900 shadow-sm border-black/5') : (themeStore.isDarkResolved ? 'text-gray-400' : 'text-gray-500')]"
            class="px-2.5 py-1 text-[10px] font-bold rounded-lg transition-all border border-transparent whitespace-nowrap">预览</button>
        </div>
      </div>
    </div>

    <!-- 普通视图内容 (HTML 预览维持 380px，SVG 预览按 viewBox 自适应高度，代码态随内容收缩) -->
    <div class="relative transition-all duration-300 overflow-hidden no-swipe"
      :class="[isPreviewing ? (isSvgDocument ? 'w-full' : 'h-[380px]') : 'h-auto']"
      :style="inlinePreviewStyle">
      <div v-show="!isPreviewing"
        class="w-full overflow-auto max-h-[380px] p-3 text-[10px] font-mono leading-relaxed vcp-scrollable no-swipe"
        :class="[
          themeStore.isDarkResolved 
            ? 'bg-[#0d1117] text-[#c9d1d9]' 
            : 'bg-[#f6f8fa] text-[#24292e]'
        ]">
        <slot name="code">
          <!-- eslint-disable vue/no-v-html -- Code view accepts Rust syntect-generated markup or HTML-escaped source; executable preview stays in its iframe. -->
          <div v-if="highlightedContent" class="vcp-html-highlighted-wrapper" v-html="highlightedCode"></div>
          <pre v-else class="w-full min-w-max"><code class="hljs" v-html="highlightedCode"></code></pre>
          <!-- eslint-enable vue/no-v-html -->
        </slot>
      </div>

      <div v-if="isPreviewing && !isFullScreen" class="absolute inset-0 no-swipe" :class="themeStore.isDarkResolved ? 'bg-[#0d1117]' : 'bg-white'">
        <iframe 
          ref="inlineFrame"
          :key="frameGeneration"
          class="vcp-inline-iframe w-full h-full border-none no-swipe"
          sandbox="allow-scripts"
          loading="lazy"
          :srcdoc="sandboxHtml"
          :data-vcp-image-nonce="imageNonce"
        ></iframe>
      </div>
    </div>
  </div>
</template>

<style scoped>
.html-preview-block {
  /* 极致轻盈的现代双层散焦微阴影，杜绝死黑与大范围污染 */
  box-shadow: 0 4px 20px -6px rgba(0, 0, 0, 0.12), 0 2px 8px -2px rgba(0, 0, 0, 0.04);
}

:root.dark .html-preview-block {
  /* 暗色模式下微调投影透明度，维持极简科技感，避免脏底 */
  box-shadow: 0 4px 20px -6px rgba(0, 0, 0, 0.35);
}

/* 高亮代码基础样式 */
.hljs { display: block; overflow-x: auto; padding: 0; background: transparent; }

/* 暗色模式高亮 (GitHub Dark 风格适配) */
.html-preview-block :deep(.hljs-tag), 
.html-preview-block :deep(.hljs-name), 
.html-preview-block :deep(.hljs-keyword) { color: #ff7b72; }
.html-preview-block :deep(.hljs-attr) { color: #79c0ff; }
.html-preview-block :deep(.hljs-string) { color: #a5d6ff; }
.html-preview-block :deep(.hljs-comment) { color: #8b949e; font-style: italic; }
.html-preview-block :deep(.hljs-meta) { color: #ff7b72; }

/* 亮色模式高亮适配 (GitHub Light 风格适配) */
/* 使用 :not(.dark) 或通过父级类名区分 */
.bg-white .hljs-tag, 
.bg-white .hljs-name, 
.bg-white .hljs-keyword { color: #d73a49; }
.bg-white .hljs-attr { color: #005cc5; }
.bg-white .hljs-string { color: #032f62; }
.bg-white .hljs-comment { color: #6a737d; font-style: italic; }
.bg-white .hljs-meta { color: #d73a49; }

/* 专属 vcp-html-block 样式隔离与重置 */
.vcp-html-highlighted-wrapper :deep(pre),
.vcp-html-highlighted-wrapper :deep(code) {
  margin: 0 !important;
  padding: 0 !important;
  background: transparent !important;
  border: none !important;
  font-size: inherit !important;
  font-family: inherit !important;
  line-height: inherit !important;
  box-shadow: none !important;
  white-space: pre !important;
  overflow-x: auto !important;
}
.vcp-html-highlighted-wrapper :deep(span) {
  display: inline !important;
  white-space: pre !important;
}
.vcp-html-highlighted-wrapper :deep(code) {
  padding: 0 !important;
  background: transparent !important;
}
</style>
