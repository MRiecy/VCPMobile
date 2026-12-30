<script setup lang="ts">
import { computed, onUnmounted, ref } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { Link2 } from '@lucide/vue';
import { shareFileNative, type NativeFileActionResult } from 'tauri-plugin-vcp-mobile';
import AttachmentCard from './AttachmentCard.vue';
import AttachmentViewer from './AttachmentViewer.vue';
import { isInlineImage, isInlineText } from './attachmentMeta';
import { useAttachmentStore } from '../../../core/stores/attachmentStore';
import { useChatHistoryStore } from '../../../core/stores/chatHistoryStore';
import { useChatSessionStore } from '../../../core/stores/chatSessionStore';
import { useOverlayStore } from '../../../core/stores/overlay';
import { useNotificationStore } from '../../../core/stores/notification';
import { isAndroid, isIOS } from '../../../core/utils/platform';
import type {
  Attachment,
  HubAttachmentDownloadMode,
  HubAttachmentDownloadProgress,
  HubAttachmentUploadStatusEvent,
  LiveReferenceMeta,
} from '../../../core/types/chat';

const props = withDefaults(
  defineProps<{
    attachments: Attachment[];
    liveReferences?: LiveReferenceMeta[];
    variant?: 'message' | 'staged';
    messageId?: string;
    topicId?: string;
    removable?: boolean;
    hideable?: boolean;
  }>(),
  {
    variant: 'message',
    removable: undefined,
    hideable: undefined,
  },
);

const liveSourceLabel = (source: string): string => {
  switch (source) {
    case 'workspace':
      return '工作区 · 实时引用';
    case 'external':
      return '外部 · 实时引用';
    case 'note':
    default:
      return '笔记 · 实时引用';
  }
};

const emit = defineEmits<{
  (e: 'remove', index: number): void;
  (e: 'toggle-hidden', index: number): void;
}>();

const isViewerOpen = ref(false);
const activeFile = ref<Attachment | null>(null);
const nativeBusy = ref(false);
const unsupportedPreviewPath = ref('');

const overlayStore = useOverlayStore();
const notificationStore = useNotificationStore();
const attachmentStore = useAttachmentStore();
const sessionStore = useChatSessionStore();

let disposed = false;
let selectionToken = 0;
onUnmounted(() => {
  disposed = true;
});

const hubDownloadMode = computed<HubAttachmentDownloadMode>(() => {
  const hub = notificationStore.hubStatus;
  if (hub.standaloneMode || !hub.configured) return 'disabled';
  return hub.state === 'online' && hub.cdsReady ? 'online' : 'offline';
});

const getDownloadState = (att: Attachment): HubAttachmentDownloadProgress | null => {
  if (att.status !== 'desktop_only' || !att.hash) return null;
  return attachmentStore.hubDownloads[att.hash.trim().toLowerCase()] ?? null;
};

const getUploadState = (att: Attachment): HubAttachmentUploadStatusEvent | null => {
  if (!att.hash || notificationStore.hubStatus.standaloneMode) return null;
  return attachmentStore.hubUploads[att.hash.trim().toLowerCase()] ?? null;
};

const canRemove = () =>
  props.removable ?? (props.variant === 'staged' || !!props.messageId);

const canToggleHidden = (att: Attachment) => {
  if (props.hideable === false) return false;
  if (props.variant === 'staged') return true;
  return Boolean(props.messageId && props.topicId && att.hash);
};

const openReadyAttachment = (att: Attachment) => {
  unsupportedPreviewPath.value = '';
  activeFile.value = att;

  if (isInlineImage(att) || isInlineText(att)) {
    isViewerOpen.value = true;
  } else {
    void openExternal(att.internalPath || att.src);
  }
};

const handleDesktopOnlySelect = async (att: Attachment, mySelectionToken: number) => {
  if (hubDownloadMode.value === 'disabled') return;
  if (hubDownloadMode.value === 'offline') {
    notificationStore.addNotification({
      type: 'info',
      title: '无法下载桌面附件',
      message: '当前未连接 VChat 中枢，连上后可点开按需下载。',
      toastOnly: true,
    });
    return;
  }
  if (!att.hash) {
    notificationStore.addNotification({
      type: 'error',
      title: '无法下载桌面附件',
      message: '该附件缺少内容哈希，无法按需下载。',
      toastOnly: true,
    });
    return;
  }

  const capturedEpoch = sessionStore.currentConversationKey?.epoch;
  try {
    const upgraded = await attachmentStore.downloadHubAttachment(att);
    const readyAttachment: Attachment = {
      ...att,
      status: 'ready',
      src: upgraded.src,
      internalPath: upgraded.internalPath,
      type: upgraded.mimeType || att.type,
      size: upgraded.size || att.size,
      thumbnailPath: upgraded.thumbnailPath ?? att.thumbnailPath,
    };
    const stillSameConversation =
      capturedEpoch === undefined || sessionStore.currentConversationKey?.epoch === capturedEpoch;
    if (!disposed && stillSameConversation && selectionToken === mySelectionToken && !isViewerOpen.value) {
      openReadyAttachment(readyAttachment);
    }
  } catch (error) {
    if (disposed) return;
    notificationStore.addNotification({
      type: 'error',
      title: '下载附件失败',
      message: error instanceof Error ? error.message : String(error),
      toastOnly: true,
    });
  }
};

