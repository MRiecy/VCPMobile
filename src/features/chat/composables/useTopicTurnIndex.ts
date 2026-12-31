import { computed, nextTick, onScopeDispose, ref, watch, type Ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { useChatSessionStore, type ConversationKey } from "../../../core/stores/chatSessionStore";
import { useChatHistoryStore } from "../../../core/stores/chatHistoryStore";
import { useNotificationStore } from "../../../core/stores/notification";
import type { ScrollToMessageOptions } from "../../../core/composables/useChatScroll";

export interface TopicTurnIndexItem {
  msgId: string;
  turnIndex: number;
  timestamp: number;
  remoteOrdinal?: number | null;
  userPreview: string;
  replyPreview: string;
  attachmentCount: number;
}

export interface TopicTurnIndex {
  totalTurns: number;
  truncated: boolean;
  fullySynced: boolean;
  items: TopicTurnIndexItem[];
}

const ordinalSortKey = (value?: number | null): number =>
  typeof value === "number" && Number.isFinite(value) ? value : Number.MAX_SAFE_INTEGER;

export function formatTurnTime(timestamp: number, now = Date.now()): string {
  if (!Number.isFinite(timestamp) || timestamp <= 0) return "";
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) return "";
  const refDate = new Date(now);
  const pad = (n: number) => String(n).padStart(2, "0");
  const hhmm = `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  const isSameDay =
    date.getFullYear() === refDate.getFullYear()
    && date.getMonth() === refDate.getMonth()
    && date.getDate() === refDate.getDate();
  if (isSameDay) return hhmm;
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${hhmm}`;
}

