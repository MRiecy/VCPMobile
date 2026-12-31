import { defineStore } from 'pinia';
import { onScopeDispose, watch } from 'vue';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import {
  HUB_EVENTS,
  type HubActivityItem,
  type HubAttachmentDownloadProgress,
  type HubAttachmentDownloadResult,
  type HubAttachmentFailedEvent,
  type HubAttachmentUploadStatusEvent,
  type HubAvatarsUpdatedEvent,
  type HubDirectoryUpdatedEvent,
  type HubEventPayloadMap,
  type HubStatusSnapshot,
  type HubTopicKeyDto,
  type HubTopicUpdatedEvent,
} from './contracts';
import { useHubStore, type HubStatusApplyResult } from '../stores/hubStore';
import { useAppLifecycleStore, type SystemSnapshotDto } from '../stores/appLifecycle';
import { useAssistantStore } from '../stores/assistant';
import { useAvatarStore } from '../stores/avatar';
import { useTopicStore } from '../stores/topicListManager';
import { useChatSessionStore } from '../stores/chatSessionStore';
import { useChatHistoryStore } from '../stores/chatHistoryStore';
import { useChatStreamStore } from '../stores/chatStreamStore';
import { useAttachmentStore } from '../stores/attachmentStore';
import { useNotificationStore } from '../stores/notification';
import { checkAndPromptPendingConfigRestore } from '../../features/settings/useConfigBackup';

interface PendingDirectoryDirty {
  hasPending: boolean;
  kind: 'bootstrap' | 'changes';
  latestSeq: number;
  ownersChanged: boolean;
  dirtyTopics: Map<string, HubTopicKeyDto>;
  archivedTopics: Map<string, HubTopicKeyDto>;
  historyResetTopics: Map<string, HubTopicKeyDto>;
  recoveredTopics: Map<string, HubTopicKeyDto>;
  unboundTopics: Map<string, HubTopicKeyDto>;
  softDeletedTopics: Map<string, HubTopicKeyDto>;
}

const topicKeyId = (key: HubTopicKeyDto) =>
  `${key.ownerType}:${key.ownerId}:${key.topicId}`;

const createPendingDirectoryDirty = (): PendingDirectoryDirty => ({
  hasPending: false,
  kind: 'changes',
  latestSeq: 0,
  ownersChanged: false,
  dirtyTopics: new Map(),
  archivedTopics: new Map(),
  historyResetTopics: new Map(),
  recoveredTopics: new Map(),
  unboundTopics: new Map(),
  softDeletedTopics: new Map(),
});

const mergeTopicKeyList = (
  target: Map<string, HubTopicKeyDto>,
  items: HubTopicKeyDto[] | undefined,
) => {
  if (!Array.isArray(items)) return;
  for (const item of items) {
    if (
      item
      && (item.ownerType === 'agent' || item.ownerType === 'group')
      && typeof item.ownerId === 'string'
      && typeof item.topicId === 'string'
    ) {
      target.set(topicKeyId(item), item);
    }
  }
};

const listMatchesOwner = (
  items: HubTopicKeyDto[] | undefined,
  ownerType: 'agent' | 'group',
  ownerId: string,
): boolean =>
  Array.isArray(items)
  && items.some((item) => item.ownerType === ownerType && item.ownerId === ownerId);

const listMatchesTopic = (
  items: HubTopicKeyDto[] | undefined,
  ownerType: 'agent' | 'group',
  ownerId: string,
  topicId: string,
): boolean =>
  Array.isArray(items)
  && items.some(
    (item) =>
      item.ownerType === ownerType
      && item.ownerId === ownerId
      && item.topicId === topicId,
  );

/**
 * 全前端唯一的 VChat Hub 事件桥与归约器：
 * 1. 独占注册全部 `vcp-hub-*` Tauri 事件监听，消灭碎片监听与重复订阅；
 * 2. 缓冲冷启动未 READY 期间的目录/头像/上线事件，进入 READY 后合并冲刷一次；
 * 3. 按 ownersChanged 与命中当前 owner 的话题清单做原地无闪烁增量刷新；
 * 4. 监测 offline -> online 跃迁自动解除 chatWindow.offlineGapBefore 翻页死锁；
 * 5. 提供 reconcileOnForeground() 在回前台时以 statusRevision 单次快照对账。
 */