const openViewer = (att: Attachment) => {
  if (att.status === 'loading' || att.status === 'processing') return;
  const myToken = ++selectionToken;
  if (att.status === 'desktop_only') {
    void handleDesktopOnlySelect(att, myToken);
    return;
  }
  openReadyAttachment(att);
};

const openExternal = async (path: string) => {
  if (nativeBusy.value) return;
  if (!path) {
    notificationStore.addNotification({
      type: 'error',
      title: '无法打开附件',
      message: '附件没有可用的本地文件路径',
    });
    return;
  }
  if (!isAndroid && !isIOS) {
    notificationStore.addNotification({
      type: 'info',
      title: '原生文件打开暂不可用',
      message: '当前预览环境不提供原生文件打开。',
      toastOnly: true,
    });
    return;
  }
  nativeBusy.value = true;
  try {
    const result = await invoke<NativeFileActionResult>('open_file', { path, fileName: activeFile.value?.name });
    unsupportedPreviewPath.value = result.outcome === 'cannotPreview' ? path : '';
  } catch (e) {
    if (String(e).toLowerCase().includes('cancel')) return;
    console.error('[AttachmentPreview] Open failed:', e);
    notificationStore.addNotification({
      type: 'error',
      title: '无法打开附件',
      message: e instanceof Error ? e.message : String(e),
    });
  } finally {
    nativeBusy.value = false;
  }
};

const handoffAttachment = async (action: 'share' | 'export') => {
  const path = unsupportedPreviewPath.value || activeFile.value?.internalPath || activeFile.value?.src;
  if (!path || nativeBusy.value) return;
  nativeBusy.value = true;
  try {
    if (action === 'share') {
      const result = await shareFileNative(path, activeFile.value?.name);
      if (result.outcome === 'cancelled') return;
      notificationStore.addNotification({
        type: 'success',
        toastOnly: true,
        message: result.outcome === 'completed' ? '已交给所选应用' : '已打开系统分享面板',
      });
    } else {
      const result = await invoke<{ displayName: string }>('export_attachment_file', {
        path,
        fileName: activeFile.value?.name,
      });
      notificationStore.addNotification({
        type: 'success',
        toastOnly: true,
        message: `${isIOS ? '已保存到所选文件位置' : '已保存到下载目录'}：${result.displayName}`,
      });
    }
    unsupportedPreviewPath.value = '';
  } catch (error) {
    if (!String(error).toLowerCase().includes('cancel')) {
      notificationStore.addNotification({ type: 'error', message: String(error), toastOnly: true });
    }
  } finally {
    nativeBusy.value = false;
  }
};

const handleRemove = async (index: number) => {
  if (props.variant === 'staged') {
    emit('remove', index);
    return;
  }

  const att = props.attachments[index];
  if (!att || !att.hash || !props.messageId || !props.topicId) return;

  const historyStore = useChatHistoryStore();
  const messageKey = historyStore.captureMessageActionKey(props.messageId);
  if (!messageKey || messageKey.conversation.topicId !== props.topicId) return;

  const confirmed = await overlayStore.showConfirm({
    title: '移除附件',
    message: '是否确定要从这条消息中移除该附件？其他消息对同一文件的引用不会受到影响。',
    isDanger: true,
  });
  if (!confirmed) return;

  try {
    await historyStore.deleteAttachment(messageKey, att.attachmentOrder ?? index, att.hash);
    attachmentStore.clearHubUploadState(att.hash);
  } catch (err) {
    console.error('[AttachmentPreview] Failed to delete attachment:', err);
    notificationStore.addNotification({
      type: 'error',
      message: '删除附件失败，请重试',
      toastOnly: true,
    });
  }
};
const handleToggleHidden = async (index: number) => {
  if (props.variant === 'staged') {
    emit('toggle-hidden', index);
    return;
  }

  const att = props.attachments[index];
  if (!att || !att.hash || !props.messageId || !props.topicId) return;

  const historyStore = useChatHistoryStore();
  const messageKey = historyStore.captureMessageActionKey(props.messageId);
  if (!messageKey || messageKey.conversation.topicId !== props.topicId) return;

  const nextHidden = !att.hiddenInContext;
  try {
    await historyStore.toggleAttachmentHidden(
      messageKey,
      att.attachmentOrder ?? index,
      att.hash,
      nextHidden,
    );
  } catch (err) {
    console.error('[AttachmentPreview] Failed to toggle attachment hidden state:', err);
    notificationStore.addNotification({
      type: 'error',
      message: '切换附件上下文隐藏状态失败',
      toastOnly: true,
    });
  }
};
</script>

