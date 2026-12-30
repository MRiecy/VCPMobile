<script setup lang="ts">
import { computed, watch, ref, nextTick, onUnmounted } from "vue";
import { useRouter } from "vue-router";
import { useVirtualList } from "@vueuse/core";
import {
  useTopicStore,
  type ArchivedTopicListItem,
  type Topic,
} from "../../core/stores/topicListManager";
import { useChatSessionStore } from "../../core/stores/chatSessionStore";
import { useChatStreamStore } from "../../core/stores/chatStreamStore";
import { useLayoutStore } from "../../core/stores/layout";
import { useOverlayStore } from "../../core/stores/overlay";
import { useNotificationStore } from "../../core/stores/notification";
import { allowChatMutation, chatMutationBlockReason } from "../chat/chatMutationPolicy";
import TopicExportSheet from "./TopicExportSheet.vue";
import type { OverlayActionItem } from "../../core/types/overlay";
import {
  Archive,
  ArchiveRestore,
  ChevronRight,
  Edit3,
  Eye,
  Lock,
  LockOpen,
  CheckCircle,
  Trash2,
  Copy,
  Pin,
  PinOff,
  Download,
} from "@lucide/vue";

const emit = defineEmits<{
  (e: "select-topic"): void;
}>();

const topicListStore = useTopicStore();
const sessionStore = useChatSessionStore();
const streamStore = useChatStreamStore();
const layoutStore = useLayoutStore();
const overlayStore = useOverlayStore();
const notificationStore = useNotificationStore();
const router = useRouter();

const exportSheetOpen = ref(false);
const exportTargetTopic = ref<Topic | null>(null);
const archivedExpanded = ref(false);

type TopicListRow =
  | { kind: "section"; id: string; label: string; pinned: boolean }
  | { kind: "topic"; id: string; topic: Topic }
  | { kind: "archived-toggle"; id: string; count: number; expanded: boolean }
  | { kind: "archived-topic"; id: string; topic: ArchivedTopicListItem };

const topicRow = (topic: Topic): TopicListRow => ({
  kind: "topic",
  id: JSON.stringify([topic.ownerType, topic.ownerId, topic.id]),
  topic,
});

const archivedTopicRow = (topic: ArchivedTopicListItem): TopicListRow => ({
  kind: "archived-topic",
  id: JSON.stringify(["archived", topic.ownerType, topic.ownerId, topic.id]),
  topic,
});

const filteredArchivedTopics = computed(() => {
  const term = topicListStore.searchTerm.toLowerCase().trim();
  if (!term) return topicListStore.archivedTopics;
  return topicListStore.archivedTopics.filter((topic) =>
    topic.name.toLowerCase().includes(term) || topic.id.toLowerCase().includes(term),
  );
});

const archivedHeaderCount = computed(() => {
  const term = topicListStore.searchTerm.trim();
  return term
    ? filteredArchivedTopics.value.length
    : Math.max(topicListStore.archivedTotal, topicListStore.archivedTopics.length);
});

const currentRows = computed<TopicListRow[]>(() => {
  const { pinned, regular } = topicListStore.topicSections;
  const rows: TopicListRow[] = [];

  if (pinned.length === 0) {
    rows.push(...regular.map(topicRow));
  } else {
    rows.push(
      { kind: "section", id: "section:pinned", label: "置顶", pinned: true },
      ...pinned.map(topicRow),
    );
    if (regular.length > 0) {
      rows.push(
        {
          kind: "section",
          id: "section:regular",
          label: "其他话题",
          pinned: false,
        },
        ...regular.map(topicRow),
      );
    }
  }

  if (archivedHeaderCount.value > 0) {
    rows.push({
      kind: "archived-toggle",
      id: "section:archived-toggle",
      count: archivedHeaderCount.value,
      expanded: archivedExpanded.value,
    });
    if (archivedExpanded.value) {
      rows.push(...filteredArchivedTopics.value.map(archivedTopicRow));
    }
  }

  return rows;
});

// 虚拟列表实现
const { list, containerProps, wrapperProps, scrollTo } = useVirtualList(currentRows, {
  itemHeight: (index) => {
    const kind = currentRows.value[index]?.kind;
    if (kind === "section") return 32;
    if (kind === "archived-toggle") return 40;
    if (kind === "archived-topic") return 66;
    return 74;
  },
  overscan: 10,
});

