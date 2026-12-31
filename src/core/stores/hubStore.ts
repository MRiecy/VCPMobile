import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import {
  HUB_COMMANDS,
  type HubAccountLoginOutcome,
  type HubActivityItem,
  type HubAttachmentDownloadMode,
  type HubBulkProgress,
  type HubCacheSummary,
  type HubConnectionTestResult,
  type HubOutboxStatusDto,
  type HubStatusSnapshot,
  type HubStatusState,
  type LoginConflictPolicy,
} from '../hub/contracts';
import type { ConfigSnapshot } from '../config/generated/config';
import { useSettingsStore } from './settings';

export interface HubConnectionBadge {
  dot: string;
  ring: string;
  accent: string;
  accentBg: string;
  tag: string;
  tagClass: string;
  label: string;
  detail: string;
  meta: string;
}

export interface HubStatusApplyResult {
  applied: boolean;
  becameOnline: boolean;
  leftStandalone: boolean;
  becameOfflineOrStandalone: boolean;
  previousSeq: number;
  seqAdvanced: boolean;
}

export const createDefaultHubOutboxStatus = (): HubOutboxStatusDto => ({
  pendingCount: 0,
  inflightCount: 0,
  retryWaitCount: 0,
  rejectedCount: 0,
  deadLetterCount: 0,
  rejectedItems: [],
});

export const createDefaultHubBulkProgress = (): HubBulkProgress => ({
  status: 'idle',
  completedTopics: 0,
  totalTopics: 0,
  syncedMessages: 0,
  currentTopicId: null,
  lastError: null,
});

export const createDefaultHubStatus = (): HubStatusState => ({
  standaloneMode: true,
  configured: false,
  state: 'disabled',
  cdsReady: false,
  hubEpoch: null,
  lastAppliedSeq: 0,
  statusRevision: 0,
  lastError: null,
});

export const hubTopicScopeKey = (
  ownerType: 'agent' | 'group',
  ownerId: string,
  topicId: string,
) => JSON.stringify([ownerType, ownerId, topicId]);

