import { defineStore } from 'pinia';
import { onScopeDispose, ref } from 'vue';

const MAX_ACTIVE_TOASTS = 4;

export interface VcpNotification {
  id: string;
  type: 'info' | 'success' | 'warning' | 'error' | 'tool' | 'agent';
  title: string;
  message: string;
  timestamp: number;
  duration?: number; // 毫秒, 0 为永不消失
  isPreformatted?: boolean;
  actions?: { label: string; value: boolean; color: string }[];
  silent?: boolean;
  toastOnly?: boolean; // 仅作为 Toast 悬浮显示，不进入通知中心历史
  historyOnly?: boolean; // 仅进入通知中心历史，不弹出 Toast
  oncePerWebview?: boolean; // 固定 ID 在当前 WebView 中仅接受一次，不随历史清除而重置
  read?: boolean;
  rawPayload?: any; // 用于保存原始数据，方便处理 action
}

export interface VcpStatus {
  status: 'open' | 'closed' | 'error' | 'connecting' | 'connected' | 'disconnected' | 'ready' | 'initializing' | 'optimizing';
  message: string;
  source: string;
}

export type HubConnectionState = 'disabled' | 'online' | 'reconciling' | 'fallback';
export type HubBulkStatus = 'idle' | 'running' | 'completed' | 'cancelled' | 'error';

export interface HubBulkProgress {
  status: HubBulkStatus;
  completedTopics: number;
  totalTopics: number;
  syncedMessages: number;
  currentTopicId: string | null;
  lastError: string | null;
}

export interface HubStatusSnapshot {
  standaloneMode: boolean;
  configured: boolean;
  state: HubConnectionState;
  cdsReady: boolean;
  hubEpoch: string | null;
  lastAppliedSeq: number;
  lastError: string | null;
  autoCacheHistory: boolean;
  bulk: HubBulkProgress;
}

export interface HubCacheSummary {
  totalActiveTopics: number;
  fullyCachedTopics: number;
  pendingTopics: number;
  cachedMessages: number;
}

export interface HubTurnForkedEvent {
  ownerType: 'agent' | 'group';
  ownerId: string;
  sourceTopicId: string;
  newTopicId: string;
  title: string;
  migratedCount: number;
  reason: 'topic_archived' | 'topic_not_found';
}

export interface HubOutboxItemDto {
  opId: string;
  scopeKey: string;
  opType: string;
  ownerType: string;
  ownerId: string;
  topicId: string;
  targetId: string;
  status: string;
  retryCount: number;
  lastError?: string | null;
  createdAt: number;
  updatedAt: number;
}

export interface HubOutboxStatusDto {
  pendingCount: number;
  inflightCount: number;
  retryWaitCount: number;
  rejectedCount: number;
  deadLetterCount: number;
  rejectedItems: HubOutboxItemDto[];
}

export interface HubOutboxRejectedEvent {
  opId: string;
  opType: string;
  scopeKey: string;
  ownerType: string;
  ownerId: string;
  topicId: string;
  targetId: string;
  message: string;
}

const createDefaultHubOutboxStatus = (): HubOutboxStatusDto => ({
  pendingCount: 0,
  inflightCount: 0,
  retryWaitCount: 0,
  rejectedCount: 0,
  deadLetterCount: 0,
  rejectedItems: [],
});

const createDefaultHubBulkProgress = (): HubBulkProgress => ({
  status: 'idle',
  completedTopics: 0,
  totalTopics: 0,
  syncedMessages: 0,
  currentTopicId: null,
  lastError: null,
});

const createDefaultHubStatus = (): HubStatusSnapshot => ({
  standaloneMode: false,
  configured: false,
  state: 'fallback',
  cdsReady: false,
  hubEpoch: null,
  lastAppliedSeq: 0,
  lastError: null,
  autoCacheHistory: false,
  bulk: createDefaultHubBulkProgress(),
});

