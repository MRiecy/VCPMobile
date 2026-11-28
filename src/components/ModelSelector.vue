<script setup lang="ts">
import { ref, computed, watch, nextTick, onUnmounted, useId } from 'vue';
import { useModelStore, type ModelInfo } from '../core/stores/modelStore';
import { useModalHistory } from '../core/composables/useModalHistory';
import {
  Search,
  Star,
  Flame,
  X,
  RefreshCw,
  Check,
  Cpu,
  Zap,
  Loader2,
  Square
} from '@lucide/vue';
import RefreshButton from './ui/RefreshButton.vue';

const ROW_HEIGHT = 56;
const OVERSCAN = 6;

const props = defineProps<{
  modelValue: boolean;
  currentModel?: string;
  title?: string;
}>();

const emit = defineEmits(['update:modelValue', 'select']);

const modelStore = useModelStore();
const searchQuery = ref('');
const activeTag = ref('全部');

// --- Modal History Shield ---
const { registerModal, unregisterModal } = useModalHistory();
const modalId = `ModelSelector:${useId()}`;

// --- O(1) Lookups ---
const hotSet = computed(() => new Set(modelStore.hotModels));
const favoriteSet = computed(() => new Set(modelStore.favorites));

// --- Dynamic Manufacturer Filter ---
const manufacturerTags = computed(() => {
  const tags = ['全部', '收藏', '热门'];
  const counts: Record<string, number> = {};

  modelStore.models.forEach((m: ModelInfo) => {
    if (m.owned_by) {
      counts[m.owned_by] = (counts[m.owned_by] || 0) + 1;
    }
  });

  // 按拥有的模型数量降序排列厂商
  const sortedManufacturers = Object.keys(counts).sort((a, b) => counts[b] - counts[a]);
  return [...tags, ...sortedManufacturers];
});

// --- List Filters & Search ---
const filteredModels = computed(() => {
  let list = modelStore.sortedModels;

  // 1. Tag 快捷切片过滤
  if (activeTag.value === '收藏') {
    list = list.filter(m => favoriteSet.value.has(m.id));
  } else if (activeTag.value === '热门') {
    list = list.filter(m => hotSet.value.has(m.id));
  } else if (activeTag.value !== '全部') {
    list = list.filter(m => m.owned_by === activeTag.value);
  }

  // 2. 搜索关键词匹配
  const query = searchQuery.value.toLowerCase().trim();
  if (!query) return list;
  return list.filter((m: ModelInfo) =>
    m.id.toLowerCase().includes(query) ||
    m.owned_by.toLowerCase().includes(query)
  );
});

// --- Virtual Window State ---
const scrollContainerRef = ref<HTMLElement | null>(null);
const scrollTop = ref(0);
const viewportHeight = ref(420);

const totalHeight = computed(() => filteredModels.value.length * ROW_HEIGHT);

const visibleRange = computed(() => {
  const start = Math.max(0, Math.floor(scrollTop.value / ROW_HEIGHT) - OVERSCAN);
  const count = Math.ceil(viewportHeight.value / ROW_HEIGHT) + OVERSCAN * 2;
  const end = Math.min(filteredModels.value.length, start + count);
  return { start, end };
});

const visibleItems = computed(() =>
  filteredModels.value.slice(visibleRange.value.start, visibleRange.value.end)
);

const offsetY = computed(() => visibleRange.value.start * ROW_HEIGHT);

const onListScroll = () => {
  if (scrollContainerRef.value) {
    scrollTop.value = scrollContainerRef.value.scrollTop;
  }
};

const resetScroll = () => {
  scrollTop.value = 0;
  if (scrollContainerRef.value) {
    scrollContainerRef.value.scrollTop = 0;
  }
};

let listResizeObserver: ResizeObserver | null = null;

const stopObservingList = () => {
  if (listResizeObserver) {
    listResizeObserver.disconnect();
    listResizeObserver = null;
  }
};

