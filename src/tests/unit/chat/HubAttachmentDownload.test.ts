import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, setActivePinia } from 'pinia';
import { mount } from '@vue/test-utils';
import AttachmentCard from '@/features/chat/attachment/AttachmentCard.vue';
import AttachmentPreview from '@/features/chat/attachment/AttachmentPreview.vue';
import { useAttachmentStore } from '@/core/stores/attachmentStore';
import { useChatSessionStore } from '@/core/stores/chatSessionStore';
import { useChatHistoryStore } from '@/core/stores/chatHistoryStore';
import { useHubStore } from '@/core/stores/hubStore';
import { useHubBridge } from '@/core/hub/hubBridge';
import { useNotificationStore } from '@/core/stores/notification';
import type { HubStatusSnapshot } from '@/core/hub/contracts';
import type { Attachment, ChatMessage, HubAttachmentDownloadResult } from '@/core/types/chat';
import { emitTauriEvent, invokeMock, mockInvoke } from '@/tests/mocks/tauri';
import { installWindow, mockWindowRead } from '@/tests/helpers/chatWindow';
import { flushPromises } from '@/tests/utils/flush';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const HASH = 'a'.repeat(64);

const makeDesktopAttachment = (overrides: Partial<Attachment> = {}): Attachment => ({
  id: 'att-desktop-1',
  name: 'spec.png',
  type: 'image/png',
  size: 49152,
  src: '',
  hash: HASH,
  status: 'desktop_only',
  ...overrides,
});

const makeHubStatus = (overrides: Partial<HubStatusSnapshot> = {}): HubStatusSnapshot => ({
  standaloneMode: false,
  configured: true,
  state: 'online',
  cdsReady: true,
  hubEpoch: 'ep-1',
  lastAppliedSeq: 10,
  statusRevision: 1,
  lastError: null,
  bulk: {
    status: 'idle',
    completedTopics: 0,
    totalTopics: 0,
    syncedMessages: 0,
    currentTopicId: null,
    lastError: null,
  },
  ...overrides,
});