export const useHubBridge = defineStore('hubBridge', () => {
  const hubStore = useHubStore();
  const lifecycleStore = useAppLifecycleStore();
  const assistantStore = useAssistantStore();
  const avatarStore = useAvatarStore();
  const topicStore = useTopicStore();
  const sessionStore = useChatSessionStore();
  const historyStore = useChatHistoryStore();
  const streamStore = useChatStreamStore();
  const attachmentStore = useAttachmentStore();
  const notificationStore = useNotificationStore();

  let mounted = false;
  let disposed = false;
  let mountPromise: Promise<void> | null = null;
  let lastObservedSeq = 0;
  let pendingDirectoryDirty = createPendingDirectoryDirty();
  let pendingAvatarsDirty = false;
  let pendingOnlineRecovery = false;
  const unlisteners: UnlistenFn[] = [];
  let unregisterSnapshotConsumer: (() => void) | null = null;
  let stopReadyWatch: (() => void) | null = null;

  const handleBecameOnline = () => {
    if (disposed) return;
    if (lifecycleStore.state !== 'READY') {
      pendingOnlineRecovery = true;
      return;
    }

    const selected = sessionStore.currentSelectedItem;
    if (selected?.id && (selected.type === 'agent' || selected.type === 'group')) {
      void topicStore.loadArchivedTopics(selected.id, selected.type).catch(() => {});
    }

    // P0-5: 离线触顶上线翻页死锁解锁 —— 恢复在线后若当前窗口存在 offlineGapBefore，
    // 自动 reconcileWindow(false) 刷新窗口边界以恢复上拉分页。
    if (historyStore.ready && historyStore.offlineGapBefore) {
      void historyStore.reconcileWindow(false).catch((error) => {
        console.warn('[HubBridge] Online offlineGapBefore recovery failed:', error);
      });
    }
  };

  const applyHubSnapshot = (payload: HubStatusSnapshot): HubStatusApplyResult => {
    const diff = hubStore.applyStatusSnapshot(payload);
    if (!diff.applied) return diff;

    if (payload.standaloneMode) {
      attachmentStore.clearAllHubUploads();
    }
    if (diff.becameOfflineOrStandalone) {
      streamStore.clearAllOptimisticHubPlaceholders();
    }
    if (diff.leftStandalone || diff.becameOnline) {
      void hubStore.refreshOutboxStatus();
    }
    if (diff.becameOnline) {
      handleBecameOnline();
    }
    return diff;
  };

  const applyDirectoryUpdate = (payload: HubDirectoryUpdatedEvent) => {
    if (disposed || !payload) return;

    if (typeof payload.latestSeq === 'number' && payload.latestSeq > lastObservedSeq) {
      lastObservedSeq = payload.latestSeq;
    }

    const isBootstrap = payload.kind === 'bootstrap';
    if (isBootstrap || payload.ownersChanged) {
      void assistantStore
        .fetchAgentsAndGroups()
        .then(() => {
          sessionStore.reconcileCurrentConversation();
          return checkAndPromptPendingConfigRestore();
        })
        .catch((err) => console.warn('[HubBridge] Directory owner refresh failed:', err));
    } else {
      void assistantStore
        .refreshUnreadCounts()
        .catch((err) => console.warn('[HubBridge] Directory unread refresh failed:', err));
    }

    const selected = sessionStore.currentSelectedItem;
    if (selected?.id && (selected.type === 'agent' || selected.type === 'group')) {
      const ownerType = selected.type;
      const ownerId = selected.id;
      const hasArchivedForOwner = listMatchesOwner(payload.archivedTopics, ownerType, ownerId);
      const affectsOwnerTopics =
        isBootstrap
        || listMatchesOwner(payload.dirtyTopics, ownerType, ownerId)
        || hasArchivedForOwner
        || listMatchesOwner(payload.softDeletedTopics, ownerType, ownerId)
        || listMatchesOwner(payload.unboundTopics, ownerType, ownerId)
        || listMatchesOwner(payload.recoveredTopics, ownerType, ownerId)
        || listMatchesOwner(payload.historyResetTopics, ownerType, ownerId);

      if (affectsOwnerTopics) {
        void topicStore
          .refreshTopicListSilent(ownerId, ownerType)
          .catch((err) => console.warn('[HubBridge] Silent topic refresh failed:', err));
      }

      if (hasArchivedForOwner) {
        void topicStore
          .handleArchivedTopicsEvent(ownerId, ownerType, payload.archivedTopics)
          .catch((err) => console.warn('[HubBridge] Archived topic sync failed:', err));
      } else if (isBootstrap && hubStore.isOnline) {
        void topicStore.loadArchivedTopics(ownerId, ownerType).catch(() => {});
      }
    }

    const activeKey = sessionStore.currentConversationKey;
    if (
      activeKey
      && listMatchesTopic(
        payload.historyResetTopics,
        activeKey.ownerType,
        activeKey.ownerId,
        activeKey.topicId,
      )
    ) {
      historyStore.handleHubTopicUpdated({
        ownerType: activeKey.ownerType,
        ownerId: activeKey.ownerId,
        topicId: activeKey.topicId,
        writtenMessages: 0,
        historyReset: true,
      });
    }
  };

  const enqueueDirectoryDirty = (payload: HubDirectoryUpdatedEvent) => {
    pendingDirectoryDirty.hasPending = true;
    if (payload.kind === 'bootstrap') {
      pendingDirectoryDirty.kind = 'bootstrap';
    }
    if (typeof payload.latestSeq === 'number' && payload.latestSeq > pendingDirectoryDirty.latestSeq) {
      pendingDirectoryDirty.latestSeq = payload.latestSeq;
    }
    if (payload.ownersChanged) {
      pendingDirectoryDirty.ownersChanged = true;
    }
    mergeTopicKeyList(pendingDirectoryDirty.dirtyTopics, payload.dirtyTopics);
    mergeTopicKeyList(pendingDirectoryDirty.archivedTopics, payload.archivedTopics);
    mergeTopicKeyList(pendingDirectoryDirty.historyResetTopics, payload.historyResetTopics);
    mergeTopicKeyList(pendingDirectoryDirty.recoveredTopics, payload.recoveredTopics);
    mergeTopicKeyList(pendingDirectoryDirty.unboundTopics, payload.unboundTopics);
    mergeTopicKeyList(pendingDirectoryDirty.softDeletedTopics, payload.softDeletedTopics);
  };

  const flushPendingBeforeReady = () => {
    if (disposed || lifecycleStore.state !== 'READY') return;

    if (pendingDirectoryDirty.hasPending) {
      const merged: HubDirectoryUpdatedEvent = {
        kind: pendingDirectoryDirty.kind,
        latestSeq: pendingDirectoryDirty.latestSeq,
        ownersChanged: pendingDirectoryDirty.ownersChanged,
        dirtyTopics: [...pendingDirectoryDirty.dirtyTopics.values()],
        archivedTopics: [...pendingDirectoryDirty.archivedTopics.values()],
        historyResetTopics: [...pendingDirectoryDirty.historyResetTopics.values()],
        recoveredTopics: [...pendingDirectoryDirty.recoveredTopics.values()],
        unboundTopics: [...pendingDirectoryDirty.unboundTopics.values()],
        softDeletedTopics: [...pendingDirectoryDirty.softDeletedTopics.values()],
      };
      pendingDirectoryDirty = createPendingDirectoryDirty();
      applyDirectoryUpdate(merged);
    }

    if (pendingAvatarsDirty) {
      pendingAvatarsDirty = false;
      void avatarStore
        .preloadMetadata()
        .catch((err) => console.warn('[HubBridge] Buffered avatar metadata refresh failed:', err));
    }

    if (pendingOnlineRecovery) {
      pendingOnlineRecovery = false;
      if (hubStore.isOnline) {
        handleBecameOnline();
      }
    }
  };

  const applySystemSnapshot = (
    snapshot: SystemSnapshotDto,
    options: { foregroundResume?: boolean } = {},
  ) => {
    if (disposed) return;

    const prevSeq = lastObservedSeq;
    let statusDiff: HubStatusApplyResult | null = null;

    if (snapshot.hub) {
      statusDiff = applyHubSnapshot(snapshot.hub);
      if (statusDiff.applied && snapshot.hub.lastAppliedSeq > lastObservedSeq) {
        lastObservedSeq = snapshot.hub.lastAppliedSeq;
      }
    }

    if (snapshot.hubActivities !== undefined) {
      hubStore.applyRemoteActivities(snapshot.hubActivities);
    }

    if (
      options.foregroundResume
      && lifecycleStore.state === 'READY'
      && snapshot.hub
      && !snapshot.hub.standaloneMode
    ) {
      const seqAdvancedSinceLastSeen =
        statusDiff?.applied && snapshot.hub.lastAppliedSeq > prevSeq;

      if (seqAdvancedSinceLastSeen) {
        void assistantStore
          .fetchAgentsAndGroups()
          .then(() => {
            sessionStore.reconcileCurrentConversation();
          })
          .catch((err) => console.warn('[HubBridge] Foreground owner refresh failed:', err));
        void avatarStore
          .preloadMetadata()
          .catch((err) => console.warn('[HubBridge] Foreground avatar refresh failed:', err));

        const selected = sessionStore.currentSelectedItem;
        if (selected?.id && (selected.type === 'agent' || selected.type === 'group')) {
          void topicStore
            .refreshTopicListSilent(selected.id, selected.type)
            .catch((err) => console.warn('[HubBridge] Foreground topic refresh failed:', err));
          if (hubStore.isOnline) {
            void topicStore.loadArchivedTopics(selected.id, selected.type).catch(() => {});
          }
        }

        if (historyStore.ready) {
          void historyStore.reconcileWindow(false).catch((err) => {
            console.warn('[HubBridge] Foreground active window reconcile failed:', err);
          });
        }
      } else if (
        !statusDiff?.becameOnline
        && hubStore.isOnline
        && historyStore.ready
        && historyStore.offlineGapBefore
      ) {
        void historyStore.reconcileWindow(false).catch((err) => {
          console.warn('[HubBridge] Foreground offlineGapBefore reconcile failed:', err);
        });
      }
    }
  };

  /**
   * 后台切前台统一对账入口：通过单次 `get_system_snapshot` 用 `statusRevision`
   * 无竞态恢复 Hub 状态、bulk 进度与远端活动，并在水位推进时增量刷新侧栏与当前窗口。
   */
  const reconcileOnForeground = async () => {
    if (disposed) return;
    await lifecycleStore.hydrateSystemStatus({ foregroundResume: true });
  };

  const registerListener = <K extends keyof HubEventPayloadMap>(
    eventName: K,
    handler: (payload: HubEventPayloadMap[K]) => void,
  ): Promise<void> =>
    listen<HubEventPayloadMap[K]>(eventName, ({ payload }) => {
      if (!disposed) handler(payload);
    })
      .then((unlisten) => {
        if (disposed || !mounted) {
          unlisten();
        } else {
          unlisteners.push(unlisten);
        }
      })
      .catch((err) => {
        console.warn(`[HubBridge] Failed to register listener ${eventName}:`, err);
      });

  const mount = async (): Promise<void> => {
    if (disposed) return;
    if (mounted) return mountPromise ?? Promise.resolve();

    mounted = true;
    unregisterSnapshotConsumer = lifecycleStore.registerSnapshotConsumer(applySystemSnapshot);
    stopReadyWatch = watch(
      () => lifecycleStore.state,
      (next, previous) => {
        if (next === 'READY' && previous !== 'READY') {
          flushPendingBeforeReady();
        }
      },
    );

    const setup = Promise.all([
      registerListener(HUB_EVENTS.STATUS_CHANGED, (payload) => {
        if (!payload) return;
        const diff = applyHubSnapshot(payload);
        if (diff.applied && payload.lastAppliedSeq > lastObservedSeq) {
          lastObservedSeq = payload.lastAppliedSeq;
        }
      }),
      registerListener(HUB_EVENTS.BULK_PROGRESS, (payload) => {
        if (payload) hubStore.applyBulkProgress(payload);
      }),
      registerListener(HUB_EVENTS.OUTBOX_CHANGED, (payload) => {
        if (payload) hubStore.applyOutboxStatus(payload);
      }),
      registerListener(HUB_EVENTS.OUTBOX_REJECTED, (payload) => {
        console.warn('[HubBridge] Hub outbox rejected:', payload);
        notificationStore.addNotification({
          id: 'vcp_hub_outbox_rejected',
          type: 'warning',
          title: '同步冲突已刷新',
          message: '桌面端状态已变更，已自动刷新',
          toastOnly: true,
          duration: 4500,
        });
        void hubStore.refreshOutboxStatus();
      }),
      registerListener(HUB_EVENTS.TURN_FORKED, (payload) => {
        if (!payload) return;
        const reasonLabel =
          payload.reason === 'topic_archived' ? '原话题已在桌面归档' : '原话题已在桌面移除';
        notificationStore.addNotification({
          id: `vcp_hub_turn_forked_${payload.newTopicId}`,
          type: 'info',
          title: '离线续聊已另建话题',
          message: `${reasonLabel}，${payload.migratedCount} 条离线消息已保存至「${payload.title}」`,
          toastOnly: true,
          duration: 5000,
        });
        const forkedKey: HubTopicKeyDto = {
          ownerType: payload.ownerType,
          ownerId: payload.ownerId,
          topicId: payload.newTopicId,
        };
        if (lifecycleStore.state !== 'READY') {
          enqueueDirectoryDirty({
            kind: 'changes',
            latestSeq: lastObservedSeq,
            ownersChanged: false,
            dirtyTopics: [forkedKey],
            archivedTopics: [],
            historyResetTopics: [],
            recoveredTopics: [],
            unboundTopics: [],
            softDeletedTopics: [],
          });
          return;
        }
        const selected = sessionStore.currentSelectedItem;
        if (selected?.id === payload.ownerId && selected.type === payload.ownerType) {
          void topicStore
            .refreshTopicListSilent(payload.ownerId, payload.ownerType)
            .catch((err) => console.warn('[HubBridge] Turn fork topic refresh failed:', err));
        }
      }),
      registerListener(HUB_EVENTS.DIRECTORY_UPDATED, (payload) => {
        if (!payload) return;
        if (lifecycleStore.state !== 'READY') {
          enqueueDirectoryDirty(payload);
          return;
        }
        applyDirectoryUpdate(payload);
      }),
      registerListener(HUB_EVENTS.AVATARS_UPDATED, (payload: HubAvatarsUpdatedEvent) => {
        if (payload?.owners && payload.owners.length === 0) return;
        if (lifecycleStore.state !== 'READY') {
          pendingAvatarsDirty = true;
          return;
        }
        void avatarStore
          .preloadMetadata()
          .catch((err) => console.warn('[HubBridge] Avatar metadata refresh failed:', err));
      }),
      registerListener(HUB_EVENTS.TOPIC_UPDATED, (payload: HubTopicUpdatedEvent) => {
        if (!payload) return;
        historyStore.handleHubTopicUpdated(payload);
      }),
      registerListener(HUB_EVENTS.ACTIVITY, (payload: HubActivityItem[]) => {
        hubStore.applyRemoteActivities(payload);
      }),
      registerListener(
        HUB_EVENTS.ATTACHMENT_DOWNLOAD_PROGRESS,
        (payload: HubAttachmentDownloadProgress) => {
          attachmentStore.handleHubDownloadProgress(payload);
        },
      ),
      registerListener(HUB_EVENTS.ATTACHMENT_FAILED, (payload: HubAttachmentFailedEvent) => {
        attachmentStore.handleHubDownloadFailed(payload);
      }),
      registerListener(HUB_EVENTS.ATTACHMENT_READY, (payload: HubAttachmentDownloadResult) => {
        attachmentStore.handleHubAttachmentReady(payload);
        historyStore.handleHubAttachmentReady(payload);
      }),
      registerListener(
        HUB_EVENTS.ATTACHMENT_UPLOAD_STATUS,
        (payload: HubAttachmentUploadStatusEvent) => {
          attachmentStore.handleHubUploadStatus(payload);
        },
      ),
    ]).then(() => undefined);

    mountPromise = setup;
    return setup;
  };

  const unmount = () => {
    mounted = false;
    mountPromise = null;
    stopReadyWatch?.();
    stopReadyWatch = null;
    unregisterSnapshotConsumer?.();
    unregisterSnapshotConsumer = null;
    for (const unlisten of unlisteners) {
      unlisten();
    }
    unlisteners.length = 0;
  };

  onScopeDispose(() => {
    disposed = true;
    unmount();
  });

  return {
    mount,
    unmount,
    applySystemSnapshot,
    reconcileOnForeground,
  };
});