const startObservingList = () => {
  stopObservingList();
  const el = scrollContainerRef.value;
  if (!el) return;

  if (el.clientHeight > 0) {
    viewportHeight.value = el.clientHeight;
  }

  if (typeof ResizeObserver === 'undefined') return;
  listResizeObserver = new ResizeObserver((entries) => {
    for (const entry of entries) {
      const h = entry.contentRect.height;
      if (h > 0) {
        viewportHeight.value = h;
      }
    }
  });
  listResizeObserver.observe(el);
};

const selectTag = (tag: string) => {
  activeTag.value = tag;
  resetScroll();
};

// 搜索词改变时同样重置回顶部
watch(searchQuery, () => {
  resetScroll();
});

// --- Drag Down Gesture Closure Mechanism ---
const maskRef = ref<HTMLElement | null>(null);
const sheetRef = ref<HTMLElement | null>(null);
const touchStartY = ref(0);
const currentTranslateY = ref(0);
const isDragging = ref(false);

const onTouchStart = (e: TouchEvent) => {
  touchStartY.value = e.touches[0].clientY;
  isDragging.value = true;
  if (sheetRef.value) {
    sheetRef.value.style.transition = 'none';
  }
};

const onTouchMove = (e: TouchEvent) => {
  if (!isDragging.value) return;
  const clientY = e.touches[0].clientY;
  const deltaY = clientY - touchStartY.value;

  if (deltaY > 0) {
    currentTranslateY.value = deltaY;
    if (sheetRef.value) {
      sheetRef.value.style.transform = `translate3d(0, ${deltaY}px, 0)`;
    }
    if (maskRef.value) {
      maskRef.value.style.opacity = String(Math.max(0, 1 - deltaY / 400));
    }
  }
};

const onTouchEnd = () => {
  if (!isDragging.value) return;
  isDragging.value = false;

  if (sheetRef.value) {
    sheetRef.value.style.transition = 'transform 0.26s cubic-bezier(0.16, 1, 0.3, 1)';
  }

  // 120px 动力学触发关闭阈值
  if (currentTranslateY.value > 120) {
    close();
  } else {
    // 弹回原点
    currentTranslateY.value = 0;
    if (sheetRef.value) {
      sheetRef.value.style.transform = '';
    }
    if (maskRef.value) {
      maskRef.value.style.opacity = '';
    }
  }
};

// --- Actions ---
const close = () => {
  currentTranslateY.value = 0;
  if (sheetRef.value) {
    sheetRef.value.style.transform = '';
    sheetRef.value.style.transition = '';
  }
  if (maskRef.value) {
    maskRef.value.style.opacity = '';
  }
  emit('update:modelValue', false);
};

const selectModel = (modelId: string) => {
  emit('select', modelId);
  close();
};

const toggleFavorite = (e: Event, modelId: string) => {
  e.stopPropagation();
  modelStore.toggleFavorite(modelId);
};

const refresh = () => {
  modelStore.fetchModels(true);
};

// --- Modal History Stack Registration ---
watch(() => props.modelValue, (newVal) => {
  if (newVal) {
    registerModal(modalId, close, () => sheetRef.value);
    resetScroll();
    void nextTick(() => {
      if (props.modelValue) {
        startObservingList();
      }
    });
    if (!modelStore.modelDiscoveryUnavailable) {
      const isStale = Date.now() - modelStore.lastRefreshed > 1000 * 60 * 5;
      if (modelStore.models.length === 0 || isStale) {
        modelStore.fetchModels(false);
      }
    }
  } else {
    stopObservingList();
    modelStore.stopTestAll();
    unregisterModal(modalId);
  }
}, { immediate: true });