describe('Step 2 VChat Hub on-demand attachment download & UI states', () => {
  beforeEach(() => {
    setActivePinia(createPinia());
  });

  it('renders distinct desktop_only card states across disabled, offline, online, downloading, processing, and hiddenInContext', async () => {
    const file = makeDesktopAttachment();

    const disabledCard = mount(AttachmentCard, {
      props: { file, hubDownloadMode: 'disabled' },
    });
    expect(disabledCard.text()).toContain('桌面专用 · 未同步');
    await disabledCard.trigger('click');
    expect(disabledCard.emitted('select')).toBeUndefined();
    disabledCard.unmount();

    const offlineCard = mount(AttachmentCard, {
      props: { file, hubDownloadMode: 'offline' },
    });
    expect(offlineCard.text()).toContain('需连接中枢');
    expect(offlineCard.text()).toContain('PNG · 48 KB');
    await offlineCard.trigger('click');
    expect(offlineCard.emitted('select')).toHaveLength(1);
    offlineCard.unmount();

    const onlineCard = mount(AttachmentCard, {
      props: { file: makeDesktopAttachment({ hiddenInContext: true }), hubDownloadMode: 'online' },
    });
    expect(onlineCard.text()).toContain('已隐藏上下文 · 点击下载 · PNG · 48 KB');
    await onlineCard.trigger('click');
    expect(onlineCard.emitted('select')).toHaveLength(1);
    onlineCard.unmount();

    const downloadingCard = mount(AttachmentCard, {
      props: {
        file,
        hubDownloadMode: 'online',
        downloadState: {
          hash: HASH,
          phase: 'downloading',
          downloadedBytes: 20480,
          totalBytes: 49152,
          progress: 42,
        },
      },
    });
    expect(downloadingCard.text()).toContain('下载中 42%');
    expect(downloadingCard.attributes('data-attachment-status')).toBe('downloading');
    await downloadingCard.trigger('click');
    expect(downloadingCard.emitted('select')).toBeUndefined();
    downloadingCard.unmount();

    const processingCard = mount(AttachmentCard, {
      props: {
        file,
        hubDownloadMode: 'online',
        downloadState: {
          hash: HASH,
          phase: 'processing',
          downloadedBytes: 49152,
          totalBytes: 49152,
          progress: 100,
        },
      },
    });
    expect(processingCard.text()).toContain('处理中');
    processingCard.unmount();
  });

  it('shows a non-intrusive offline hint toast instead of invoking download when Hub is offline', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const hubStore = useHubStore();
    const notificationStore = useNotificationStore();
    hubStore.applyStatusSnapshot(makeHubStatus({ state: 'fallback', cdsReady: false }));

    const wrapper = mount(AttachmentPreview, {
      props: { attachments: [makeDesktopAttachment()] },
      global: { plugins: [pinia], stubs: { Teleport: true, AttachmentViewer: true } },
    });

    await wrapper.find('.vcp-attachment-card').trigger('click');
    await flushPromises();

    expect(invokeMock).not.toHaveBeenCalledWith('hub_download_attachment', expect.anything());
    expect(notificationStore.activeToasts[0]).toMatchObject({
      type: 'info',
      title: '无法下载桌面附件',
      toastOnly: true,
    });
    wrapper.unmount();
  });

  it('downloads on tap when online, deduplicates concurrent taps, shows progress, opens viewer, and handles failure cleanly', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const hubStore = useHubStore();
    const notificationStore = useNotificationStore();
    const hubBridge = useHubBridge();
    await hubBridge.mount();
    hubStore.applyStatusSnapshot(makeHubStatus());
    const session = useChatSessionStore();
    installWindow(session, { id: 'a1', name: 'Agent', type: 'agent' }, 't1');

    const pending = deferred<HubAttachmentDownloadResult>();
    mockInvoke('hub_download_attachment', () => pending.promise);

    const wrapper = mount(AttachmentPreview, {
      props: { attachments: [makeDesktopAttachment()] },
      global: {
        plugins: [pinia],
        stubs: {
          Teleport: true,
          AttachmentViewer: {
            name: 'AttachmentViewer',
            props: ['file', 'isOpen'],
            template: '<div data-testid="stub-viewer" :data-open="String(isOpen)" :data-src="file?.src || \'\'" />',
          },
        },
      },
    });

    // Click triggers single IPC download
    await wrapper.find('.vcp-attachment-card').trigger('click');
    await flushPromises();
    expect(invokeMock).toHaveBeenCalledWith('hub_download_attachment', {
      hash: HASH,
      originalName: 'spec.png',
      mimeType: 'image/png',
    });

    // Concurrent call in attachmentStore reuses the same in-flight promise (Single-Flight)
    const attachmentStore = useAttachmentStore();
    const secondCall = attachmentStore.downloadHubAttachment(makeDesktopAttachment());
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'hub_download_attachment')).toHaveLength(1);

    // Progress event updates card live
    emitTauriEvent('vcp-hub-attachment-download-progress', {
      hash: HASH,
      phase: 'downloading',
      downloadedBytes: 30000,
      totalBytes: 49152,
      progress: 61,
    });
    await flushPromises();
    expect(wrapper.text()).toContain('下载中 61%');

    // Resolve download -> opens AttachmentViewer with upgraded ready attachment
    const readyPayload: HubAttachmentDownloadResult = {
      hash: HASH,
      internalPath: `/cas/${HASH}.png`,
      src: `file:///cas/${HASH}.png`,
      mimeType: 'image/png',
      size: 49152,
      thumbnailPath: `/thumbs/${HASH}_thumb.webp`,
      status: 'ready',
    };
    emitTauriEvent('vcp-hub-attachment-ready', readyPayload);
    pending.resolve(readyPayload);
    await secondCall;
    await flushPromises();

    expect(attachmentStore.hubDownloads[HASH]).toBeUndefined();
    const viewer = wrapper.find('[data-testid="stub-viewer"]');
    expect(viewer.attributes('data-open')).toBe('true');
    expect(viewer.attributes('data-src')).toBe(`file:///cas/${HASH}.png`);

    wrapper.unmount();

    // Error path cleans up progress state and notifies user
    mockInvoke('hub_download_attachment', () => Promise.reject(new Error('目标资源不存在 (404)')));
    const errWrapper = mount(AttachmentPreview, {
      props: { attachments: [makeDesktopAttachment()] },
      global: { plugins: [pinia], stubs: { Teleport: true, AttachmentViewer: true } },
    });
    await errWrapper.find('.vcp-attachment-card').trigger('click');
    await vi.waitFor(() => {
      expect(attachmentStore.hubDownloads[HASH]).toBeUndefined();
      expect(
        notificationStore.activeToasts[notificationStore.activeToasts.length - 1],
      ).toMatchObject({
        type: 'error',
        title: '下载附件失败',
        toastOnly: true,
      });
    });
    errWrapper.unmount();
    hubBridge.unmount();
  });

  it('does not pop open AttachmentViewer if user switched conversations while download was in flight', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    useHubStore().applyStatusSnapshot(makeHubStatus());
    const session = useChatSessionStore();
    installWindow(session, { id: 'a1', name: 'Agent', type: 'agent' }, 't1');

    const pending = deferred<HubAttachmentDownloadResult>();
    mockInvoke('hub_download_attachment', () => pending.promise);

    const wrapper = mount(AttachmentPreview, {
      props: { attachments: [makeDesktopAttachment()] },
      global: {
        plugins: [pinia],
        stubs: {
          Teleport: true,
          AttachmentViewer: {
            name: 'AttachmentViewer',
            props: ['file', 'isOpen'],
            template: '<div data-testid="stub-viewer" :data-open="String(isOpen)" />',
          },
        },
      },
    });

    await wrapper.find('.vcp-attachment-card').trigger('click');
    await flushPromises();

    // Switch conversation before download completes
    installWindow(session, { id: 'a1', name: 'Agent', type: 'agent' }, 't2');
    pending.resolve({
      hash: HASH,
      internalPath: `/cas/${HASH}.png`,
      src: `file:///cas/${HASH}.png`,
      mimeType: 'image/png',
      size: 49152,
      thumbnailPath: null,
      status: 'ready',
    });
    await flushPromises();

    expect(wrapper.find('[data-testid="stub-viewer"]').attributes('data-open')).toBe('false');
    wrapper.unmount();
  });

  it('promotes all visible message attachments sharing the downloaded hash via hubBridge', async () => {
    const hubBridge = useHubBridge();
    await hubBridge.mount();
    const session = useChatSessionStore();
    const item = { id: 'a1', name: 'Agent', type: 'agent' as const };
    installWindow(session, item, 't1');

    const messages: ChatMessage[] = [
      {
        id: 'm1',
        role: 'user',
        content: 'first',
        timestamp: 1000,
        attachments: [makeDesktopAttachment({ id: 'a-1' })],
      },
      {
        id: 'm2',
        role: 'user',
        content: 'second',
        timestamp: 2000,
        attachments: [
          makeDesktopAttachment({ id: 'a-2' }),
          makeDesktopAttachment({ id: 'other', hash: 'b'.repeat(64), name: 'other.pdf' }),
        ],
      },
    ];
    mockWindowRead(messages);

    const historyStore = useChatHistoryStore();
    await historyStore.ensureWindow();
    await flushPromises();

    emitTauriEvent('vcp-hub-attachment-ready', {
      hash: HASH,
      internalPath: `/cas/${HASH}.png`,
      src: `file:///cas/${HASH}.png`,
      mimeType: 'image/png',
      size: 49152,
      thumbnailPath: `/thumbs/${HASH}_thumb.webp`,
      status: 'ready',
    });
    await flushPromises();

    expect(historyStore.currentChatHistory[0].attachments?.[0]).toMatchObject({
      status: 'ready',
      internalPath: `/cas/${HASH}.png`,
      src: `file:///cas/${HASH}.png`,
      thumbnailPath: `/thumbs/${HASH}_thumb.webp`,
    });
    expect(historyStore.currentChatHistory[1].attachments?.[0].status).toBe('ready');
    expect(historyStore.currentChatHistory[1].attachments?.[1].status).toBe('desktop_only');
    hubBridge.unmount();
  });

  it('ignores late progress events after failure and never hijacks viewer when user opens another attachment', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const hubBridge = useHubBridge();
    await hubBridge.mount();
    useHubStore().applyStatusSnapshot(makeHubStatus());
    const session = useChatSessionStore();
    installWindow(session, { id: 'a1', name: 'Agent', type: 'agent' }, 't1');

    // 1. Late progress event after failure must NOT lock card in downloading state.
    mockInvoke('hub_download_attachment', () => Promise.reject(new Error('network reset')));
    const attachmentStore = useAttachmentStore();
    await expect(attachmentStore.downloadHubAttachment(makeDesktopAttachment())).rejects.toThrow(
      'network reset',
    );
    emitTauriEvent('vcp-hub-attachment-download-progress', {
      hash: HASH,
      phase: 'downloading',
      downloadedBytes: 12345,
      totalBytes: 49152,
      progress: 25,
    });
    await flushPromises();
    expect(attachmentStore.hubDownloads[HASH]).toBeUndefined();

    // 2. Completing a slow download must NOT replace AttachmentViewer if user opened another ready attachment.
    const pending = deferred<HubAttachmentDownloadResult>();
    mockInvoke('hub_download_attachment', () => pending.promise);
    const readyOther: Attachment = {
      id: 'att-ready-other',
      name: 'already-local.png',
      type: 'image/png',
      size: 1024,
      src: 'file:///cas/other.png',
      internalPath: '/cas/other.png',
      hash: 'c'.repeat(64),
      status: 'ready',
    };

    const wrapper = mount(AttachmentPreview, {
      props: { attachments: [makeDesktopAttachment(), readyOther] },
      global: {
        plugins: [pinia],
        stubs: {
          Teleport: true,
          AttachmentViewer: {
            name: 'AttachmentViewer',
            props: ['file', 'isOpen'],
            template: '<div data-testid="stub-viewer" :data-open="String(isOpen)" :data-name="file?.name || \'\'" />',
          },
        },
      },
    });

    const cards = wrapper.findAll('.vcp-attachment-card');
    await cards[0].trigger('click'); // starts download of spec.png
    await flushPromises();
    await cards[1].trigger('click'); // opens already-local.png in viewer
    await flushPromises();

    const viewer = wrapper.find('[data-testid="stub-viewer"]');
    expect(viewer.attributes('data-open')).toBe('true');
    expect(viewer.attributes('data-name')).toBe('already-local.png');

    pending.resolve({
      hash: HASH,
      internalPath: `/cas/${HASH}.png`,
      src: `file:///cas/${HASH}.png`,
      mimeType: 'image/png',
      size: 49152,
      thumbnailPath: null,
      status: 'ready',
    });
    await flushPromises();

    // Viewer stays on already-local.png instead of being hijacked by spec.png
    expect(viewer.attributes('data-name')).toBe('already-local.png');
    wrapper.unmount();
    hubBridge.unmount();
  });
});
