<script setup lang="ts">
/**
 * GlobalSearchView.vue — 全局消息搜索页。
 *
 * 分层定位：SlidePage 页面栈成员（overlay 类型 'globalSearch'），
 * 检索层走本地 SQLite FTS5（trigram），离线可用。
 *
 * Rust 接受目标窗口后关闭搜索页，ChatView 负责定位锚点。
 */
import { computed, nextTick, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { ArrowLeft, ArrowUpDown, ChevronDown, Clock, Search, SlidersHorizontal, X } from '@lucide/vue';
import SlidePage from '../../components/ui/SlidePage.vue';
import { useOverlayStore } from '../../core/stores/overlay';
import { useChatSessionStore } from '../../core/stores/chatSessionStore';
import { useAssistantStore } from '../../core/stores/assistant';
import {
  useTopicStore,
  type ArchivedTopicListItem,
  type ArchivedTopicsResponse,
} from '../../core/stores/topicListManager';
import { useHubStore } from '../../core/stores/hubStore';
import { useNotificationStore } from '../../core/stores/notification';
import { useGlobalSearchStore } from './globalSearchStore';
import {
  ROLE_LABELS,
  SEARCH_MIN_CHARS,
  TIME_LABELS,
  type FtsSearchResultItem,
  type RoleFilter,
  type TimeFilter,
} from './types';

const props = defineProps<{
  isOpen: boolean;
  zIndex: number;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
}>();

const store = useGlobalSearchStore();
const overlayStore = useOverlayStore();
const sessionStore = useChatSessionStore();
const assistantStore = useAssistantStore();
const topicStore = useTopicStore();
const hubStore = useHubStore();
const notificationStore = useNotificationStore();

const searchInput = ref<HTMLInputElement | null>(null);
const filterOpen = ref(false);
const jumpingKey = ref<string | null>(null);
let debounceTimer: ReturnType<typeof setTimeout> | null = null;

// ---------- 生命周期 ----------
watch(
  () => props.isOpen,
  async (open) => {
    if (!open) {
      if (debounceTimer) {
        clearTimeout(debounceTimer);
        debounceTimer = null;
      }
      filterOpen.value = false;
      jumpingKey.value = null;
      store.reset();
      return;
    }
    await nextTick();
    searchInput.value?.focus();
  },
  // 组件由首开 latch 挂载时 isOpen 已为 true，必须 immediate 才能触发首开逻辑
  { immediate: true },
);

// ---------- 输入防抖（275ms，对齐日记搜索） ----------
watch(
  () => store.query,
  () => {
    if (!props.isOpen) return;
    if (debounceTimer) clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => void store.search(), 275);
  },
);

// 过滤器变更立即重搜（不走防抖）
watch(
  [
    () => store.scope,
    () => store.scopeTopicId,
    () => store.scopeOwnerId,
    () => store.scopeOwnerType,
    () => store.speakerAgentId,
    () => store.role,
    () => store.timeRange,
    () => store.customStartDate,
    () => store.customEndDate,
    () => store.sort,
  ],
  () => {
    if (!props.isOpen) return;
    void store.search();
  },
);

// ---------- 过滤器交互 ----------
const scopeLabel = computed(() => {
  if (store.scope === 'topic') return store.scopeTopicTitle || '当前话题';
  if (store.scope === 'owner') return store.scopeOwnerLabel || '指定 Agent / 群组';
  return '全部';
});

const currentTopicAvailable = computed(() => !!sessionStore.currentConversationKey);

const setScopeAll = () => {
  store.scope = 'all';
};

const setScopeCurrentTopic = () => {
  const key = sessionStore.currentConversationKey;
  if (!key) return;
  const topic = topicStore.topics.find(
    (candidate) =>
      candidate.id === key.topicId &&
      candidate.ownerId === key.ownerId &&
      candidate.ownerType === key.ownerType,
  );
  store.scope = 'topic';
  store.scopeTopicId = key.topicId;
  store.scopeTopicTitle = topic?.name ?? '当前话题';
  store.scopeOwnerId = key.ownerId;
  store.scopeOwnerType = key.ownerType;
};