// --- Latency Color Classification ---
const getLatencyClass = (modelId: string) => {
  const res = modelStore.testResults[modelId];
  if (!res) return 'opacity-50';
  if (res.status === 'testing') return 'text-blue-500';
  if (res.status === 'failed') return 'text-red-500';

  const latency = res.latency || 0;
  if (latency < 1500) return 'text-emerald-600 dark:text-emerald-400 font-medium';
  if (latency < 5000) return 'text-amber-600 dark:text-amber-400 font-medium';
  return 'text-orange-600 dark:text-orange-400 font-medium';
};

const getLatencyDotClass = (modelId: string) => {
  const res = modelStore.testResults[modelId];
  if (!res || res.status !== 'success') return 'bg-gray-400';

  const latency = res.latency || 0;
  if (latency < 1500) return 'bg-emerald-500';
  if (latency < 5000) return 'bg-amber-500';
  return 'bg-orange-500';
};

const getTestResultText = (modelId: string) => {
  const res = modelStore.testResults[modelId];
  if (!res) return '';
  if (res.status === 'testing') return '测试中...';
  if (res.status === 'failed') {
    const err = res.error || '';
    const errLower = err.toLowerCase();

    if (
      errLower.includes('timeout') ||
      errLower.includes('timed out') ||
      errLower.includes('timedout') ||
      err.includes('超时')
    ) {
      return '连接超时 (60s)';
    }

    if (err.includes('401')) return '401 鉴权失败';
    if (err.includes('403')) return '403 拒绝访问';
    if (err.includes('404')) return '404 模型缺失';
    if (err.includes('429')) return '429 频控限流';
    if (err.includes('500') || err.includes('502') || err.includes('503') || err.includes('504')) return '5xx 服务端错误';
    if (errLower.includes('connect') || err.includes('连接') || errLower.includes('reach')) return '网络异常';
    return '连接失败';
  }
  const sec = (res.latency || 0) / 1000;
  return `${sec.toFixed(1)}s`;
};

// --- Test All Filtered Models ---
const testAllFiltered = () => {
  const ids = filteredModels.value.map(m => m.id);
  modelStore.testAllModels(ids);
};

onUnmounted(() => {
  stopObservingList();
  modelStore.stopTestAll();
  unregisterModal(modalId);
});
</script>

