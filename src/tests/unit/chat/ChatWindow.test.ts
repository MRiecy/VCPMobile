import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, getActivePinia, setActivePinia } from 'pinia';
import { useChatHistoryStore } from '@/core/stores/chatHistoryStore';
import { useChatSessionStore } from '@/core/stores/chatSessionStore';
import { installWindow, mockWindowRead, windowPage } from '@/tests/helpers/chatWindow';
import { invokeMock, mockInvoke } from '@/tests/mocks/tauri';

const owner = { id: 'a', type: 'agent' as const };
const row = (id: string, timestamp: number) => ({ id, timestamp, role: 'user', content: id });
beforeEach(() => setActivePinia(createPinia()));
afterEach(() => disposePinia(getActivePinia()!));

describe('accepted chat window', () => {
  it('holds the most recent anchored bubble until the user explicitly requests latest', async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    installWindow(session, owner, 't', 'a');
    mockWindowRead([row('a', 1)]);
    await history.ensureWindow();
    history.followingLatest = true;
    history.projectLiveMessage(session.currentConversationKey!, row('b', 2));
    expect(history.currentChatHistory.map(m => m.id)).toEqual(['a']);
    expect(history.hasEvictedNewer).toBe(true);
    const navigate = vi.spyOn(session, 'selectTopicById');
    mockWindowRead([row('a', 1), row('b', 2)], { anchorId: null });
    await history.returnToLatest();
    expect(navigate).not.toHaveBeenCalled();
    expect(invokeMock).toHaveBeenLastCalledWith('read_chat_window', expect.objectContaining({
      latest: true,
      older: false,
      newer: false,
    }));
    expect(history.ready).toBe(true);
    expect(history.anchored).toBe(false);
    expect(history.currentChatHistory.map(m => m.id)).toEqual(['a', 'b']);
  });

  it('switches anchor atomically via jumpToMessage without dropping ready state and supersedes older jumps', async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    installWindow(session, owner, 't');
    mockWindowRead([row('m9', 9), row('m10', 10)], { hasMoreOlder: true });
    await history.ensureWindow();
    expect(history.ready).toBe(true);
    expect(history.anchored).toBe(false);

    let resolveA!: (page: ReturnType<typeof windowPage>) => void;
    let resolveB!: (page: ReturnType<typeof windowPage>) => void;
    mockInvoke('read_chat_window', (args) => new Promise((resolve) => {
      if (args?.around === 'm2') resolveA = resolve;
      else resolveB = resolve;
    }));

    const jumpA = history.jumpToMessage('m2');
    expect(history.ready).toBe(true);
    const jumpB = history.jumpToMessage('m5');
    expect(history.ready).toBe(true);

    resolveB(windowPage([row('m4', 4), row('m5', 5), row('m6', 6)], {
      hasMoreOlder: true,
      hasMoreNewer: true,
      pinned: true,
      anchorId: 'm5',
    }));
    resolveA(windowPage([row('m1', 1), row('m2', 2)], {
      hasMoreOlder: false,
      hasMoreNewer: true,
      pinned: true,
      anchorId: 'm2',
    }));

    expect(await jumpB).toMatchObject({ addedCount: 3 });
    expect(await jumpA).toMatchObject({ aborted: true });
    expect(history.ready).toBe(true);
    expect(history.anchored).toBe(true);
    expect(history.pinned).toBe(true);
    expect(history.currentChatHistory.map(m => m.id)).toEqual(['m4', 'm5', 'm6']);
  });

  it('coalesces mounting with navigation and ignores a previous anchor page in the same topic', async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    installWindow(session, owner, 't', 'old');
    let resolve!: (page: ReturnType<typeof windowPage>) => void;
    mockInvoke('read_chat_window', () => new Promise(done => { resolve = done; }));
    const mounting = history.ensureWindow();
    const navigating = history.ensureWindow();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'read_chat_window')).toHaveLength(1);
    installWindow(session, owner, 't', 'new');
    mockWindowRead([row('new', 2)]);
    await history.ensureWindow();
    resolve(windowPage([row('old', 1)]));
    expect(await mounting).toMatchObject({ aborted: true });
    expect(await navigating).toMatchObject({ aborted: true });
    expect(history.currentChatHistory.map(m => m.id)).toEqual(['new']);
  });

  it('does not insert live rows into a retained older page that previously reached the newest row', async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    installWindow(session, owner, 't');
    mockWindowRead([row('tail', 2)], { hasMoreOlder: true });
    await history.ensureWindow();
    mockWindowRead([row('old', 1), row('tail', 2)], { pinned: true });
    await history.loadMoreHistory();
    expect(invokeMock).toHaveBeenCalledWith('read_chat_window', expect.objectContaining({
      older: true, before: { id: 'tail', timestamp: 2 },
    }));
    expect(history.hasEvictedNewer).toBe(false);
    history.projectLiveMessage(session.currentConversationKey!, row('new', 3));
    expect(history.currentChatHistory.map(m => m.id)).toEqual(['old', 'tail']);
    expect(history.hasEvictedNewer).toBe(true);
  });

  it('loads newer messages downward from an anchored window and resumes live following at the tail', async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    installWindow(session, owner, 't', 'm1');
    mockWindowRead([row('m1', 1), row('m2', 2)], { hasMoreOlder: false, hasMoreNewer: true, pinned: true });
    await history.ensureWindow();
    expect(history.anchored).toBe(true);
    expect(history.hasEvictedNewer).toBe(true);

    mockWindowRead([row('m1', 1), row('m2', 2), row('m3', 3)], {
      hasMoreOlder: false,
      hasMoreNewer: false,
      pinned: false,
    });
    const result = await history.loadNewerHistory();
    expect(result.addedCount).toBe(1);
    expect(invokeMock).toHaveBeenCalledWith('read_chat_window', expect.objectContaining({
      newer: true,
      after: { id: 'm2', timestamp: 2 },
    }));
    expect(history.anchored).toBe(false);
    expect(history.pinned).toBe(false);
    expect(history.hasEvictedNewer).toBe(false);

    history.followingLatest = true;
    history.projectLiveMessage(session.currentConversationKey!, row('m4', 4));
    expect(history.currentChatHistory.map(m => m.id)).toEqual(['m1', 'm2', 'm3', 'm4']);
    expect(history.hasEvictedNewer).toBe(false);
  });

  it('keeps the loaded window intact when re-selecting the active owner resolves to the same revision', async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    const currentFocus = {
      target: { kind: 'topic', ownerType: 'agent', ownerId: 'a', topicId: 't' },
      focusRevision: 1,
      windowRevision: 1,
      anchorId: null,
    };
    mockInvoke('connect_chat_view', () => ({ documentId: 1, focus: currentFocus }));
    mockInvoke('register_chat_navigation_intent', () => ({ focus: currentFocus }));
    mockInvoke('request_chat_navigation', () => ({ status: 'accepted', focus: currentFocus }));
    installWindow(session, owner, 't');
    session.lastActiveTopicMap = {};
    mockWindowRead([row('m1', 1), row('m2', 2)]);
    await history.ensureWindow();
    const windowBefore = session.acceptedWindow;
    const readsBefore = invokeMock.mock.calls.filter(([cmd]) => cmd === 'read_chat_window').length;

    await expect(session.selectItem(owner)).resolves.toBe('accepted');
    expect(invokeMock).toHaveBeenCalledWith('request_chat_navigation', expect.objectContaining({
      selectRecent: true,
      rememberedTopicId: 't',
    }));
    expect(session.acceptedWindow).toBe(windowBefore);
    expect(history.ready).toBe(true);
    await history.ensureWindow();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'read_chat_window')).toHaveLength(readsBefore);
  });
});