// 拦截容器引用，用于数据变化时手动控制滚动位置
const scrollContainerRef = ref<HTMLElement | null>(null);
const bindContainerRef = (el: unknown) => {
  const htmlEl = el as HTMLElement | null;
  containerProps.ref.value = htmlEl;
  scrollContainerRef.value = htmlEl;
};

// 新建话题后自动滚动到顶部，强制虚拟列表重新计算并让用户看到新话题
watch(
  () => topicListStore.topics.length,
  async (newLen, oldLen) => {
    if (newLen > oldLen && scrollContainerRef.value) {
      await nextTick();
      scrollContainerRef.value.scrollTop = 0;
    }
  },
);

const showTopicContextMenu = (topicId: string) => {
  // 每次打开菜单时，从 store 中获取最新的 topic 状态，避免闭包捕获旧状态
  const topic = topicListStore.topics.find((t) => t.id === topicId);
  if (!topic) return;

  const itemId = topic.ownerId;
  const ownerType = topic.ownerType;

  const mutationScope = { ownerId: itemId, ownerType, topicId: topic.id };
  const menuItems: OverlayActionItem[] = [
    {
      label: "修改标题",
      icon: Edit3,
      handler: () => {
        overlayStore.openPrompt({
          title: "修改话题标题",
          initialValue: topic.name,
          placeholder: "请输入新的话题标题...",
          onConfirm: (newTitle: string) => {
            if (newTitle && newTitle.trim()) {
              topicListStore.updateTopicTitle(
                itemId,
                ownerType,
                topic.id,
                newTitle.trim(),
              );
            }
          },
        });
      },
    },
    {
      label: "复制 ID",
      icon: Copy,
      handler: async () => {
        try {
          await navigator.clipboard.writeText(topic.id);
          notificationStore.addNotification({
            type: "info",
            title: "复制成功",
            message: "话题 ID 已复制到剪贴板",
            toastOnly: true,
          });
        } catch (err) {
          console.error("Failed to copy ID:", err);
          notificationStore.addNotification({
            type: "error",
            title: "复制失败",
            message: "无法访问剪贴板",
            toastOnly: true,
          });
        }
      },
    },
    {
      label: "导出话题",
      icon: Download,
      handler: () => {
        exportTargetTopic.value = topic;
        void nextTick(() => {
          exportSheetOpen.value = true;
        });
      },
    },
  ];

  // 锁定 / 解锁（对齐桌面 deleteProtected）与未读标记（单聊与群聊均支持）
  menuItems.push(
    {
      label: topic.locked ? "解锁话题" : "锁定话题",
      icon: topic.locked ? LockOpen : Lock,
      handler: () => {
        topicListStore.toggleTopicLock(itemId, ownerType, topic.id);
      },
    },
    {
      label: topic.unread ? "标为已读" : "标为未读",
      icon: CheckCircle,
      handler: () => {
        topicListStore.setTopicUnread(
          itemId,
          ownerType,
          topic.id,
          !topic.unread,
        );
      },
    },
  );

  menuItems.push(
    {
      label: "归档话题",
      icon: Archive,
      get disabled() { return chatMutationBlockReason(mutationScope) !== null; },
      handler: async () => {
        if (!allowChatMutation(mutationScope)) return;
        await topicListStore.archiveTopic(itemId, ownerType, topic.id);
      },
    },
    {
      label: "删除话题",
      icon: Trash2,
      danger: true,
      get disabled() { return chatMutationBlockReason(mutationScope) !== null; },
      handler: async () => {
        if (!allowChatMutation(mutationScope)) return;
        const confirm1 = await overlayStore.showConfirm({
          title: "删除话题",
          message: `确定要删除话题 "${topic.name}" 吗？此操作不可逆转。`,
          isDanger: true
        });
        if (confirm1) {
          const confirm2 = await overlayStore.showConfirm({
            title: "最终确认",
            message: `【最终确认】真的要永久删除 "${topic.name}" 吗？`,
            isDanger: true
          });
          if (confirm2) {
            await topicListStore.deleteTopic(itemId, ownerType, topic.id);
          }
        }
      },
    },
  );

  const pinned = topicListStore.isTopicPinned(itemId, ownerType, topic.id);
  overlayStore.openContextMenu(menuItems, "Topic Options", {
    label: pinned ? "取消置顶" : "置顶",
    icon: pinned ? PinOff : Pin,
    selected: pinned,
    handler: () => {
      topicListStore.toggleTopicPinned(itemId, ownerType, topic.id);
    },
  });
};