<template>
  <Teleport to="body">
    <!-- 遮罩层 -->
    <Transition name="ms-fade">
      <div
        v-if="modelValue"
        ref="maskRef"
        class="vcp-viewport-surface fixed inset-0 bg-black/50 z-sheet"
        @click="close"
        @touchmove.prevent
      />
    </Transition>

    <!-- 抽屉内容 -->
    <Transition name="ms-slide">
      <div
        v-if="modelValue"
        ref="sheetRef"
        role="dialog"
        aria-modal="true"
        :aria-label="title || '选择模型'"
        class="ms-sheet vcp-viewport-bottom fixed bottom-0 left-0 right-0 z-sheet bg-[var(--secondary-bg)] text-[var(--primary-text)] rounded-t-2xl flex flex-col border-t border-[var(--border-color)] overflow-hidden select-none no-rubber-band"
        style="height: min(82vh, 680px); padding-right: var(--vcp-safe-right, 0px); padding-bottom: calc(var(--vcp-safe-bottom, 0px) + 12px); padding-left: var(--vcp-safe-left, 0px);"
      >
        <!-- 顶部拉手条及头部 (支持手势下拉) -->
        <div
          class="w-full shrink-0"
          @touchstart="onTouchStart"
          @touchmove.prevent="onTouchMove"
          @touchend="onTouchEnd"
          @touchcancel="onTouchEnd"
        >
          <div class="w-10 h-1 bg-current opacity-20 rounded-full mx-auto mt-3 mb-1 cursor-grab active:cursor-grabbing"></div>

          <!-- 头部区域 -->
          <div class="px-4 pt-2 pb-2.5 flex items-center justify-between border-b border-[var(--vcp-border-subtle)]">
            <div class="flex flex-col min-w-0">
              <h3 class="text-[16px] font-bold tracking-tight truncate">
                {{ title || '选择模型' }}
              </h3>
              <span class="font-mono text-[11px] opacity-60 mt-0.5">
                共 {{ modelStore.models.length }} 个可用模型
              </span>
            </div>
            <div class="flex items-center gap-2 shrink-0">
              <!-- 停止测试按钮 -->
              <button
                v-if="modelStore.isTestingAll"
                type="button"
                @click="modelStore.stopTestAll"
                class="px-2.5 py-1.5 rounded-lg bg-red-500 text-white text-[11px] font-semibold active:opacity-80 transition-opacity flex items-center gap-1 shrink-0"
                title="停止当前测试"
              >
                <Square :size="10" class="fill-current shrink-0" />
                <span>停止测试</span>
              </button>
              <!-- 开启批量测试按钮 -->
              <button
                v-else
                type="button"
                @click="testAllFiltered"
                class="p-2 rounded-lg bg-black/[0.05] dark:bg-white/[0.06] active:opacity-65 transition-opacity shrink-0"
                title="测试当前列表中模型的延迟"
              >
                <Zap :size="17" />
              </button>
              <RefreshButton
                bare
                @refresh="refresh"
                class="p-2 rounded-lg bg-black/[0.05] dark:bg-white/[0.06] active:opacity-65 transition-opacity"
                label="同步模型列表"
                :size="17"
                :loading="modelStore.isLoading"
              />
            </div>
          </div>
        </div>

        <!-- 搜索框 -->
        <div class="px-4 pt-2.5 pb-2 shrink-0">
          <div class="relative flex items-center rounded-xl bg-black/[0.04] dark:bg-white/[0.06] border border-[var(--vcp-border-subtle)] focus-within:border-blue-500/60 transition-colors">
            <Search class="absolute left-3 opacity-45 pointer-events-none" :size="15" />
            <input
              v-model="searchQuery"
              type="text"
              placeholder="搜索模型名称..."
              class="w-full pl-9 pr-9 py-2.5 bg-transparent text-[14px] outline-none placeholder-current/40"
            />
            <button
              v-if="searchQuery"
              type="button"
              @click="searchQuery = ''"
              aria-label="清空搜索"
              class="absolute right-2.5 p-1 opacity-55 active:opacity-100"
            >
              <X :size="15" />
            </button>
          </div>
        </div>

        <!-- 厂商快捷分类 Tags (横向滚动栏，无缩放抖动) -->
        <div class="px-4 pb-2.5 shrink-0 border-b border-[var(--vcp-border-subtle)]">
          <div class="flex items-center gap-1.5 overflow-x-auto no-scrollbar -mx-4 px-4">
            <button
              v-for="tag in manufacturerTags"
              :key="tag"
              type="button"
              @click="selectTag(tag)"
              class="px-3 py-1 rounded-md text-xs font-medium whitespace-nowrap transition-colors shrink-0"
              :class="activeTag === tag
                ? 'bg-blue-500 text-white'
                : 'bg-black/[0.05] dark:bg-white/[0.06] opacity-75 active:opacity-100'"
            >
              {{ tag }}
            </button>
          </div>
        </div>

        <!-- 模型列表 (定高虚拟滚动窗口) -->
        <div
          ref="scrollContainerRef"
          class="flex-1 min-h-0 overflow-y-auto px-2 py-1 no-rubber-band vcp-scrollable"
          @scroll.passive="onListScroll"
        >
          <!-- 骨架屏 -->
          <div v-if="modelStore.isLoading && filteredModels.length === 0" class="px-2 py-1 space-y-1.5">
            <div
              v-for="i in 6"
              :key="i"
              class="relative overflow-hidden flex items-center gap-3 px-3.5 rounded-lg border border-[var(--vcp-border-subtle)]"
              style="height: 56px; box-sizing: border-box;"
            >
              <div class="flex-1 space-y-2">
                <div class="h-3.5 w-1/2 bg-current opacity-10 rounded shimmer-bar"></div>
                <div class="h-2.5 w-1/4 bg-current opacity-10 rounded shimmer-bar"></div>
              </div>
              <div class="w-6 h-6 rounded-full bg-current opacity-10 shimmer-bar shrink-0"></div>
            </div>
          </div>

          <!-- 兜底屏 -->
          <div v-else-if="filteredModels.length === 0" class="py-16 text-center opacity-55">
            <Cpu :size="26" class="mx-auto mb-2.5 opacity-60" />
            <p class="text-sm font-medium">
              {{ modelStore.modelDiscoveryUnavailable ? '当前原始 URL 不提供模型发现' : '未找到匹配的模型' }}
            </p>
            <p v-if="modelStore.modelDiscoveryUnavailable" class="mx-auto mt-2 max-w-64 text-[11px] leading-4 opacity-75">
              主聊天仍会使用原地址；模型需由该网关另行提供或从缓存选择
            </p>
          </div>

          <!-- 虚拟窗口模型列表 -->
          <div v-else class="relative w-full" :style="{ height: `${totalHeight}px` }">
            <div
              class="absolute left-0 right-0 top-0"
              :style="{ transform: `translate3d(0, ${offsetY}px, 0)` }"
            >
              <div
                v-for="item in visibleItems"
                :key="item.id"
                @click="selectModel(item.id)"
                class="relative px-3.5 flex items-center gap-3 rounded-lg border-b border-[var(--vcp-border-subtle)] active:opacity-75 transition-opacity cursor-pointer"
                :class="{ 'bg-blue-500/[0.08]': currentModel === item.id }"
                style="height: 56px; box-sizing: border-box;"
              >
                <div
                  v-if="currentModel === item.id"
                  class="absolute left-0 top-2 bottom-2 w-[2px] bg-blue-500 rounded-r"
                ></div>

                <div class="flex-1 min-w-0 flex flex-col justify-center">
                  <div class="flex items-center gap-1.5">
                    <span
                      class="font-mono text-[13.5px] font-medium tracking-tight truncate"
                      :class="{ 'text-blue-500 font-semibold': currentModel === item.id }"
                    >
                      {{ item.id }}
                    </span>
                    <Flame
                      v-if="hotSet.has(item.id)"
                      :size="13"
                      class="text-orange-500 fill-orange-500/20 shrink-0"
                    />
                  </div>
                  <div class="flex items-center gap-2 mt-0.5 font-mono text-[11px]">
                    <span class="opacity-55 shrink-0 truncate max-w-[45%]">{{ item.owned_by }}</span>
                    <template v-if="modelStore.testResults[item.id]">
                      <span class="opacity-30 shrink-0">•</span>
                      <span class="flex items-center gap-1 min-w-0" :class="getLatencyClass(item.id)">
                        <span
                          v-if="modelStore.testResults[item.id].status === 'testing'"
                          class="w-1 h-1 rounded-full bg-blue-500 shrink-0"
                        ></span>
                        <span
                          v-else-if="modelStore.testResults[item.id].status === 'success'"
                          class="w-1 h-1 rounded-full shrink-0"
                          :class="getLatencyDotClass(item.id)"
                        ></span>
                        <span
                          v-else-if="modelStore.testResults[item.id].status === 'failed'"
                          class="w-1 h-1 rounded-full bg-red-500 shrink-0"
                        ></span>
                        <span class="truncate">{{ getTestResultText(item.id) }}</span>
                      </span>
                    </template>
                  </div>
                </div>

                <div class="flex items-center gap-1.5 shrink-0">
                  <button
                    v-if="!modelStore.testResults[item.id]"
                    type="button"
                    @click.stop="modelStore.testModel(item.id)"
                    class="p-2 opacity-45 hover:text-blue-500 hover:opacity-100 active:opacity-40 transition-opacity shrink-0"
                    title="测试延迟"
                  >
                    <Zap :size="15" />
                  </button>
                  <button
                    v-else-if="modelStore.testResults[item.id].status === 'testing'"
                    type="button"
                    class="p-2 text-blue-500 animate-spin will-change-transform shrink-0"
                    aria-label="测试中"
                  >
                    <Loader2 :size="15" />
                  </button>
                  <button
                    v-else
                    type="button"
                    @click.stop="modelStore.testModel(item.id)"
                    class="p-2 active:opacity-50 transition-opacity shrink-0"
                    :class="getLatencyClass(item.id)"
                    :title="modelStore.testResults[item.id].status === 'failed' ? modelStore.testResults[item.id].error : '重新测试'"
                  >
                    <RefreshCw :size="13" />
                  </button>

                  <button
                    type="button"
                    @click="toggleFavorite($event, item.id)"
                    class="p-2 transition-opacity active:opacity-50 shrink-0"
                    :class="favoriteSet.has(item.id) ? 'text-yellow-500' : 'opacity-30'"
                    :aria-label="favoriteSet.has(item.id) ? '取消收藏' : '收藏模型'"
                  >
                    <Star :size="18" :fill="favoriteSet.has(item.id) ? 'currentColor' : 'none'" />
                  </button>
                  <Check v-if="currentModel === item.id" :size="16" class="text-blue-500 shrink-0" />
                </div>
              </div>
            </div>
          </div>
        </div>

        <!-- 底部取消 -->
        <div class="px-4 pt-2 pb-1 shrink-0 border-t border-[var(--vcp-border-subtle)]">
          <button
            type="button"
            @click="close"
            class="w-full py-3 rounded-xl text-[14px] font-medium bg-black/[0.05] dark:bg-white/[0.06] active:opacity-70 transition-opacity"
          >
            取消
          </button>
        </div>
      </div>
    </Transition>
  </Teleport>
