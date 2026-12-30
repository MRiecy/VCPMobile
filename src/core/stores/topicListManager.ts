import { defineStore } from "pinia";
import { ref, computed } from "vue";
import { invoke, Channel } from "@tauri-apps/api/core";
import {
  useChatSessionStore,
  type ConversationOwnerType,
} from "./chatSessionStore";
import { useAssistantStore } from "./assistant";
import type { TopicDto } from "../types/assistant";
import type { ChatMessage } from "../types/chat";
import { parseLocalPreferenceObject } from "../preferences/localPreference";

import { useNotificationStore } from "./notification";
import { allowChatMutation, notifyCallDeletionBlocked } from "../../features/chat/chatMutationPolicy";

export type TopicSortMode = "created" | "updated";
export type Topic = TopicDto & { updatedAt: number };

export interface ArchivedTopicListItem {
  id: string;
  name: string;
  ownerId: string;
  ownerType: ConversationOwnerType;
  createdAt: number;
  archivedAt: number;
  updatedAt: number;
  msgCount: number;
  remoteMsgCount?: number | null;
  locked: boolean;
}

export interface ArchivedTopicsResponse {
  items: ArchivedTopicListItem[];
  total: number;
  source: "hub_merged" | "local";
}

export interface ArchivedTopicMessagesResponse {
  remoteMsgCount: number;
  rangeStart?: number | null;
  rangeEnd?: number | null;
  hasMoreOlder: boolean;
  messages: ChatMessage[];
  source: "hub" | "local";
}

export interface ArchivedTopicPreviewState {
  topic: ArchivedTopicListItem;
  messages: ChatMessage[];
  hasMoreOlder: boolean;
  rangeStart: number | null;
  loading: boolean;
  loadingOlder: boolean;
  error: string | null;
  source: "hub" | "local";
}

interface ArchiveTopicResultDto {
  archivedAt: number;
  replacement?: TopicDto | null;
}

const normalizeSortMode = (value: unknown): TopicSortMode =>
  value === "updated" ? "updated" : "created";

const normalizeTopicTimestamp = (
  value: number | null | undefined,
  fallback: number,
) => (
  typeof value === "number" && Number.isFinite(value) && value > 0
    ? value
    : fallback
);

interface TopicUnreadMutationDto {
  unreadCount: number;
  updatedAt: number | null;
}

const topicPreferenceKey = (
  ownerId: string,
  ownerType: string,
  topicId: string,
) => JSON.stringify([ownerType, ownerId, topicId]);

const parseTopicPreferenceKey = (
  key: string,
): [string, string, string] | null => {
  try {
    const parsed: unknown = JSON.parse(key);
    if (
      Array.isArray(parsed) &&
      parsed.length === 3 &&
      parsed.every((part) => typeof part === "string")
    ) {
      return parsed as [string, string, string];
    }
  } catch {
    // 损坏的本地展示偏好由下一次成功列表加载清理。
  }
  return null;
};

/**
 * 话题列表管理 Store
 */