const openOwnerPicker = () => {
  const actions = assistantStore.combinedItems.map((item) => ({
    label: item.name,
    selected:
      store.scope === 'owner' &&
      store.scopeOwnerId === item.id &&
      store.scopeOwnerType === item.type,
    handler: () => {
      store.scope = 'owner';
      store.scopeOwnerId = item.id;
      store.scopeOwnerType = item.type;
      store.scopeOwnerLabel = item.name;
    },
  }));
  if (actions.length === 0) return;
  overlayStore.openContextMenu(actions, '选择 Agent / 群组');
};

const speakerLabel = computed(() => {
  if (!store.speakerAgentId) return '全部 Agent';
  return assistantStore.agents.find((agent) => agent.id === store.speakerAgentId)?.name ?? '指定 Agent';
});

const setAllSpeakers = () => {
  store.speakerAgentId = null;
};

const openSpeakerPicker = () => {
  const actions = assistantStore.agents.map((agent) => ({
    label: agent.name,
    selected: store.speakerAgentId === agent.id,
    handler: () => {
      store.speakerAgentId = agent.id;
      store.role = 'assistant';
    },
  }));
  if (actions.length === 0) return;
  overlayStore.openContextMenu(actions, '选择发言 Agent');
};

const setRole = (r: RoleFilter) => {
  store.role = r;
  if (r === 'user' || r === 'system') {
    store.speakerAgentId = null;
  }
};

const setTimeRange = (t: TimeFilter) => {
  store.timeRange = t;
};

const toggleSort = () => {
  store.sort = store.sort === 'time' ? 'rank' : 'time';
  notificationStore.addNotification({
    type: 'info',
    title: '全局搜索',
    message:
      store.sort === 'rank'
        ? '已切换为按相关度排序（bm25，仅对 ≥3 字关键词生效）'
        : '已切换为按时间倒序',
    toastOnly: true,
    duration: 2000,
  });
};

/**
 * 与后端 split_trigram_terms 同规则：任一空格分隔词 ≥3 字即走 FTS，bm25 才有意义。
 * 纯短词查询后端强制时间倒序，此时 rank 模式结果与 time 完全一致，需提示用户。
 */
const queryHasLongTerm = computed(() =>
  store.query
    .trim()
    .split(/\s+/)
    .some((t) => [...t].length >= 3),
);
const rankIneffective = computed(
  () =>
    store.sort === 'rank' &&
    store.hasSearched &&
    store.query.trim().length >= SEARCH_MIN_CHARS &&
    !queryHasLongTerm.value,
);

const roleFilters: RoleFilter[] = ['all', 'user', 'assistant', 'system'];
const timeFilters: TimeFilter[] = ['all', 'today', 'week', 'month', 'custom'];

// ---------- 筛选面板（摘要条 + 展开分组） ----------
const scopeSummary = computed(() =>
  store.scope === 'all' ? '全部范围' : scopeLabel.value,
);
const timeSummary = computed(() => {
  if (store.timeRange !== 'custom') return TIME_LABELS[store.timeRange];
  if (store.customStartDate && store.customEndDate) {
    return `${store.customStartDate} 至 ${store.customEndDate}`;
  }
  if (store.customStartDate) return `${store.customStartDate} 起`;
  if (store.customEndDate) return `截至 ${store.customEndDate}`;
  return TIME_LABELS.custom;
});
const filterSummary = computed(
  () => [
    scopeSummary.value,
    ROLE_LABELS[store.role],
    ...(store.speakerAgentId ? [`发言者：${speakerLabel.value}`] : []),
    timeSummary.value,
  ].join(' · '),
);
const activeFilterCount = computed(
  () =>
    (store.scope !== 'all' ? 1 : 0) +
    (store.role !== 'all' ? 1 : 0) +
    (store.speakerAgentId ? 1 : 0) +
    (store.timeRange !== 'all' ? 1 : 0),
);

const searchSourceLabel = computed(() => {
  if (!store.hasSearched || !store.searchSource) return '';
  if (store.searchSource === 'hub') return '中枢全库';
  if (hubStore.isHubMode && hubStore.status.configured) return '仅本机缓存';
  return '';
});

// ---------- 结果渲染 ----------
interface SnippetSegment {
  text: string;
  hit: boolean;
}

/** snippet 只含 FTS5 注入的 <mark> 标记；按标记切分后用模板渲染，正文天然转义 */
const snippetSegments = (snippet: string): SnippetSegment[] => {
  return snippet
    .split(/<\/?mark>/g)
    .map((text, i) => ({ text, hit: i % 2 === 1 }))
    .filter((s) => s.text.length > 0);
};

