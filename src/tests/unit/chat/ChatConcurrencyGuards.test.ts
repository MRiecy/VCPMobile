import { beforeEach, describe, expect, it } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useChatHistoryStore } from "@/core/stores/chatHistoryStore";
import { useChatSessionStore } from "@/core/stores/chatSessionStore";
import { useChatStreamStore } from "@/core/stores/chatStreamStore";
import { useSettingsStore } from "@/core/stores/settings";
import { useAssistantStore } from "@/core/stores/assistant";
import { useNotificationStore } from "@/core/stores/notification";
import {
  channelInstances,
  invokeMock,
  mockInvoke,
} from "@/tests/mocks/tauri";
import { makeConfigSnapshot, makeSettings } from "@/tests/helpers/config";
import { installWindow, mockWindowRead, windowPage } from "@/tests/helpers/chatWindow";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const message = (id: string, topicId: string) => ({
  id,
  role: "user",
  name: "User",
  content: id,
  timestamp: 1,
  topicId,
  blocks: [],
});

describe("chat conversation concurrency guards", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    mockInvoke("reconnect_chat_streams", () => ({ generations: [], activeRequests: [], groupTurns: [] }));
    mockInvoke("reconcile_chat_window", args => ({
      ...windowPage([]), memberIds: (args?.known as { id: string }[]).map(row => row.id),
    }));
  });

  it("keeps destructive operations blocked until the first inventory is known", async () => {
    const receipt = deferred<any>();
    mockInvoke("reconnect_chat_streams", () => receipt.promise);
    const stream = useChatStreamStore();
    expect(stream.isOwnerBusy("agent-a", "agent")).toBe(true);
    const connecting = stream.checkAndRecoverInterruptedStreams();
    expect(stream.isConversationBusy("agent-a", "agent", "topic-a")).toBe(true);
    receipt.resolve({ generations: [], activeRequests: [], groupTurns: [] });
    await connecting;
    expect(stream.activityInventoryKnown).toBe(true);
    expect(stream.isOwnerBusy("agent-a", "agent")).toBe(false);
  });

  it("keeps a loaded partial until an ordered snapshot and delta replace it", async () => {
    const session = useChatSessionStore();
    installWindow(session, { id: "agent-a", type: "agent" }, "topic-a");
    mockWindowRead([{
      id: "live", role: "assistant", content: "saved partial", timestamp: 1,
      blocks: [{ type: "markdown", content: "saved partial" }],
    }]);
    const history = useChatHistoryStore();
    await history.ensureWindow();
    const visibleMessage = history.currentChatHistory[0];
    const receipt = deferred<any>();
    let output: { emit: (event: unknown) => void } | undefined;
    mockInvoke("reconnect_chat_streams", args => {
      output = args?.channel as typeof output;
      return receipt.promise;
    });
    const stream = useChatStreamStore();
    const connecting = stream.checkAndRecoverInterruptedStreams();
    const event = {
      messageId: "live", consumerRevision: 111,
      context: { ownerId: "agent-a", ownerType: "agent", topicId: "topic-a" },
    };
    output?.emit({ ...event, type: "reconnecting" });
    expect(visibleMessage.content).toBe("saved partial");
    expect(visibleMessage.isReconnecting).toBe(true);
    output?.emit({ ...event, type: "aurora", aurora: {
      kind: "snapshot", streamId: 60, content: "helper snapshot", stableBlocks: [],
      tailBlock: { type: "markdown", content: "helper snapshot", hash: "base" },
    } });
    output?.emit({ ...event, type: "aurora", aurora: {
      kind: "delta", streamId: 60, chunk: " + live",
      tailOp: { op: "append", content: " + live", previousHash: "base", hash: "next", mode: "plain", blockType: "markdown" },
    } });
    receipt.resolve({ generations: [{
      msgId: "live", ownerId: "agent-a", ownerType: "agent", topicId: "topic-a", createdAt: 1,
    }], activeRequests: [], groupTurns: [] });
    await connecting;
    await new Promise<void>(resolve => window.setTimeout(resolve, 0));
    expect(stream.getActiveStreamMessage("agent-a", "agent", "topic-a", "live")).toBe(visibleMessage);
    expect(history.currentChatHistory).toHaveLength(1);
    expect(visibleMessage.content).toBe("helper snapshot + live");
    expect(visibleMessage.isReconnecting).toBe(false);
  });

  it("does not replace a live terminal with a stale database placeholder in the same anchored window", async () => {
    const session = useChatSessionStore();
    const stream = useChatStreamStore();
    const history = useChatHistoryStore();
    const key = { ownerType: "agent" as const, ownerId: "a", topicId: "t" };
    const partial = { ...message("reply", "t"), role: "assistant", content: "partial" };
    const committed = { ...partial, content: "durable", finishReason: "stop" };
    installWindow(session, { type: "agent", id: "a" }, "t", partial.id);
    mockWindowRead([partial]);
    await history.ensureWindow();
    const readStarted = deferred<void>();
    const slow = deferred<ReturnType<typeof windowPage>>();
    let reads = 0;
    mockInvoke("reconcile_chat_window", () => {
      if (++reads > 1) return windowPage([committed]);
      readStarted.resolve();
      return slow.promise;
    });
    const recovery = stream.checkAndRecoverInterruptedStreams();
    await readStarted.promise;
    const output = channelInstances[0]!;
    output.emit({ context: key, type: "end", messageId: partial.id, timestamp: 1,
      consumerRevision: 2, content: committed.content, blocks: [], finishReason: "stop" });
    expect(history.currentChatHistory[0]?.finishReason).toBe("stop");
    slow.resolve(windowPage([partial]));
    await recovery;
    output.emit({ context: key, type: "thinking", messageId: partial.id, consumerRevision: 2 });
    expect(history.currentChatHistory).toHaveLength(1);
    expect(history.currentChatHistory[0]).toMatchObject({ content: "durable", finishReason: "stop" });
    expect(stream.isMessageActive("a", "agent", "t", partial.id)).toBe(false);
  });

  it("fences late frames after an external committed deletion", async () => {
    let output: { emit: (event: unknown) => void } | undefined;
    const receipt = deferred<any>();
    mockInvoke("reconnect_chat_streams", args => {
      output = args?.channel as typeof output;
      return receipt.promise;
    });
    const stream = useChatStreamStore();
    const connecting = stream.checkAndRecoverInterruptedStreams();
    const identity = {
      messageId: "deleted", consumerRevision: 150,
      context: { ownerId: "agent-a", ownerType: "agent", topicId: "topic-a" },
    };
    output?.emit({ ...identity, type: "reconnecting" });
    stream.retireStreamProjection("agent-a", "agent", "topic-a", "deleted");
    output?.emit({
      ...identity, type: "end", content: "late terminal", finishReason: "completed", blocks: [],
    });
    receipt.resolve({ generations: [{
      msgId: "deleted", topicId: "topic-a", ownerId: "agent-a", ownerType: "agent", createdAt: 1,
    }], activeRequests: [], groupTurns: [] });
    await connecting;
    expect(stream.getActiveStreamMessage("agent-a", "agent", "topic-a", "deleted")).toBeUndefined();
    expect(stream.isMessageActive("agent-a", "agent", "topic-a", "deleted")).toBe(false);
    expect(useNotificationStore().activeToasts).toEqual([]);
  });

  it("keeps group handoff activity and ignores a prior turn's delayed finish", async () => {
    const receipt = deferred<any>();
    let output: { emit: (event: unknown) => void } | undefined;
    mockInvoke("reconnect_chat_streams", args => {
      output = args?.channel as typeof output;
      return receipt.promise;
    });
    const stream = useChatStreamStore();
    const connecting = stream.checkAndRecoverInterruptedStreams();
    const event = (turnId: string, active: boolean) => ({
      type: "group_turn", messageId: "", consumerRevision: 170, chunk: { active },
      context: { ownerId: "group-a", ownerType: "group", topicId: "topic-a", turnId },
    });
    output?.emit(event("new-turn", true));
    receipt.resolve({ generations: [], activeRequests: [], groupTurns: [] });
    await connecting;
    output?.emit(event("old-turn", false));
    expect(stream.isConversationBusy("group-a", "group", "topic-a")).toBe(true);
    output?.emit(event("new-turn", false));
    expect(stream.isConversationBusy("group-a", "group", "topic-a")).toBe(false);
  });

  it("settles overlapping request attempts independently of their consumer revisions", async () => {
    const stream = useChatStreamStore();
    await stream.checkAndRecoverInterruptedStreams();
    const output = channelInstances[0];
    const activity = (requestId: string, active: boolean, consumerRevision: number) => ({
      type: "request_activity", messageId: "", consumerRevision, chunk: { active },
      context: { ownerId: "agent-a", ownerType: "agent", topicId: "topic-a", requestId },
    });
    output?.emit(activity("attempt-a", true, 10));
    output?.emit(activity("attempt-b", true, 20));
    output?.emit(activity("attempt-a", false, 11));
    expect(stream.isConversationBusy("agent-a", "agent", "topic-a")).toBe(true);
    output?.emit(activity("attempt-b", false, 21));
    expect(stream.isConversationBusy("agent-a", "agent", "topic-a")).toBe(false);
    output?.emit(activity("attempt-a", true, 10));
    expect(stream.isConversationBusy("agent-a", "agent", "topic-a")).toBe(false);
  });

  it("invalidates an A snapshot even when selection later returns to A", () => {
    const session = useChatSessionStore();
    session.setConversation({ id: "agent-a", type: "agent" }, "topic-a");
    const firstA = { ...session.currentConversationKey! };

    session.setConversation({ id: "agent-b", type: "agent" }, "topic-b");
    session.setConversation({ id: "agent-a", type: "agent" }, "topic-a");

    expect(session.currentConversationKey?.epoch).toBeGreaterThan(firstA.epoch);
    expect(session.isConversationCurrent(firstA)).toBe(false);
  });

  it("does not let a slow owner selection overwrite a newer selection", async () => {
    const session = useChatSessionStore();
    const assistant = useAssistantStore();
    assistant.agents = [
      { id: "agent-b", name: "B", model: "test", avatarCalculatedColor: null },
      { id: "agent-c", name: "C", model: "test", avatarCalculatedColor: null },
    ];
    const topicsB = deferred<unknown>();
    const arrival = deferred<void>();
    const selected = (id: string, revision: number) => ({
      status: "accepted", focus: { focusRevision: revision, windowRevision: revision, anchorId: null,
        target: { kind: "topic", ownerType: "agent", ownerId: "agent-" + id, topicId: "topic-" + id } },
    });
    const initialFocus = { target: { kind: "welcome" }, focusRevision: 0, windowRevision: 0, anchorId: null };
    mockInvoke("connect_chat_view", () => ({ documentId: 1, focus: initialFocus }));
    mockInvoke("register_chat_navigation_intent", () => ({ focus: initialFocus }));
    mockInvoke("request_chat_navigation", args => {
      if ((args?.target as { ownerId: string }).ownerId === "agent-c") return selected("c", 2);
      arrival.resolve();
      return topicsB.promise;
    });

    const selectingB = session.selectItem({ id: "agent-b", name: "B", type: "agent" });
    await arrival.promise;
    const selectingC = session.selectItem({ id: "agent-c", name: "C", type: "agent" });
    await selectingC;
    topicsB.resolve(selected("b", 1));
    await selectingB;

    expect(session.currentConversationKey).toMatchObject({
      ownerId: "agent-c",
      topicId: "topic-c",
    });
  });

  it("keeps a send bound to its entry conversation across an await", async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    const settings = useSettingsStore();
    settings.snapshot = makeConfigSnapshot(makeSettings({
      "identity.userName": "User",
      "server.url": "https://example.invalid",
      "server.apiKey": "key",
    }));
    mockWindowRead([]);
    installWindow(session, { id: "agent-a", type: "agent" }, "topic-a");
    await history.ensureWindow();

    const append = deferred<{ blocks: any[]; topicUpdatedAt: number }>();
    mockInvoke("append_single_message", () => append.promise);
    const pendingSend = history.sendMessage("hello");

    session.setConversation({ id: "agent-b", type: "agent" }, "topic-b");
    history.resetHistoryForConversation();
    append.resolve({ blocks: [], topicUpdatedAt: 100 });
    await pendingSend;

    const appendCall = invokeMock.mock.calls.find(
      ([command]) => command === "append_single_message",
    );
    expect(appendCall?.[1]).toMatchObject({
      ownerId: "agent-a",
      ownerType: "agent",
      topicId: "topic-a",
    });
    const generationCall = invokeMock.mock.calls.find(
      ([command]) => command === "handle_agent_chat_message",
    );
    expect(generationCall?.[1]).toMatchObject({
      payload: { agentId: "agent-a", topicId: "topic-a" },
    });
    expect(history.currentChatHistory).toEqual([]);
  });

  it("coalesces connection calls and serializes a Channel only at registration", async () => {
    const receipt = deferred<any>();
    mockInvoke("reconnect_chat_streams", () => receipt.promise);
    const stream = useChatStreamStore();
    const first = stream.checkAndRecoverInterruptedStreams();
    const concurrent = stream.checkAndRecoverInterruptedStreams();
    const calls = invokeMock.mock.calls.filter(([command]) => command === "reconnect_chat_streams");
    expect(calls).toHaveLength(1);
    expect(calls[0]?.[1]?.channel).toBeDefined();
    const connectionId = calls[0]?.[1]?.connectionId;
    receipt.resolve({ generations: [], activeRequests: [], groupTurns: [] });
    await Promise.all([first, concurrent]);
    await stream.checkAndRecoverInterruptedStreams();
    const retry = invokeMock.mock.calls.filter(([command]) => command === "reconnect_chat_streams")[1];
    expect(retry?.[1]).toEqual({ connectionId });
    expect(invokeMock.mock.calls.some(([command]) =>
      command === "get_active_generations" || command === "recover_active_generation")).toBe(false);
  });

  it("lets Rust reconcile offline results and fences late frames after durable completion", async () => {
    const onlineDescriptor = Object.getOwnPropertyDescriptor(navigator, "onLine");
    Object.defineProperty(navigator, "onLine", { configurable: true, value: false });
    try {
      let output: { emit: (event: unknown) => void } | undefined;
      const event = {
        messageId: "offline", consumerRevision: 1,
        context: { ownerId: "agent-a", ownerType: "agent", topicId: "topic-a" },
      };
      mockInvoke("reconnect_chat_streams", args => {
        output = args?.channel as typeof output;
        output?.emit({ ...event, type: "end", content: "durable offline result", finishReason: "completed", blocks: [] });
        return { generations: [], activeRequests: [], groupTurns: [] };
      });
      const stream = useChatStreamStore();
      await stream.checkAndRecoverInterruptedStreams();
      output?.emit({ ...event, type: "thinking" });
      const recovered = stream.getActiveStreamMessage("agent-a", "agent", "topic-a", "offline");
      expect(recovered?.content).toBe("durable offline result");
      expect(recovered?.isThinking).toBe(false);
      expect(stream.isMessageActive("agent-a", "agent", "topic-a", "offline")).toBe(false);
    } finally {
      if (onlineDescriptor) Object.defineProperty(navigator, "onLine", onlineDescriptor);
      else Reflect.deleteProperty(navigator, "onLine");
    }
  });

});

