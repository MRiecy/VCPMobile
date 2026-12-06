import { beforeEach, describe, expect, it } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import {
  useTopicStore,
  type Topic,
} from "@/core/stores/topicListManager";
import {
  channelInstances,
  invokeMock,
  mockInvoke,
} from "@/tests/mocks/tauri";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

const topic = (
  id: string,
  name = id,
  overrides: Partial<Topic> = {},
): Topic => ({
  id,
  name,
  createdAt: 1,
  updatedAt: 1,
  locked: true,
  unread: false,
  unreadCount: 0,
  msgCount: 0,
  ownerId: "agent-a",
  ownerType: "agent" as const,
  ...overrides,
});

describe("topic list concurrency guards", () => {
  beforeEach(() => {
    localStorage.clear();
    setActivePinia(createPinia());
  });

  it("sorts pinned and regular sections by the same selected rule", () => {
    const store = useTopicStore();
    store.topics = [
      topic("older-active", "Older active", { createdAt: 100, updatedAt: 900 }),
      topic("newer-created", "Newer created", { createdAt: 300, updatedAt: 400 }),
      topic("middle", "Middle", { createdAt: 200, updatedAt: 800 }),
    ];
    store.setSortMode("created");
    store.toggleTopicPinned("agent-a", "agent", "older-active");
    store.toggleTopicPinned("agent-a", "agent", "newer-created");

    expect(store.topicSections.pinned.map((item) => item.id)).toEqual([
      "newer-created",
      "older-active",
    ]);
    expect(store.topicSections.regular.map((item) => item.id)).toEqual(["middle"]);

    store.setSortMode("updated");
    expect(store.topicSections.pinned.map((item) => item.id)).toEqual([
      "older-active",
      "newer-created",
    ]);
    expect(store.topicSections.regular.map((item) => item.id)).toEqual(["middle"]);
  });

  it("lets an authoritative message bubble replace activity with an older live maximum", async () => {
    mockInvoke("get_topics_streamed", () => Promise.resolve());
    const store = useTopicStore();
    store.setSortMode("updated");
    const loading = store.loadTopicList("agent-a", "agent");
    channelInstances[channelInstances.length - 1]?.emit([
      topic("topic-a", "Topic A", { updatedAt: 900 }),
      topic("topic-b", "Topic B", { updatedAt: 500 }),
    ]);
    await loading;

    store.setTopicUpdatedAt("agent-a", "agent", "topic-a", 400);
    expect(store.topics.map((item) => item.id)).toEqual(["topic-b", "topic-a"]);
    expect(store.topics.find((item) => item.id === "topic-a")?.updatedAt).toBe(400);

    mockInvoke("set_topic_unread", () => null);
    await store.setTopicUnread("agent-a", "agent", "topic-a", false);
    expect(store.topics.map((item) => item.id)).toEqual(["topic-b", "topic-a"]);
  });

  it("deduplicates concurrent loads for the same owner", async () => {
    const pending = deferred<void>();
    mockInvoke("get_topics_streamed", () => pending.promise);
    const store = useTopicStore();

    const first = store.loadTopicList("agent-a", "agent");
    const second = store.loadTopicList("agent-a", "agent");

    expect(
      invokeMock.mock.calls.filter(([command]) => command === "get_topics_streamed"),
    ).toHaveLength(1);
    pending.resolve();
    await Promise.all([first, second]);
  });

  it("restarts an in-flight list when its backend sort mode changes", async () => {
    const requests = [deferred<void>(), deferred<void>()];
    let callIndex = 0;
    mockInvoke("get_topics_streamed", () => requests[callIndex++].promise);
    const store = useTopicStore();

    const createdLoad = store.loadTopicList("agent-a", "agent");
    store.setSortMode("updated");
    await expect.poll(() => callIndex).toBe(2);

    channelInstances[0]?.emit([topic("stale-created")]);
    channelInstances[1]?.emit([
      topic("fresh-updated", "Fresh updated", { updatedAt: 900 }),
    ]);
    expect(store.topics.map((item) => item.id)).toEqual(["fresh-updated"]);
    expect(invokeMock.mock.calls
      .filter(([command]) => command === "get_topics_streamed")
      .map(([, args]) => args?.sortMode))
      .toEqual(["created", "updated"]);

    requests.forEach(({ resolve }) => resolve());
    await Promise.all([createdLoad, requests[1].promise]);
  });

  it("rejects stale chunks and stale finally across A to B to A", async () => {
    const requests = [deferred<void>(), deferred<void>(), deferred<void>()];
    let callIndex = 0;
    mockInvoke("get_topics_streamed", () => requests[callIndex++].promise);
    const store = useTopicStore();

    const firstA = store.loadTopicList("agent-a", "agent");
    const loadB = store.loadTopicList("agent-b", "agent");
    const latestA = store.loadTopicList("agent-a", "agent");

    channelInstances[0].emit([topic("stale-a")]);
    channelInstances[1].emit([topic("stale-b")]);
    expect(store.topics).toEqual([]);

    channelInstances[2].emit([topic("latest-a")]);
    expect(store.topics.map((item) => item.id)).toEqual(["latest-a"]);

    requests[0].resolve();
    requests[1].resolve();
    await Promise.all([firstA, loadB]);
    expect(store.loading).toBe(true);

    requests[2].resolve();
    await latestA;
    expect(store.loading).toBe(false);
  });

  it("invalidates an in-flight channel and allows an explicit same-owner reload", async () => {
    const requests = [deferred<void>(), deferred<void>()];
    let callIndex = 0;
    mockInvoke("get_topics_streamed", () => requests[callIndex++].promise);
    const store = useTopicStore();

    const stale = store.loadTopicList("agent-a", "agent");
    store.invalidateAllTopicCaches();
    const fresh = store.loadTopicList("agent-a", "agent");

    channelInstances[0].emit([topic("stale")]);
    channelInstances[1].emit([topic("fresh")]);
    expect(store.topics.map((item) => item.id)).toEqual(["fresh"]);

    requests[0].resolve();
    requests[1].resolve();
    await Promise.all([stale, fresh]);
  });

  it("does not inject a late create result into a different owner's list", async () => {
    const loads = [deferred<void>(), deferred<void>()];
    const create = deferred<any>();
    let loadIndex = 0;
    mockInvoke("get_topics_streamed", () => loads[loadIndex++].promise);
    mockInvoke("create_topic", () => create.promise);
    const store = useTopicStore();

    const loadA = store.loadTopicList("agent-a", "agent");
    channelInstances[0].emit([topic("topic-a")]);
    loads[0].resolve();
    await loadA;

    const creatingA = store.createTopic("agent-a", "agent", "new-a");
    const loadB = store.loadTopicList("agent-b", "agent");
    channelInstances[1].emit([topic("topic-b")]);
    loads[1].resolve();
    await loadB;

    create.resolve(topic("created-a"));
    await creatingA;
    expect(store.topics.map((item) => item.id)).toEqual(["topic-b"]);
  });
});