export const useNotificationStore = defineStore('notification', () => {
  const historyList = ref<VcpNotification[]>([]);
  const activeToasts = ref<VcpNotification[]>([]);
  const unreadCount = ref(0);
  const isDrawerOpen = ref(false);

  const vcpStatus = ref<VcpStatus>({
    status: 'connecting',
    message: '等待初始化...',
    source: 'VCPLog'
  });

  const vcpCoreStatus = ref<VcpStatus>({
    status: 'connecting',
    message: '核心引擎初始化...',
    source: 'Core'
  });

  const hubStatus = ref<HubStatusSnapshot>(createDefaultHubStatus());
  const hubOutboxStatus = ref<HubOutboxStatusDto>(createDefaultHubOutboxStatus());

  const updateStatus = (payload: VcpStatus) => {
    vcpStatus.value = payload;
  };

  const updateCoreStatus = (payload: VcpStatus) => {
    // Rust bootstraps once per process. A late snapshot or event may still describe its startup.
    const current = vcpCoreStatus.value.status;
    if ((current === 'ready' || current === 'error') &&
        (payload.status === 'initializing' || payload.status === 'optimizing')) return;
    vcpCoreStatus.value = payload;
  };

  const updateHubStatus = (payload: HubStatusSnapshot) => {
    hubStatus.value = {
      ...payload,
      bulk: payload.bulk ? { ...payload.bulk } : hubStatus.value.bulk,
    };
    if (payload.standaloneMode) {
      hubOutboxStatus.value = createDefaultHubOutboxStatus();
    }
  };

  const updateHubBulkProgress = (progress: HubBulkProgress) => {
    hubStatus.value = {
      ...hubStatus.value,
      bulk: { ...progress },
    };
  };

  const updateHubOutboxStatus = (payload: HubOutboxStatusDto) => {
    hubOutboxStatus.value = {
      pendingCount: payload.pendingCount ?? 0,
      inflightCount: payload.inflightCount ?? 0,
      retryWaitCount: payload.retryWaitCount ?? 0,
      rejectedCount: payload.rejectedCount ?? 0,
      deadLetterCount: payload.deadLetterCount ?? 0,
      rejectedItems: Array.isArray(payload.rejectedItems) ? [...payload.rejectedItems] : [],
    };
  };

  const toastTimers = new Set<ReturnType<typeof setTimeout>>();
  const acceptedOnceIds = new Set<string>();

  const addNotification = (payload: Partial<VcpNotification>) => {
    if (payload.silent) return;

    // 告知记忆属于当前 Store，不依赖 Toast、历史留存或用户是否已读。
    if (payload.oncePerWebview && payload.id) {
      if (acceptedOnceIds.has(payload.id)) return;
      acceptedOnceIds.add(payload.id);
    }

    // --- 单例抑制逻辑 (P0 级别优化) ---
    // 如果提供了固定 ID (如 vcp_hub_outbox_rejected)，则尝试查找并更新现有 Toast
    if (payload.id) {
      // 1) 检查当前活动 Toast：如果同 ID 已在展示，直接原地更新
      const existingIndex = activeToasts.value.findIndex(t => t.id === payload.id);
      if (existingIndex !== -1) {
        const updated = {
          ...activeToasts.value[existingIndex],
          ...payload,
          timestamp: Date.now(),
          id: payload.id || activeToasts.value[existingIndex].id,
        } as VcpNotification;
        activeToasts.value[existingIndex] = updated;

        if (updated.duration !== 0) {
          const timer = setTimeout(() => {
            activeToasts.value = activeToasts.value.filter(t => t.id !== updated.id);
          }, updated.duration || 3000);
          toastTimers.add(timer);
        }
        return;
      }

      // 2) 检查历史记录：如果同 ID 在 30s 冷却窗口内已出现过，抑制新 Toast
      const recentHistory = historyList.value.find(
        n => n.id === payload.id && (Date.now() - n.timestamp) < 30_000
      );
      if (recentHistory) {
        // 更新历史条目核心字段，但不弹出新 Toast
        recentHistory.timestamp = Date.now();
        recentHistory.title = payload.title || recentHistory.title;
        recentHistory.type = payload.type || recentHistory.type;
        recentHistory.message = payload.message || recentHistory.message;
        recentHistory.isPreformatted = payload.isPreformatted !== undefined ? payload.isPreformatted : recentHistory.isPreformatted;
        recentHistory.actions = payload.actions || recentHistory.actions;
        recentHistory.rawPayload = payload.rawPayload || recentHistory.rawPayload;
        return;
      }
    }

    const id = payload.id || Math.random().toString(36).substring(2, 9);
    const timestamp = Date.now();
    const notification: VcpNotification = {
      timestamp,
      read: false,
      title: payload.title || 'VCP Notification',
      message: payload.message || '',
      type: payload.type || 'info',
      ...payload,
      id,
    } as VcpNotification;

    // 1. 如果不是纯 Toast，则入历史列表（置顶）并增加未读数
    if (!payload.toastOnly) {
      // 历史列表也进行 ID 查重，防止列表膨胀
      const historyIndex = historyList.value.findIndex(n => n.id === id);
      if (historyIndex !== -1) {
        historyList.value[historyIndex] = notification;
      } else {
        historyList.value.unshift(notification);
        if (historyList.value.length > 100) historyList.value.pop();
        unreadCount.value++;
      }
    }

    // 2. 推入活动气泡 (抽屉打开时抑制常规入库通知的 Toast；toastOnly 不入历史列表，仍需弹出反馈)
    if ((!isDrawerOpen.value || payload.toastOnly) && !payload.historyOnly) {
      // 超出上限时按 FIFO 淘汰最旧气泡，通知历史不受影响。
      activeToasts.value = [...activeToasts.value, notification].slice(-MAX_ACTIVE_TOASTS);

      // 3. 自动移除逻辑 (如果 duration 为 0 则不自动消失)
      if (notification.duration !== 0) {
        const timer = setTimeout(() => {
          activeToasts.value = activeToasts.value.filter(t => t.id !== id);
        }, notification.duration || 3000);
        toastTimers.add(timer);
      }
    }
  };

  const clearHistory = () => {
    historyList.value = [];
    unreadCount.value = 0;
  };

  const removeHistoryItem = (id: string) => {
    const removed = historyList.value.find(n => n.id === id);
    if (removed && !removed.read) {
      unreadCount.value = Math.max(0, unreadCount.value - 1);
    }
    historyList.value = historyList.value.filter(n => n.id !== id);
  };

  const markAllRead = () => {
    historyList.value.forEach(n => n.read = true);
    unreadCount.value = 0;
  };

  /**
   * 执行通知动作（如：审批）
   * 将业务逻辑从 UI 组件下沉到 Store，确保状态一致性
   */
  const executeAction = async (notificationId: string, action: { label: string; value: any }, reason?: string) => {
    const item = historyList.value.find(n => n.id === notificationId);
    if (!item) return;

    if (item.type === 'warning' && item.rawPayload?.type === 'tool_approval_request') {
      const responseData: any = {
        requestId: item.rawPayload.data.requestId,
        approved: action.value
      };

      const trimmedReason = reason?.trim();
      if (trimmedReason) {
        responseData.reason = trimmedReason;
      }

      const response = {
        type: 'tool_approval_response',
        data: responseData
      };

      try {
        const { invoke } = await import('@tauri-apps/api/core');
        // 通过 vcp_log_service 接口回传
        await invoke('send_vcp_log_message', { payload: response });

        // 处理后 UI 反馈：清空按钮并从 Toast 移除
        item.actions = [];
        item.message = `[已处理] 操作: ${action.label}${trimmedReason ? ` (理由: ${trimmedReason})` : ''}`;
        activeToasts.value = activeToasts.value.filter(t => t.id !== item.id);
      } catch (e) {
        console.error('[NotificationStore] Action failed:', e);
      }
    }
  };

  // 幽灵 Toast 清理机制 (每 30s 检查一次)
  const ghostCleanupInterval = setInterval(() => {
    const now = Date.now();
    activeToasts.value = activeToasts.value.filter(toast => {
      // duration === 0 为审批类通知，不应被清理
      if (toast.duration === 0) return true;
      const duration = toast.duration || 3000;
      return now - toast.timestamp < duration + 5000; // 冗余 5s 后强制清理
    });
  }, 30000);

  onScopeDispose(() => {
    clearInterval(ghostCleanupInterval);
    toastTimers.forEach(clearTimeout);
    toastTimers.clear();
  });

  return {
    historyList,
    activeToasts,
    unreadCount,
    isDrawerOpen,
    vcpStatus,
    vcpCoreStatus,
    hubStatus,
    hubOutboxStatus,
    updateStatus,
    updateCoreStatus,
    updateHubStatus,
    updateHubBulkProgress,
    updateHubOutboxStatus,
    addNotification,
    clearHistory,
    removeHistoryItem,
    markAllRead,
    executeAction
  };
});
