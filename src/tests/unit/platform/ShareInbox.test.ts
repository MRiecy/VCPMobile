import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { flushPromises } from '@vue/test-utils';
import { reactive } from 'vue';
import { useShareStore, type CurrentShare, type ShareReadResult } from '../../../core/stores/shareStore';
import { emitTauriEvent, mockInvoke, invokeMock } from '../../mocks/tauri';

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

  it('preserves a single share with attachments through preparation, binding and recovery', async () => {
    const attachments: CurrentShare['attachments'] = [
      { type: 'image/png', name: 'shared.png', src: 'cas/shared.png', size: 128, hash: 'image-hash', status: 'done' },
    ];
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
});