const ownerName = (item: FtsSearchResultItem): string => {
  if (item.ownerType === 'agent') {
    return assistantStore.agents.find((a) => a.id === item.ownerId)?.name ?? '';
  }
  return assistantStore.groups.find((g) => g.id === item.ownerId)?.name ?? '';
};

const roleLabel = (role: string): string =>
  (ROLE_LABELS as Record<string, string>)[role] ?? role;

const resultSpeakerName = (item: FtsSearchResultItem): string => {
  if (item.ownerType !== 'group' || item.role !== 'assistant') return '';
  return item.speakerName?.trim() ?? '';
};

const fmtTime = (ts: number): string => {
  const d = new Date(ts);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
};

// ---------- 跳转定位闭环 ----------
const resultItemKey = (item: FtsSearchResultItem) =>
  `${item.ownerType}:${item.ownerId}:${item.topicId}:${item.msgId}`;

const findArchivedTopicForResult = async (
  item: Pick<FtsSearchResultItem, 'ownerType' | 'ownerId' | 'topicId'>,
  ownerFilter?: { ownerType: 'agent' | 'group'; ownerId: string },
): Promise<ArchivedTopicListItem | null> => {
  const targetOwnerType = ownerFilter?.ownerType ?? item.ownerType;
  const targetOwnerId = ownerFilter?.ownerId ?? item.ownerId;
  const localMatch = topicStore.archivedTopics.find(
    (candidate) =>
      candidate.ownerType === targetOwnerType
      && candidate.ownerId === targetOwnerId
      && candidate.id === item.topicId,
  );
  if (localMatch) return localMatch;

  try {
    const PAGE_LIMIT = 500;
    const MAX_SCAN_OFFSET = 2000;
    for (let offset = 0; offset < MAX_SCAN_OFFSET; ) {
      const response = await invoke<ArchivedTopicsResponse>('get_archived_topics', {
        ownerId: targetOwnerId,
        ownerType: targetOwnerType,
        limit: PAGE_LIMIT,
        offset,
      });
      const hit = response.items.find(
        (candidate) =>
          candidate.id === item.topicId
          && candidate.ownerType === targetOwnerType
          && candidate.ownerId === targetOwnerId,
      );
      if (hit) return hit;
      const fetched = response.items.length;
      if (fetched === 0 || offset + fetched >= response.total) break;
      offset += fetched;
    }
    return null;
  } catch {
    return null;
  }
};

const jumpToResult = async (item: FtsSearchResultItem) => {
  if (jumpingKey.value !== null) return;
  const key = resultItemKey(item);
  jumpingKey.value = key;
  const intent = sessionStore.beginNavigation();
  try {
    const result = await sessionStore.selectTopicById(item.ownerId, item.ownerType, item.topicId, intent, item.msgId);
    if (!sessionStore.isNavigationCurrent(intent)) return;
    if (result === 'accepted') {
      emit('close');
    } else if (result === 'missing') {
      const archivedTopic = await findArchivedTopicForResult(item, {
        ownerType: item.ownerType,
        ownerId: item.ownerId,
      });
      if (!sessionStore.isNavigationCurrent(intent)) return;
      if (archivedTopic) {
        notificationStore.addNotification({
          type: 'info',
          title: '该话题已归档',
          message: `「${archivedTopic.name}」已在桌面归档，已切换为只读预览`,
          toastOnly: true,
        });
        void topicStore.openArchivedPreview(archivedTopic, { targetMsgId: item.msgId });
        emit('close');
      } else {
        notificationStore.addNotification({
          type: 'warning',
          title: '全局搜索',
          message: '目标消息已不存在或所属话题已删除',
          toastOnly: true,
        });
      }
    } else {
      sessionStore.notifyNavigationResult(result);
    }
  } catch (e) {
    if (!sessionStore.isNavigationCurrent(intent)) return;
    console.error('[GlobalSearch] Jump failed:', e);
    notificationStore.addNotification({
      type: 'error',
      title: '全局搜索',
      message: `跳转失败: ${String(e)}`,
      toastOnly: true,
    });
  } finally {
    if (jumpingKey.value === key) {
      jumpingKey.value = null;
    }
  }
};
</script>

