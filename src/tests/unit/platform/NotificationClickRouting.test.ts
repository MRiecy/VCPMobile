import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { reactive } from 'vue';
import { createPinia, disposePinia } from 'pinia';
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';
import App from '../../../App.vue';
import { invokeMock, mockInvoke } from '../../mocks/tauri';
import { useChatSessionStore } from '../../../core/stores/chatSessionStore';

vi.mock('/vcpmobile.svg', () => ({ default: '/vcpmobile.svg' }));
const context = vi.hoisted(() => ({
  lifecycle: {} as { state: string; lifecycleSnapshot: { phase: string } | null; bootstrap: () => Promise<void> },
  notice: vi.fn(),
  voice: {} as { active: boolean },
  closeTopModal: vi.fn(() => false),
  shareRefresh: vi.fn(async () => {}),
  shareRead: vi.fn(async () => {}),
  sharePoll: vi.fn(async () => {}),
}));
const native = vi.hoisted(() => ({ ios: true }));
vi.mock('../../../core/utils/platform', () => ({
  get isAndroid() { return !native.ios; },
  get isIOS() { return native.ios; },
  get nativePlatform() { return native.ios ? 'ios' : 'android'; },
}));
vi.mock('../../../core/composables/useAppLifecycle', () => ({ useAppLifecycle: () => {} }));
vi.mock('../../../core/composables/useKeyboardInsets', () => ({ retainNativeInsetsBridge: () => () => {} }));
vi.mock('../../../core/composables/useSidebarSwipe', () => ({ useSidebarSwipe: () => {} }));
vi.mock('../../../core/composables/useEmoticonFixer', () => ({ useEmoticonFixer: () => ({ initGlobalFixer: () => {} }) }));
vi.mock('../../../core/composables/useNotificationProcessor', () => ({ useNotificationProcessor: () => ({ processPayload: () => ({ silent: true }) }) }));
vi.mock('../../../core/composables/useAutoUpdate', () => ({ useAutoUpdate: () => ({ isPromptOpen: false, updateInfo: null }) }));
vi.mock('../../../core/composables/useModalHistory', () => ({ useModalHistory: () => ({ initRootHistory: () => {}, closeTopModal: context.closeTopModal, modalStackLength: () => 0, canCloseAllModals: () => true }) }));
vi.mock('../../../core/stores/appLifecycle', () => ({ useAppLifecycleStore: () => context.lifecycle }));
vi.mock('../../../core/stores/theme', () => ({ useThemeStore: () => ({ availableThemes: [], currentThemeInfo: null, isDarkResolved: false }) }));
vi.mock('../../../core/stores/layout', () => ({ useLayoutStore: () => ({ leftDrawerOpen: false, rightDrawerOpen: false, setLeftDrawer: () => {}, setRightDrawer: () => {} }) }));
vi.mock('../../../core/stores/overlay', () => ({ useOverlayStore: () => ({}) }));
vi.mock('../../../core/stores/notification', () => ({ useNotificationStore: () => ({ addNotification: context.notice }) }));
vi.mock('../../../features/chat/voice/voiceCallStore', () => ({ useVoiceCallStore: () => context.voice }));
vi.mock('../../../core/stores/assistant', () => ({ useAssistantStore: () => ({ agents: [], groups: [] }) }));
vi.mock('../../../core/stores/shareStore', () => ({ useShareStore: () => ({
  current: null, failures: [], selectorOpen: false, busy: false,
  refresh: context.shareRefresh, readCurrent: context.shareRead, pollAndroid: context.sharePoll, notify: () => {},
}) }));
vi.mock('../../../features/cli/vcpCliStore', () => ({ useVcpCliStore: () => ({}) }));
vi.mock('vue-router', () => ({ useRouter: () => ({ isReady: async () => {}, afterEach: () => () => {} }) }));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(finish => { resolve = finish; });
  return { promise, resolve };
}
const chatClick = (topicId: string) => ({
  kind: 'chat', ownerId: 'agent', ownerType: 'agent', topicId,
});
const replyClick = (messageId: string) => ({
  kind: 'chat', ownerType: 'group', ownerId: 'group', topicId: 'topic', messageId,
});
const pendingCommand = 'plugin:vcp-mobile|get_pending_notification';
type IOSClick = ReturnType<typeof replyClick> | { kind: 'app' };
let pendingIOSClick: IOSClick | undefined;
const takePendingClick = () => {
  const click = pendingIOSClick;
  pendingIOSClick = undefined;
  return click ?? {};
};
const signalIOSClick = () => window.dispatchEvent(new Event('vcp-notification-pending'));
const iosClick = (click: IOSClick) => {
  pendingIOSClick = click;
  signalIOSClick();
};
const androidClick = (topicId: string) => window.dispatchEvent(new CustomEvent('vcp-notification-click', { detail: chatClick(topicId) }));
let wrapper: VueWrapper | undefined;
let pinia: ReturnType<typeof createPinia>;
const session = () => useChatSessionStore(pinia);
const navigationCalls = () => invokeMock.mock.calls.filter(([name]) => name === 'request_chat_navigation');
const accept = (args?: Record<string, unknown>) => ({
  status: 'accepted', focus: {
    target: args?.target, focusRevision: Number(args?.sequence),
    windowRevision: Number(args?.sequence), anchorId: args?.anchorId ?? null,
  },
});
const mountApp = () => {
  wrapper = mount(App, { global: { plugins: [pinia], stubs: {
    PermissionGate: true, BootScreen: true, AgentSidebar: true, RightSidebar: true,
    GlobalOverlayManager: true, FeatureOverlays: true, GuideOverlay: true,
    UpdatePrompt: true, ShareAgentSelector: true, RouterView: true,
  } } });
};

