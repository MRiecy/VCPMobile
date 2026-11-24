import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { flushPromises } from '@vue/test-utils';
import { reactive } from 'vue';
import { useShareStore, type CurrentShare, type ShareReadResult } from '../../../core/stores/shareStore';
import { emitTauriEvent, mockInvoke, invokeMock, listenMock } from '../../mocks/tauri';

const context = vi.hoisted(() => ({ session: {} as {
  currentTopicId: string | null;
  currentSelectedItem: { id: string; type: string } | null;
  beginNavigation: () => number;
  isNavigationCurrent: (intent: number) => boolean;
  notifyNavigationResult: (result: string) => void;
  selectTopicById: (agentId: string, ownerType: string, topicId: string, intent: number) => Promise<string>;
}, notices: vi.fn(), android: false }));
vi.mock('../../../core/stores/chatSessionStore', () => ({ useChatSessionStore: () => context.session }));
vi.mock('../../../core/stores/assistant', () => ({ useAssistantStore: () => ({ agents: [{ id: 'agent' }], fetchAgentsAndGroups: async () => {} }) }));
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
  items: [], attachments: [], revision: 0,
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
    selectTopicById: vi.fn(async () => 'accepted'),
  });
  context.notices.mockClear();
  context.android = false;
});
afterEach(() => disposePinia(pinia));

