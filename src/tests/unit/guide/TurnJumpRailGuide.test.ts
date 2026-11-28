import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, getActivePinia, setActivePinia } from 'pinia';
import { nextTick } from 'vue';
import { mount } from '@vue/test-utils';
import '@/features/guide/guides';
import GuideOverlay from '@/features/guide/components/GuideOverlay.vue';
import { useGuideStore, DEFAULT_SETTLE_MS } from '@/features/guide/stores/guideStore';
import { registerTarget, unregisterTarget } from '@/features/guide/registry';
import { useOverlayStore } from '@/core/stores/overlay';
import { useLayoutStore } from '@/core/stores/layout';
import { useChatSessionStore } from '@/core/stores/chatSessionStore';
import { useChatHistoryStore } from '@/core/stores/chatHistoryStore';
import { useNotificationStore } from '@/core/stores/notification';
import { installWindow, mockWindowRead } from '@/tests/helpers/chatWindow';
import {
  resetTurnJumpRailGuideState,
  turnJumpRailDemoMode,
  turnJumpRailDirectoryOpen,
  turnJumpRailDisabled,
  turnJumpRailForceAwake,
  turnJumpRailTurnCount,
} from '@/features/chat/turnJumpRailController';

vi.mock('@tauri-apps/api/app', () => ({
  getVersion: vi.fn(() => Promise.resolve('1.1.4')),
}));

const MOCK_RECT = {
  top: 120,
  left: 300,
  width: 32,
  height: 200,
  right: 332,
  bottom: 320,
  x: 300,
  y: 120,
  toJSON: () => ({}),
};

const origGetBoundingClientRect = Element.prototype.getBoundingClientRect;
const origScrollIntoView = Element.prototype.scrollIntoView;

beforeEach(() => {
  setActivePinia(createPinia());
  Element.prototype.getBoundingClientRect = function getBoundingClientRect() {
    if (this.classList.contains('guide-overlay')) {
      return {
        top: 0,
        left: 0,
        x: 0,
        y: 0,
        width: window.innerWidth,
        height: window.innerHeight,
        right: window.innerWidth,
        bottom: window.innerHeight,
        toJSON: () => ({}),
      } as DOMRect;
    }
    return MOCK_RECT as DOMRect;
  };
  Element.prototype.scrollIntoView = function scrollIntoView() {};
});

afterEach(() => {
  vi.useRealTimers();
  Element.prototype.getBoundingClientRect = origGetBoundingClientRect;
  Element.prototype.scrollIntoView = origScrollIntoView;
  const store = useGuideStore();
  store.pendingQueue = [];
  while (store.activeGuideId) {
    store.finish();
  }
  resetTurnJumpRailGuideState();
  turnJumpRailTurnCount.value = 0;
  turnJumpRailDisabled.value = true;
  document.body.innerHTML = '';
  const pinia = getActivePinia() as unknown as { _e?: { stop: () => void } } | null;
  pinia?._e?.stop();
});

function createTarget(id: string): HTMLElement {
  const el = document.createElement('div');
  document.body.appendChild(el);
  registerTarget(id, el);
  return el;
}

async function seedConversationWithMessages(count: number, topicId = 't1') {
  const sessionStore = useChatSessionStore();
  const historyStore = useChatHistoryStore();
  const rows = Array.from({ length: count }, (_, i) => ({
    id: `m_${i + 1}`,
    role: i % 2 === 0 ? 'user' : 'assistant',
    content: `msg ${i + 1}`,
    timestamp: 1000 + i * 100,
  })) as never;
  mockWindowRead(rows);
  installWindow(sessionStore, { id: 'a1', type: 'agent' }, topicId);
  await historyStore.ensureWindow();
}