export function useTopicTurnIndex(options: {
  activeViewportMessageId: Readonly<Ref<string | null>>;
  scrollToMessage: (msgId: string, scrollOptions?: ScrollToMessageOptions) => boolean;
  beginJumpGuard?: () => () => void;
}) {
  const sessionStore = useChatSessionStore();
  const historyStore = useChatHistoryStore();
  const notificationStore = useNotificationStore();

  const turns = ref<TopicTurnIndexItem[]>([]);
  const totalTurns = ref(0);
  const truncated = ref(false);
  const fullySynced = ref(true);
  const loading = ref(false);

  let fetchGeneration = 0;
  let jumpGeneration = 0;
  let disposed = false;

  const resetIndex = () => {
    fetchGeneration += 1;
    jumpGeneration += 1;
    turns.value = [];
    totalTurns.value = 0;
    truncated.value = false;
    fullySynced.value = true;
    loading.value = false;
  };

  const fetchTurnIndex = async (key: ConversationKey) => {
    const generation = ++fetchGeneration;
    loading.value = true;
    try {
      const result = await invoke<TopicTurnIndex>("get_topic_turn_index", {
        ownerType: key.ownerType,
        ownerId: key.ownerId,
        topicId: key.topicId,
      });
      if (disposed || generation !== fetchGeneration || !sessionStore.isConversationCurrent(key)) {
        return;
      }
      turns.value = result.items;
      totalTurns.value = result.totalTurns;
      truncated.value = result.truncated;
      fullySynced.value = result.fullySynced;
    } catch (error) {
      if (disposed || generation !== fetchGeneration) return;
      console.warn("[useTopicTurnIndex] Failed to fetch topic turn index:", error);
    } finally {
      if (!disposed && generation === fetchGeneration) {
        loading.value = false;
      }
    }
  };

  // 零 listen / 零双防抖：仅订阅话题轮次结构版本号（topicTurnRevision）与会话身份，纯本地窗口滑动期间 0 次 IPC。
  watch(
    [
      () => sessionStore.currentConversationKey,
      () => historyStore.ready,
      () => historyStore.topicTurnRevision,
      () => !historyStore.hasMoreHistory && !historyStore.hasEvictedNewer && !historyStore.offlineGapBefore,
    ],
    ([key, ready, turnRevision, fullLocalBounds], previous) => {
      const prevKey = previous?.[0] ?? null;
      const prevReady = previous?.[1] ?? false;
      const prevTurnRevision = previous?.[2];
      const prevFullLocalBounds = previous?.[3] ?? false;
      const conversationChanged =
        prevKey?.ownerId !== key?.ownerId
        || prevKey?.ownerType !== key?.ownerType
        || prevKey?.topicId !== key?.topicId
        || prevKey?.epoch !== key?.epoch;

      if (!key || conversationChanged) {
        resetIndex();
      }
      const promotedToFullSync = !fullySynced.value && fullLocalBounds && !prevFullLocalBounds;
      if (
        key
        && ready
        && (conversationChanged || !prevReady || turnRevision !== prevTurnRevision || promotedToFullSync)
      ) {
        void fetchTurnIndex(key);
      }
    },
    { immediate: true },
  );

  const resolveIndexByMsgId = (list: TopicTurnIndexItem[], msgId: string): number => {
    const directIdx = list.findIndex((item) => item.msgId === msgId);
    if (directIdx !== -1) return directIdx;

    const visibleMsg = historyStore.currentChatHistory.find((m) => m.id === msgId);
    if (!visibleMsg) return -1;

    // Binary search using canonical Hub sort order: (remoteOrdinal, timestamp, msgId)
    const targetOrdinal = ordinalSortKey(visibleMsg.remoteOrdinal);
    let low = 0;
    let high = list.length - 1;
    let best = -1;
    while (low <= high) {
      const mid = (low + high) >> 1;
      const item = list[mid];
      const itemOrdinal = ordinalSortKey(item.remoteOrdinal);
      const cmp =
        itemOrdinal - targetOrdinal
        || item.timestamp - visibleMsg.timestamp
        || (item.msgId < visibleMsg.id ? -1 : item.msgId > visibleMsg.id ? 1 : 0);
      if (cmp <= 0) {
        best = mid;
        low = mid + 1;
      } else {
        high = mid - 1;
      }
    }
    return best;
  };

  const activeTurnIndex = computed(() => {
    const list = turns.value;
    if (list.length === 0) return -1;

    const visibleId = options.activeViewportMessageId.value;
    if (visibleId) {
      const visibleIdx = resolveIndexByMsgId(list, visibleId);
      if (visibleIdx !== -1) return visibleIdx;
    }

    const anchorId = historyStore.activeAnchorId;
    if (anchorId) {
      const anchorIdx = resolveIndexByMsgId(list, anchorId);
      if (anchorIdx !== -1) return anchorIdx;
    }

    if (historyStore.followingLatest && !historyStore.hasEvictedNewer) {
      return list.length - 1;
    }

    return 0;
  });

  const jumpToTurn = async (turn: TopicTurnIndexItem) => {
    const key = sessionStore.currentConversationKey;
    if (!key) return;
    const generation = ++jumpGeneration;

    if (historyStore.currentChatHistory.some((msg) => msg.id === turn.msgId)) {
      if (options.scrollToMessage(turn.msgId, { behavior: "instant", block: "start", flash: true })) {
        return;
      }
    }

    const releaseJumpGuard = options.beginJumpGuard?.();
    try {
      const result = await historyStore.jumpToMessage(turn.msgId);
      if (
        disposed
        || generation !== jumpGeneration
        || !sessionStore.isConversationCurrent(key)
        || result.aborted
        || result.error
      ) {
        return;
      }
      await nextTick();
      if (disposed || generation !== jumpGeneration || !sessionStore.isConversationCurrent(key)) {
        return;
      }
      options.scrollToMessage(turn.msgId, { behavior: "instant", block: "start", flash: true });
    } catch (error) {
      if (disposed || generation !== jumpGeneration) return;
      notificationStore.addNotification({
        type: "error",
        title: "无法跳转到该轮次",
        message: error instanceof Error ? error.message : String(error),
        toastOnly: true,
      });
    } finally {
      releaseJumpGuard?.();
    }
  };

  onScopeDispose(() => {
    disposed = true;
  });

  return {
    turns,
    totalTurns,
    truncated,
    fullySynced,
    loading,
    activeTurnIndex,
    jumpToTurn,
    refresh: () => {
      const key = sessionStore.currentConversationKey;
      if (key && historyStore.ready) {
        void fetchTurnIndex(key);
      }
    },
  };
}