beforeEach(() => {
  pinia = createPinia();
  native.ios = true;
  context.lifecycle = reactive({ state: 'BOOTING', lifecycleSnapshot: null, bootstrap: vi.fn(async () => {}) });
  const initialFocus = { target: { kind: 'welcome' }, focusRevision: 0, windowRevision: 0, anchorId: null };
  mockInvoke('connect_chat_view', () => ({ documentId: 1, focus: initialFocus }));
  mockInvoke('register_chat_navigation_intent', () => ({ focus: initialFocus }));
  mockInvoke('request_chat_navigation', accept);
  context.notice.mockClear();
  context.voice = reactive({ active: false });
  context.closeTopModal.mockReset().mockReturnValue(false);
  context.shareRefresh.mockReset().mockResolvedValue(undefined);
  context.shareRead.mockReset().mockResolvedValue(undefined);
  context.sharePoll.mockReset().mockResolvedValue(undefined);
  pendingIOSClick = undefined;
  mockInvoke(pendingCommand, takePendingClick);
});
afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  disposePinia(pinia);
  vi.restoreAllMocks();
});

describe('root notification navigation', () => {
  it('keeps the active call when a notification targets another topic', async () => {
    native.ios = true;
    context.lifecycle.state = 'READY';
    session().setConversation({ type: 'agent', id: 'calling-agent' }, 'call-topic', {
      documentId: 1, focusRevision: 1, windowRevision: 1, anchorId: 'reading',
    });
    const admission = deferred<void>();
    mockInvoke('request_chat_navigation', async () => {
      await admission.promise;
      return { status: 'call_in_progress' };
    });
    mountApp();
    await flushPromises();
    iosClick(replyClick('other-reply'));
    await flushPromises();
    expect(navigationCalls()).toHaveLength(1);
    context.voice.active = true;
    admission.resolve();
    await flushPromises();
    expect(session().currentTopicId).toBe('call-topic');
    expect(session().acceptedWindow?.anchorId).toBe('reading');
    expect(context.notice).toHaveBeenCalledOnce();
    expect(context.notice).toHaveBeenCalledWith(expect.objectContaining({ title: '通话中无法切换会话' }));
    expect(invokeMock.mock.calls.some(([name]) => name === 'end_voice_conversation')).toBe(false);
  });

  it('opens a cold iOS notification at its committed message rather than the newest group reply', async () => {
    pendingIOSClick = replyClick('db-reply-a');
    session().setConversation({ id: 'other', type: 'agent' }, 'old');
    mountApp();
    await flushPromises();
    expect(session().currentTopicId).toBe('old');
    context.lifecycle.state = 'READY';
    await flushPromises();
    signalIOSClick();
    await flushPromises();
    expect(navigationCalls()).toHaveLength(1);
    expect(session().currentConversationKey).toMatchObject({ ownerId: 'group', ownerType: 'group', topicId: 'topic' });
    expect(session().acceptedWindow?.anchorId).toBe('db-reply-a');
  });

  it('anchors only the newer iOS reply when message reads finish out of order', async () => {
    const oldRead = deferred<void>();
    mockInvoke('request_chat_navigation', async args => {
      if (args?.anchorId === 'old') await oldRead.promise;
      return accept(args);
    });
    context.lifecycle.state = 'READY';
    mountApp();
    await flushPromises();
    iosClick({ ...replyClick('old'), topicId: 'older-topic' });
    await flushPromises();
    iosClick(replyClick('new'));
    await flushPromises();
    oldRead.resolve();
    await flushPromises();
    expect(session().currentTopicId).toBe('topic');
    expect(session().acceptedWindow?.anchorId).toBe('new');
  });

  it('reports a deleted iOS message without switching the current conversation', async () => {
    mockInvoke('request_chat_navigation', () => ({ status: 'missing' }));
    context.lifecycle.state = 'READY';
    mountApp();
    await flushPromises();
    iosClick(replyClick('deleted'));
    await flushPromises();
    expect(session().currentConversationKey).toBeNull();
    expect(context.notice).toHaveBeenCalledWith(expect.objectContaining({ title: '通知已过期' }));
  });

  it('keeps the existing Android latest-click intent while waiting for READY', async () => {
    native.ios = false;
    mountApp();
    await flushPromises();
    androidClick('old');
    androidClick('new');
    await flushPromises();
    expect(navigationCalls()).toHaveLength(0);
    context.lifecycle.state = 'READY';
    await flushPromises();
    expect(navigationCalls()).toHaveLength(1);
    expect(session().currentTopicId).toBe('new');
  });
});