describe('turn-jump-rail guide', () => {
  it('auto-triggers only when topic has >= 6 messages and rail is ready', async () => {
    vi.useFakeTimers();
    const store = useGuideStore();
    // Mark earlier guides done so turn-jump-rail starts cleanly
    store.completed = ['plus-longpress', 'sidebar-gestures', 'theme-longpress', 'diary-longpress'];

    const trackEl = createTarget('turn-jump-rail-track');
    turnJumpRailDisabled.value = false;
    turnJumpRailTurnCount.value = 3;
    useOverlayStore().pageStack = [] as never;
    useLayoutStore().setLeftDrawer(false);
    useLayoutStore().setRightDrawer(false);

    // 5 messages: must stay silent
    await seedConversationWithMessages(5, 't1');
    store.init();
    await nextTick();
    vi.advanceTimersByTime(DEFAULT_SETTLE_MS + 100);
    expect(store.activeGuideId).toBeNull();

    // 6 messages: triggers turn-jump-rail
    await seedConversationWithMessages(6, 't2');
    await nextTick();
    vi.advanceTimersByTime(DEFAULT_SETTLE_MS + 100);
    expect(store.activeGuideId).toBe('turn-jump-rail');

    unregisterTarget('turn-jump-rail-track', trackEl);
  });

  it('shows toast and aborts replay when current topic has < 2 turns', async () => {
    vi.useFakeTimers();
    const store = useGuideStore();
    const notificationStore = useNotificationStore();
    turnJumpRailDisabled.value = false;
    turnJumpRailTurnCount.value = 1;

    store.replay('turn-jump-rail');
    await nextTick();
    vi.advanceTimersByTime(500);

    expect(store.activeGuideId).toBeNull();
    expect(notificationStore.activeToasts.some((t) =>
      t.message.includes('请先进入包含多轮对话的话题再观看该指引'),
    )).toBe(true);
  });

  it('walks through all 4 steps with force-awake, deferred directory open, and clean exit', async () => {
    vi.useFakeTimers();
    const store = useGuideStore();
    const trackEl = createTarget('turn-jump-rail-track');
    const dirBtnEl = createTarget('turn-jump-rail-dir-button');
    const sheetEl = createTarget('turn-directory-sheet');

    turnJumpRailDisabled.value = false;
    turnJumpRailTurnCount.value = 4;

    const wrapper = mount(GuideOverlay);
    store.start('turn-jump-rail');
    await nextTick();
    vi.advanceTimersByTime(140);
    await nextTick();

    // Step 1/4: scrub-loop & force awake
    expect(wrapper.find('.guide-card').text()).toContain('[1/4]');
    expect(wrapper.find('.guide-highlight--danger').text()).toBe('向左滑出');
    expect(turnJumpRailForceAwake.value).toBe(true);
    expect(turnJumpRailDemoMode.value).toBe('scrub-loop');

    // Step 2/4: scrub-to-top
    await wrapper.find('.guide-btn').trigger('click');
    await nextTick();
    vi.advanceTimersByTime(140);
    await nextTick();
    expect(wrapper.find('.guide-card').text()).toContain('[2/4]');
    expect(turnJumpRailDemoMode.value).toBe('scrub-to-top');
    expect(turnJumpRailDirectoryOpen.value).toBe(false);

    // Step 3/4: dir button tap animation only, directory NOT yet open
    await wrapper.find('.guide-btn').trigger('click');
    await nextTick();
    vi.advanceTimersByTime(140);
    await nextTick();
    expect(wrapper.find('.guide-card').text()).toContain('[3/4]');
    expect(turnJumpRailDemoMode.value).toBe('none');
    expect(turnJumpRailDirectoryOpen.value).toBe(false);

    // Clicking 下一步 executes perform -> opens directory sheet -> Step 4/4
    await wrapper.find('.guide-btn').trigger('click');
    await nextTick();
    vi.advanceTimersByTime(140);
    await nextTick();
    expect(turnJumpRailDirectoryOpen.value).toBe(true);
    expect(wrapper.find('.guide-card').text()).toContain('[4/4]');
    expect(wrapper.find('.guide-btn').text()).toBe('我知道了');
    expect(wrapper.find('.guide-demo').exists()).toBe(false);

    // Clicking 我知道了 finishes & cleans up
    await wrapper.find('.guide-btn').trigger('click');
    await nextTick();
    expect(store.isCompleted('turn-jump-rail')).toBe(true);
    expect(turnJumpRailDirectoryOpen.value).toBe(false);
    expect(turnJumpRailForceAwake.value).toBe(false);
    expect(turnJumpRailDemoMode.value).toBe('none');

    unregisterTarget('turn-jump-rail-track', trackEl);
    unregisterTarget('turn-jump-rail-dir-button', dirBtnEl);
    unregisterTarget('turn-directory-sheet', sheetEl);
    wrapper.unmount();
  });
});