</template>

<style scoped>
.ms-sheet {
  contain: layout style paint;
  -webkit-tap-highlight-color: transparent;
}

.ms-fade-enter-active,
.ms-fade-leave-active {
  transition: opacity 0.2s ease;
}

.ms-fade-enter-from,
.ms-fade-leave-to {
  opacity: 0;
}

.ms-slide-enter-active,
.ms-slide-leave-active {
  transition: transform 0.26s cubic-bezier(0.16, 1, 0.3, 1);
  will-change: transform;
}

.ms-slide-enter-from,
.ms-slide-leave-to {
  transform: translate3d(0, 100%, 0);
}

.no-scrollbar {
  scrollbar-width: none;
}

.no-scrollbar::-webkit-scrollbar {
  display: none;
}

/* 🌟 Shimmer 扫光动画 🌟 */
.shimmer-bar {
  position: relative;
  overflow: hidden;
}

.shimmer-bar::after {
  position: absolute;
  top: 0;
  right: 0;
  bottom: 0;
  left: 0;
  transform: translateX(-100%);
  background-image: linear-gradient(
    90deg,
    rgba(255, 255, 255, 0) 0%,
    rgba(255, 255, 255, 0.25) 30%,
    rgba(255, 255, 255, 0.5) 60%,
    rgba(255, 255, 255, 0) 100%
  );
  animation: vcp-shimmer 1.5s infinite ease-in-out;
  content: '';
}

@media (prefers-color-scheme: dark) {
  .shimmer-bar::after {
    background-image: linear-gradient(
      90deg,
      rgba(255, 255, 255, 0) 0%,
      rgba(255, 255, 255, 0.05) 30%,
      rgba(255, 255, 255, 0.12) 60%,
      rgba(255, 255, 255, 0) 100%
    );
  }
}

@keyframes vcp-shimmer {
  100% {
    transform: translateX(100%);
  }
}
</style>
