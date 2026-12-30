import { computed, onScopeDispose, ref } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { ChatMessage, HubAttachmentDownloadResult } from '../types/chat';
import { clearHtmlCache, clearMessageCache } from '../utils/astRenderer';
import { useChatSessionStore, type ConversationKey } from './chatSessionStore';
import { useChatStreamStore } from './chatStreamStore';
import { useNotificationStore } from './notification';
import { useTopicStore } from './topicListManager';

export const MAX_HISTORY_MESSAGES = 500;
const OPTIMISTIC_HUB_PLACEHOLDER_PREFIX = '__hub_pending__:';
const isOptimisticHubPlaceholderId = (id: string) => id.startsWith(OPTIMISTIC_HUB_PLACEHOLDER_PREFIX);

export interface HistoryPageResult {
  addedCount: number;
  error?: unknown;
  aborted?: boolean;
}

interface WindowPage {
  memberIds: string[];
  messages: ChatMessage[];
  hasMoreOlder: boolean;
  hasMoreNewer: boolean;
  offlineGapBefore?: boolean;
  pinned: boolean;
  anchorId?: string | null;
  anchorRemoved: boolean;
  replacementAnchorId: string | null;
  topicActivity: { msgCount: number; updatedAt: number; unread: boolean; unreadCount: number };
}

type TopicKey = Omit<ConversationKey, 'epoch'>;
const matchesTopic = (left: TopicKey, right: TopicKey) =>
  left.ownerId === right.ownerId && left.ownerType === right.ownerType && left.topicId === right.topicId;

const remoteOrdinalSortKey = (message: ChatMessage): number =>
  typeof message.remoteOrdinal === 'number' && Number.isFinite(message.remoteOrdinal)
    ? message.remoteOrdinal
    : Number.MAX_SAFE_INTEGER;

export const compareMessages = (a: ChatMessage, b: ChatMessage) =>
  remoteOrdinalSortKey(a) - remoteOrdinalSortKey(b)
  || a.timestamp - b.timestamp
  || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);