<template>
  <SlidePage :is-open="props.isOpen" :z-index="props.zIndex">
    <div class="gs-page">
      <!-- 顶栏 -->
      <header class="gs-header">
        <button type="button" class="gs-icon-btn" aria-label="返回" @click="emit('close')">
          <ArrowLeft :size="20" />
        </button>
        <span class="gs-title">全局搜索</span>
        <button
          type="button"
          class="gs-sort-btn"
          :aria-label="store.sort === 'time' ? '当前：时间倒序，点击切换为相关度' : '当前：相关度，点击切换为时间倒序'"
          @click="toggleSort"
        >
          <component :is="store.sort === 'time' ? Clock : ArrowUpDown" :size="14" />
          <span class="gs-sort-label">{{ store.sort === 'time' ? '时间' : '相关度' }}</span>
        </button>
      </header>

      <!-- 搜索框 -->
      <div class="gs-toolbar">
        <div class="gs-search">
          <Search :size="14" class="gs-search-icon" />
          <input
            ref="searchInput"
            v-model="store.query"
            type="search"
            class="gs-search-input"
            :placeholder="`搜索全部消息内容（至少 ${SEARCH_MIN_CHARS} 个字符）…`"
            enterkeyhint="search"
          />
          <button
            v-if="store.query"
            type="button"
            class="gs-search-clear"
            aria-label="清空搜索"
            @click="store.query = ''"
          >
            <X :size="14" />
          </button>
        </div>
      </div>

      <!-- 筛选：摘要条 + 展开分组面板（替代旧单行横滑 chips） -->
      <div class="gs-filter">
        <button
          type="button"
          class="gs-filter-toggle"
          :aria-expanded="filterOpen"
          aria-controls="gs-filter-panel"
          @click="filterOpen = !filterOpen"
        >
          <SlidersHorizontal :size="13" class="gs-filter-icon" />
          <span class="gs-filter-summary">{{ filterSummary }}</span>
          <span v-if="searchSourceLabel" data-testid="gs-source-tag" class="gs-source-tag">{{ searchSourceLabel }}</span>
          <span v-if="activeFilterCount" class="gs-filter-badge">{{ activeFilterCount }}</span>
          <ChevronDown :size="14" class="gs-filter-chevron" :class="{ open: filterOpen }" />
        </button>

        <div v-if="filterOpen" id="gs-filter-panel" class="gs-filter-panel">
          <div class="gs-filter-group">
            <span class="gs-filter-label">范围</span>
            <div class="gs-filter-row" role="group" aria-label="搜索范围">
              <button
                type="button" class="gs-chip" :class="{ active: store.scope === 'all' }"
                @click="setScopeAll"
              >全部</button>
              <button
                type="button" class="gs-chip" :class="{ active: store.scope === 'topic' }"
                :disabled="!currentTopicAvailable"
                @click="setScopeCurrentTopic"
              >当前话题</button>
              <button
                type="button" class="gs-chip gs-chip-ellipsis" :class="{ active: store.scope === 'owner' }"
                @click="openOwnerPicker"
              >{{ store.scope === 'owner' ? scopeLabel : '指定 Agent / 群组' }}</button>
            </div>
          </div>

          <div class="gs-filter-group">
            <span class="gs-filter-label">消息类型</span>
            <div class="gs-filter-row" role="group" aria-label="消息类型">
              <button
                v-for="r in roleFilters" :key="r"
                type="button" class="gs-chip" :class="{ active: store.role === r }"
                @click="setRole(r)"
              >{{ ROLE_LABELS[r] }}</button>
            </div>
          </div>

          <div class="gs-filter-group">
            <span class="gs-filter-label">发言 Agent</span>
            <div class="gs-filter-row" role="group" aria-label="发言 Agent">
              <button
                type="button" class="gs-chip" :class="{ active: !store.speakerAgentId }"
                @click="setAllSpeakers"
              >全部</button>
              <button
                type="button" class="gs-chip gs-chip-ellipsis" :class="{ active: !!store.speakerAgentId }"
                :disabled="assistantStore.agents.length === 0"
                @click="openSpeakerPicker"
              >{{ store.speakerAgentId ? speakerLabel : '指定 Agent' }}</button>
            </div>
          </div>

          <div class="gs-filter-group">
            <span class="gs-filter-label">时间</span>
            <div class="gs-filter-content">
              <div class="gs-filter-row" role="group" aria-label="时间范围">
                <button
                  v-for="t in timeFilters" :key="t"
                  type="button" class="gs-chip" :class="{ active: store.timeRange === t }"
                  @click="setTimeRange(t)"
                >{{ TIME_LABELS[t] }}</button>
              </div>
              <div v-if="store.timeRange === 'custom'" class="gs-date-range">
                <label class="gs-date-field">
                  <span>从</span>
                  <input
                    v-model="store.customStartDate"
                    type="date"
                    class="gs-date-input"
                    :max="store.customEndDate || undefined"
                    aria-label="开始日期"
                  />
                </label>
                <label class="gs-date-field">
                  <span>至</span>
                  <input
                    v-model="store.customEndDate"
                    type="date"
                    class="gs-date-input"
                    :min="store.customStartDate || undefined"
                    aria-label="结束日期"
                  />
                </label>
              </div>
            </div>
          </div>
        </div>
      </div>

      <!-- 结果主体 -->
      <div class="gs-body vcp-scrollable no-rubber-band">
        <div v-if="store.error" class="gs-state">
          <p class="gs-state-error">{{ store.error }}</p>
          <button type="button" class="gs-retry-btn" @click="store.search()">重试</button>
        </div>
        <div v-else-if="!store.canSearch" class="gs-state">
          <p>输入至少 {{ SEARCH_MIN_CHARS }} 个字符开始搜索全部消息</p>
          <p class="gs-state-hint">支持多关键词（空格分隔）、范围 / 消息类型 / 发言 Agent / 时间组合过滤</p>
        </div>
        <div v-else-if="store.searching && store.results.length === 0" class="gs-state">
          <p>正在搜索…</p>
        </div>
        <div v-else-if="store.hasSearched && store.results.length === 0" class="gs-state">
          <p>没有匹配的消息</p>
          <p class="gs-state-hint">换个关键词，或放宽范围 / 时间过滤</p>
        </div>

        <template v-else>
          <p v-if="rankIneffective" class="gs-limit-hint">
            相关度排序仅对 ≥3 字的关键词生效，当前查询已按时间倒序展示
          </p>
          <button
            v-for="item in store.results"
            :key="resultItemKey(item)"
            type="button"
            class="gs-item"
            :disabled="jumpingKey !== null"
            @click="jumpToResult(item)"
          >
            <div class="gs-item-top">
              <span class="gs-item-topic">{{ item.topicTitle }}</span>
              <span v-if="ownerName(item)" class="gs-item-owner">{{ ownerName(item) }}</span>
              <span v-if="resultSpeakerName(item)" class="gs-item-speaker">
                {{ resultSpeakerName(item) }}
              </span>
              <span class="gs-item-role">{{ roleLabel(item.role) }}</span>
              <time class="gs-item-time">{{ fmtTime(item.timestamp) }}</time>
            </div>
            <div class="gs-item-snippet">
              <template v-for="(seg, i) in snippetSegments(item.snippet)" :key="i">
                <mark v-if="seg.hit" class="gs-mark">{{ seg.text }}</mark>
                <template v-else>{{ seg.text }}</template>
              </template>
            </div>
          </button>

          <p v-if="store.loadMoreError" class="gs-limit-hint gs-state-error">
            {{ store.loadMoreError }}
          </p>
          <button
            v-if="store.limited && store.sort === 'time'"
            type="button"
            class="gs-load-more"
            :disabled="store.loadingMore"
            @click="store.loadMore()"
          >
            {{ store.loadingMore ? '加载中…' : store.loadMoreError ? '重试加载更多' : '加载更多' }}
          </button>
          <p v-if="store.limited && store.sort === 'rank'" class="gs-limit-hint">
            相关度排序仅展示前 {{ store.results.length }} 条，请缩小范围或细化关键词
          </p>
        </template>
      </div>
    </div>
  </SlidePage>
