import { computed, onScopeDispose, readonly, ref } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import type { ChatMessage } from '../types/chat';
import {
  isOptimisticHubPlaceholderId,
  type HubAttachmentDownloadResult,
  type HubTopicUpdatedEvent,
} from '../hub/contracts';
import { clearHtmlCache, clearMessageCache } from '../utils/astRenderer';
import { useChatSessionStore, type ConversationKey } from './chatSessionStore';
import { useChatStreamStore } from './chatStreamStore';
import { useNotificationStore } from './notification';
import { useTopicStore } from './topicListManager';

export const MAX_HISTORY_MESSAGES = 500;
const INITIAL_WINDOW_LIMIT = 15;
const PAGE_WINDOW_LIMIT = 10;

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
  const baseRows = ref<ChatMessage[]>([]);
  const loadedConversationKey = ref<ConversationKey | null>(null);
  const loadedWindowRevision = ref<number | null>(null);
  const windowCommitVersion = ref(0);
  const topicTurnRevision = ref(0);
  const hasMoreHistory = ref(false);
  const hasEvictedNewer = ref(false);
  const offlineGapBefore = ref(false);
  const anchorRemoved = ref(false);
  const replacementAnchorId = ref<string | null>(null);
  const pinned = ref(false);
  const isLoadingHistory = ref(false);
  const followingLatest = ref(false);
  const activeAnchorId = ref<string | null>(null);
  const ready = computed(() => session.isConversationCurrent(loadedConversationKey.value)
    && loadedWindowRevision.value === (session.acceptedWindow?.windowRevision ?? null));
  const anchored = computed(() => ready.value
    ? Boolean(activeAnchorId.value)
    : Boolean(session.acceptedWindow?.anchorId));
  const isDetachedFromLatest = computed(() =>
    hasEvictedNewer.value || (!ready.value && Boolean(session.acceptedWindow?.anchorId)),
  );
  const canCommitConversation = (key: ConversationKey) => ready.value && session.isConversationCurrent(key);

  const setFollowingLatest = (next: boolean) => {
    followingLatest.value = next;
    if (next && ready.value && !hasEvictedNewer.value) {
      if (activeAnchorId.value !== null) activeAnchorId.value = null;
      if (pinned.value) pinned.value = false;
    }
  };

  /**
   * 唯一当前窗口投影合成者：合并 SQLite 持久化窗口 (baseRows) 与 chatStreamStore 的活跃尾部
   * （实时流气泡与纯内存单聊思考占位），彻底解除 chatStreamStore 对历史列表的反向修改。
   */
  const currentChatHistory = computed<ChatMessage[]>(() => {
    const rows = baseRows.value;
    const key = loadedConversationKey.value;
    if (!key || !ready.value || isDetachedFromLatest.value) {
      return rows;
    }
    const activeTail = streams.getActiveTailMessages(key);
    if (activeTail.length === 0) {
      return rows;
    }
    const tailById = new Map(activeTail.map(msg => [msg.id, msg]));
    const presentIds = new Set<string>();
    let substituted = false;
    const merged = rows.map(row => {
      presentIds.add(row.id);
      const active = tailById.get(row.id);
      if (active && active !== row) {
        substituted = true;
        return active;
      }
      return row;
    });
    const additions = activeTail.filter(msg => !presentIds.has(msg.id));
    if (additions.length === 0) {
      return substituted ? merged : rows;
    }
    return [...merged, ...additions]
      .sort(compareMessages)
      .slice(-MAX_HISTORY_MESSAGES);
  });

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
  let lastTopicMsgCount: number | null = null;
  let lastTopicUpdatedAt: number | null = null;
  let pendingRemoteTurnDirty = false;
  let disposed = false;
  const resetDetachedTailState = () => {
    pinned.value = false;
    activeAnchorId.value = null;
    hasEvictedNewer.value = false;
    anchorRemoved.value = false;
    replacementAnchorId.value = null;
  };
  const resetHistoryForConversation = () => {
    reading = null;
    lastTopicMsgCount = null;
    lastTopicUpdatedAt = null;
    pendingRemoteTurnDirty = false;
    baseRows.value = [];
    loadedConversationKey.value = null;
    loadedWindowRevision.value = null;
    topicTurnRevision.value = 0;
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
  });

  const bumpWindowCommitVersion = () => {
    windowCommitVersion.value += 1;
  };
  const bumpTopicTurnRevision = () => {
    topicTurnRevision.value += 1;
  };

  // Capture committed changes across the SQLite/IPC await. A burst larger
  // than a whole window requests one fresh baseline instead of growing a log.
  const noteMessageChange = (key: TopicKey, id: string) => {
    if (!reading || !matchesTopic(reading.key, key) || !reading.changed) return;
    reading.changed.add(id);
    if (reading.changed.size > MAX_HISTORY_MESSAGES) reading.changed = null;
  };

  const findMessage = (topic: TopicKey, messageId: string): ChatMessage | undefined => {
    const loaded = loadedConversationKey.value;
    if (!loaded || !matchesTopic(loaded, topic) || !canCommitConversation(loaded)) {
      return undefined;
    }
    return baseRows.value.find(row => row.id === messageId);
  };

  const projectLiveMessage = (key: ConversationKey, message: ChatMessage) => {
    if (isOptimisticHubPlaceholderId(message.id)) return;
    noteMessageChange(key, message.id);
    if (!canCommitConversation(key)) {
      return;
    }
    const existing = baseRows.value.findIndex(row => row.id === message.id);
    if (existing !== -1) {
      if (baseRows.value[existing] !== message) {
        const next = [...baseRows.value];
        next[existing] = message;
        baseRows.value = next;
      }
      bumpWindowCommitVersion();
      bumpTopicTurnRevision();
      return;
    }
    const oldest = baseRows.value[0];
    if (oldest && compareMessages(message, oldest) < 0) return;
    if (isDetachedFromLatest.value ||
      (!followingLatest.value && baseRows.value.length >= MAX_HISTORY_MESSAGES)) {
      hasEvictedNewer.value = true;
      bumpTopicTurnRevision();
      return;
    }
    const rows = [...baseRows.value, message].sort(compareMessages);
    if (rows.length > MAX_HISTORY_MESSAGES) hasMoreHistory.value = true;
    baseRows.value = rows.slice(-MAX_HISTORY_MESSAGES);
    bumpWindowCommitVersion();
    bumpTopicTurnRevision();
  };

  const removeMessage = (key: ConversationKey, messageId: string, bumpCommit = true) => {
    if (!canCommitConversation(key)) return;
    if (activeAnchorId.value === messageId) {
      activeAnchorId.value = null;
    }
    const idx = baseRows.value.findIndex(row => row.id === messageId);
    if (idx !== -1) {
      baseRows.value = baseRows.value.filter(row => row.id !== messageId);
      if (bumpCommit) {
        bumpWindowCommitVersion();
        bumpTopicTurnRevision();
      }
    }
  };

  const replaceMessageAndTruncateAfter = (
    key: ConversationKey,
    messageId: string,
    replacement: ChatMessage,
  ) => {
    noteMessageChange(key, messageId);
    streams.retireTopicStreams(key.ownerId, key.ownerType, key.topicId);
    if (!canCommitConversation(key)) return;
    resetDetachedTailState();
    const idx = baseRows.value.findIndex(row => row.id === messageId);
    if (idx === -1) return;
    for (let i = idx + 1; i < baseRows.value.length; i++) {
      const removedId = baseRows.value[i].id;
      noteMessageChange(key, removedId);
      streams.retireStreamProjection(key.ownerId, key.ownerType, key.topicId, removedId);
    }
    const next = baseRows.value.slice(0, idx + 1);
    next[idx] = replacement;
    baseRows.value = next;
    bumpWindowCommitVersion();
    bumpTopicTurnRevision();
  };

  const truncateAfterIndex = (key: ConversationKey, lastKeepIndex: number) => {
    streams.retireTopicStreams(key.ownerId, key.ownerType, key.topicId);
    if (!canCommitConversation(key)) return;
    resetDetachedTailState();
    for (let i = Math.max(0, lastKeepIndex + 1); i < baseRows.value.length; i++) {
      const removedId = baseRows.value[i].id;
      noteMessageChange(key, removedId);
      streams.retireStreamProjection(key.ownerId, key.ownerType, key.topicId, removedId);
    }
    baseRows.value = baseRows.value.slice(0, lastKeepIndex + 1);
    bumpWindowCommitVersion();
    bumpTopicTurnRevision();
  };

  const confirmRegenerateTruncation = (key: ConversationKey, targetMessageId: string) => {
    noteMessageChange(key, targetMessageId);
    streams.retireStreamProjection(key.ownerId, key.ownerType, key.topicId, targetMessageId);
    if (!canCommitConversation(key)) return;
    const wasEvictedNewer = hasEvictedNewer.value;
    if (key.ownerType === 'agent') {
      const idx = baseRows.value.findIndex(row => row.id === targetMessageId);
      if (idx !== -1) {
        for (let i = idx; i < baseRows.value.length; i++) {
          const removedId = baseRows.value[i].id;
          noteMessageChange(key, removedId);
          streams.retireStreamProjection(key.ownerId, key.ownerType, key.topicId, removedId);
        }
        baseRows.value = baseRows.value.slice(0, idx);
      }
      resetDetachedTailState();
      bumpWindowCommitVersion();
      bumpTopicTurnRevision();
    } else {
      baseRows.value = baseRows.value.filter(row => row.id !== targetMessageId);
      pinned.value = false;
      activeAnchorId.value = null;
      anchorRemoved.value = false;
      replacementAnchorId.value = null;
      if (wasEvictedNewer) {
        void read('latest', false, false);
      } else {
        hasEvictedNewer.value = false;
        bumpWindowCommitVersion();
        bumpTopicTurnRevision();
      }
    }
  };

  const updateMessage = (
    key: ConversationKey,
    messageId: string,
    updater: (msg: ChatMessage) => ChatMessage | void,
    bumpCommit = false,
  ) => {
    if (!canCommitConversation(key)) return;
    const idx = baseRows.value.findIndex(row => row.id === messageId);
    if (idx === -1) return;
    const updated = updater(baseRows.value[idx]);
    if (updated) {
      baseRows.value[idx] = updated;
    }
    if (bumpCommit) {
      bumpWindowCommitVersion();
      bumpTopicTurnRevision();
    }
  };

  const notifyStreamFinalized = (key: ConversationKey) => {
    if (!canCommitConversation(key)) return;
    bumpWindowCommitVersion();
    bumpTopicTurnRevision();
  };

  const read = (operation: Operation, force = false, pinOlder = true, aroundAnchorId?: string): Promise<HistoryPageResult> => {
    const key = session.currentConversationKey;
    const view = session.acceptedWindow;
    if (disposed || !key || !view) return Promise.resolve({ addedCount: 0, aborted: true });
    if (operation === 'open' && ready.value && !force) return Promise.resolve({ addedCount: 0 });
    if (operation !== 'around' && operation !== 'latest'
      && reading?.revision === view.windowRevision && session.isConversationCurrent(reading.key)) {
      const pending = reading;
      // A forced read (e.g. historyReset: true) MUST invalidate any in-flight non-force read
      // immediately so it neither gets swallowed nor commits a stale pre-reset flash frame.
      if (force && !pending.force) {
        // Fall through: assigning `reading = task` below aborts `pending` via `current()`.
      } else if (operation === pending.operation && (!force || pending.force)) {
        return pending.result;
      } else {
        return pending.result.then(previous => previous.aborted || !session.isConversationCurrent(key)
          || session.acceptedWindow?.windowRevision !== view.windowRevision
          ? { addedCount: 0, aborted: true } : read(operation, force, pinOlder, aroundAnchorId));
      }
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
        const existing = ready.value ? baseRows.value : [];
        const oldest = existing[0];
        const newest = existing[existing.length - 1];
        if (mode === 'older' && !oldest) return { addedCount: 0, aborted: true };
        if (mode === 'newer' && !newest) return { addedCount: 0, aborted: true };
        if (mode === 'around' && !aroundAnchorId) return { addedCount: 0, aborted: true };
        const changes = task.changed;
        const observedIds = existing.map(row => row.id);
        const known = force || !changes || mode === 'around' || mode === 'latest'
          ? []
          : existing.filter(row => !changes.has(row.id)).map(row => ({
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
            limit: mode === 'older' || mode === 'newer' ? PAGE_WINDOW_LIMIT : INITIAL_WINDOW_LIMIT,
            before: mode === 'older' ? { timestamp: oldest.timestamp, id: oldest.id } : null,
            after: mode === 'newer' ? { timestamp: newest.timestamp, id: newest.id } : null,
          });
        if (!current()) return { addedCount: 0, aborted: true };
        if (!task.changed || task.changed.size) {
          // Rust may have advanced pagination already for older/newer. Re-read those
          // members without advancing a second page, while preserving 'latest'/'around'
          // target semantics so returnToLatest/jumpToMessage never degrade into a detached reconcile.
          if (mode !== 'latest' && mode !== 'around' && (mode !== 'open' || ready.value)) {
            mode = 'reconcile';
          }
          continue;
        }
        const wasReady = ready.value;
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
        if (page.anchorRemoved && (!wasReady || !anchorRemoved.value)) {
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
                : wasReady
                  ? activeAnchorId.value
                  : (session.acceptedWindow?.anchorId ?? null);

        const atLatestTail = !page.hasMoreNewer && !page.pinned && !resolvedAnchorId;
        if (atLatestTail) {
          streams.reconcileOptimisticHubPlaceholder(key, rows);
        }

        const nextMsgCount = page.topicActivity.msgCount;
        const nextUpdatedAt = page.topicActivity.updatedAt;
        const topicTurnChanged =
          !wasReady
          || force
          || pendingRemoteTurnDirty
          || lastTopicMsgCount === null
          || nextMsgCount !== lastTopicMsgCount
          || nextUpdatedAt !== lastTopicUpdatedAt;
        lastTopicMsgCount = nextMsgCount;
        lastTopicUpdatedAt = nextUpdatedAt;
        pendingRemoteTurnDirty = false;

        baseRows.value = rows;
        hasMoreHistory.value = page.hasMoreOlder;
        hasEvictedNewer.value = page.hasMoreNewer;
        offlineGapBefore.value = Boolean(page.offlineGapBefore);
        anchorRemoved.value = page.anchorRemoved;
        replacementAnchorId.value = page.replacementAnchorId;
        pinned.value = page.pinned;
        activeAnchorId.value = resolvedAnchorId;
        loadedConversationKey.value = key;
        loadedWindowRevision.value = view.windowRevision;
        bumpWindowCommitVersion();
        if (topicTurnChanged) {
          bumpTopicTurnRevision();
        }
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

  const handleHubTopicUpdated = (payload: HubTopicUpdatedEvent) => {
    if (disposed || !payload) return;
    const key = session.currentConversationKey;
    if (!key || !matchesTopic(key, payload)) return;
    if (payload.historyReset) clearHtmlCache();
    if (payload.writtenMessages > 0 || payload.historyReset) {
      pendingRemoteTurnDirty = true;
    }
    void reconcileWindow(Boolean(payload.historyReset)).catch((error) => {
      console.warn('[ChatWindow] Hub active topic reconcile failed:', error);
    });
  };

  // When any desktop_only attachment finishes on-demand download & CAS upgrade,
  // immediately promote all visible message cards sharing that hash in-place
  // and align msg.updatedAt (+1) with Rust's bump_messages_updated_at_for_attachment.
  const handleHubAttachmentReady = (payload: HubAttachmentDownloadResult) => {
    if (disposed || !payload?.hash) return;
    const targetHash = payload.hash.trim().toLowerCase();
    if (!targetHash) return;
    const loaded = loadedConversationKey.value;
    for (const msg of baseRows.value) {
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
      msg.updatedAt = (typeof msg.updatedAt === 'number' ? msg.updatedAt : msg.timestamp) + 1;
      if (loaded) noteMessageChange(loaded, msg.id);
    }
  };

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
  return {
    currentChatHistory,
    loadedConversationKey,
    loadedWindowRevision,
    windowCommitVersion: readonly(windowCommitVersion),
    topicTurnRevision: readonly(topicTurnRevision),
    activeAnchorId: readonly(activeAnchorId),
    isLoadingHistory,
    hasMoreHistory,
    hasEvictedNewer,
    offlineGapBefore,
    followingLatest,
    setFollowingLatest,
    pinned,
    anchored,
    isDetachedFromLatest,
    anchorRemoved,
    replacementAnchorId,
    ready,
    canCommitConversation,
    findMessage,
    noteMessageChange,
    projectLiveMessage,
    removeMessage,
    replaceMessageAndTruncateAfter,
    truncateAfterIndex,
    confirmRegenerateTruncation,
    updateMessage,
    notifyStreamFinalized,
    ensureWindow,
    loadMoreHistory,
    loadNewerHistory,
    jumpToMessage,
    returnToLatest,
    reconcileWindow,
    handleHubTopicUpdated,
    handleHubAttachmentReady,
    resetHistoryForConversation,
  };
}
