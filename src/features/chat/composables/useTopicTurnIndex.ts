import { computed, onScopeDispose, ref, watch, type Ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { useChatSessionStore, type ConversationKey } from "../../../core/stores/chatSessionStore";
import { useChatHistoryStore } from "../../../core/stores/chatHistoryStore";
import { useTopicStore } from "../../../core/stores/topicListManager";
import { useNotificationStore } from "../../../core/stores/notification";
import { scrollToMessageById } from "../../../core/utils/scrollToMessage";

export interface TopicTurnIndexItem {
  msgId: string;
  turnIndex: number;
  timestamp: number;
  userPreview: string;
  replyPreview: string;
  attachmentCount: number;
}

export interface TopicTurnIndex {
  totalTurns: number;
  truncated: boolean;
  items: TopicTurnIndexItem[];
}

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
}) {
  const sessionStore = useChatSessionStore();
  const historyStore = useChatHistoryStore();
  const topicStore = useTopicStore();
  const notificationStore = useNotificationStore();

  const turns = ref<TopicTurnIndexItem[]>([]);
  const totalTurns = ref(0);
  const truncated = ref(false);
  const loading = ref(false);

  let fetchGeneration = 0;
  let refreshTimer: number | null = null;
  let disposed = false;

  const clearRefreshTimer = () => {
    if (refreshTimer !== null) {
      window.clearTimeout(refreshTimer);
      refreshTimer = null;
    }
  };

  const resetIndex = () => {
    fetchGeneration += 1;
    clearRefreshTimer();
    turns.value = [];
    totalTurns.value = 0;
    truncated.value = false;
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
    } catch (error) {
      if (disposed || generation !== fetchGeneration) return;
      console.warn("[useTopicTurnIndex] Failed to fetch topic turn index:", error);
    } finally {
      if (!disposed && generation === fetchGeneration) {
        loading.value = false;
      }
    }
  };

  const scheduleRefresh = (key: ConversationKey) => {
    clearRefreshTimer();
    refreshTimer = window.setTimeout(() => {
      refreshTimer = null;
      if (!disposed && historyStore.ready && sessionStore.isConversationCurrent(key)) {
        void fetchTurnIndex(key);
      }
    }, 250);
  };

  watch(
    [() => sessionStore.currentConversationKey, () => historyStore.ready],
    ([key, ready], previous) => {
      const prevKey = previous?.[0] ?? null;
      const conversationChanged =
        prevKey?.ownerId !== key?.ownerId
        || prevKey?.ownerType !== key?.ownerType
        || prevKey?.topicId !== key?.topicId
        || prevKey?.epoch !== key?.epoch;

      if (!key || conversationChanged) {
        resetIndex();
      }
      if (key && ready) {
        void fetchTurnIndex(key);
      }
    },
    { immediate: true },
  );

  watch(
    [
      () => sessionStore.currentTopic?.msgCount,
      () => sessionStore.currentTopic?.updatedAt,
      () => historyStore.currentChatHistory.length,
    ],
    () => {
      const key = sessionStore.currentConversationKey;
      if (!key || !historyStore.ready) return;
      scheduleRefresh(key);
    },
  );

  const activeTurnIndex = computed(() => {
    const list = turns.value;
    if (list.length === 0) return -1;

    const visibleId = options.activeViewportMessageId.value;
    if (visibleId) {
      const directIdx = list.findIndex((item) => item.msgId === visibleId);
      if (directIdx !== -1) return directIdx;

      const visibleMsg = historyStore.currentChatHistory.find((m) => m.id === visibleId);
      if (visibleMsg) {
        // Binary search for the last turn with timestamp <= visibleMsg.timestamp
        let low = 0;
        let high = list.length - 1;
        let best = -1;
        while (low <= high) {
          const mid = (low + high) >> 1;
          const item = list[mid];
          if (
            item.timestamp < visibleMsg.timestamp
            || (item.timestamp === visibleMsg.timestamp && item.msgId <= visibleMsg.id)
          ) {
            best = mid;
            low = mid + 1;
          } else {
            high = mid - 1;
          }
        }
        if (best !== -1) return best;
        return 0;
      }
    }

    if (historyStore.followingLatest && !historyStore.hasEvictedNewer) {
      return list.length - 1;
    }
    return 0;
  });

  const jumpToTurn = async (turn: TopicTurnIndexItem) => {
    const key = sessionStore.currentConversationKey;
    if (!key) return;

    if (historyStore.currentChatHistory.some((msg) => msg.id === turn.msgId)) {
      if (scrollToMessageById(turn.msgId, { behavior: "smooth", flash: true })) {
        return;
      }
    }

    const intent = sessionStore.beginNavigation();
    try {
      const result = await sessionStore.selectTopicById(
        key.ownerId,
        key.ownerType,
        key.topicId,
        intent,
        turn.msgId,
      );
      if (sessionStore.isNavigationCurrent(intent)) {
        sessionStore.notifyNavigationResult(result);
        if (result === "accepted") {
          topicStore.markTopicAsRead(key.ownerId, key.ownerType, key.topicId);
        }
      }
    } catch (error) {
      if (sessionStore.isNavigationCurrent(intent)) {
        notificationStore.addNotification({
          type: "error",
          title: "无法跳转到该轮次",
          message: error instanceof Error ? error.message : String(error),
          toastOnly: true,
        });
      }
    }
  };

  onScopeDispose(() => {
    disposed = true;
    clearRefreshTimer();
  });

  return {
    turns,
    totalTurns,
    truncated,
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