describe('one current share', () => {
  it('restores a healthy draft without repeating attachment preparation on foreground refresh', async () => {
    const original = { ...share(2, 'draft'), agentId: 'agent', topicId: 'topic', revision: 4 };
    mockInvoke('read_current_share', () => available(original));
    const store = useShareStore();
    await store.refresh();
    await store.refresh();

    expect(store.activeDraft).toEqual(original);
    expect(store.busy).toBe(false);
    expect(invokeMock.mock.calls.some(([name]) => name === 'prepare_current_share')).toBe(false);
  });

  it('reads an empty Android inbox once after a foreground native intake', async () => {
    context.android = true;
    mockInvoke('receive_android_share', () => undefined);
    mockInvoke('read_current_share', () => available(null));
    const store = useShareStore();
    await store.refresh();

    expect(invokeMock.mock.calls).toEqual([['receive_android_share'], ['read_current_share']]);
    expect(store.current).toBeNull();
    expect(store.selectorOpen).toBe(false);
    expect(context.notices).not.toHaveBeenCalled();
  });

  it('discards the share when selector is closed', async () => {
    const prepared = share(3, 'prepared');
    mockInvoke('read_current_share', () => available(prepared));
    mockInvoke('discard_current_share', () => undefined);
    const store = useShareStore();
    await store.refresh();
    store.closeSelector();
    await flushPromises();

    expect(store.selectorOpen).toBe(false);
    expect(store.current?.state).toBe('discarded');
    expect(invokeMock).toHaveBeenCalledWith('discard_current_share', { generation: 3, deliveryId: 'share-3' });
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
    let current = share(3, 'prepared');
    mockInvoke('read_current_share', () => available(current));
    mockInvoke('discard_current_share', () => undefined);
    mockInvoke('receive_android_share', () => {
      current = share(4, 'ready');
      emitTauriEvent('vcp-share-inbox-changed', null);
    });
    mockInvoke('prepare_current_share', () => share(4, 'prepared'));
    const store = useShareStore();
    await store.refresh();
    store.closeSelector();
    await store.pollAndroid();
    await flushPromises();

    expect(store.current?.deliveryId).toBe('share-4');
    expect(store.current?.state).toBe('prepared');
    expect(store.selectorOpen).toBe(true);
  });

  it('observes admission and file publication before a cold-start handoff returns', async () => {
    const handoff = deferred<void>();
    let current = share(6, 'receiving');
    mockInvoke('read_current_share', () => available(current));
    mockInvoke('receive_android_share', () => {
      emitTauriEvent('vcp-share-inbox-changed', null);
      return handoff.promise;
    });
    mockInvoke('prepare_current_share', () => share(6, 'prepared'));
    const store = useShareStore();
    const polling = store.pollAndroid();
    await flushPromises();
    expect(store.current?.state).toBe('receiving');
    expect(listenMock).toHaveBeenCalledExactlyOnceWith('vcp-share-inbox-changed', expect.any(Function));
    expect(invokeMock).toHaveBeenCalledWith('receive_android_share');
    expect(invokeMock.mock.calls.find(([name]) => name === 'receive_android_share')).toHaveLength(1);

    current = share(6, 'ready');
    emitTauriEvent('vcp-share-inbox-changed', null);
    await flushPromises();
    expect(store.current?.state).toBe('prepared');
    expect(store.selectorOpen).toBe(true);
    handoff.resolve();
    await polling;
    expect(store.current?.state).toBe('prepared');
    expect(store.selectorOpen).toBe(true);
    expect(invokeMock.mock.calls.filter(([name]) => name === 'receive_android_share')).toHaveLength(1);
    expect(invokeMock.mock.calls.some(([name]) => ['read_android_share', 'accept_android_share', 'finish_android_share'].includes(name))).toBe(false);
  });

  it('accepts B while A is handing off files and reads B again after A returns', async () => {
    const oldHandoff = deferred<void>();
    let current = share(1, 'receiving');
    let receives = 0;
    mockInvoke('receive_android_share', () => {
      current = ++receives === 1 ? share(1, 'receiving') : share(2, 'ready');
      emitTauriEvent('vcp-share-inbox-changed', null);
      return receives === 1 ? oldHandoff.promise : undefined;
    });
    mockInvoke('read_current_share', () => available(current));
    mockInvoke('prepare_current_share', args => {
      current = share(Number(args?.generation), 'prepared');
      return current;
    });
    const store = useShareStore();
    const oldPoll = store.pollAndroid();
    await flushPromises();
    expect(store.current?.deliveryId).toBe('share-1');

    await store.pollAndroid();
    await flushPromises();
    expect(store.current).toEqual(share(2, 'prepared'));
    expect(store.selectorOpen).toBe(true);
    oldHandoff.resolve();
    await oldPoll;

    expect(store.current).toEqual(share(2, 'prepared'));
    expect(context.notices).not.toHaveBeenCalled();
    expect(listenMock).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([name]) => name === 'receive_android_share')).toEqual([
      ['receive_android_share'], ['receive_android_share'],
    ]);
  });

  it('releases an installed listener and ignores notifications after store disposal', async () => {
    const install = listenMock.getMockImplementation()!;
    const stop = vi.fn();
    listenMock.mockImplementationOnce(async (event, handler) => {
      stop.mockImplementation(await install(event, handler));
      return stop;
    });
    mockInvoke('receive_android_share', () => undefined);
    mockInvoke('read_current_share', () => available(share(11, 'prepared')));
    const store = useShareStore();
    await store.pollAndroid();
    const reads = invokeMock.mock.calls.filter(([name]) => name === 'read_current_share').length;
    store.$dispose();
    expect(stop).toHaveBeenCalledTimes(1);
    emitTauriEvent('vcp-share-inbox-changed', null);
    await flushPromises();
    expect(invokeMock.mock.calls.filter(([name]) => name === 'read_current_share')).toHaveLength(reads);
  });

  it('releases a late listener installation without starting a native intake', async () => {
    const installation = deferred<() => void>();
    const stop = vi.fn();
    listenMock.mockImplementationOnce(() => installation.promise);
    const store = useShareStore();
    const polling = store.pollAndroid();
    expect(invokeMock).not.toHaveBeenCalled();
    store.$dispose();
    installation.resolve(stop);
    await polling;
    expect(stop).toHaveBeenCalledTimes(1);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('does not prepare a read that completes after store disposal', async () => {
    const pending = deferred<CurrentShare>();
    mockInvoke('receive_android_share', () => undefined);
    mockInvoke('read_current_share', async () => available(await pending.promise));
    const store = useShareStore();
    const polling = store.pollAndroid();
    await flushPromises();
    store.$dispose();
    pending.resolve(share(12, 'ready'));
    await polling;
    expect(store.current).toBeNull();
    expect(invokeMock.mock.calls.some(([name]) => name === 'prepare_current_share')).toBe(false);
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

  it('coalesces a notification during a read and still observes its newer slot', async () => {
    const pending = deferred<CurrentShare>();
    const store = useShareStore();
    let reads = 0;
    mockInvoke('read_current_share', async () => available(++reads === 1 ? await pending.promise : share(2, 'failed')));
    const first = store.refresh();
    void store.refresh();
    pending.resolve(share(1, 'receiving'));
    await first; await flushPromises();
    expect(reads).toBe(2);
    expect(store.current?.deliveryId).toBe('share-2');
    expect(store.selectorOpen).toBe(true);
  });

  it('keeps a prepared share when an earlier empty read arrives later', async () => {
    const pending = deferred<CurrentShare | null>();
    const preparing = deferred<CurrentShare>();
    const prepared = share(10, 'prepared');
    let reads = 0;
    mockInvoke('read_current_share', async () => available(++reads === 1 ? share(10, 'ready') : await pending.promise));
    mockInvoke('prepare_current_share', () => preparing.promise);
    const store = useShareStore();
    await store.refresh();
    const reading = store.refresh();

    preparing.resolve(prepared);
    await flushPromises();
    expect(store.current).toEqual(prepared);
    pending.resolve(null);
    await reading;

    expect(store.current).toEqual(prepared);
    expect(store.selectorOpen).toBe(true);
  });

  it.each([false, true])('preserves a single share through preparation, binding and recovery (attachment=%s)', async withAttachment => {
    const attachments: CurrentShare['attachments'] = withAttachment
      ? [{ type: 'image/png', name: 'shared.png', src: 'cas/shared.png', size: 128, hash: 'image-hash', status: 'done' }]
      : [];
    let current: CurrentShare = { ...share(13, 'ready'), text: 'shared text' };
    mockInvoke('receive_android_share', () => { emitTauriEvent('vcp-share-inbox-changed', null); });
    mockInvoke('read_current_share', () => available(current));
    mockInvoke('prepare_current_share', () => {
      if (current.state === 'ready') current = { ...current, state: 'prepared', attachments };
      return current;
    });
    mockInvoke('bind_current_share', () => {
      current = { ...current, state: 'draft', agentId: 'agent', topicId: 'topic', revision: 1 };
      return current;
    });
    const store = useShareStore();
    await store.pollAndroid();
    await flushPromises();
    expect(store.current?.text).toBe('shared text');
    expect(store.current?.attachments).toEqual(attachments);
    await store.openDraft('agent');
    expect(store.activeDraft?.text).toBe('shared text');
    expect(context.session.selectTopicById).toHaveBeenCalledExactlyOnceWith('agent', 'agent', 'topic', 1);

    store.$dispose();
    const recovered = useShareStore();
    await recovered.pollAndroid();
    await flushPromises();
    expect(recovered.activeDraft).toEqual(current);
    expect(recovered.activeDraft?.attachments).toEqual(attachments);
    expect(invokeMock.mock.calls.filter(([name]) => name === 'bind_current_share')).toHaveLength(1);
    expect(context.notices).not.toHaveBeenCalled();
  });

  it('ignores a read captured before discard without reopening or preparing its old contents', async () => {
    const original = share(7, 'prepared');
    const pending = deferred<CurrentShare>();
    let reads = 0;
    mockInvoke('read_current_share', async () => available(++reads === 1 ? original : await pending.promise));
    mockInvoke('discard_current_share', () => undefined);
    const store = useShareStore();
    await store.refresh();
    const reading = store.refresh();

    await store.discard();
    expect(store.current?.state).toBe('discarded');
    pending.resolve(original);
    await reading;
    await flushPromises();

    expect(store.current?.state).toBe('discarded');
    expect(store.selectorOpen).toBe(false);
    expect(invokeMock.mock.calls.some(([name]) => name === 'prepare_current_share')).toBe(false);
    expect(context.notices).not.toHaveBeenCalled();
  });

  it('clears active draft on clearDraft()', async () => {
    const original = { ...share(1, 'draft'), agentId: 'agent', topicId: 'topic' };
    mockInvoke('read_current_share', () => available(original));
    const store = useShareStore();
    await store.refresh();
    expect(store.activeDraft).toEqual(original);
    store.clearDraft();
    expect(store.current).toBeNull();
    expect(store.activeDraft).toBeNull();
  });

  it('does not reopen selector or revive activeDraft on refresh after clearDraft()', async () => {
    let currentShare: CurrentShare | null = { ...share(1, 'draft'), agentId: 'agent', topicId: 'topic' };
    mockInvoke('read_current_share', () => available(currentShare));
    mockInvoke('discard_current_share', () => {
      if (currentShare) currentShare = { ...currentShare, state: 'discarded' };
    });
    const store = useShareStore();
    await store.refresh();
    expect(store.activeDraft).toEqual(currentShare);
    expect(store.selectorOpen).toBe(false);

    await store.clearDraft();
    expect(store.current).toBeNull();
    expect(store.activeDraft).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith('discard_current_share', { generation: 1, deliveryId: 'share-1' });

    await store.refresh();
    expect(store.selectorOpen).toBe(false);
    expect(store.activeDraft).toBeNull();
  });

  it('does not reopen selector on refresh even if incoming share is in draft state', async () => {
    const draft = { ...share(2, 'draft'), agentId: 'agent', topicId: 'topic' };
    mockInvoke('read_current_share', () => available(draft));
    const store = useShareStore();
    await store.refresh();
    expect(store.selectorOpen).toBe(false);
  });
});