export const useTopicStore = defineStore("topic", () => {
  const sessionStore = useChatSessionStore();
  const assistantStore = useAssistantStore();
  const notificationStore = useNotificationStore();

  // --- 状态 (State) ---
  const topics = ref<Topic[]>([]);
  const loading = ref(false);
  const archivedTopics = ref<ArchivedTopicListItem[]>([]);
  const archivedTotal = ref(0);
  const archivedLoading = ref(false);
  const archivedSource = ref<"hub_merged" | "local">("local");
  const archivedPreview = ref<ArchivedTopicPreviewState | null>(null);
  const searchTerm = ref("");
  const sortMode = ref<TopicSortMode>("created");
  const pinnedTopicKeys = ref<string[]>([]);
  const currentAgentId = ref<string | null>(null);
  const currentOwnerType = ref<string | null>(null);
  let loadGeneration = 0;
  let archivedLoadGeneration = 0;
  let archivedPreviewGeneration = 0;
  let activeLoadKey: string | null = null;
  let activeLoadPromise: Promise<void> | null = null;
  let unreadMutationTail: Promise<void> = Promise.resolve();

  const ownerKey = (
    ownerId: string,
    ownerType: string,
    topicSortMode: TopicSortMode,
  ) => `${ownerType}:${ownerId}:${topicSortMode}`;
  const isCurrentOwner = (ownerId: string, ownerType: string) =>
    currentAgentId.value === ownerId && currentOwnerType.value === ownerType;
  const effectiveSortMode = computed<TopicSortMode>(() =>
    normalizeSortMode(sortMode.value),
  );
  const validPinnedKeys = () =>
    Array.isArray(pinnedTopicKeys.value)
      ? pinnedTopicKeys.value.filter((key) => typeof key === "string")
      : [];
  const pinnedKeySet = computed(
    () => new Set(validPinnedKeys()),
  );
  const isTopicPinned = (
    ownerId: string,
    ownerType: string,
    topicId: string,
  ) => pinnedKeySet.value.has(topicPreferenceKey(ownerId, ownerType, topicId));
  const enqueueUnreadMutation = <T>(operation: () => Promise<T>): Promise<T> => {
    const queued = unreadMutationTail.catch(() => undefined).then(operation);
    unreadMutationTail = queued.then(
      () => undefined,
      () => undefined,
    );
    return queued;
  };

  // --- 事件监听 (Event Listeners) ---
  // 注意：topic-index-updated 事件当前在 Rust 侧未被 emit，已移除死代码

  /**
   * 使所有话题列表缓存失效
   * 同步完成后调用，确保下次切到任意 Agent/Group 时重新加载最新话题
   */
  const invalidateAllTopicCaches = () => {
    // 使所有在途 Channel 失去提交资格；它们可以自然结束，但不能再污染新列表。
    loadGeneration += 1;
    archivedLoadGeneration += 1;
    archivedPreviewGeneration += 1;
    activeLoadKey = null;
    activeLoadPromise = null;
    loading.value = false;
    topics.value = [];
    archivedLoading.value = false;
    archivedTopics.value = [];
    archivedTotal.value = 0;
    archivedPreview.value = null;
    // 当前 owner 身份保留，由调用方显式 reload，避免依赖不会再次触发的 selection watch。
    console.log("[TopicStore] All topic caches invalidated");
  };

  // --- 计算属性 (Getters) ---

  /**
   * 过滤后的搜索列表 (支持标题和日期搜索)
   */
  const filteredTopics = computed(() => {
    const term = searchTerm.value.toLowerCase().trim();
    if (!term) return topics.value;

    return topics.value.filter((topic) => {
      // 标题匹配
      const nameMatch = topic.name.toLowerCase().includes(term);

      // 日期匹配 (格式化后搜索)
      let dateMatch = false;
      const createdAt = topic.createdAt;
      if (createdAt) {
        // Rust 返回的是毫秒级时间戳 (i64) 或秒级
        const date = new Date(createdAt > 1e11 ? createdAt : createdAt * 1000);
        const fullDateStr = `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")} ${String(date.getHours()).padStart(2, "0")}:${String(date.getMinutes()).padStart(2, "0")}`;
        const shortDateStr = `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`;
        dateMatch =
          fullDateStr.toLowerCase().includes(term) ||
          shortDateStr.toLowerCase().includes(term);
      }

      return nameMatch || dateMatch;
    });
  });

  const compareDescending = (left: number, right: number) => {
    if (left === right) return 0;
    return left > right ? -1 : 1;
  };

  const compareTopics = (
    left: Topic,
    right: Topic,
    topicSortMode: TopicSortMode = effectiveSortMode.value,
  ) => {
    if (topicSortMode === "updated") {
      const updatedComparison = compareDescending(
        left.updatedAt,
        right.updatedAt,
      );
      if (updatedComparison !== 0) return updatedComparison;
    }

    const createdComparison = compareDescending(left.createdAt, right.createdAt);
    if (createdComparison !== 0) return createdComparison;
    if (left.id === right.id) return 0;
    return left.id > right.id ? -1 : 1;
  };

  const orderTopics = (
    items: Topic[],
    topicSortMode: TopicSortMode = effectiveSortMode.value,
  ) => [...items].sort(
    (left, right) => compareTopics(left, right, topicSortMode),
  );

  const reorderTopics = () => {
    topics.value = orderTopics(topics.value);
  };

  const topicSections = computed(() => {
    const pinned: Topic[] = [];
    const regular: Topic[] = [];

    for (const topic of filteredTopics.value) {
      const target = isTopicPinned(topic.ownerId, topic.ownerType, topic.id)
        ? pinned
        : regular;
      target.push(topic);
    }

    return { pinned, regular };
  });

  const toggleTopicPinned = (
    ownerId: string,
    ownerType: string,
    topicId: string,
  ) => {
    const key = topicPreferenceKey(ownerId, ownerType, topicId);
    if (pinnedKeySet.value.has(key)) {
      pinnedTopicKeys.value = validPinnedKeys().filter(
        (candidate) => candidate !== key,
      );
      return false;
    }

    pinnedTopicKeys.value = [...validPinnedKeys(), key];
    return true;
  };

  const removePinnedTopic = (
    ownerId: string,
    ownerType: string,
    topicId: string,
  ) => {
    const key = topicPreferenceKey(ownerId, ownerType, topicId);
    if (!pinnedKeySet.value.has(key)) return;
    pinnedTopicKeys.value = validPinnedKeys().filter(
      (candidate) => candidate !== key,
    );
  };

  const pruneMissingPinsForOwner = (
    ownerId: string,
    ownerType: string,
    liveTopicIds: Set<string>,
  ) => {
    pinnedTopicKeys.value = validPinnedKeys().filter((key) => {
      const identity = parseTopicPreferenceKey(key);
      if (!identity) return false;
      const [savedOwnerType, savedOwnerId, savedTopicId] = identity;
      if (savedOwnerType !== ownerType || savedOwnerId !== ownerId) return true;
      return liveTopicIds.has(savedTopicId);
    });
  };

  const setTopicUpdatedAt = (
    ownerId: string,
    ownerType: string,
    topicId: string,
    updatedAt: number,
  ) => {
    if (!isCurrentOwner(ownerId, ownerType)) return;
    const index = topics.value.findIndex((topic) => topic.id === topicId);
    if (index === -1) return;
    const nextUpdatedAt = normalizeTopicTimestamp(
      updatedAt,
      topics.value[index].updatedAt,
    );
    if (nextUpdatedAt === topics.value[index].updatedAt) return;
    topics.value[index] = {
      ...topics.value[index],
      updatedAt: nextUpdatedAt,
    };
    reorderTopics();
  };

  // --- 核心 Action (Actions) ---

  /**
   * 加载话题列表
   * @param ownerId Agent ID or Group ID
   * @param ownerType "agent" or "group"
   */
  const loadTopicList = (
    ownerId: string,
    owner_type: ConversationOwnerType,
  ): Promise<void> => {
    if (!ownerId) return Promise.resolve();

    const requestedSortMode = effectiveSortMode.value;
    const key = ownerKey(ownerId, owner_type, requestedSortMode);
    if (activeLoadKey === key && activeLoadPromise) {
      return activeLoadPromise;
    }

    const ownerChanged = !isCurrentOwner(ownerId, owner_type);
    const generation = ++loadGeneration;
    currentAgentId.value = ownerId;
    currentOwnerType.value = owner_type;
    console.log(`[TopicStore] Loading topics for ${owner_type}: ${ownerId}`);
    loading.value = true;
    topics.value = [];
    if (ownerChanged) {
      archivedTopics.value = [];
      archivedTotal.value = 0;
    }
    void loadArchivedTopics(ownerId, owner_type).catch(() => {});

    const requestTopics = new Map<string, Topic>();
    // The IIFE can reach finally before its first await if Channel/IPC setup throws.
    let request!: Promise<void>;
    // eslint-disable-next-line prefer-const
    request = (async () => {
      try {
      // 1. 创建 Channel 用于接收流式数据
      const channel = new Channel<TopicDto[]>();

      channel.onmessage = (chunk) => {
        // owner + generation 双重校验覆盖同 owner 重入和 A -> B -> A。
        if (generation !== loadGeneration || !isCurrentOwner(ownerId, owner_type)) return;

        const mappedChunk: Topic[] = chunk.map((t) => ({
          ...t,
          ownerId: ownerId,
          ownerType: owner_type,
          name: t.name || t.id,
          updatedAt: normalizeTopicTimestamp(t.updatedAt, t.createdAt),
          unreadCount: t.unreadCount ?? 0,
          msgCount: t.msgCount ?? 0,
        }));

        for (const topic of mappedChunk) {
          requestTopics.set(topic.id, topic);
        }
        topics.value = [...requestTopics.values()];
      };

      // 调用 Rust 命令开始流式获取
      await invoke("get_topics_streamed", { 
        ownerId, 
        ownerType: owner_type,
        sortMode: requestedSortMode,
        onChunk: channel 
      });

      if (generation === loadGeneration && isCurrentOwner(ownerId, owner_type)) {
        pruneMissingPinsForOwner(
          ownerId,
          owner_type,
          new Set(requestTopics.keys()),
        );
      }

      console.log(
        `[TopicStore] Topic list streaming completed for ${ownerId}`,
      );
      } catch (e) {
        if (generation === loadGeneration) {
          console.error("[TopicStore] Failed to load topics:", e);
          notificationStore.addNotification({
            type: "error",
            title: "话题加载失败",
            message: "暂时无法读取话题列表，请稍后重试",
            toastOnly: true,
          });
        }
        throw e;
      } finally {
        if (generation === loadGeneration) {
          loading.value = false;
        }
        if (activeLoadPromise === request) {
          activeLoadKey = null;
          activeLoadPromise = null;
        }
      }
    })();

    activeLoadKey = key;
    activeLoadPromise = request;
    return request;
  };

  const setSortMode = (mode: TopicSortMode) => {
    const normalizedMode = normalizeSortMode(mode);
    const changed = normalizedMode !== effectiveSortMode.value;
    sortMode.value = normalizedMode;
    reorderTopics();

    if (
      changed &&
      loading.value &&
      currentAgentId.value &&
      (currentOwnerType.value === "agent" || currentOwnerType.value === "group")
    ) {
      void loadTopicList(
        currentAgentId.value,
        currentOwnerType.value,
      ).catch(() => {});
    }
  };

  /**
   * 加载当前智能体/群组的归档话题目录（按需拉取元数据，不入库消息）
   */
  const loadArchivedTopics = async (
    ownerId: string,
    ownerType: ConversationOwnerType,
  ): Promise<void> => {
    if (!ownerId) return;
    const generation = ++archivedLoadGeneration;
    archivedLoading.value = true;
    try {
      const response = await invoke<ArchivedTopicsResponse>("get_archived_topics", {
        ownerId,
        ownerType,
        limit: 200,
        offset: 0,
      });
      if (generation !== archivedLoadGeneration || !isCurrentOwner(ownerId, ownerType)) return;
      archivedTopics.value = Array.isArray(response.items) ? response.items : [];
      archivedTotal.value = typeof response.total === "number" ? response.total : archivedTopics.value.length;
      archivedSource.value = response.source === "hub_merged" ? "hub_merged" : "local";
    } catch (error) {
      if (generation === archivedLoadGeneration) {
        console.warn("[TopicStore] Failed to load archived topics:", error);
      }
    } finally {
      if (generation === archivedLoadGeneration) {
        archivedLoading.value = false;
      }
    }
  };

  /**
   * 归档话题（写本地 + Outbox 同步桌面；若为最后一个活跃话题则自动切到替代话题）
   */
  const archiveTopic = async (
    ownerId: string,
    ownerType: ConversationOwnerType,
    topicId: string,
  ) => {
    if (!allowChatMutation({ ownerId, ownerType, topicId })) return;
    const key = sessionStore.currentConversationKey;
    const navigation =
      key?.ownerId === ownerId && key.ownerType === ownerType && key.topicId === topicId
        ? sessionStore.beginNavigation()
        : null;
    try {
      const result = await invoke<ArchiveTopicResultDto>("archive_topic", {
        ownerId,
        ownerType,
        topicId,
      });
      const replacement: Topic | null = result.replacement
        ? {
            ...result.replacement,
            ownerId,
            ownerType,
            updatedAt: normalizeTopicTimestamp(
              result.replacement.updatedAt,
              result.replacement.createdAt,
            ),
          }
        : null;
      removePinnedTopic(ownerId, ownerType, topicId);

      if (isCurrentOwner(ownerId, ownerType)) {
        const remaining = topics.value.filter((topic) => topic.id !== topicId);
        topics.value = orderTopics(
          replacement ? [replacement, ...remaining] : remaining,
        );
        void loadArchivedTopics(ownerId, ownerType).catch(() => {});
      }
      await enqueueUnreadMutation(() => assistantStore.refreshUnreadCounts());

      notificationStore.addNotification({
        type: "success",
        title: "话题已归档",
        message: "可在话题列表底部「已归档」区只读查看或随时恢复",
        toastOnly: true,
      });

      if (navigation !== null && sessionStore.isNavigationCurrent(navigation)) {
        const fallbackTarget = replacement
          ?? (isCurrentOwner(ownerId, ownerType) ? topics.value[0] ?? null : null);
        if (fallbackTarget) {
          try {
            const navResult = await sessionStore.selectTopicById(
              ownerId,
              ownerType,
              fallbackTarget.id,
              navigation,
            );
            sessionStore.notifyNavigationResult(navResult);
          } catch (error) {
            if (sessionStore.isNavigationCurrent(navigation)) {
              notificationStore.addNotification({
                type: "error",
                title: "切换活跃话题失败",
                message: String(error),
                toastOnly: true,
              });
            }
          }
        }
      }
    } catch (error) {
      if (notifyCallDeletionBlocked(error)) return;
      console.error("[TopicStore] Failed to archive topic:", error);
      notificationStore.addNotification({
        type: "error",
        title: "归档话题失败",
        message: error instanceof Error ? error.message : String(error),
        toastOnly: true,
        duration: 5000,
      });
      throw error;
    }
  };

  /**
   * 取消归档话题（兼容本地与仅桌面端归档话题）
   */
  const unarchiveTopic = async (
    item: ArchivedTopicListItem,
    options: { openAfter?: boolean } = {},
  ): Promise<Topic> => {
    const navigation = options.openAfter ? sessionStore.beginNavigation() : null;
    try {
      const restoredDto = await invoke<TopicDto>("unarchive_topic", {
        ownerId: item.ownerId,
        ownerType: item.ownerType,
        topicId: item.id,
        title: item.name,
        createdAt: item.createdAt,
      });
      const restored: Topic = {
        ...restoredDto,
        ownerId: item.ownerId,
        ownerType: item.ownerType,
        updatedAt: normalizeTopicTimestamp(restoredDto.updatedAt, restoredDto.createdAt),
      };

      if (isCurrentOwner(item.ownerId, item.ownerType)) {
        archivedTopics.value = archivedTopics.value.filter((candidate) => candidate.id !== item.id);
        archivedTotal.value = Math.max(0, archivedTotal.value - 1);
        topics.value = orderTopics([
          restored,
          ...topics.value.filter((candidate) => candidate.id !== restored.id),
        ]);
      }
      await enqueueUnreadMutation(() => assistantStore.refreshUnreadCounts());

      if (
        archivedPreview.value
        && archivedPreview.value.topic.id === item.id
        && archivedPreview.value.topic.ownerId === item.ownerId
        && archivedPreview.value.topic.ownerType === item.ownerType
      ) {
        archivedPreviewGeneration += 1;
        archivedPreview.value = null;
      }

      notificationStore.addNotification({
        type: "success",
        title: "已取消归档",
        message: `已恢复话题「${restored.name}」`,
        toastOnly: true,
      });

      if (navigation !== null && sessionStore.isNavigationCurrent(navigation)) {
        try {
          const navResult = await sessionStore.selectTopicById(
            item.ownerId,
            item.ownerType,
            restored.id,
            navigation,
          );
          sessionStore.notifyNavigationResult(navResult);
        } catch (error) {
          if (sessionStore.isNavigationCurrent(navigation)) {
            notificationStore.addNotification({
              type: "error",
              title: "已恢复话题，但打开失败",
              message: String(error),
              toastOnly: true,
            });
          }
        }
      }

      return restored;
    } catch (error) {
      console.error("[TopicStore] Failed to unarchive topic:", error);
      notificationStore.addNotification({
        type: "error",
        title: "取消归档失败",
        message: error instanceof Error ? error.message : String(error),
        toastOnly: true,
        duration: 5000,
      });
      throw error;
    }
  };

  /**
   * 打开归档话题只读预览（按需拉取消息，零 SQLite 写入）
   */
  const openArchivedPreview = async (item: ArchivedTopicListItem): Promise<void> => {
    const generation = ++archivedPreviewGeneration;
    archivedPreview.value = {
      topic: { ...item },
      messages: [],
      hasMoreOlder: false,
      rangeStart: null,
      loading: true,
      loadingOlder: false,
      error: null,
      source: "local",
    };
    try {
      const response = await invoke<ArchivedTopicMessagesResponse>("get_archived_topic_messages", {
        ownerId: item.ownerId,
        ownerType: item.ownerType,
        topicId: item.id,
        limit: 50,
      });
      if (generation !== archivedPreviewGeneration || !archivedPreview.value) return;
      archivedPreview.value = {
        ...archivedPreview.value,
        messages: Array.isArray(response.messages) ? response.messages : [],
        hasMoreOlder: Boolean(response.hasMoreOlder),
        rangeStart: response.rangeStart ?? null,
        loading: false,
        error: null,
        source: response.source === "hub" ? "hub" : "local",
      };
    } catch (error) {
      if (generation !== archivedPreviewGeneration || !archivedPreview.value) return;
      archivedPreview.value = {
        ...archivedPreview.value,
        loading: false,
        error: error instanceof Error ? error.message : String(error),
      };
    }
  };

  const loadOlderArchivedMessages = async (): Promise<void> => {
    const current = archivedPreview.value;
    if (!current || current.loading || current.loadingOlder || !current.hasMoreOlder) return;
    const generation = archivedPreviewGeneration;
    archivedPreview.value = { ...current, loadingOlder: true };
    try {
      const response = await invoke<ArchivedTopicMessagesResponse>("get_archived_topic_messages", {
        ownerId: current.topic.ownerId,
        ownerType: current.topic.ownerType,
        topicId: current.topic.id,
        limit: 50,
        beforeOrdinal: current.rangeStart ?? undefined,
      });
      if (generation !== archivedPreviewGeneration || !archivedPreview.value) return;
      const existingIds = new Set(archivedPreview.value.messages.map((msg) => msg.id));
      const older = (response.messages || []).filter((msg) => !existingIds.has(msg.id));
      archivedPreview.value = {
        ...archivedPreview.value,
        messages: [...older, ...archivedPreview.value.messages],
        hasMoreOlder: Boolean(response.hasMoreOlder),
        rangeStart: response.rangeStart ?? archivedPreview.value.rangeStart,
        loadingOlder: false,
      };
    } catch (error) {
      if (generation !== archivedPreviewGeneration || !archivedPreview.value) return;
      archivedPreview.value = {
        ...archivedPreview.value,
        loadingOlder: false,
      };
      notificationStore.addNotification({
        type: "error",
        title: "加载更早归档消息失败",
        message: error instanceof Error ? error.message : String(error),
        toastOnly: true,
      });
    }
  };

  const closeArchivedPreview = () => {
    archivedPreviewGeneration += 1;
    archivedPreview.value = null;
  };

  /**
   * 处理中枢推送的远端归档变更：刷新归档目录，并在当前活跃话题被远端归档时切入只读预览
   */
  const handleArchivedTopicsEvent = async (
    ownerId: string,
    ownerType: ConversationOwnerType,
    archivedKeys: Array<{ ownerType: ConversationOwnerType; ownerId: string; topicId: string }>,
  ) => {
    if (!archivedKeys.length) return;
    const archivedForOwner = archivedKeys.filter(
      (key) => key.ownerId === ownerId && key.ownerType === ownerType,
    );
    const archivedIds = new Set(archivedForOwner.map((key) => key.topicId));
    const currentKey = sessionStore.currentConversationKey;
    const activeTopicSnapshot = currentKey
      && currentKey.ownerId === ownerId
      && currentKey.ownerType === ownerType
      && archivedIds.has(currentKey.topicId)
      ? topics.value.find((topic) => topic.id === currentKey.topicId) ?? null
      : null;

    if (isCurrentOwner(ownerId, ownerType) && archivedIds.size > 0) {
      topics.value = topics.value.filter((topic) => !archivedIds.has(topic.id));
      for (const id of archivedIds) {
        removePinnedTopic(ownerId, ownerType, id);
      }
      await loadArchivedTopics(ownerId, ownerType);
    }

    if (currentKey && currentKey.ownerId === ownerId && currentKey.ownerType === ownerType && archivedIds.has(currentKey.topicId)) {
      const matched = archivedTopics.value.find((item) => item.id === currentKey.topicId) ?? {
        id: currentKey.topicId,
        name: activeTopicSnapshot?.name || currentKey.topicId,
        ownerId,
        ownerType,
        createdAt: activeTopicSnapshot?.createdAt ?? Date.now(),
        archivedAt: Date.now(),
        updatedAt: activeTopicSnapshot?.updatedAt ?? Date.now(),
        msgCount: activeTopicSnapshot?.msgCount ?? 0,
        remoteMsgCount: null,
        locked: activeTopicSnapshot?.locked ?? true,
      };
      notificationStore.addNotification({
        type: "info",
        title: "话题已归档",
        message: "当前话题已在桌面端归档，已切换为只读预览",
        toastOnly: true,
      });
      await openArchivedPreview(matched);
    }
  };

  /**
   * 创建新话题
   */
  const createTopic = async (
    ownerId: string,
    ownerType: ConversationOwnerType,
    name: string,
  ) => {
    try {
      console.log(
        `[TopicStore] Creating new topic "${name}" for ${ownerType} ${ownerId}`,
      );
      const newTopic = await invoke<TopicDto>("create_topic", {
        ownerId,
        ownerType,
        name,
      });

      // 初始化默认状态
      const topicWithState: Topic = {
        ...newTopic,
        ownerId,
        ownerType,
        updatedAt: normalizeTopicTimestamp(newTopic.updatedAt, newTopic.createdAt),
        unreadCount: 0,
        msgCount: 0,
        unread: false,
        locked: true,
      };

      if (isCurrentOwner(ownerId, ownerType)) {
        topics.value = orderTopics([
          topicWithState,
          ...topics.value.filter((topic) => topic.id !== topicWithState.id),
        ]);
      }
      notificationStore.addNotification({
        type: "success",
        title: "话题创建成功",
        message: `已开启新话题: ${name}`,
        toastOnly: true,
      });
      return topicWithState;
    } catch (e: any) {
      console.error("[TopicStore] Failed to create topic:", e);

      // 统一错误通知
      notificationStore.addNotification({
        type: "error",
        title: "创建话题失败",
        message:
          typeof e === "string" ? e : e.message || "系统或网络异常，请稍后重试",
        duration: 5000,
      });

      throw e;
    }
  };

  /**
   * 从指定消息创建分支话题
   */
  const createBranchTopic = async (
    ownerId: string,
    ownerType: ConversationOwnerType,
    topicId: string,
    messageId: string,
    allowPartial = false,
  ) => {
    try {
      console.log(
        `[TopicStore] Creating branch topic from ${ownerType} ${ownerId} topic ${topicId} msg ${messageId} (allowPartial=${allowPartial})`,
      );
      const branchTopic = await invoke<TopicDto>("create_topic_branch", {
        ownerId,
        ownerType,
        topicId,
        msgId: messageId,
        allowPartial,
      });

      const topicWithState: Topic = {
        ...branchTopic,
        ownerId,
        ownerType,
        updatedAt: normalizeTopicTimestamp(branchTopic.updatedAt, branchTopic.createdAt),
        unreadCount: 0,
        msgCount: branchTopic.msgCount,
        unread: false,
        locked: true,
      };

      if (isCurrentOwner(ownerId, ownerType)) {
        topics.value = orderTopics([
          topicWithState,
          ...topics.value.filter((topic) => topic.id !== topicWithState.id),
        ]);
      }
      return topicWithState;
    } catch (e: any) {
      const message = typeof e === "string" ? e : e?.message || "系统或网络异常，请稍后重试";
      if (message.startsWith("PARTIAL_CACHE:")) {
        throw e;
      }
      console.error("[TopicStore] Failed to create branch topic:", e);

      notificationStore.addNotification({
        type: "error",
        title: "创建分支失败",
        message,
        duration: 5000,
      });

      throw e;
    }
  };

  /**
   * 删除话题
   */
  const deleteTopic = async (
    ownerId: string,
    ownerType: ConversationOwnerType,
    topicId: string,
  ) => {
    if (!allowChatMutation({ ownerId, ownerType, topicId })) return;
    const key = sessionStore.currentConversationKey;
    const navigation = key?.ownerId === ownerId && key.ownerType === ownerType && key.topicId === topicId
      ? sessionStore.beginNavigation() : null;
    try {
      console.log(`[TopicStore] Deleting topic ${topicId}`);
      const replacementDto = await invoke<TopicDto | null>("delete_topic", {
        ownerId,
        ownerType,
        topicId,
      });
      const replacement: Topic | null = replacementDto
        ? {
            ...replacementDto,
            ownerId,
            ownerType,
            updatedAt: normalizeTopicTimestamp(
              replacementDto.updatedAt,
              replacementDto.createdAt,
            ),
          }
        : null;
      removePinnedTopic(ownerId, ownerType, topicId);

      if (isCurrentOwner(ownerId, ownerType)) {
        const remaining = topics.value.filter((t) => t.id !== topicId);
        topics.value = orderTopics(
          replacement ? [replacement, ...remaining] : remaining,
        );
      }
      await enqueueUnreadMutation(() => assistantStore.refreshUnreadCounts());

      notificationStore.addNotification({
        type: "success",
        title: "话题删除成功",
        message: "话题及其记录已被移除",
        toastOnly: true,
      });

      if (replacement && navigation !== null && sessionStore.isNavigationCurrent(navigation)) {
        try {
          const result = await sessionStore.selectTopicById(ownerId, ownerType, replacement.id, navigation);
          sessionStore.notifyNavigationResult(result);
        } catch (error) {
          if (sessionStore.isNavigationCurrent(navigation)) notificationStore.addNotification({
            type: "error", title: "无法打开替代话题", message: String(error), toastOnly: true,
          });
        }
      }
    } catch (e) {
      if (notifyCallDeletionBlocked(e)) return;
      console.error("[TopicStore] Failed to delete topic:", e);
      throw e;
    }
  };

  /**
   * 更新话题标题
   */
  const updateTopicTitle = async (
    ownerId: string,
    ownerType: string,
    topicId: string,
    newTitle: string,
    expectedTitle?: string,
  ) => {
    try {
      console.log(
        `[TopicStore] Updating title for topic ${topicId} to "${newTitle}"`,
      );
      // 注意：确保 Rust 端已实现 update_topic_title 命令
      const updatedAt = await invoke<number | null>("update_topic_title", {
        ownerId,
        ownerType,
        topicId,
        title: newTitle,
        expectedTitle: expectedTitle ?? null,
      });

      if (updatedAt === null) return false;
      if (!isCurrentOwner(ownerId, ownerType)) return;
      const index = topics.value.findIndex((t) => t.id === topicId);
      if (index !== -1) {
        topics.value[index] = {
          ...topics.value[index],
          name: newTitle,
          updatedAt,
        };
        reorderTopics();
      }
      return true;
    } catch (e) {
      console.error("[TopicStore] Failed to update topic title:", e);
      throw e;
    }
  };

  /**
   * 切换话题锁定状态
   */
  const toggleTopicLock = async (
    ownerId: string,
    ownerType: string,
    topicId: string,
  ) => {
    try {
      if (!isCurrentOwner(ownerId, ownerType)) return;
      const index = topics.value.findIndex((t) => t.id === topicId);
      if (index === -1) return;

      const targetLockState = !topics.value[index].locked;
      console.log(
        `[TopicStore] Toggling lock for ${topicId} to ${targetLockState}`,
      );

      // 调用 Rust 命令切换锁定
      const updatedAt = await invoke<number | null>("toggle_topic_lock", {
        ownerId,
        ownerType,
        topicId,
        locked: targetLockState,
      });
      if (!isCurrentOwner(ownerId, ownerType)) return;
      const currentIndex = topics.value.findIndex((t) => t.id === topicId);
      if (currentIndex === -1) return;
      topics.value[currentIndex] = {
        ...topics.value[currentIndex],
        locked: targetLockState,
        updatedAt: updatedAt ?? topics.value[currentIndex].updatedAt,
      };
      reorderTopics();
    } catch (e) {
      console.error("[TopicStore] Failed to toggle topic lock:", e);
      throw e;
    }
  };

  /**
   * 设置未读状态 (手动标记)
   */
  const setTopicUnread = async (
    ownerId: string,
    ownerType: string,
    topicId: string,
    unread: boolean,
  ) =>
    enqueueUnreadMutation(async () => {
      try {
        console.log(
          `[TopicStore] Setting unread state for ${topicId} to ${unread}`,
        );
        const updatedAt = await invoke<number | null>("set_topic_unread", {
          ownerId,
          ownerType,
          topicId,
          unread,
        });

        if (isCurrentOwner(ownerId, ownerType)) {
          const index = topics.value.findIndex((t) => t.id === topicId);
          if (index !== -1) {
            topics.value[index] = {
              ...topics.value[index],
              unread,
              unreadCount: unread ? topics.value[index].unreadCount : 0,
              updatedAt: updatedAt ?? topics.value[index].updatedAt,
            };
            reorderTopics();
          }
        }
        await assistantStore.refreshUnreadCounts();
      } catch (e) {
        console.error("[TopicStore] Failed to set topic unread:", e);
        throw e;
      }
    });

  /**
   * 增加话题的消息计数 (UI 乐观更新)
   */
  const incrementTopicMsgCount = (ownerId: string, ownerType: string, topicId: string) => {
    if (!isCurrentOwner(ownerId, ownerType)) return;
    const index = topics.value.findIndex((t) => t.id === topicId);
    if (index !== -1) {
      topics.value[index] = { 
        ...topics.value[index], 
        msgCount: (topics.value[index].msgCount || 0) + 1 
      };
      topics.value = [...topics.value];
    }
  };

  /**
   * 记录后台 Agent 回复并采用数据库返回的最终未读计数
   */
  const incrementTopicUnreadCount = (
    ownerId: string,
    ownerType: string,
    topicId: string,
  ): Promise<void> => {
    if (ownerType !== "agent" && ownerType !== "group") return Promise.resolve();
    return enqueueUnreadMutation(async () => {
      try {
        const result = await invoke<TopicUnreadMutationDto>("increment_topic_unread_count", {
          ownerId,
          ownerType,
          topicId,
        });
        const currentKey = sessionStore.currentConversationKey;
        const isCurrentConversation = Boolean(
          currentKey &&
            currentKey.ownerId === ownerId &&
            currentKey.ownerType === ownerType &&
            currentKey.topicId === topicId,
        );
        if (isCurrentOwner(ownerId, ownerType) && !isCurrentConversation) {
          const index = topics.value.findIndex((topic) => topic.id === topicId);
          if (index !== -1) {
            topics.value[index] = {
              ...topics.value[index],
              unreadCount: result.unreadCount,
              unread: true,
              updatedAt: result.updatedAt ?? topics.value[index].updatedAt,
            };
            reorderTopics();
          }
        }
        await assistantStore.refreshUnreadCounts();
      } catch (e) {
        console.error("[TopicStore] Failed to increment topic unread count:", e);
        throw e;
      }
    });
  };

  /**
   * 减少话题的消息计数 (UI 乐观更新)
   */
  const decrementTopicMsgCount = (
    ownerId: string,
    ownerType: string,
    topicId: string,
    count: number = 1,
  ) => {
    if (!isCurrentOwner(ownerId, ownerType)) return;
    const index = topics.value.findIndex((t) => t.id === topicId);
    if (index !== -1) {
      topics.value[index] = { 
        ...topics.value[index], 
        msgCount: Math.max(0, (topics.value[index].msgCount || 0) - count) 
      };
      topics.value = [...topics.value];
    }
  };

  const setTopicMsgCount = (
    ownerId: string,
    ownerType: string,
    topicId: string,
    count: number,
  ) => {
    if (!isCurrentOwner(ownerId, ownerType)) return;
    const index = topics.value.findIndex((topic) => topic.id === topicId);
    if (index === -1) return;
    topics.value[index] = {
      ...topics.value[index],
      msgCount: Math.max(0, count),
    };
    topics.value = [...topics.value];
  };

  const projectWindowActivity = (
    ownerId: string, ownerType: string, topicId: string,
    activity: { msgCount: number; updatedAt: number; unread: boolean; unreadCount: number },
  ) => {
    if (!isCurrentOwner(ownerId, ownerType)) return;
    const index = topics.value.findIndex(topic => topic.id === topicId);
    if (index === -1) return;
    topics.value[index] = { ...topics.value[index], ...activity };
    reorderTopics();
  };

  /**
   * 标记话题为已读 (清空未读数并取消未读标记)
   */
  const markTopicAsRead = (ownerId: string, ownerType: string, topicId: string) => {
    if (ownerType !== "agent" && ownerType !== "group") return;
    void setTopicUnread(ownerId, ownerType, topicId, false).catch(() => {});
  };

  return {
    topics,
    loading,
    archivedTopics,
    archivedTotal,
    archivedLoading,
    archivedSource,
    archivedPreview,
    searchTerm,
    sortMode,
    effectiveSortMode,
    pinnedTopicKeys,
    filteredTopics,
    topicSections,
    setSortMode,
    isTopicPinned,
    toggleTopicPinned,
    setTopicUpdatedAt,
    projectWindowActivity,
    loadTopicList,
    loadArchivedTopics,
    archiveTopic,
    unarchiveTopic,
    openArchivedPreview,
    loadOlderArchivedMessages,
    closeArchivedPreview,
    handleArchivedTopicsEvent,
    createTopic,
    createBranchTopic,
    deleteTopic,
    updateTopicTitle,
    currentAgentId,
    toggleTopicLock,
    setTopicUnread,
    invalidateAllTopicCaches,
    incrementTopicMsgCount,
    incrementTopicUnreadCount,
    decrementTopicMsgCount,
    setTopicMsgCount,
    markTopicAsRead,
  };
}, {
  persist: {
    pick: ["sortMode", "pinnedTopicKeys"],
    serializer: {
      serialize: JSON.stringify,
      deserialize(raw) {
        const value = parseLocalPreferenceObject(raw);
        return {
          sortMode: normalizeSortMode(value.sortMode),
          pinnedTopicKeys: Array.isArray(value.pinnedTopicKeys) && value.pinnedTopicKeys.every(key => typeof key === "string")
            ? value.pinnedTopicKeys : [],
        };
      },
    },
    afterHydrate: ({ store }) => store.$persist(),
  },
});
