import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { flushPromises } from '@vue/test-utils';
import { reactive } from 'vue';
import { useShareStore, type CurrentShare, type ShareHandoff, type ShareReadResult } from '../../../core/stores/shareStore';
import { emitTauriEvent, mockInvoke, invokeMock } from '../../mocks/tauri';

const context = vi.hoisted(() => ({ session: {} as {
  currentTopicId: string | null;
  currentSelectedItem: { id: string; type: string } | null;
  beginNavigation: () => number;
  isNavigationCurrent: (intent: number) => boolean;
  notifyNavigationResult: (result: string) => void;
  selectTopicById: (agentId: string, ownerType: string, topicId: string, intent: number) => Promise<string>;
}, notices: vi.fn(), discardUnreferencedHash: vi.fn(), android: false }));
vi.mock('../../../core/stores/chatSessionStore', () => ({ useChatSessionStore: () => context.session }));
vi.mock('../../../core/stores/assistant', () => ({ useAssistantStore: () => ({ agents: [{ id: 'agent' }], fetchAgentsAndGroups: async () => {} }) }));
vi.mock('../../../core/stores/attachmentStore', () => ({ useAttachmentStore: () => ({ discardUnreferencedHash: context.discardUnreferencedHash }) }));
vi.mock('../../../core/stores/topicListManager', () => ({ useTopicStore: () => ({ loadTopicList: async () => {} }) }));
vi.mock('../../../core/stores/notification', () => ({ useNotificationStore: () => ({ addNotification: context.notices }) }));
vi.mock('../../../core/utils/platform', () => ({ get isAndroid() { return context.android; } }));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}
const share = (generation: number, state: CurrentShare['state']): CurrentShare => ({
  generation, deliveryId: `share-${generation}`, state, text: `text-${generation}`,
  items: [], attachments: [],
});
const available = (current: CurrentShare | null, needsPreparation = current?.state === 'ready'): ShareReadResult => ({
  status: 'available', current, needsPreparation,
});
let pinia: Pinia;
beforeEach(() => {
  pinia = createPinia();
  setActivePinia(pinia);
  context.session = reactive({
    currentTopicId: 'topic', currentSelectedItem: { id: 'agent', type: 'agent' },
    beginNavigation: () => 1, isNavigationCurrent: intent => intent === 1, notifyNavigationResult: vi.fn(),
    selectTopicById: vi.fn(async (agentId: string, ownerType: string, topicId: string) => {
      context.session.currentSelectedItem = { id: agentId, type: ownerType };
      context.session.currentTopicId = topicId;
      return 'accepted';
    }),
  });
  context.notices.mockClear();
  context.discardUnreferencedHash.mockClear();
  context.android = false;
});
afterEach(() => disposePinia(pinia));