const showTopicRowContextMenu = (row: TopicListRow) => {
  if (row.kind === "topic") {
    showTopicContextMenu(row.topic.id);
  } else if (row.kind === "archived-topic") {
    showArchivedTopicContextMenu(row.topic);
  }
};

const toggleArchivedSection = () => {
  archivedExpanded.value = !archivedExpanded.value;
  if (archivedExpanded.value) {
    const selected = sessionStore.currentSelectedItem;
    if (selected?.id && (selected.type === "agent" || selected.type === "group")) {
      void topicListStore.loadArchivedTopics(selected.id, selected.type).catch(() => {});
    }
  }
};

const isArchivedPreviewActive = (topic: ArchivedTopicListItem) => {
  const preview = topicListStore.archivedPreview;
  return Boolean(
    preview
    && preview.topic.id === topic.id
    && preview.topic.ownerId === topic.ownerId
    && preview.topic.ownerType === topic.ownerType,
  );
};

const isTopicGenerating = (topic: Topic) =>
  streamStore.isTopicGenerating(topic.ownerId, topic.ownerType, topic.id);

const formatArchivedDate = (ts: number) => {
  if (!ts || !Number.isFinite(ts)) return "";
  const ms = ts > 1e11 ? ts : ts * 1000;
  const date = new Date(ms);
  return `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`;
};

const openArchivedTopic = async (topic: ArchivedTopicListItem) => {
  layoutStore.setLeftDrawer(false);
  if (router.currentRoute.value.path !== "/chat") {
    await router.push("/chat");
  }
  emit("select-topic");
  await topicListStore.openArchivedPreview(topic);
};

const showArchivedTopicContextMenu = (topic: ArchivedTopicListItem) => {
  const actions: OverlayActionItem[] = [
    {
      label: "只读预览",
      icon: Eye,
      handler: () => {
        void openArchivedTopic(topic);
      },
    },
    {
      label: "取消归档",
      icon: ArchiveRestore,
      handler: async () => {
        await topicListStore.unarchiveTopic(topic);
      },
    },
    {
      label: "复制 ID",
      icon: Copy,
      handler: async () => {
        try {
          await navigator.clipboard.writeText(topic.id);
          notificationStore.addNotification({
            type: "info",
            title: "复制成功",
            message: "话题 ID 已复制到剪贴板",
            toastOnly: true,
          });
        } catch (err) {
          console.error("Failed to copy archived topic ID:", err);
        }
      },
    },
  ];
  overlayStore.openContextMenu(actions, "归档话题");
};

// 兜底同步：当聊天上下文的选中项变化时，自动重新加载对应 Agent/Group 的话题列表
watch(
  [
    () => sessionStore.currentSelectedItem?.id,
    () => sessionStore.currentSelectedItem?.type,
  ] as const,
  ([ownerId, ownerType]) => {
    archivedExpanded.value = false;
    if (ownerId && (ownerType === "agent" || ownerType === "group")) {
      void topicListStore.loadTopicList(ownerId, ownerType).catch(() => {});
    }
  },
  { immediate: true },
);

let disposed = false;
let pendingIntent: number | null = null;

const selectTopic = async (
  itemId: string,
  ownerType: "agent" | "group",
  topicId: string,
) => {
  topicListStore.closeArchivedPreview();
  const intent = sessionStore.beginNavigation();
  pendingIntent = intent;
  const isCurrent = () => !disposed && sessionStore.isNavigationCurrent(intent);
  try {
    const result = await sessionStore.selectTopicById(itemId, ownerType, topicId, intent);
    if (!isCurrent()) return;
    if (result !== "accepted") {
      sessionStore.notifyNavigationResult(result);
      return;
    }
    layoutStore.setLeftDrawer(false);
    if (router.currentRoute.value.path !== "/chat") await router.push("/chat");
    if (isCurrent()) emit("select-topic");
  } catch (error) {
    if (isCurrent()) notificationStore.addNotification({ type: 'error', title: '打开话题失败', message: String(error), toastOnly: true });
  } finally {
    if (pendingIntent === intent) pendingIntent = null;
  }
};