</template>

<style scoped>
/* 全局搜索页：密排线性布局，无大圆角 / 无背景模糊 / 灰度优先 */
.gs-page {
  display: flex;
  flex-direction: column;
  height: 100%;
  background: var(--primary-bg);
  color: var(--primary-text);
}

.gs-header {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: calc(var(--vcp-safe-top, 0px) + 10px) 12px 10px;
  border-bottom: 1px solid rgba(128, 128, 128, 0.15);
  flex-shrink: 0;
}

.gs-title {
  flex: 1;
  font-size: 16px;
  font-weight: 700;
  letter-spacing: -0.01em;
}

.gs-icon-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 34px;
  height: 34px;
  border-radius: 8px;
  color: var(--primary-text);
  opacity: 0.75;
  transition: opacity 0.15s ease, background 0.15s ease;
}

.gs-icon-btn:active {
  opacity: 1;
  background: rgba(128, 128, 128, 0.12);
}

.gs-icon-btn.is-active {
  opacity: 1;
  color: var(--accent-bg, #3b82f6);
}

.gs-sort-btn {
  display: flex;
  align-items: center;
  gap: 4px;
  height: 30px;
  padding: 0 10px;
  border-radius: 8px;
  border: 1px solid rgba(128, 128, 128, 0.25);
  color: var(--primary-text);
  transition: background 0.15s ease;
  flex-shrink: 0;
}

.gs-sort-btn:active {
  background: rgba(128, 128, 128, 0.12);
}

.gs-sort-label {
  font-size: 12px;
  line-height: 1;
}

.gs-toolbar {
  padding: 10px 12px 6px;
  flex-shrink: 0;
}

.gs-search {
  position: relative;
  display: flex;
  align-items: center;
}

.gs-search-icon {
  position: absolute;
  left: 10px;
  opacity: 0.5;
  pointer-events: none;
}

.gs-search-input {
  width: 100%;
  background: var(--secondary-bg);
  color: var(--primary-text);
  font-size: 14px;
  border-radius: 8px;
  padding: 9px 32px 9px 30px;
  outline: none;
  border: 1px solid rgba(128, 128, 128, 0.15);
  transition: border-color 0.15s ease;
  /* 隐藏 type=search 聚焦时的原生清除按钮，避免与自定义 X 叠加 */
  -webkit-appearance: none;
  appearance: none;
}

.gs-search-input::-webkit-search-cancel-button,
.gs-search-input::-webkit-search-decoration {
  display: none;
  -webkit-appearance: none;
}

.gs-search-input:focus {
  border-color: var(--accent-bg, #3b82f6);
}

.gs-search-clear {
  position: absolute;
  right: 8px;
  display: flex;
  align-items: center;
  padding: 4px;
  border-radius: 50%;
  color: var(--secondary-text);
  opacity: 0.7;
}

/* 筛选：摘要条常驻可见（当前过滤状态一目了然），点击展开分组面板 */
.gs-filter {
  padding: 4px 12px 8px;
  flex-shrink: 0;
}

.gs-filter-toggle {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  padding: 6px 10px;
  border-radius: 6px;
  background: var(--secondary-bg);
  color: var(--secondary-text);
  font-size: 12px;
  text-align: left;
  transition: background 0.15s ease;
}

.gs-filter-toggle:active {
  background: rgba(128, 128, 128, 0.18);
}

.gs-filter-icon {
  flex-shrink: 0;
  opacity: 0.6;
}

.gs-filter-summary {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.gs-source-tag {
  flex-shrink: 0;
  font-family: ui-monospace, monospace;
  font-size: 10px;
  color: var(--secondary-text);
  opacity: 0.65;
  padding: 1px 5px;
  border-radius: 4px;
  border: 1px solid rgba(128, 128, 128, 0.2);
}

.gs-filter-badge {
  flex-shrink: 0;
  min-width: 16px;
  height: 16px;
  padding: 0 4px;
  border-radius: 8px;
  background: var(--accent-bg, #3b82f6);
  color: #fff;
  font-size: 10px;
  line-height: 16px;
  text-align: center;
  font-family: monospace;
}

.gs-filter-chevron {
  flex-shrink: 0;
  opacity: 0.6;
  transition: transform 0.15s ease;
}

.gs-filter-chevron.open {
  transform: rotate(180deg);
}

.gs-filter-panel {
  margin-top: 6px;
  padding: 8px 10px 4px;
  border-radius: 6px;
  background: var(--secondary-bg);
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.gs-filter-group {
  display: flex;
  align-items: flex-start;
  gap: 8px;
}

.gs-filter-label {
  flex-shrink: 0;
  width: 28px;
  padding-top: 5px;
  font-size: 11px;
  color: var(--secondary-text);
  opacity: 0.7;
}

.gs-filter-row {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  min-width: 0;
}

.gs-filter-content {
  display: flex;
  flex: 1;
  min-width: 0;
  flex-direction: column;
  gap: 6px;
}

.gs-date-range {
  display: flex;
  flex-wrap: wrap;
  gap: 6px 10px;
}

.gs-date-field {
  display: flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  color: var(--secondary-text);
}

.gs-date-input {
  min-width: 124px;
  padding: 4px 6px;
  border: 1px solid rgba(128, 128, 128, 0.2);
  border-radius: 4px;
  background: var(--primary-bg);
  color: var(--primary-text);
  font-family: ui-monospace, monospace;
  font-size: 11px;
}

.gs-chip {
  flex-shrink: 0;
  font-size: 12px;
  padding: 4px 10px;
  border-radius: 6px;
  background: var(--primary-bg);
  color: var(--secondary-text);
  border: 1px solid transparent;
  transition: all 0.15s ease;
  white-space: nowrap;
}

.gs-chip.active {
  color: var(--accent-bg, #3b82f6);
  border-color: var(--accent-bg, #3b82f6);
  background: transparent;
}

.gs-chip:disabled {
  opacity: 0.35;
}

.gs-chip-ellipsis {
  max-width: 120px;
  overflow: hidden;
  text-overflow: ellipsis;
}

.gs-body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 0 12px 16px;
}

.gs-state {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  padding: 48px 24px;
  gap: 8px;
  font-size: 13px;
  color: var(--secondary-text);
  text-align: center;
}

.gs-state-hint {
  font-size: 12px;
  opacity: 0.6;
}

.gs-state-error {
  color: #ef4444;
}

.gs-retry-btn {
  margin-top: 4px;
  padding: 6px 16px;
  font-size: 13px;
  border-radius: 6px;
  background: var(--secondary-bg);
  color: var(--primary-text);
}

/* 结果项：密排线性行，左侧 2px accent bar 作为 hover/active 反馈 */
.gs-item {
  display: block;
  width: 100%;
  text-align: left;
  padding: 8px 10px;
  border-left: 2px solid transparent;
  border-bottom: 1px solid rgba(128, 128, 128, 0.1);
  transition: border-color 0.15s ease, background 0.15s ease;
}

.gs-item:active {
  border-left-color: var(--accent-bg, #3b82f6);
  background: rgba(128, 128, 128, 0.06);
}

.gs-item-top {
  display: flex;
  align-items: baseline;
  gap: 8px;
  min-width: 0;
}

.gs-item-topic {
  font-size: 13px;
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  flex-shrink: 1;
  min-width: 0;
}

.gs-item-owner {
  font-size: 11px;
  color: var(--secondary-text);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  flex-shrink: 2;
  min-width: 0;
}

.gs-item-speaker {
  font-size: 11px;
  color: var(--accent-bg, #3b82f6);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  flex-shrink: 2;
  min-width: 0;
}

.gs-item-role {
  font-size: 10px;
  color: var(--secondary-text);
  border: 1px solid rgba(128, 128, 128, 0.25);
  border-radius: 4px;
  padding: 0 4px;
  flex-shrink: 0;
}

.gs-item-time {
  margin-left: auto;
  font-family: ui-monospace, monospace;
  font-size: 11px;
  color: var(--secondary-text);
  flex-shrink: 0;
}

.gs-item-snippet {
  margin-top: 3px;
  font-size: 12px;
  line-height: 1.5;
  color: var(--secondary-text);
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
  word-break: break-all;
}

.gs-mark {
  background: transparent;
  color: var(--accent-bg, #3b82f6);
  font-weight: 600;
}

.gs-load-more {
  display: block;
  width: 100%;
  margin: 10px 0;
  padding: 8px;
  font-size: 13px;
  border-radius: 6px;
  background: var(--secondary-bg);
  color: var(--secondary-text);
}

.gs-load-more:disabled {
  opacity: 0.5;
}

.gs-limit-hint {
  padding: 10px 4px;
  font-size: 12px;
  color: var(--secondary-text);
  opacity: 0.7;
  text-align: center;
}
</style>
