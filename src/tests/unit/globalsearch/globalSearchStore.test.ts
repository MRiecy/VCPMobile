import { beforeEach, describe, expect, it } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useGlobalSearchStore } from "@/features/globalsearch/globalSearchStore";
import type { FtsSearchResultItem, GlobalSearchResponse, SearchSource } from "@/features/globalsearch/types";
import { clearInvokeMocks, invokeMock, mockInvoke } from "@/tests/mocks/tauri";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function item(msgId: string, timestamp: number, topicId = "t1"): FtsSearchResultItem {
  return {
    msgId,
    topicId,
    role: "assistant",
    speakerName: "Agent",
    timestamp,
    topicTitle: "话题",
    ownerId: "a1",
    ownerType: "agent",
    snippet: `含<mark>关键词</mark>的摘要 ${msgId}`,
  };
}

function makePage(start: number, count: number): FtsSearchResultItem[] {
  return Array.from({ length: count }, (_, i) => item(`m${start + i}`, start + i));
}

function makeResponse(
  items: FtsSearchResultItem[],
  source: SearchSource = "local",
): GlobalSearchResponse {
  return { items, source };
}

describe("globalSearchStore", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    clearInvokeMocks();
  });

  it("drops stale search responses via generation guard", async () => {
    const first = deferred<GlobalSearchResponse>();
    const second = deferred<GlobalSearchResponse>();
    const requests = [first, second];
    let index = 0;
    mockInvoke("search_messages_fts", () => requests[index++].promise);

    const store = useGlobalSearchStore();
    store.query = "机器学习";
    const p1 = store.search();
    store.query = "部署方案";
    const p2 = store.search();

    // 后发起的先返回
    second.resolve(makeResponse([item("new", 200)], "hub"));
    await p2;
    expect(store.results.map((r) => r.msgId)).toEqual(["new"]);
    expect(store.searchSource).toBe("hub");
    expect(store.searching).toBe(false);

    // 先发起的迟到响应必须被丢弃
    first.resolve(makeResponse([item("stale", 100)], "local"));
    await p1;
    expect(store.results.map((r) => r.msgId)).toEqual(["new"]);
    expect(store.searchSource).toBe("hub");
  });


  it("paginates with keyset cursor and guards against online-to-offline degradation", async () => {
    const pages = [
      makeResponse(makePage(1000, 50), "hub"),
      makeResponse(makePage(900, 20), "local_fallback"),
      makeResponse(makePage(900, 20), "hub"),
    ];
    let index = 0;
    mockInvoke("search_messages_fts", () => pages[index++]);

    const store = useGlobalSearchStore();
    store.query = "关键词";
    await store.search();
    expect(store.results).toHaveLength(50);
    expect(store.searchSource).toBe("hub");
    expect(store.limited).toBe(true);

    // Online -> offline degradation during loadMore must preserve hub source & pagination retry.
    await store.loadMore();
    const secondCall = invokeMock.mock.calls[1][1] as { filter: Record<string, unknown> };
    expect(secondCall.filter.beforeTimestamp).toBe(1049);
    expect(secondCall.filter.beforeMessageId).toBe("m1049");
    expect(store.results).toHaveLength(50);
    expect(store.searchSource).toBe("hub");
    expect(store.limited).toBe(true);
    expect(store.loadMoreError).toBeTruthy();

    // Retry after hub reconnect appends the next hub page cleanly.
    await store.loadMore();
    expect(store.results).toHaveLength(70);
    expect(store.searchSource).toBe("hub");
    expect(store.limited).toBe(false);
    expect(store.loadMoreError).toBeNull();

    store.reset();
    expect(store.searchSource).toBeNull();
    expect(store.loadMoreError).toBeNull();
  });

  it("releases a stale load-more request when a new search starts", async () => {
    const stalePage = deferred<GlobalSearchResponse>();
    const freshSearch = deferred<GlobalSearchResponse>();
    const responses = [
      Promise.resolve(makeResponse(makePage(1000, 50), "local")),
      stalePage.promise,
      freshSearch.promise,
    ];
    let index = 0;
    mockInvoke("search_messages_fts", () => responses[index++]);

    const store = useGlobalSearchStore();
    store.query = "旧关键词";
    await store.search();

    const staleRequest = store.loadMore();
    expect(store.loadingMore).toBe(true);

    store.query = "新关键词";
    const freshRequest = store.search();
    expect(store.loadingMore).toBe(false);

    freshSearch.resolve(makeResponse([item("fresh", 2000)], "hub"));
    await freshRequest;
    stalePage.resolve(makeResponse([], "local"));
    await staleRequest;

    expect(store.results.map((result) => result.msgId)).toEqual(["fresh"]);
    expect(store.searchSource).toBe("hub");
    expect(store.loadingMore).toBe(false);
  });


});