// 话题搜索逻辑集成
const props = defineProps<{
  searchQuery?: string;
}>();

watch(
  () => props.searchQuery,
  async (newVal) => {
    topicListStore.searchTerm = newVal || "";
    await nextTick();
    scrollTo(0);
  },
  { immediate: true }
);

onUnmounted(() => {
  disposed = true;
  if (pendingIntent !== null && sessionStore.isNavigationCurrent(pendingIntent)) sessionStore.beginNavigation();
  topicListStore.searchTerm = "";
});
</script>

<template>
  <div v-if="topicListStore.loading && topicListStore.topics.length === 0"
    class="p-8 opacity-50 flex justify-center" aria-label="正在加载话题">
    <svg class="animate-spin h-6 w-6 text-primary-text" viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <circle class="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" stroke-width="4"></circle>
      <path class="opacity-75" fill="currentColor"
        d="M4 12a8 8 0 018-8V0C5.373 0 0 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z">
      </path>
    </svg>
  </div>

  <div v-else-if="topicListStore.topics.length === 0 && archivedHeaderCount === 0"
    class="p-8 opacity-30 text-center flex flex-col items-center gap-2">
    <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
      <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"></path>
    </svg>
    <span class="text-xs">暂无话题，请先选择助手</span>
  </div>

  <div v-else :ref="bindContainerRef" :style="containerProps.style" @scroll="containerProps.onScroll" class="h-full overflow-y-auto vcp-scrollable px-4 py-4 no-rubber-band">
    <div v-bind="wrapperProps" class="flex flex-col">
      <div v-for="item in list" :key="item.data.id" :class="item.data.kind === 'topic' || item.data.kind === 'archived-topic' ? 'pb-2' : ''">
        <div v-if="item.data.kind === 'section'"
          class="h-8 flex items-center gap-2 px-1 text-[10px] font-black tracking-[0.14em] uppercase text-secondary-text"
          :aria-label="`${item.data.label}分区`">
          <Pin v-if="item.data.pinned" :size="11" class="text-[var(--highlight-text)]" />
          <span>{{ item.data.label }}</span>
          <span class="h-px flex-1 bg-black/5 dark:bg-white/10" aria-hidden="true"></span>
        </div>

        <button
          v-else-if="item.data.kind === 'archived-toggle'"
          type="button"
          data-testid="archived-topics-toggle"
          class="h-10 w-full flex items-center gap-2 px-1 pt-1 text-[10px] font-bold tracking-[0.12em] uppercase text-secondary-text hover:text-primary-text active:opacity-70 transition-opacity bg-transparent border-0 cursor-pointer select-none"
          :aria-expanded="item.data.expanded"
          @click="toggleArchivedSection"
        >
          <ChevronRight
            :size="12"
            class="shrink-0 transition-transform duration-150"
            :class="{ 'rotate-90': item.data.expanded }"
          />
          <Archive :size="11" class="shrink-0 opacity-75" />
          <span>已归档</span>
          <span class="font-mono tabular-nums opacity-80">· {{ item.data.count }}</span>
          <span class="h-px flex-1 bg-black/5 dark:bg-white/10" aria-hidden="true"></span>
        </button>

        <div
          v-else-if="item.data.kind === 'archived-topic'"
          data-testid="archived-topic-row"
          @click="openArchivedTopic(item.data.topic)"
          v-longpress="() => showTopicRowContextMenu(item.data)"
          class="h-[58px] px-3 rounded-lg border border-black/5 dark:border-white/10 border-l-2 bg-black/[0.02] dark:bg-white/[0.03] flex items-center justify-between gap-2.5 cursor-pointer opacity-75 active:opacity-100 transition-opacity select-none"
          :class="isArchivedPreviewActive(item.data.topic) ? 'border-l-primary opacity-100 bg-primary/5' : 'border-l-transparent'"
        >
          <div class="flex flex-col min-w-0 flex-1">
            <div class="flex items-center gap-1.5 min-w-0">
              <span class="text-[13px] font-semibold truncate text-primary-text">
                {{ item.data.topic.name }}
              </span>
              <span class="px-1.5 py-0.5 rounded font-mono text-[9px] font-bold bg-black/5 dark:bg-white/10 text-secondary-text shrink-0">
                归档
              </span>
            </div>
            <span class="text-[10px] font-mono tabular-nums text-secondary-text opacity-70 truncate mt-0.5">
              {{ formatArchivedDate(item.data.topic.archivedAt) }} · {{ item.data.topic.remoteMsgCount ?? item.data.topic.msgCount }} 条
            </span>
          </div>
        </div>

        <div v-else @click="
          selectTopic(
            item.data.topic.ownerId,
            item.data.topic.ownerType,
            item.data.topic.id,
          )
          " v-longpress="() => showTopicRowContextMenu(item.data)">
          <div class="relative p-3 glass-panel rounded-xl flex items-center gap-3 border shadow-sm cursor-pointer transition-[background-color,border-color,transform,box-shadow] duration-300 z-10 w-full active:scale-[0.98] origin-center"
            :class="[
              !topicListStore.archivedPreview && sessionStore.currentTopicId === item.data.topic.id
                ? 'glass-panel-active'
                : 'border-transparent hover:bg-black/5 dark:hover:bg-white/5',
              isTopicGenerating(item.data.topic) ? 'border-l-2 !border-l-blue-500' : '',
            ]">
            <!-- 未读小红点 / 计数角标 (基于桌面端主题同步) -->
            <div v-if="item.data.topic.unreadCount && item.data.topic.unreadCount > 0"
              class="absolute -top-1.5 -right-1.5 min-w-[18px] h-[18px] px-1 rounded-full border-2 border-white dark:border-gray-900 text-[9px] font-bold text-white flex items-center justify-center z-10 shadow-sm"
              style="background: linear-gradient(135deg, #ff6b6b 0%, #ee5a6f 100%)">
              {{ item.data.topic.unreadCount > 99 ? "99+" : item.data.topic.unreadCount }}
            </div>
            <div v-else-if="item.data.topic.unreadCount === -1 || item.data.topic.unread"
              class="absolute -top-1 -right-1 w-3 h-3 rounded-full border-2 border-white dark:border-gray-900 z-10 shadow-sm shrink-0"
              style="background: #ff6b6b"></div>

            <div
              class="relative w-10 h-10 rounded-xl flex items-center justify-center shrink-0 border border-black/5 dark:border-white/10"
              style="background: var(--vcp-highlight-bg-10); color: var(--highlight-text)">
              <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"></path>
              </svg>
            </div>
            <div class="flex flex-col overflow-hidden flex-1">
              <div class="flex justify-between items-center w-full gap-1.5">
                <div class="flex items-center min-w-0 flex-1 gap-1.5">
                  <span class="font-bold text-sm truncate text-primary-text">{{
                    item.data.topic.name
                    }}</span>
                  <span
                    v-if="isTopicGenerating(item.data.topic)"
                    data-testid="topic-generating-badge"
                    class="inline-flex items-center gap-1 shrink-0 px-1.5 py-0.5 rounded font-mono text-[9px] font-bold tracking-tight text-blue-600 dark:text-blue-400 bg-blue-500/10 border border-blue-500/25 leading-none"
                  >
                    <span aria-hidden="true" class="w-1.5 h-1.5 rounded-full bg-blue-500 shrink-0"></span>
                    <span>生成中</span>
                  </span>
                </div>
                <span v-if="item.data.topic.msgCount !== undefined"
                  class="text-[11px] font-bold shrink-0 px-[8px] py-[3px] rounded-[10px]" style="
                    background-color: var(--accent-bg);
                    color: var(--highlight-text);
                    font-family: 'Arial Rounded MT Bold', 'Helvetica Rounded', Arial, sans-serif;
                  ">
                  {{ item.data.topic.msgCount }}
                </span>
              </div>
              <span class="text-[9px] text-secondary-text opacity-70 truncate font-mono tracking-tighter">{{
                item.data.topic.id
                }}</span>
            </div>

            <!-- 解锁状态标签 (桌面端还原) -->
            <div v-if="!item.data.topic.locked"
              class="absolute bottom-1 right-2 flex items-center gap-[2px] bg-black/5 dark:bg-white/10 px-1 py-[1px] rounded text-[9px] text-yellow-600 dark:text-yellow-400 border border-yellow-600/20 dark:border-yellow-400/20">
              <LockOpen :size="8" />
              <span class="scale-90 font-bold uppercase tracking-tighter leading-none pt-[1px]">Unlock</span>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>

  <TopicExportSheet v-model="exportSheetOpen" :topic="exportTargetTopic" />
</template>
