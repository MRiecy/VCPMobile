<script setup lang="ts">
import { computed, onBeforeUnmount, reactive, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { isIOS } from '../../../core/utils/platform';
import {
  buildDefaultApiParamsJson,
  type HostApiCallResponse,
  type HostApiCatalogEntry,
  type HostApiDomain,
  type HostApiTier,
} from '../types';

const props = defineProps<{
  isOpen: boolean;
  active: boolean;
}>();

const emit = defineEmits<{
  copy: [text: string, title?: string];
}>();

type DomainFilter = 'all' | HostApiDomain;

const domainOptions: Array<{ id: DomainFilter; label: string }> = [
  { id: 'all', label: '全部' },
  { id: 'app', label: 'App 业务域' },
  { id: 'device', label: 'Device 设备域' },
  { id: 'android', label: 'Android 高阶接管' },
];

const entries = ref<HostApiCatalogEntry[]>([]);
const loading = ref(false);
const loadError = ref('');
const hasLoadedOnce = ref(false);
const selectedDomain = ref<DomainFilter>('all');
const keyword = ref('');
const expandedApiId = ref<string | null>(null);

const exampleMode = reactive<Record<string, 'js' | 'cli'>>({});
const tryItOpen = reactive<Record<string, boolean>>({});
const tryParamsDraft = reactive<Record<string, string>>({});
const tryParamsError = reactive<Record<string, string>>({});
const tryRunning = reactive<Record<string, boolean>>({});
const tryResult = reactive<Record<string, HostApiCallResponse | null>>({});

let catalogGeneration = 0;

const isCurrentGeneration = (gen: number) => props.isOpen && gen === catalogGeneration;

const loadCatalog = async (force = false) => {
  if (!props.isOpen) return;
  if (hasLoadedOnce.value && !force && entries.value.length > 0) return;

  const gen = ++catalogGeneration;
  loading.value = true;
  loadError.value = '';
  try {
    const raw = await invoke<HostApiCatalogEntry[]>('get_host_api_catalog');
    if (!isCurrentGeneration(gen)) return;
    entries.value = Array.isArray(raw) ? raw : [];
    hasLoadedOnce.value = true;
  } catch (e: unknown) {
    console.error('[ApiReferencePanel] Failed to load Host API catalog:', e);
    if (isCurrentGeneration(gen)) {
      loadError.value = `读取 Host API 目录失败：${String(e)}`;
    }
  } finally {
    if (isCurrentGeneration(gen)) {
      loading.value = false;
    }
  }
};

const domainCounts = computed(() => {
  const counts: Record<DomainFilter, number> = {
    all: entries.value.length,
    app: 0,
    device: 0,
    android: 0,
  };
  for (const item of entries.value) {
    if (item.domain in counts) {
      counts[item.domain] += 1;
    }
  }
  return counts;
});

const filteredEntries = computed(() => {
  const q = keyword.value.trim().toLowerCase();
  return entries.value.filter((item) => {
    if (selectedDomain.value !== 'all' && item.domain !== selectedDomain.value) {
      return false;
    }
    if (!q) return true;
    return (
      item.id.toLowerCase().includes(q) ||
      item.title.toLowerCase().includes(q) ||
      item.summary.toLowerCase().includes(q) ||
      item.category.toLowerCase().includes(q) ||
      item.permissions.some((perm) => perm.toLowerCase().includes(q))
    );
  });
});

const groupedCategories = computed(() => {
  const groups = new Map<string, HostApiCatalogEntry[]>();
  for (const entry of filteredEntries.value) {
    const cat = entry.category || entry.domain.toUpperCase();
    const bucket = groups.get(cat);
    if (bucket) {
      bucket.push(entry);
    } else {
      groups.set(cat, [entry]);
    }
  }
  return Array.from(groups.entries()).map(([category, items]) => ({
    category,
    items,
  }));
});

const tierAccentClass = (tier: HostApiTier): string => {
  if (tier === 'l2_root') return 'border-l-rose-500';
  if (tier === 'l1_system') return 'border-l-amber-500';
  return 'border-l-blue-500';
};

const tierBadgeClass = (tier: HostApiTier): string => {
  if (tier === 'l2_root') {
    return 'bg-rose-500/10 text-rose-600 dark:text-rose-400 border-rose-500/25';
  }
  if (tier === 'l1_system') {
    return 'bg-amber-500/10 text-amber-600 dark:text-amber-400 border-amber-500/25';
  }
  return 'bg-blue-500/10 text-blue-600 dark:text-blue-400 border-blue-500/25';
};

const tierShortLabel = (tier: HostApiTier): string => {
  if (tier === 'l2_root') return 'L2';
  if (tier === 'l1_system') return 'L1';
  return 'L0';
};

const platformBadgeLabel = (platforms: string[]): string => {
  const hasAndroid = platforms.includes('android');
  const hasIos = platforms.includes('ios');
  if (hasAndroid && hasIos) return '双端';
  if (hasAndroid) return 'Android';
  if (hasIos) return 'iOS';
  return platforms.join('/') || '通用';
};

const toggleExpand = (entry: HostApiCatalogEntry) => {
  if (expandedApiId.value === entry.id) {
    expandedApiId.value = null;
    return;
  }
  if (!exampleMode[entry.id]) {
    exampleMode[entry.id] = 'js';
  }
  if (tryParamsDraft[entry.id] === undefined) {
    tryParamsDraft[entry.id] = buildDefaultApiParamsJson(entry);
  }
  expandedApiId.value = entry.id;
};

const toggleTryIt = (entry: HostApiCatalogEntry) => {
  if (tryParamsDraft[entry.id] === undefined) {
    tryParamsDraft[entry.id] = buildDefaultApiParamsJson(entry);
  }
  tryItOpen[entry.id] = !tryItOpen[entry.id];
};

const resetTryParams = (entry: HostApiCatalogEntry) => {
  tryParamsDraft[entry.id] = buildDefaultApiParamsJson(entry);
  tryParamsError[entry.id] = '';
};

const formatSchemaJson = (schema: unknown): string => {
  if (schema === undefined || schema === null) return '{}';
  if (typeof schema === 'string') return schema;
  try {
    return JSON.stringify(schema, null, 2);
  } catch {
    return String(schema);
  }
};

const formatResponsePayload = (res: HostApiCallResponse): string => {
  if (res.ok) {
    return formatSchemaJson(res.data ?? null);
  }
  return formatSchemaJson(res.error ?? { code: 'execution_failed', message: 'Unknown error' });
};

const runLiveTryIt = async (entry: HostApiCatalogEntry) => {
  if (tryRunning[entry.id]) return;
  tryParamsError[entry.id] = '';

  const rawText = (tryParamsDraft[entry.id] ?? '').trim();
  let parsedParams: unknown = {};
  if (rawText) {
    try {
      parsedParams = JSON.parse(rawText);
    } catch (e: unknown) {
      tryParamsError[entry.id] =
        e instanceof Error ? `JSON 参数语法错误: ${e.message}` : 'JSON 参数语法错误';
      return;
    }
  }

  const gen = catalogGeneration;
  tryRunning[entry.id] = true;
  try {
    const response = await invoke<HostApiCallResponse>('call_host_api', {
      request: {
        method: entry.id,
        params: parsedParams,
      },
    });
    if (!isCurrentGeneration(gen)) return;
    tryResult[entry.id] = response;
  } catch (e: unknown) {
    if (!isCurrentGeneration(gen)) return;
    tryResult[entry.id] = {
      ok: false,
      error: {
        code: 'ipc_error',
        message: String(e),
      },
      durationMs: 0,
    };
  } finally {
    if (isCurrentGeneration(gen)) {
      tryRunning[entry.id] = false;
    }
  }
};

watch(
  () => [props.isOpen, props.active] as const,
  ([open, active]) => {
    if (!open) {
      catalogGeneration += 1;
      expandedApiId.value = null;
      hasLoadedOnce.value = false;
      entries.value = [];
      loadError.value = '';
      return;
    }
    if (active) {
      void loadCatalog(false);
    }
  },
  { immediate: true },
);

onBeforeUnmount(() => {
  catalogGeneration += 1;
});
</script>

<template>
  <div class="flex flex-col flex-1 min-h-0">
    <!-- Sticky Filter Header -->
    <div class="px-4 py-2.5 shrink-0 border-b border-black/5 dark:border-white/5 space-y-2">
      <!-- Domain Filter Pills -->
      <div class="flex items-center gap-1.5 overflow-x-auto scrollbar-none">
        <button
          v-for="opt in domainOptions"
          :key="opt.id"
          type="button"
          :data-api-domain="opt.id"
          class="px-2.5 py-1 rounded-md text-[11px] font-bold border shrink-0 flex items-center gap-1.5 transition-colors"
          :class="
            selectedDomain === opt.id
              ? 'bg-black/6 dark:bg-white/8 text-[var(--highlight-text)] border-[var(--highlight-text)]/30'
              : 'border-black/6 dark:border-white/6 opacity-65 hover:opacity-100'
          "
          @click="selectedDomain = opt.id"
        >
          <span>{{ opt.label }}</span>
          <span class="font-mono text-[9.5px] opacity-60">{{ domainCounts[opt.id] }}</span>
        </button>
      </div>

      <!-- Instant Monospace Search Input -->
      <div class="flex items-center gap-2">
        <div class="relative flex-1 min-w-0">
          <input
            v-model="keyword"
            data-api-search-input
            type="text"
            spellcheck="false"
            autocapitalize="off"
            placeholder="filter: android.accessibility / diary / battery..."
            class="w-full h-8.5 bg-black/5 dark:bg-white/5 border border-black/10 dark:border-white/10 rounded-lg px-3 pr-12 font-mono text-[11.5px] text-primary-text placeholder-opacity-40 focus:outline-none focus:border-[var(--highlight-text)]/50"
          />
          <button
            v-if="keyword"
            type="button"
            aria-label="清除 API 过滤词"
            class="absolute right-2.5 top-1/2 -translate-y-1/2 opacity-45 hover:opacity-85 text-[9px] font-mono uppercase font-bold"
            @click="keyword = ''"
          >
            Clear
          </button>
        </div>

        <button
          type="button"
          data-api-catalog-refresh
          :disabled="loading"
          class="h-8.5 px-2.5 shrink-0 rounded-lg border border-black/10 dark:border-white/10 bg-black/3 dark:bg-white/3 text-[10.5px] font-mono font-bold opacity-75 hover:opacity-100 transition-opacity disabled:opacity-35"
          @click="loadCatalog(true)"
        >
          {{ loading ? '...' : 'SYNC' }}
        </button>
      </div>
    </div>

    <!-- Error Alert -->
    <div
      v-if="loadError"
      role="alert"
      class="mx-4 mt-2 shrink-0 border-l-2 border-red-500 pl-2.5 py-0.5 text-[10.5px] font-mono text-red-500"
    >
      {{ loadError }}
    </div>

    <!-- Grouped Dense Linear API List -->
    <div
      class="flex-1 min-h-0 overflow-y-auto no-rubber-band px-4 py-2.5 pb-[calc(var(--vcp-safe-bottom,48px)+16px)] space-y-3.5"
    >
      <p
        v-if="loading && entries.length === 0"
        role="status"
        class="py-10 text-center text-[10.5px] font-mono opacity-45"
      >
        INDEXING HOST API CATALOG…
      </p>

      <p
        v-else-if="!loadError && groupedCategories.length === 0"
        class="py-10 text-center text-[11px] font-mono opacity-45"
      >
        {{ keyword ? 'NO MATCHING HOST API' : 'HOST API CATALOG EMPTY' }}
      </p>

      <section
        v-for="group in groupedCategories"
        :key="group.category"
        class="space-y-1.5"
      >
        <!-- Category Header -->
        <div class="flex items-center justify-between px-0.5">
          <span class="text-[10px] font-mono font-bold uppercase tracking-wider opacity-50">
            {{ group.category }}
          </span>
          <span class="text-[9.5px] font-mono opacity-40">{{ group.items.length }}</span>
        </div>

        <!-- Linear Expandable API Rows -->
        <div
          v-for="entry in group.items"
          :key="entry.id"
          :data-api-row="entry.id"
          class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 rounded-lg overflow-hidden transition-colors"
          :class="[
            tierAccentClass(entry.tier),
            expandedApiId === entry.id
              ? 'bg-black/4 dark:bg-white/4'
              : 'bg-black/2 dark:bg-white/2',
          ]"
        >
          <!-- Collapsed Row -->
          <button
            type="button"
            :data-api-toggle="entry.id"
            :aria-expanded="expandedApiId === entry.id"
            class="w-full px-3 py-2.5 flex items-center justify-between gap-2.5 text-left hover:bg-black/3 dark:hover:bg-white/3 transition-colors"
            @click="toggleExpand(entry)"
          >
            <div class="flex flex-col min-w-0 flex-1 gap-0.5">
              <span class="font-mono text-[11.5px] font-bold text-primary-text break-all leading-snug">
                {{ entry.id }}
              </span>
              <span class="text-[11px] opacity-65 truncate">
                {{ entry.title }}
              </span>
            </div>

            <div class="flex items-center gap-1.5 shrink-0">
              <span
                class="px-1.5 py-0.5 rounded text-[9px] font-mono border border-black/10 dark:border-white/10 opacity-65"
              >
                {{ platformBadgeLabel(entry.platforms) }}
              </span>
              <span
                class="px-1.5 py-0.5 rounded text-[9px] font-mono font-bold border"
                :class="tierBadgeClass(entry.tier)"
              >
                {{ tierShortLabel(entry.tier) }}
              </span>
              <svg
                aria-hidden="true"
                class="opacity-35 transition-transform duration-200 ml-0.5"
                :class="expandedApiId === entry.id ? 'rotate-180' : ''"
                width="14"
                height="14"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2.5"
              >
                <path d="m6 9 6 6 6-6" />
              </svg>
            </div>
          </button>

          <!-- Expanded API Reference Spec -->
          <div
            v-if="expandedApiId === entry.id"
            class="border-t border-black/6 dark:border-white/6 p-3 bg-black/2 dark:bg-black/25 space-y-3"
          >
            <!-- Summary & Copy ID -->
            <div class="space-y-2">
              <div class="flex items-start justify-between gap-2">
                <p class="text-[11px] leading-relaxed opacity-80 flex-1 min-w-0">
                  {{ entry.summary }}
                </p>
                <button
                  type="button"
                  class="px-2 py-0.5 rounded border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/5 font-mono text-[9.5px] opacity-70 hover:opacity-100 shrink-0"
                  @click.stop="emit('copy', entry.id, 'API 路径已复制')"
                >
                  COPY ID
                </button>
              </div>

              <!-- Required Permissions -->
              <div v-if="entry.permissions.length > 0" class="flex items-center gap-1 flex-wrap">
                <span class="text-[9px] font-mono uppercase opacity-45 mr-0.5">REQUIRED PERMS:</span>
                <span
                  v-for="perm in entry.permissions"
                  :key="perm"
                  class="px-1.5 py-0.5 rounded bg-black/5 dark:bg-white/6 border border-black/8 dark:border-white/8 font-mono text-[9.5px]"
                >
                  {{ perm }}
                </span>
              </div>

              <p
                v-if="isIOS && !entry.platforms.includes('ios')"
                class="border-l-2 border-amber-500 pl-2 text-[10px] text-amber-600 dark:text-amber-400 leading-relaxed"
              >
                此能力属于 Android 专属系统接管域；在 iOS 客户端试调将返回 <code class="font-mono">unsupported_platform</code>。
              </p>
            </div>

            <!-- Parameters Table -->
            <div class="space-y-1.5">
              <span class="text-[9.5px] font-mono uppercase font-bold opacity-50 block">
                PARAMETERS ({{ entry.params.length }})
              </span>
              <div
                v-if="entry.params.length === 0"
                class="rounded-md bg-black/3 dark:bg-white/3 border border-black/6 dark:border-white/6 px-2.5 py-1.5 font-mono text-[10px] opacity-50"
              >
                {} // 无输入参数
              </div>
              <div
                v-else
                class="rounded-md border border-black/8 dark:border-white/8 divide-y divide-black/6 dark:divide-white/6 overflow-hidden"
              >
                <div
                  v-for="param in entry.params"
                  :key="param.name"
                  class="px-2.5 py-2 bg-black/2 dark:bg-white/2 flex flex-col gap-0.5"
                >
                  <div class="flex items-baseline justify-between gap-2 flex-wrap">
                    <div class="flex items-baseline gap-1.5 min-w-0">
                      <span class="font-mono text-[11px] font-bold text-primary-text">
                        {{ param.name }}<span v-if="param.required" class="text-rose-500 ml-0.5">*</span>
                      </span>
                      <span class="font-mono text-[10px] text-blue-600 dark:text-blue-400">
                        {{ param.type }}
                      </span>
                    </div>
                    <span
                      v-if="param.defaultValue !== undefined"
                      class="font-mono text-[9.5px] opacity-45"
                    >
                      default: {{ JSON.stringify(param.defaultValue) }}
                    </span>
                    <span v-else-if="!param.required" class="font-mono text-[9px] opacity-40">
                      optional
                    </span>
                  </div>
                  <span class="text-[10.5px] opacity-65 leading-snug">
                    {{ param.description }}
                  </span>
                </div>
              </div>
            </div>

            <!-- Return Schema JSON Block -->
            <div class="space-y-1">
              <span class="text-[9.5px] font-mono uppercase font-bold opacity-50 block">
                RETURNS SCHEMA
              </span>
              <div class="rounded-md bg-black/4 dark:bg-black/40 border border-black/8 dark:border-white/8 p-2.5 overflow-x-auto">
                <pre class="font-mono text-[10px] leading-relaxed opacity-85 whitespace-pre-wrap break-all">{{ formatSchemaJson(entry.returnsSchema) }}</pre>
              </div>
            </div>

            <!-- Dual-Mode Invocation Example Switcher (JS SDK / CLI) -->
            <div class="space-y-1.5">
              <div class="flex items-center justify-between gap-2">
                <div class="flex items-center gap-1">
                  <button
                    type="button"
                    :data-api-example-js="entry.id"
                    class="px-2 py-0.5 rounded text-[10px] font-mono font-bold border transition-colors"
                    :class="
                      (exampleMode[entry.id] || 'js') === 'js'
                        ? 'bg-blue-500/12 text-blue-600 dark:text-blue-400 border-blue-500/30'
                        : 'border-transparent opacity-55 hover:opacity-90'
                    "
                    @click.stop="exampleMode[entry.id] = 'js'"
                  >
                    JS 插件 SDK
                  </button>
                  <button
                    type="button"
                    :data-api-example-cli="entry.id"
                    class="px-2 py-0.5 rounded text-[10px] font-mono font-bold border transition-colors"
                    :class="
                      exampleMode[entry.id] === 'cli'
                        ? 'bg-blue-500/12 text-blue-600 dark:text-blue-400 border-blue-500/30'
                        : 'border-transparent opacity-55 hover:opacity-90'
                    "
                    @click.stop="exampleMode[entry.id] = 'cli'"
                  >
                    CLI 终端命令
                  </button>
                </div>

                <button
                  type="button"
                  class="px-2 py-0.5 rounded border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/5 font-mono text-[9.5px] opacity-75 hover:opacity-100"
                  @click.stop="
                    emit(
                      'copy',
                      (exampleMode[entry.id] || 'js') === 'js' ? entry.jsExample : entry.cliExample,
                      '调用示例已复制',
                    )
                  "
                >
                  COPY
                </button>
              </div>

              <div class="rounded-md bg-black/5 dark:bg-black/45 border border-black/8 dark:border-white/8 p-2.5 overflow-x-auto">
                <pre
                  class="font-mono text-[10.5px] leading-relaxed select-text whitespace-pre-wrap break-all"
                >{{ (exampleMode[entry.id] || 'js') === 'js' ? entry.jsExample : entry.cliExample }}</pre>
              </div>
            </div>

            <!-- Live API Try-It Console -->
            <div class="border-t border-black/6 dark:border-white/6 pt-2.5 space-y-2">
              <div class="flex items-center justify-between">
                <button
                  type="button"
                  :data-api-try-toggle="entry.id"
                  class="flex items-center gap-1.5 text-[10.5px] font-mono font-bold text-[var(--highlight-text)]"
                  @click.stop="toggleTryIt(entry)"
                >
                  <span>{{ tryItOpen[entry.id] ? '▾' : '▸' }}</span>
                  <span>实机在线试调 // LIVE TRY-IT</span>
                </button>

                <button
                  v-if="tryItOpen[entry.id]"
                  type="button"
                  class="text-[9.5px] font-mono opacity-55 hover:opacity-100"
                  @click.stop="resetTryParams(entry)"
                >
                  重置参数
                </button>
              </div>

              <div v-if="tryItOpen[entry.id]" class="space-y-2">
                <textarea
                  v-model="tryParamsDraft[entry.id]"
                  :data-api-try-params="entry.id"
                  rows="3"
                  spellcheck="false"
                  autocapitalize="off"
                  class="w-full rounded-md bg-black/5 dark:bg-black/40 border border-black/10 dark:border-white/10 p-2.5 font-mono text-[10.5px] leading-relaxed text-primary-text focus:outline-none focus:border-[var(--highlight-text)]/50 resize-y"
                />

                <p v-if="tryParamsError[entry.id]" class="text-[10px] font-mono text-red-500">
                  {{ tryParamsError[entry.id] }}
                </p>

                <div class="flex items-center justify-between gap-2">
                  <div class="flex items-center gap-1.5 min-w-0">
                    <template v-if="tryResult[entry.id]">
                      <span
                        class="px-1.5 py-0.5 rounded font-mono text-[9.5px] font-bold border"
                        :class="
                          tryResult[entry.id]?.ok
                            ? 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400 border-emerald-500/30'
                            : 'bg-rose-500/12 text-rose-600 dark:text-rose-400 border-rose-500/30'
                        "
                      >
                        {{
                          tryResult[entry.id]?.ok
                            ? 'OK'
                            : `ERR · ${tryResult[entry.id]?.error?.code || 'failed'}`
                        }}
                      </span>
                      <span class="font-mono text-[10px] opacity-60">
                        {{ tryResult[entry.id]?.durationMs ?? 0 }}ms
                      </span>
                    </template>
                  </div>

                  <button
                    type="button"
                    :data-api-try-run="entry.id"
                    :disabled="tryRunning[entry.id]"
                    class="px-3 py-1.5 rounded-md text-white text-[11px] font-bold transition-opacity disabled:opacity-40"
                    style="background-color: var(--highlight-text)"
                    @click.stop="runLiveTryIt(entry)"
                  >
                    {{ tryRunning[entry.id] ? '调用中...' : '试调 API' }}
                  </button>
                </div>

                <!-- Response Output -->
                <div
                  v-if="tryResult[entry.id]"
                  class="relative rounded-md bg-black/5 dark:bg-black/45 border border-black/8 dark:border-white/8 p-2.5"
                >
                  <button
                    type="button"
                    class="absolute top-2 right-2 px-1.5 py-0.5 rounded bg-black/8 dark:bg-white/10 font-mono text-[9px] opacity-70 hover:opacity-100"
                    @click.stop="
                      emit(
                        'copy',
                        formatResponsePayload(tryResult[entry.id]!),
                        'API 试调响应已复制',
                      )
                    "
                  >
                    COPY
                  </button>
                  <pre
                    class="font-mono text-[10px] leading-relaxed whitespace-pre-wrap break-all pr-10"
                    :class="tryResult[entry.id]?.ok ? 'text-primary-text/90' : 'text-rose-500'"
                  >{{ formatResponsePayload(tryResult[entry.id]!) }}</pre>
                </div>
              </div>
            </div>
          </div>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped>
.scrollbar-none::-webkit-scrollbar {
  display: none;
}
.scrollbar-none {
  scrollbar-width: none;
  -ms-overflow-style: none;
}
</style>
