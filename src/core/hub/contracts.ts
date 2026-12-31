export const HUB_PENDING_PLACEHOLDER_PREFIX = '__hub_pending__:' as const;

export const isOptimisticHubPlaceholderId = (id: string): boolean =>
  id.startsWith(HUB_PENDING_PLACEHOLDER_PREFIX);

export const HUB_EVENTS = {
  STATUS_CHANGED: 'vcp-hub-status-changed',
  DIRECTORY_UPDATED: 'vcp-hub-directory-updated',
  TOPIC_UPDATED: 'vcp-hub-topic-updated',
  AVATARS_UPDATED: 'vcp-hub-avatars-updated',
  BULK_PROGRESS: 'vcp-hub-bulk-progress',
  OUTBOX_CHANGED: 'vcp-hub-outbox-changed',
  OUTBOX_REJECTED: 'vcp-hub-outbox-rejected',
  TURN_FORKED: 'vcp-hub-turn-forked',
  ACTIVITY: 'vcp-hub-activity',
  ATTACHMENT_READY: 'vcp-hub-attachment-ready',
  ATTACHMENT_DOWNLOAD_PROGRESS: 'vcp-hub-attachment-download-progress',
  ATTACHMENT_UPLOAD_STATUS: 'vcp-hub-attachment-upload-status',
} as const;

export type HubEventName = (typeof HUB_EVENTS)[keyof typeof HUB_EVENTS];

export const HUB_COMMANDS = {
  ACCOUNT_LOGIN: 'hub_account_login',
  SWITCH_TO_STANDALONE: 'hub_switch_to_standalone',
  SKIP_LOGIN_ONBOARDING: 'hub_skip_login_onboarding',
  SYNC_NOW: 'hub_sync_now',
  START_BULK_CACHE: 'hub_start_bulk_cache',
  CANCEL_BULK_CACHE: 'hub_cancel_bulk_cache',
  GET_CACHE_SUMMARY: 'hub_get_cache_summary',
  GET_OUTBOX_STATUS: 'hub_get_outbox_status',
  RETRY_REJECTED_OUTBOX: 'hub_retry_rejected_outbox',
  CLEAR_REJECTED_OUTBOX: 'hub_clear_rejected_outbox',
  TEST_CONNECTION: 'hub_test_connection',
  DOWNLOAD_ATTACHMENT: 'hub_download_attachment',
} as const;

export type LoginConflictPolicy = 'use_cloud' | 'overwrite_cloud';

export type HubAccountLoginOutcome =
  | {
      status: 'applied';
      snapshot: import('../config/generated/config').ConfigSnapshot;
      restoredFromCloud: boolean;
      seededFromDesktop: boolean;
      pendingBlobDownloads: number;
    }
  | {
      status: 'conflict';
      cloudUpdatedAt: number;
    };

export type HubOwnerType = 'agent' | 'group';

export interface HubOwnerKeyDto {
  ownerType: HubOwnerType;
  ownerId: string;
}

export interface HubTopicKeyDto {
  ownerType: HubOwnerType;
  ownerId: string;
  topicId: string;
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

export interface HubStatusState {
  standaloneMode: boolean;
  configured: boolean;
  state: HubConnectionState;
  cdsReady: boolean;
  hubEpoch: string | null;
  lastAppliedSeq: number;
  statusRevision: number;
  lastError: string | null;
}

export interface HubStatusSnapshot extends HubStatusState {
  bulk?: HubBulkProgress;
}

export interface HubCacheSummary {
  totalActiveTopics: number;
  fullyCachedTopics: number;
  pendingTopics: number;
  cachedMessages: number;
}

export interface HubConnectionTestResult {
  ok: boolean;
  healthOk: boolean;
  infoOk: boolean;
  protocolVersion: number | null;
  cdsReady: boolean | null;
  hubEpoch: string | null;
  latestSeq: number | null;
  capabilities: string[];
  latencyMs: number;
  message: string;
}

export interface HubTurnForkedEvent {
  ownerType: HubOwnerType;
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

export interface HubDirectoryUpdatedEvent {
  kind: 'bootstrap' | 'changes';
  latestSeq: number;
  ownersChanged: boolean;
  dirtyTopics: HubTopicKeyDto[];
  archivedTopics: HubTopicKeyDto[];
  historyResetTopics: HubTopicKeyDto[];
  recoveredTopics: HubTopicKeyDto[];
  unboundTopics: HubTopicKeyDto[];
  softDeletedTopics: HubTopicKeyDto[];
}

export interface HubTopicUpdatedEvent {
  ownerType: HubOwnerType;
  ownerId: string;
  topicId: string;
  writtenMessages: number;
  historyReset: boolean;
}

export interface HubAvatarsUpdatedEvent {
  owners?: HubOwnerKeyDto[];
}

export interface HubActivityItem {
  ownerType: HubOwnerType;
  ownerId: string;
  topicId: string;
  speaker?: string | null;
  phase: string;
}

export type HubActivityEvent = HubActivityItem;

export type HubAttachmentDownloadMode = 'online' | 'offline' | 'disabled';

export interface HubAttachmentDownloadProgress {
  hash: string;
  phase: 'downloading' | 'processing' | string;
  downloadedBytes: number;
  totalBytes: number | null;
  progress: number | null;
}

export interface HubAttachmentDownloadResult {
  hash: string;
  internalPath: string;
  src: string;
  mimeType: string;
  size: number;
  thumbnailPath: string | null;
  status: 'ready' | string;
}

export interface HubAttachmentUploadStatusEvent {
  hash: string;
  status: 'uploading' | 'uploaded' | 'error';
  existing?: boolean | null;
  error?: string | null;
}

export interface HubEventPayloadMap {
  [HUB_EVENTS.STATUS_CHANGED]: HubStatusSnapshot;
  [HUB_EVENTS.DIRECTORY_UPDATED]: HubDirectoryUpdatedEvent;
  [HUB_EVENTS.TOPIC_UPDATED]: HubTopicUpdatedEvent;
  [HUB_EVENTS.AVATARS_UPDATED]: HubAvatarsUpdatedEvent;
  [HUB_EVENTS.BULK_PROGRESS]: HubBulkProgress;
  [HUB_EVENTS.OUTBOX_CHANGED]: HubOutboxStatusDto;
  [HUB_EVENTS.OUTBOX_REJECTED]: HubOutboxRejectedEvent;
  [HUB_EVENTS.TURN_FORKED]: HubTurnForkedEvent;
  [HUB_EVENTS.ACTIVITY]: HubActivityItem[];
  [HUB_EVENTS.ATTACHMENT_READY]: HubAttachmentDownloadResult;
  [HUB_EVENTS.ATTACHMENT_DOWNLOAD_PROGRESS]: HubAttachmentDownloadProgress;
  [HUB_EVENTS.ATTACHMENT_UPLOAD_STATUS]: HubAttachmentUploadStatusEvent;
}