describe('one-shot share inbox', () => {
  it('discards the share when selector is closed and does not revive on stale read', async () => {
    const prepared = share(3, 'prepared');
    const staleRead = deferred<ShareReadResult>();
    let reads = 0;
    mockInvoke('read_current_share', () => (++reads === 1 ? available(prepared) : staleRead.promise));
    mockInvoke('discard_current_share', () => undefined);
    const store = useShareStore();
    await store.refresh();
    expect(store.selectorOpen).toBe(true);

    const late = store.readCurrent();
    store.closeSelector();
    await flushPromises();
    expect(store.selectorOpen).toBe(false);
    expect(store.current).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith('discard_current_share', { generation: 3, deliveryId: 'share-3' });

    staleRead.resolve(available(prepared));
    await late;
    expect(store.selectorOpen).toBe(false);
    expect(store.current).toBeNull();
  });

  it('reports a real read failure instead of treating it as an unavailable container', async () => {
    mockInvoke('read_current_share', async () => { throw new Error('manifest read failed'); });
    const store = useShareStore();
    await store.refresh().catch(store.notify);

    expect(context.notices).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
      type: 'error', title: '分享处理失败', message: 'manifest read failed',
    }));
  });

  it('opens a new native share without reviving the dismissed previous share', async () => {
    let current: CurrentShare | null = share(3, 'prepared');
    mockInvoke('read_current_share', () => available(current));
    mockInvoke('discard_current_share', () => { current = null; });
    mockInvoke('receive_android_share', () => {
      current = share(4, 'ready');
      emitTauriEvent('vcp-share-inbox-changed', null);
    });
    mockInvoke('prepare_current_share', () => share(4, 'prepared'));
    const store = useShareStore();
    await store.refresh();
    store.closeSelector();
    await flushPromises();
    await store.pollAndroid();
    await flushPromises();

    expect(store.current?.deliveryId).toBe('share-4');
    expect(store.current?.state).toBe('prepared');
    expect(store.selectorOpen).toBe(true);
  });

  it('receives B while A imports and ignores the late A result', async () => {
    const pending = deferred<CurrentShare>();
    const store = useShareStore();
    let reads = 0;
    mockInvoke('read_current_share', () => available(++reads === 1 ? share(1, 'ready') : share(2, 'receiving')));
    mockInvoke('prepare_current_share', () => pending.promise);
    await store.refresh();
    await store.refresh();
    expect(store.current?.deliveryId).toBe('share-2');
    pending.resolve(share(1, 'prepared'));
    await flushPromises();
    expect(store.current?.state).toBe('receiving');
    expect(store.selectorOpen).toBe(false);
    expect(context.notices).not.toHaveBeenCalled();
  });

  it('delivers a one-shot injection on confirm and never refills on topic re-entry or restart', async () => {
    const attachments: CurrentShare['attachments'] = [
      { type: 'image/png', name: 'shared.png', src: 'cas/shared.png', size: 128, hash: 'image-hash', status: 'done' },
    ];
    let current: CurrentShare | null = { ...share(13, 'ready'), text: 'shared text' };
    mockInvoke('receive_android_share', () => { emitTauriEvent('vcp-share-inbox-changed', null); });
    mockInvoke('read_current_share', () => available(current));
    mockInvoke('prepare_current_share', () => {
      if (current?.state === 'ready') current = { ...current, state: 'prepared', attachments };
      return current;
    });
    mockInvoke('bind_current_share', (): ShareHandoff => {
      current = null;
      return {
        generation: 13,
        deliveryId: 'share-13',
        agentId: 'agent',
        topicId: 'topic_new',
        text: 'shared text',
        attachments,
      };
    });
    const store = useShareStore();
    await store.pollAndroid();
    await flushPromises();
    expect(store.selectorOpen).toBe(true);

    await store.confirmShare('agent');
    expect(store.selectorOpen).toBe(false);
    expect(store.current).toBeNull();
    expect(context.session.selectTopicById).toHaveBeenCalledExactlyOnceWith('agent', 'agent', 'topic_new', 1);

    // One-shot consumption: first take yields payload, second take yields null.
    const injected = store.takePendingInjection('agent', 'topic_new');
    expect(injected).toEqual({
      generation: 13,
      deliveryId: 'share-13',
      agentId: 'agent',
      topicId: 'topic_new',
      text: 'shared text',
      attachments,
    });
    expect(store.pendingInjection).toBeNull();
    expect(store.takePendingInjection('agent', 'topic_new')).toBeNull();

    // Switching away and returning to the same topic does not revive anything.
    context.session.currentTopicId = 'other_topic';
    await flushPromises();
    context.session.currentTopicId = 'topic_new';
    await flushPromises();
    await store.refresh();
    expect(store.pendingInjection).toBeNull();
    expect(store.current).toBeNull();
    expect(store.selectorOpen).toBe(false);

    // Fresh store (app restart) does not revive the consumed share either.
    store.$dispose();
    const restarted = useShareStore();
    await restarted.refresh();
    expect(restarted.current).toBeNull();
    expect(restarted.pendingInjection).toBeNull();
    expect(restarted.selectorOpen).toBe(false);
    expect(context.notices).not.toHaveBeenCalled();
  });

  it('drops unconsumed pendingInjection and releases attachments when navigation fails or switches away', async () => {
    const attachments: CurrentShare['attachments'] = [
      { type: 'image/png', name: 'shared.png', src: 'cas/shared.png', size: 128, hash: 'orphan-hash', status: 'done' },
    ];
    mockInvoke('read_current_share', () => available({ ...share(5, 'prepared'), attachments }));
    mockInvoke('bind_current_share', (): ShareHandoff => ({
      generation: 5,
      deliveryId: 'share-5',
      agentId: 'agent',
      topicId: 'topic_blocked',
      text: 'blocked',
      attachments,
    }));
    context.session.selectTopicById = vi.fn(async () => 'call_in_progress');
    const store = useShareStore();
    await store.refresh();

    await store.confirmShare('agent');
    expect(store.pendingInjection).toBeNull();
    expect(store.current).toBeNull();
    expect(store.selectorOpen).toBe(false);
    expect(context.session.notifyNavigationResult).toHaveBeenCalledWith('call_in_progress');
    expect(context.discardUnreferencedHash).toHaveBeenCalledWith('orphan-hash');
  });
});