/** One projection of the Rust-accepted observation window. Scroll physics stay in ChatView. */
export function useChatWindow() {
  const session = useChatSessionStore();
  const streams = useChatStreamStore();
  const topics = useTopicStore();
  const notifications = useNotificationStore();
  const currentChatHistory = ref<ChatMessage[]>([]);
  const loadedConversationKey = ref<ConversationKey | null>(null);
  const loadedWindowRevision = ref<number | null>(null);
  const hasMoreHistory = ref(false);
  const hasEvictedNewer = ref(false);
  const offlineGapBefore = ref(false);
  const anchorRemoved = ref(false);
  const replacementAnchorId = ref<string | null>(null);
  const pinned = ref(false);
  const isLoadingHistory = ref(false);
  const followingLatest = ref(false);
  const activeAnchorId = ref<string | null>(null);
  const anchored = computed(() => ready.value
    ? Boolean(activeAnchorId.value)
    : Boolean(session.acceptedWindow?.anchorId));
  const isDetachedFromLatest = computed(() =>
    anchored.value || pinned.value || hasEvictedNewer.value,
  );
  const ready = computed(() => session.isConversationCurrent(loadedConversationKey.value)
    && loadedWindowRevision.value === (session.acceptedWindow?.windowRevision ?? null));
  const canCommitConversation = (key: ConversationKey) => ready.value && session.isConversationCurrent(key);

  type Operation = 'open' | 'older' | 'newer' | 'around' | 'latest' | 'reconcile';
  interface Read {
    key: ConversationKey;
    revision: number;
    operation: Operation;
    changed: Set<string> | null;
    force: boolean;
    result: Promise<HistoryPageResult>;
  }
  let reading: Read | null = null;
  let disposed = false;
  let unlistenHubTopic: UnlistenFn | null = null;
  let unlistenHubAttachmentReady: UnlistenFn | null = null;
  const resetHistoryForConversation = () => {
    reading = null;
    currentChatHistory.value = [];
    loadedConversationKey.value = null;
    loadedWindowRevision.value = null;
    hasMoreHistory.value = false;
    hasEvictedNewer.value = false;
    offlineGapBefore.value = false;
    anchorRemoved.value = false;
    replacementAnchorId.value = null;
    pinned.value = false;
    isLoadingHistory.value = false;
    activeAnchorId.value = null;
  };
  onScopeDispose(() => {
    disposed = true;
    reading = null;
    unlistenHubTopic?.();
    unlistenHubTopic = null;
    unlistenHubAttachmentReady?.();
    unlistenHubAttachmentReady = null;
  });

  // Capture committed changes across the SQLite/IPC await. A burst larger
  // than a whole window requests one fresh baseline instead of growing a log.
  const noteMessageChange = (key: TopicKey, id: string) => {
    if (!reading || !matchesTopic(reading.key, key) || !reading.changed) return;
    reading.changed.add(id);
    if (reading.changed.size > MAX_HISTORY_MESSAGES) reading.changed = null;
  };

  const projectLiveMessage = (key: ConversationKey, message: ChatMessage) => {
    const isTransient = isOptimisticHubPlaceholderId(message.id);
    if (!canCommitConversation(key)) {
      if (!isTransient) noteMessageChange(key, message.id);
      return;
    }
    const existing = currentChatHistory.value.findIndex(row => row.id === message.id);
    if (existing !== -1) {
      if (currentChatHistory.value[existing] !== message) {
        if (!isTransient) noteMessageChange(key, message.id);
        currentChatHistory.value[existing] = message;
      }
      return;
    }
    if (!isTransient) noteMessageChange(key, message.id);
    const oldest = currentChatHistory.value[0];
    if (oldest && compareMessages(message, oldest) < 0) return;
    if (isDetachedFromLatest.value ||
      (!followingLatest.value && currentChatHistory.value.length >= MAX_HISTORY_MESSAGES)) {
      hasEvictedNewer.value = true;
      return;
    }
    const rows = [...currentChatHistory.value, message].sort(compareMessages);
    if (rows.length > MAX_HISTORY_MESSAGES) hasMoreHistory.value = true;
    currentChatHistory.value = rows.slice(-MAX_HISTORY_MESSAGES);
  };

  const replaceOptimisticPlaceholder = (
    key: ConversationKey,
    placeholderId: string,
    replacement: ChatMessage,
  ): boolean => {
    if (!canCommitConversation(key)) return false;
    const placeholderIndex = currentChatHistory.value.findIndex(row => row.id === placeholderId);
    if (placeholderIndex === -1) return false;
    noteMessageChange(key, replacement.id);
    const existingRealIndex = currentChatHistory.value.findIndex(row => row.id === replacement.id);
    if (existingRealIndex !== -1) {
      currentChatHistory.value[existingRealIndex] = replacement;
      currentChatHistory.value = currentChatHistory.value.filter(row => row.id !== placeholderId);
    } else {
      const next = [...currentChatHistory.value];
      next[placeholderIndex] = replacement;
      currentChatHistory.value = next;
    }
    return true;
  };

  const removeTransientMessage = (key: ConversationKey, messageId: string) => {
    if (!canCommitConversation(key)) return;
    const idx = currentChatHistory.value.findIndex(row => row.id === messageId);
    if (idx !== -1) {
      currentChatHistory.value = currentChatHistory.value.filter(row => row.id !== messageId);
    }
  };

  const read = (operation: Operation, force = false, pinOlder = true, aroundAnchorId?: string): Promise<HistoryPageResult> => {
    const key = session.currentConversationKey;
    const view = session.acceptedWindow;
    if (disposed || !key || !view) return Promise.resolve({ addedCount: 0, aborted: true });
    if (operation === 'open' && ready.value) return Promise.resolve({ addedCount: 0 });
    if (operation !== 'around' && operation !== 'latest'
      && reading?.revision === view.windowRevision && session.isConversationCurrent(reading.key)) {
      const pending = reading;
      if (operation === 'open' || (operation === pending.operation && (!force || pending.force))) return pending.result;
      return pending.result.then(previous => previous.aborted || !session.isConversationCurrent(key)
        || session.acceptedWindow?.windowRevision !== view.windowRevision
        ? { addedCount: 0, aborted: true } : read(operation, force, pinOlder, aroundAnchorId));
    }
    if (loadedConversationKey.value && !session.isConversationCurrent(loadedConversationKey.value)) {
      resetHistoryForConversation();
    }
    const topic = { ownerId: key.ownerId, ownerType: key.ownerType, topicId: key.topicId };
    const identity = { key: topic, documentId: view.documentId, focusRevision: view.focusRevision, windowRevision: view.windowRevision };
    const task: Read = { key, revision: view.windowRevision, operation, force, changed: new Set(),
      result: Promise.resolve({ addedCount: 0 }) };
    const current = () => !disposed && reading === task && session.isConversationCurrent(key)
      && session.acceptedWindow?.windowRevision === view.windowRevision
      && session.acceptedWindow.documentId === view.documentId;
    reading = task;
    isLoadingHistory.value = true;
    task.result = (async (): Promise<HistoryPageResult> => {
      let mode = operation;
      do {
        const existing = ready.value ? currentChatHistory.value : [];
        const persistedExisting = existing.filter(row => !isOptimisticHubPlaceholderId(row.id));
        const oldest = persistedExisting[0];
        const newest = persistedExisting[persistedExisting.length - 1];
        if (mode === 'older' && !oldest) return { addedCount: 0, aborted: true };
        if (mode === 'newer' && !newest) return { addedCount: 0, aborted: true };
        if (mode === 'around' && !aroundAnchorId) return { addedCount: 0, aborted: true };
        const changes = task.changed;
        const observedIds = persistedExisting.map(row => row.id);
        const known = force || !changes || mode === 'around' || mode === 'latest'
          ? []
          : persistedExisting.filter(row => !changes.has(row.id)).map(row => ({
            id: row.id,
            contentHash: row.content_hash,
            finishReason: row.finishReason,
            updatedAt: row.updatedAt,
            remoteOrdinal: row.remoteOrdinal ?? null,
            syncOrigin: row.syncOrigin ?? null,
          }));
        task.changed = new Set();
        const page = mode === 'reconcile'
          ? await invoke<WindowPage>('reconcile_chat_window', {
            ...identity, observedIds, followLatest: followingLatest.value && !isDetachedFromLatest.value,
            known, force,
          })
          : await invoke<WindowPage>('read_chat_window', {
            ...identity, observedIds, known,
            older: mode === 'older',
            newer: mode === 'newer',
            around: mode === 'around' ? aroundAnchorId : null,
            latest: mode === 'latest',
            pinOlder,
            limit: mode === 'older' || mode === 'newer' ? 10 : 5,
            before: mode === 'older' ? { timestamp: oldest.timestamp, id: oldest.id } : null,
            after: mode === 'newer' ? { timestamp: newest.timestamp, id: newest.id } : null,
          });
        if (!current()) return { addedCount: 0, aborted: true };
        if (!task.changed || task.changed.size) {
          // Rust may have advanced pagination already. Re-read those members
          // without advancing a second page or installing the stale result.
          mode = 'reconcile';
          continue;
        }
        const byId = new Map(existing.map(row => [row.id, row]));
        let addedCount = 0;
        for (const row of page.messages) {
          if (byId.has(row.id)) clearMessageCache(row.id);
          else addedCount++;
          byId.set(row.id, streams.acceptPersistedMessage(key, row));
        }
        const rows = page.memberIds.map(id => {
          const row = byId.get(id);
          if (!row) throw new Error('聊天窗口缺少消息内容');
          return row;
        });
        if (page.anchorRemoved && (!ready.value || !anchorRemoved.value)) {
          notifications.addNotification({ type: 'info', title: '原消息已删除', message: '已保留此处仍存在的聊天记录。', toastOnly: true });
        }
        const resolvedAnchorId = page.anchorId !== undefined
          ? page.anchorId
          : mode === 'around'
            ? (aroundAnchorId ?? null)
            : mode === 'latest'
              ? null
              : mode === 'newer' && !page.hasMoreNewer && !page.pinned
                ? null
                : (session.acceptedWindow?.anchorId ?? null);

        // 尾部活跃流合流不变量：窗口处于最新尾部时，将内存中的活跃流气泡（含纯内存单聊思考占位）
        // 合并保留在 SQLite 权威列表之后，彻底防止 vcp-hub-topic-updated / reconcileWindow 抹杀正在生成的气泡。
        let mergedRows = rows;
        const atLatestTail = !page.hasMoreNewer && !page.pinned && !resolvedAnchorId;
        if (atLatestTail) {
          const activeTail = streams.getActiveTailMessages(key);
          if (activeTail.length > 0) {
            const presentIds = new Set(rows.map(row => row.id));
            const missingTail = activeTail.filter(msg => !presentIds.has(msg.id));
            if (missingTail.length > 0) {
              mergedRows = [...rows, ...missingTail]
                .sort(compareMessages)
                .slice(-MAX_HISTORY_MESSAGES);
            }
          }
        }

        currentChatHistory.value = mergedRows;
        hasMoreHistory.value = page.hasMoreOlder;
        hasEvictedNewer.value = page.hasMoreNewer;
        offlineGapBefore.value = Boolean(page.offlineGapBefore);
        anchorRemoved.value = page.anchorRemoved;
        replacementAnchorId.value = page.replacementAnchorId;
        pinned.value = page.pinned;
        activeAnchorId.value = resolvedAnchorId;
        loadedConversationKey.value = key;
        loadedWindowRevision.value = view.windowRevision;
        topics.projectWindowActivity(key.ownerId, key.ownerType, key.topicId, page.topicActivity);
        return { addedCount };
      } while (current());
      return { addedCount: 0, aborted: true };
    })().catch(error => {
      if (!current() || String(error) === 'stale_window') return { addedCount: 0, aborted: true };
      if (String(error) === 'message_missing') {
        notifications.addNotification({ type: 'info', title: '目标已不存在', message: '目标消息已被删除。', toastOnly: true });
        return { addedCount: 0, error };
      }
      if (operation !== 'reconcile') notifications.addNotification({
        id: 'chat-window-recovery', type: 'error', title: '历史加载失败', message: String(error), toastOnly: true,
      });
      return { addedCount: 0, error };
    }).finally(() => {
      if (reading === task) { reading = null; isLoadingHistory.value = false; }
    });
    return task.result;
  };

  const ensureWindow = () => read('open');
  const reconcileWindow = async (force = false) => {
    if (!session.acceptedWindow) return;
    const result = await read(ready.value ? 'reconcile' : 'open', force);
    if (result.error) throw result.error;
  };
  void listen<{
    ownerType: string;
    ownerId: string;
    topicId: string;
    historyReset?: boolean;
  }>('vcp-hub-topic-updated', ({ payload }) => {
    if (disposed || !payload) return;
    const key = session.currentConversationKey;
    if (!key || !matchesTopic(key, payload as TopicKey)) return;
    if (payload.historyReset) clearHtmlCache();
    void reconcileWindow(Boolean(payload.historyReset)).catch((error) => {
      console.warn('[ChatWindow] Hub active topic reconcile failed:', error);
    });
  }).then((unlisten) => {
    if (disposed) unlisten();
    else unlistenHubTopic = unlisten;
  }).catch(() => {});

  // When any desktop_only attachment finishes on-demand download & CAS upgrade,
  // immediately promote all visible message cards sharing that hash in-place.
  void listen<HubAttachmentDownloadResult>('vcp-hub-attachment-ready', ({ payload }) => {
    if (disposed || !payload?.hash) return;
    const targetHash = payload.hash.trim().toLowerCase();
    const key = session.currentConversationKey;
    for (const msg of currentChatHistory.value) {
      if (!msg.attachments?.some((att) => att.hash?.trim().toLowerCase() === targetHash)) {
        continue;
      }
      msg.attachments = msg.attachments.map((att) => {
        if (att.hash?.trim().toLowerCase() !== targetHash) return att;
        return {
          ...att,
          status: 'ready',
          src: payload.src,
          internalPath: payload.internalPath,
          type: payload.mimeType || att.type,
          size: payload.size || att.size,
          thumbnailPath: payload.thumbnailPath ?? att.thumbnailPath,
        };
      });
      if (key) {
        noteMessageChange(key, msg.id);
      }
    }
  }).then((unlisten) => {
    if (disposed) unlisten();
    else unlistenHubAttachmentReady = unlisten;
  }).catch(() => {});
  const loadMoreHistory = (pinOlder = true) => ready.value && hasMoreHistory.value
    ? read('older', false, pinOlder) : Promise.resolve<HistoryPageResult>({ addedCount: 0, aborted: true });
  const loadNewerHistory = () => ready.value && hasEvictedNewer.value
    ? read('newer', false, false) : Promise.resolve<HistoryPageResult>({ addedCount: 0, aborted: true });
  const jumpToMessage = (anchorId: string): Promise<HistoryPageResult> => ready.value
    ? read('around', false, false, anchorId)
    : Promise.resolve<HistoryPageResult>({ addedCount: 0, aborted: true });
  const returnToLatest = async (): Promise<HistoryPageResult> => {
    const key = session.currentConversationKey;
    if (!key || !ready.value) return { addedCount: 0, aborted: true };
    if (isDetachedFromLatest.value) {
      return read('latest', false, false);
    }
    return ensureWindow();
  };
  return { currentChatHistory, loadedConversationKey, loadedWindowRevision, isLoadingHistory, hasMoreHistory,
    hasEvictedNewer, offlineGapBefore, followingLatest, pinned, anchored, isDetachedFromLatest, anchorRemoved, replacementAnchorId, ready, canCommitConversation,
    noteMessageChange, projectLiveMessage, replaceOptimisticPlaceholder, removeTransientMessage, ensureWindow, loadMoreHistory, loadNewerHistory, jumpToMessage, returnToLatest,
    reconcileWindow, resetHistoryForConversation };
}