export const useHubStore = defineStore('hub', () => {
  const status = ref<HubStatusState>(createDefaultHubStatus());
  const bulkProgress = ref<HubBulkProgress>(createDefaultHubBulkProgress());
  const outboxStatus = ref<HubOutboxStatusDto>(createDefaultHubOutboxStatus());
  const remoteActivities = ref<HubActivityItem[]>([]);

  let lastStatusRevision = 0;

  const isStandalone = computed(() => status.value.standaloneMode);
  const isHubMode = computed(() => !status.value.standaloneMode);
  const isOnline = computed(
    () => !status.value.standaloneMode && status.value.state === 'online' && status.value.cdsReady,
  );
  const isReconciling = computed(
    () => !status.value.standaloneMode && status.value.state === 'reconciling',
  );
  const downloadMode = computed<HubAttachmentDownloadMode>(() => {
    const hub = status.value;
    if (hub.standaloneMode || !hub.configured) return 'disabled';
    return isOnline.value ? 'online' : 'offline';
  });

  const isBulkRunning = computed(() => bulkProgress.value.status === 'running');
  const bulkProgressPercent = computed(() => {
    const p = bulkProgress.value;
    if (p.totalTopics <= 0) return 0;
    return Math.min(100, Math.round((p.completedTopics / p.totalTopics) * 100));
  });

  const bulkProgressText = computed(() => {
    const p = bulkProgress.value;
    if (p.status === 'running') {
      return `全量缓存中 ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
    }
    if (p.status === 'completed') {
      return `已完成 · ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
    }
    if (p.status === 'cancelled') {
      return `已暂停（支持断点续传） · ${p.completedTopics}/${p.totalTopics} 话题 · ${p.syncedMessages} 条`;
    }
    if (p.status === 'error') {
      return `缓存中断：${p.lastError || '未知错误'}`;
    }
    return '';
  });

  const connectionBadge = computed<HubConnectionBadge>(() => {
    const hub = status.value;
    if (hub.standaloneMode) {
      return {
        dot: 'bg-zinc-400 dark:bg-zinc-500',
        ring: 'ring-zinc-400/20',
        accent: 'border-l-gray-400',
        accentBg: '',
        tag: 'DISABLED',
        tagClass: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
        label: '单机模式',
        detail: '已停用 VChat 中枢连接与离线写队列',
        meta: '',
      };
    }
    if (hub.state === 'online' && hub.cdsReady) {
      return {
        dot: 'bg-emerald-500',
        ring: 'ring-emerald-500/20',
        accent: 'border-l-emerald-500',
        accentBg: 'bg-emerald-500',
        tag: 'ONLINE',
        tagClass: 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400',
        label: 'HUB ONLINE',
        detail: '实时目录、流式推送与同步通道均已就绪',
        meta: `CDS READY · SEQ #${hub.lastAppliedSeq}`,
      };
    }
    if (!hub.configured) {
      return {
        dot: 'bg-zinc-400 dark:bg-zinc-500',
        ring: 'ring-zinc-400/20',
        accent: 'border-l-gray-400',
        accentBg: '',
        tag: 'UNCONFIGURED',
        tagClass: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
        label: 'LOCAL FALLBACK',
        detail: '尚未配置中枢地址或访问令牌，本地变更已记入写队列',
        meta: '',
      };
    }
    return {
      dot: 'bg-zinc-400 dark:bg-zinc-500',
      ring: 'ring-zinc-400/20',
      accent: 'border-l-gray-400',
      accentBg: '',
      tag: hub.cdsReady ? 'FALLBACK' : 'OFFLINE',
      tagClass: 'bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]',
      label: 'LOCAL FALLBACK',
      detail: hub.lastError || '等待中枢重连，已自动回退本地通道',
      meta: hub.lastAppliedSeq > 0 ? `LAST SEQ #${hub.lastAppliedSeq}` : '',
    };
  });

  const outboxPendingCount = computed(
    () =>
      outboxStatus.value.pendingCount
      + outboxStatus.value.inflightCount
      + outboxStatus.value.retryWaitCount,
  );
  const outboxFailedCount = computed(
    () => outboxStatus.value.rejectedCount + outboxStatus.value.deadLetterCount,
  );
  const outboxTotalCount = computed(
    () => outboxPendingCount.value + outboxFailedCount.value,
  );

  const remoteBusyTopicKeys = computed(() => {
    const keys = new Set<string>();
    for (const item of remoteActivities.value) {
      keys.add(hubTopicScopeKey(item.ownerType, item.ownerId, item.topicId));
    }
    return keys;
  });

  const remoteBusyOwnerKeys = computed(() => {
    const keys = new Set<string>();
    for (const item of remoteActivities.value) {
      keys.add(`${item.ownerType}:${item.ownerId}`);
    }
    return keys;
  });

  const applyStatusSnapshot = (payload: HubStatusSnapshot): HubStatusApplyResult => {
    const incomingRevision =
      typeof payload.statusRevision === 'number' && Number.isFinite(payload.statusRevision)
        ? payload.statusRevision
        : 0;
    if (incomingRevision < lastStatusRevision) {
      return {
        applied: false,
        becameOnline: false,
        leftStandalone: false,
        becameOfflineOrStandalone: false,
        previousSeq: status.value.lastAppliedSeq,
        seqAdvanced: false,
      };
    }

    const previous = status.value;
    const wasOnline = !previous.standaloneMode && previous.state === 'online' && previous.cdsReady;
    const nowOnline = !payload.standaloneMode && payload.state === 'online' && payload.cdsReady;
    const leftStandalone = !payload.standaloneMode && previous.standaloneMode;
    const becameOnline = nowOnline && !wasOnline;
    const becameOfflineOrStandalone =
      payload.standaloneMode || (payload.state !== 'online' && payload.state !== 'reconciling');
    const previousSeq = previous.lastAppliedSeq;
    const seqAdvanced = payload.lastAppliedSeq > previousSeq;

    lastStatusRevision = incomingRevision;
    const nextStatus: HubStatusState = {
      standaloneMode: payload.standaloneMode,
      configured: payload.configured,
      state: payload.state,
      cdsReady: payload.cdsReady,
      hubEpoch: payload.hubEpoch,
      lastAppliedSeq: payload.lastAppliedSeq,
      statusRevision: incomingRevision,
      lastError: payload.lastError,
    };
    const statusFieldsChanged =
      previous.standaloneMode !== nextStatus.standaloneMode
      || previous.configured !== nextStatus.configured
      || previous.state !== nextStatus.state
      || previous.cdsReady !== nextStatus.cdsReady
      || previous.hubEpoch !== nextStatus.hubEpoch
      || previous.lastAppliedSeq !== nextStatus.lastAppliedSeq
      || previous.statusRevision !== nextStatus.statusRevision
      || previous.lastError !== nextStatus.lastError;
    if (statusFieldsChanged) {
      status.value = nextStatus;
    }

    if (payload.bulk) {
      bulkProgress.value = { ...payload.bulk };
    } else if (payload.standaloneMode) {
      bulkProgress.value = createDefaultHubBulkProgress();
    }

    if (payload.standaloneMode) {
      outboxStatus.value = createDefaultHubOutboxStatus();
    }
    if (becameOfflineOrStandalone) {
      remoteActivities.value = [];
    }

    return {
      applied: true,
      becameOnline,
      leftStandalone,
      becameOfflineOrStandalone,
      previousSeq,
      seqAdvanced,
    };
  };

  const applyBulkProgress = (progress: HubBulkProgress) => {
    bulkProgress.value = { ...progress };
  };

  const applyOutboxStatus = (payload: HubOutboxStatusDto) => {
    outboxStatus.value = {
      pendingCount: payload.pendingCount ?? 0,
      inflightCount: payload.inflightCount ?? 0,
      retryWaitCount: payload.retryWaitCount ?? 0,
      rejectedCount: payload.rejectedCount ?? 0,
      deadLetterCount: payload.deadLetterCount ?? 0,
      rejectedItems: Array.isArray(payload.rejectedItems) ? [...payload.rejectedItems] : [],
    };
  };

  const applyRemoteActivities = (items: HubActivityItem[] | null | undefined) => {
    if (status.value.standaloneMode || status.value.state === 'disabled' || !Array.isArray(items)) {
      remoteActivities.value = [];
      return;
    }
    remoteActivities.value = items.filter(
      (item): item is HubActivityItem =>
        Boolean(item)
        && (item.ownerType === 'agent' || item.ownerType === 'group')
        && typeof item.ownerId === 'string'
        && item.ownerId.length > 0
        && typeof item.topicId === 'string'
        && item.topicId.length > 0,
    );
  };

  // --- Unified Hub IPC Actions ---

  const refreshOutboxStatus = async (): Promise<HubOutboxStatusDto | null> => {
    if (status.value.standaloneMode) return null;
    try {
      const next = await invoke<HubOutboxStatusDto>(HUB_COMMANDS.GET_OUTBOX_STATUS);
      applyOutboxStatus(next);
      return next;
    } catch (err) {
      console.warn('[HubStore] Failed to refresh outbox status:', err);
      return null;
    }
  };

  const syncNow = async (): Promise<HubBulkProgress> => {
    const progress = await invoke<HubBulkProgress>(HUB_COMMANDS.SYNC_NOW);
    applyBulkProgress(progress);
    void refreshOutboxStatus();
    return progress;
  };

  const startBulkCache = async (): Promise<HubBulkProgress> => {
    const progress = await invoke<HubBulkProgress>(HUB_COMMANDS.START_BULK_CACHE);
    applyBulkProgress(progress);
    return progress;
  };

  const cancelBulkCache = async (): Promise<HubBulkProgress> => {
    const progress = await invoke<HubBulkProgress>(HUB_COMMANDS.CANCEL_BULK_CACHE);
    applyBulkProgress(progress);
    return progress;
  };

  const retryRejectedOutbox = async (): Promise<HubOutboxStatusDto> => {
    const next = await invoke<HubOutboxStatusDto>(HUB_COMMANDS.RETRY_REJECTED_OUTBOX, {});
    applyOutboxStatus(next);
    return next;
  };

  const clearRejectedOutbox = async (): Promise<HubOutboxStatusDto> => {
    const next = await invoke<HubOutboxStatusDto>(HUB_COMMANDS.CLEAR_REJECTED_OUTBOX, {});
    applyOutboxStatus(next);
    return next;
  };

  const testConnection = async (url: string, token: string): Promise<HubConnectionTestResult> => {
    return invoke<HubConnectionTestResult>(HUB_COMMANDS.TEST_CONNECTION, {
      url,
      token,
    });
  };

  const getCacheSummary = async (): Promise<HubCacheSummary> => {
    return invoke<HubCacheSummary>(HUB_COMMANDS.GET_CACHE_SUMMARY);
  };

  const accountLogin = async (
    url: string,
    username: string,
    password: string,
    conflictPolicy?: LoginConflictPolicy,
  ): Promise<HubAccountLoginOutcome> => {
    const outcome = await invoke<HubAccountLoginOutcome>(HUB_COMMANDS.ACCOUNT_LOGIN, {
      url,
      username,
      password,
      conflictPolicy: conflictPolicy ?? null,
    });
    if (outcome.status === 'applied') {
      useSettingsStore().acceptSnapshot(outcome.snapshot);
    }
    return outcome;
  };

  const switchToStandalone = async (): Promise<ConfigSnapshot> => {
    const snapshot = await invoke<ConfigSnapshot>(HUB_COMMANDS.SWITCH_TO_STANDALONE);
    useSettingsStore().acceptSnapshot(snapshot);
    return snapshot;
  };

  const skipLoginOnboarding = async (): Promise<ConfigSnapshot> => {
    const snapshot = await invoke<ConfigSnapshot>(HUB_COMMANDS.SKIP_LOGIN_ONBOARDING);
    useSettingsStore().acceptSnapshot(snapshot);
    return snapshot;
  };

  return {
    status,
    outboxStatus,
    remoteActivities,
    isStandalone,
    isHubMode,
    isOnline,
    isReconciling,
    downloadMode,
    bulkProgress,
    isBulkRunning,
    bulkProgressPercent,
    bulkProgressText,
    connectionBadge,
    outboxPendingCount,
    outboxFailedCount,
    outboxTotalCount,
    remoteBusyTopicKeys,
    remoteBusyOwnerKeys,
    applyStatusSnapshot,
    applyBulkProgress,
    applyOutboxStatus,
    applyRemoteActivities,
    refreshOutboxStatus,
    syncNow,
    startBulkCache,
    cancelBulkCache,
    retryRejectedOutbox,
    clearRejectedOutbox,
    testConnection,
    getCacheSummary,
    accountLogin,
    switchToStandalone,
    skipLoginOnboarding,
  };
});