<template>
  <div
    class="vcp-attachment-preview w-full max-w-full"
    :class="variant === 'staged'
      ? 'flex items-center gap-2 px-2 py-1 overflow-x-auto scrollbar-hide'
      : 'flex flex-wrap gap-2 mt-2'"
  >
    <div v-if="unsupportedPreviewPath" class="w-full border-l-2 border-gray-400 pl-3 py-2 text-xs">
      <p class="mb-2 opacity-70">系统无法预览此文件，附件仍保留。</p>
      <div class="flex flex-wrap items-center gap-3">
        <button :disabled="nativeBusy" class="min-h-11 underline disabled:opacity-40" @click="handoffAttachment('share')">分享给其他应用</button>
        <button :disabled="nativeBusy" class="min-h-11 underline disabled:opacity-40" @click="handoffAttachment('export')">导出到文件</button>
        <button :disabled="nativeBusy" class="min-h-11 opacity-60" @click="unsupportedPreviewPath = ''">关闭</button>
      </div>
    </div>

    <AttachmentCard
      v-for="(att, index) in (attachments || []).filter(Boolean)"
      :key="att?.id || `${att?.hash || 'attachment'}:${att?.attachmentOrder ?? index}`"
      data-longpress-native
      :file="att"
      :variant="variant"
      :show-remove="canRemove()"
      :show-hide-toggle="canToggleHidden(att)"
      :hub-download-mode="hubDownloadMode"
      :download-state="getDownloadState(att)"
      :upload-state="getUploadState(att)"
      @select="openViewer(att)"
      @remove="handleRemove(index)"
      @toggle-hidden="handleToggleHidden(index)"
    />

    <div
      v-for="(liveRef, idx) in (liveReferences || [])"
      :key="`live-ref:${liveRef.refOrder ?? idx}:${liveRef.sourcePath}:${liveRef.displayName}`"
      data-testid="live-reference-chip"
      data-longpress-native
      class="vcp-live-ref-chip flex items-center gap-2 min-h-[44px] min-w-[160px] max-w-[260px] px-2.5 py-1.5 rounded-lg border border-black/10 dark:border-white/10 border-l-2 bg-black/5 dark:bg-white/5 select-none cursor-default"
      :class="liveRef.hiddenInContext
        ? 'border-l-amber-500/80 opacity-55'
        : 'border-l-gray-400/80'"
      :title="liveRef.sourcePath || liveRef.displayName"
    >
      <Link2 :size="14" class="shrink-0 opacity-60" />
      <div class="flex flex-col min-w-0 flex-1">
        <div class="flex items-center gap-1.5 min-w-0">
          <span class="text-xs font-medium truncate text-[var(--primary-text)] leading-tight">
            {{ liveRef.displayName || '实时引用' }}
          </span>
          <span
            v-if="liveRef.hiddenInContext"
            class="shrink-0 text-[9px] font-mono px-1 py-0.5 rounded bg-amber-500/15 text-amber-600 dark:text-amber-400 leading-none"
          >
            已隐藏
          </span>
        </div>
        <span
          v-if="liveRef.sourcePath"
          class="text-[10px] font-mono opacity-60 truncate leading-tight mt-0.5"
        >
          {{ liveRef.sourcePath }}
        </span>
        <span class="text-[9px] font-mono opacity-45 truncate leading-tight mt-0.5">
          {{ liveSourceLabel(liveRef.liveSource) }}
        </span>
      </div>
    </div>

    <Teleport to="#vcp-feature-overlays">
      <AttachmentViewer
        :file="activeFile"
        :is-open="isViewerOpen"
        @close="isViewerOpen = false"
        @open-external="openExternal"
        @share-file="handoffAttachment('share')"
        @export-file="handoffAttachment('export')"
      />
    </Teleport>
  </div>
</template>
