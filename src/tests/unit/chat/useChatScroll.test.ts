import process from "node:process";
import { computed, nextTick, ref } from "vue";
import { describe, expect, it, vi } from "vitest";
import { useChatScroll } from "@/core/composables/useChatScroll";
import { scrollToMessageById } from "@/core/utils/scrollToMessage";

const flushFrames = async () => {
  await new Promise((resolve) => setTimeout(resolve, 5));
  await nextTick();
};

const settleInitialRendering = async () => {
  await new Promise((resolve) => setTimeout(resolve, 210));
  await nextTick();
};

function installControllableResizeObserver() {
  const original = window.ResizeObserver;
  let notify: (() => void) | null = null;

  class TestResizeObserver implements ResizeObserver {
    constructor(nextCallback: ResizeObserverCallback) {
      notify = () => nextCallback([], this);
    }

    observe() {}
    unobserve() {}
    disconnect() {}
  }

  window.ResizeObserver = TestResizeObserver;

  return {
    trigger: () => {
      if (!notify) {
        throw new Error("ResizeObserver has not been initialized");
      }
      notify();
    },
    restore: () => {
      window.ResizeObserver = original;
    },
  };
}

function createTouchEvent(type: string, pageY?: number): TouchEvent {
  const event = new Event(type, { bubbles: true });
  Object.defineProperty(event, "touches", {
    configurable: true,
    value: pageY === undefined ? [] : [{ pageY }],
  });
  return event as TouchEvent;
}

function scrollTopArgument(
  options?: ScrollToOptions | number,
  y?: number,
): number {
  return typeof options === "number"
    ? Number(y || 0)
    : Number(options?.top || 0);
}

describe("useChatScroll pagination completion", () => {
  it("preserves a stale pagination rejection without finishing a newer request", async () => {
    const list = document.createElement("div");
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 1000 },
      clientHeight: { configurable: true, value: 100 },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.scrollTo = vi.fn();
    const messageListRef = ref<HTMLElement | null>(null);
    let rejectOld!: (reason: unknown) => void;
    let finishCurrent!: (value: { addedCount: number }) => void;
    const oldPage = new Promise<{ addedCount: number }>((_resolve, reject) => {
      rejectOld = reject;
    });
    const currentPage = new Promise<{ addedCount: number }>((resolve) => {
      finishCurrent = resolve;
    });
    const onLoadMore = vi.fn()
      .mockReturnValueOnce(oldPage)
      .mockReturnValueOnce(currentPage);
    const scroll = useChatScroll({
      messageListRef,
      messageCount: computed(() => 0),
      hasMoreHistory: ref(true),
      isLoadingHistory: ref(false),
      onLoadMore,
    });
    const failure = new Error("unexpected history callback failure");
    const propagated: unknown[] = [];
    // Pagination is launched by a DOM event without a returned promise. Observe
    // the same unhandled-rejection boundary used by the app's error reporter.
    const recordRejection = (reason: unknown) => { propagated.push(reason); };
    process.on("unhandledRejection", recordRejection);
    try {
      messageListRef.value = list;
      await nextTick();
      list.dispatchEvent(new WheelEvent("wheel", { deltaY: -1 }));
      expect(onLoadMore).toHaveBeenCalledTimes(1);

      scroll.reset();
      list.dispatchEvent(new WheelEvent("wheel", { deltaY: -1 }));
      expect(onLoadMore).toHaveBeenCalledTimes(2);
      vi.mocked(list.scrollTo).mockClear();

      rejectOld(failure);
      await flushFrames();
      expect(propagated).toEqual([failure]);
      expect(list.scrollTo).not.toHaveBeenCalled();
      list.dispatchEvent(new WheelEvent("wheel", { deltaY: -1 }));
      expect(onLoadMore).toHaveBeenCalledTimes(2);

      finishCurrent({ addedCount: 0 });
      await flushFrames();
      expect(list.scrollTo).toHaveBeenCalledTimes(1);
      expect(propagated).toEqual([failure]);
    } finally {
      // Keep rejected fixtures observed and release pending work even on failure.
      void oldPage.catch(() => {});
      finishCurrent({ addedCount: 0 });
      scroll.dispose();
      process.off("unhandledRejection", recordRejection);
    }
  });

  it("leaves loading-top after a zero-result page and permits retry", async () => {
    const list = document.createElement("div");
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 1000 },
      clientHeight: { configurable: true, value: 100 },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.scrollTo = vi.fn();

    const messageListRef = ref<HTMLElement | null>(null);
    const count = ref(0);
    const hasMoreHistory = ref(true);
    const isLoadingHistory = ref(true);
    const onLoadMore = vi.fn(async () => ({ addedCount: 0 }));
    const scroll = useChatScroll({
      messageListRef,
      messageCount: computed(() => count.value),
      hasMoreHistory,
      isLoadingHistory,
      onLoadMore,
    });

    messageListRef.value = list;
    await nextTick();
    isLoadingHistory.value = false;
    await nextTick();
    list.dispatchEvent(new Event("scroll"));
    await flushFrames();
    expect(onLoadMore).toHaveBeenCalledTimes(1);

    list.dispatchEvent(new WheelEvent("wheel", { deltaY: -1 }));
    await flushFrames();
    expect(onLoadMore).toHaveBeenCalledTimes(2);
    scroll.dispose();
  });
});

function createLayoutScroll(list: HTMLElement) {
  const messageListRef = ref<HTMLElement | null>(null);
  const count = ref(1);
  const scroll = useChatScroll({
    messageListRef,
    messageCount: computed(() => count.value),
    hasMoreHistory: ref(false),
    isLoadingHistory: ref(false),
    onLoadMore: vi.fn(async () => ({ addedCount: 0 })),
  });
  messageListRef.value = list;
  return scroll;
}

describe("useChatScroll streaming follow intent", () => {
  it("keeps an anchored message at the same offset when media above it grows near the tail", async () => {
    const resize = installControllableResizeObserver();
    const list = document.createElement("div");
    const row = document.createElement("article");
    row.dataset.messageId = "last";
    list.append(row);
    let height = 1000;
    let rowOffset = 640;
    Object.defineProperties(list, {
      scrollTop: { writable: true, value: 650 },
      scrollHeight: { get: () => height },
      clientHeight: { value: 300 },
    });
    list.scrollTo = vi.fn();
    list.getBoundingClientRect = () => new DOMRect(0, 0, 300, 300);
    row.getBoundingClientRect = () => new DOMRect(0, rowOffset - list.scrollTop, 300, 200);
    const element = ref<HTMLElement | null>(null);
    const scroll = useChatScroll({ messageListRef: element, messageCount: computed(() => 1),
      hasMoreHistory: ref(false), isLoadingHistory: ref(false), anchored: ref(true),
      onLoadMore: vi.fn(async () => ({ addedCount: 0 })) });
    try {
      element.value = list;
      await nextTick();
      row.dispatchEvent(new Event("vcp-message-anchor", { bubbles: true }));
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      rowOffset += 80;
      height += 80;
      resize.trigger();
      await flushFrames();
      expect(list.scrollTop).toBe(730);
      expect(scroll.followingLatest.value).toBe(false);
      expect(list.scrollTo).not.toHaveBeenCalled();
    } finally {
      scroll.dispose();
      resize.restore();
    }
  });
  it("keeps an explicitly opened reply in view as the first history layout settles", async () => {
    const resizeObserver = installControllableResizeObserver();
    const list = document.createElement("div");
    const message = document.createElement("div");
    message.dataset.messageId = "old-reply";
    list.appendChild(message);
    document.body.appendChild(list);
    list.scrollTo = vi.fn();
    message.scrollIntoView = vi.fn(() => { list.scrollTop = 300; });
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 1200 },
      clientHeight: { configurable: true, value: 400 },
    });
    const scroll = createLayoutScroll(list);
    try {
      await nextTick();
      expect(scrollToMessageById("old-reply", { flash: false, behavior: "instant" })).toBe(true);
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      resizeObserver.trigger();
      expect(list.scrollTop).toBe(300);
      expect(list.scrollTo).not.toHaveBeenCalled();
      expect(scroll.showScrollToBottom.value).toBe(true);
    } finally {
      scroll.dispose();
      resizeObserver.restore();
      list.remove();
    }
  });

  it("keeps following when a delayed programmatic scroll event sees another large content batch", async () => {
    const resizeObserver = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    list.appendChild(inner);
    let scrollHeight = 1000;
    const clientHeight = 400;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeight },
      clientHeight: { configurable: true, get: () => clientHeight },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = Math.min(
        scrollTopArgument(options, y),
        Math.max(0, scrollHeight - clientHeight),
      );
    });
    const scroll = createLayoutScroll(list);

    try {
      await nextTick();
      resizeObserver.trigger();
      await flushFrames();
      expect(list.scrollTop).toBe(600);
      await settleInitialRendering();

      scrollHeight = 1200;
      resizeObserver.trigger();
      expect(list.scrollTop).toBe(800);

      // 上一次程序置底的 scroll 事件抵达前，下一批内容又增长了 200px。
      scrollHeight = 1400;
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      expect(scroll.showScrollToBottom.value).toBe(false);

      resizeObserver.trigger();
      expect(list.scrollTop).toBe(1000);
      expect(scroll.showScrollToBottom.value).toBe(false);
    } finally {
      scroll.dispose();
      resizeObserver.restore();
    }
  });

  it("pauses following for a user drag toward history and resumes at the bottom", async () => {
    const resizeObserver = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    list.appendChild(inner);
    let scrollHeight = 1000;
    const clientHeight = 400;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeight },
      clientHeight: { configurable: true, get: () => clientHeight },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    const scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = Math.min(
        scrollTopArgument(options, y),
        Math.max(0, scrollHeight - clientHeight),
      );
    });
    list.scrollTo = scrollTo;
    const scroll = createLayoutScroll(list);

    try {
      await nextTick();
      resizeObserver.trigger();
      await settleInitialRendering();
      scrollTo.mockClear();

      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 120));
      list.scrollTop = 300;
      list.dispatchEvent(new Event("scroll"));
      list.dispatchEvent(createTouchEvent("touchend"));
      await flushFrames();
      expect(scroll.showScrollToBottom.value).toBe(true);

      scrollHeight = 1200;
      resizeObserver.trigger();
      await flushFrames();
      expect(scrollTo).not.toHaveBeenCalled();

      list.scrollTop = 800;
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      expect(scroll.showScrollToBottom.value).toBe(false);

      scrollHeight = 1300;
      resizeObserver.trigger();
      expect(list.scrollTop).toBe(900);
      expect(scrollTo).toHaveBeenCalledTimes(1);
    } finally {
      scroll.dispose();
      resizeObserver.restore();
    }
  });

  it("does not snap back to a stale readingAnchor when content resizes during upward scroll", async () => {
    const resizeObserver = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    const oldBottomMsg = document.createElement("article");
    oldBottomMsg.dataset.messageId = "msg-bottom";
    const upperMsg = document.createElement("article");
    upperMsg.dataset.messageId = "msg-upper";
    inner.append(upperMsg, oldBottomMsg);
    list.appendChild(inner);

    let scrollHeight = 1200;
    const clientHeight = 400;
    let bottomTop = 500;
    const upperTop = 100;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeight },
      clientHeight: { configurable: true, get: () => clientHeight },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.getBoundingClientRect = () => new DOMRect(0, 0, 300, clientHeight);
    oldBottomMsg.getBoundingClientRect = () => new DOMRect(0, bottomTop - list.scrollTop, 300, 150);
    upperMsg.getBoundingClientRect = () => new DOMRect(0, upperTop - list.scrollTop, 300, 150);
    list.scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = Math.min(
        scrollTopArgument(options, y),
        Math.max(0, scrollHeight - clientHeight),
      );
    });
    const scroll = createLayoutScroll(list);

    try {
      await nextTick();
      resizeObserver.trigger();
      await settleInitialRendering();
      expect(list.scrollTop).toBe(800);

      // Scroll up far enough to record a readingAnchor, then return to bottom via touchend.
      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 140));
      list.scrollTop = 450;
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      list.dispatchEvent(createTouchEvent("touchend"));

      list.dispatchEvent(createTouchEvent("touchstart", 300));
      list.dispatchEvent(createTouchEvent("touchmove", 200));
      list.scrollTop = 800;
      list.dispatchEvent(createTouchEvent("touchend"));
      await flushFrames();

      // Now drag up again and have off-screen content-visibility height change before scroll RAF.
      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 130));
      list.scrollTop = 300;
      list.dispatchEvent(new Event("scroll"));
      scrollHeight = 1350;
      bottomTop = 650;
      resizeObserver.trigger();
      await flushFrames();
      list.dispatchEvent(createTouchEvent("touchend"));

      expect(list.scrollTop).toBe(300);
      expect(scroll.followingLatest.value).toBe(false);
    } finally {
      scroll.dispose();
      resizeObserver.restore();
    }
  });

  it("stays detached when a quick upward flick releases inside the bottom proximity buffer", async () => {
    const resizeObserver = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    list.appendChild(inner);
    let scrollHeight = 1000;
    const clientHeight = 400;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeight },
      clientHeight: { configurable: true, get: () => clientHeight },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    const scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = Math.min(
        scrollTopArgument(options, y),
        Math.max(0, scrollHeight - clientHeight),
      );
    });
    list.scrollTo = scrollTo;
    const scroll = createLayoutScroll(list);

    try {
      await nextTick();
      resizeObserver.trigger();
      await settleInitialRendering();
      scrollTo.mockClear();

      // Finger lifts while still within 150px of bottom, then momentum carries scrollTop upward.
      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 125));
      list.scrollTop = 560;
      list.dispatchEvent(createTouchEvent("touchend"));

      list.scrollTop = 520;
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      expect(scroll.followingLatest.value).toBe(false);

      list.scrollTop = 300;
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();

      scrollHeight = 1200;
      resizeObserver.trigger();
      await flushFrames();
      expect(list.scrollTop).toBe(300);
      expect(scrollTo).not.toHaveBeenCalled();
      expect(scroll.showScrollToBottom.value).toBe(true);
    } finally {
      scroll.dispose();
      resizeObserver.restore();
    }
  });

  it("re-applies bottom following when the scroll viewport height changes", async () => {
    const resizeObserver = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    list.appendChild(inner);
    const scrollHeight = 1000;
    let clientHeight = 400;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeight },
      clientHeight: { configurable: true, get: () => clientHeight },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    const scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = Math.min(
        scrollTopArgument(options, y),
        Math.max(0, scrollHeight - clientHeight),
      );
    });
    list.scrollTo = scrollTo;
    const scroll = createLayoutScroll(list);

    try {
      await nextTick();
      resizeObserver.trigger();
      await flushFrames();
      expect(list.scrollTop).toBe(600);
      scrollTo.mockClear();

      clientHeight = 300;
      resizeObserver.trigger();
      expect(list.scrollTop).toBe(700);
      expect(scrollTo).toHaveBeenCalledTimes(1);
    } finally {
      scroll.dispose();
      resizeObserver.restore();
    }
  });
});

describe("useChatScroll layout-change anchoring", () => {
  it("keeps a near-bottom reader attached to the new bottom", async () => {
    const list = document.createElement("div");
    let scrollHeight = 1000;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeight },
      clientHeight: { configurable: true, value: 100 },
      scrollTop: { configurable: true, writable: true, value: 850 },
    });
    list.scrollTo = vi.fn();
    const scroll = createLayoutScroll(list);
    await nextTick();

    await scroll.preserveViewportAcrossLayoutChange(() => {
      scrollHeight = 1400;
    });

    expect(list.scrollTo).toHaveBeenCalledWith({ top: 1400, behavior: "auto" });
    expect(scroll.showScrollToBottom.value).toBe(false);
    scroll.dispose();
  });

  it("restores the same partially visible message and its negative viewport offset", async () => {
    const list = document.createElement("div");
    const message = document.createElement("article");
    message.dataset.messageId = "message-7";
    list.appendChild(message);
    let messageTop = 70;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 2000 },
      clientHeight: { configurable: true, value: 400 },
      scrollTop: { configurable: true, writable: true, value: 300 },
    });
    list.getBoundingClientRect = () => ({
      top: 100,
      bottom: 500,
      left: 0,
      right: 400,
      width: 400,
      height: 400,
      x: 0,
      y: 100,
      toJSON: () => ({}),
    });
    message.getBoundingClientRect = () => ({
      top: messageTop,
      bottom: messageTop + 180,
      left: 0,
      right: 400,
      width: 400,
      height: 180,
      x: 0,
      y: messageTop,
      toJSON: () => ({}),
    });
    list.scrollTo = vi.fn();
    const scroll = createLayoutScroll(list);
    await nextTick();

    await scroll.preserveViewportAcrossLayoutChange(() => {
      messageTop = 20;
    });

    expect(list.scrollTop).toBe(250);
    expect(scroll.showScrollToBottom.value).toBe(true);
    scroll.dispose();
  });

  it("falls back to the bounded previous scrollTop when the anchor disappears", async () => {
    const list = document.createElement("div");
    const message = document.createElement("article");
    message.dataset.messageId = "message-8";
    list.appendChild(message);
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 1000 },
      clientHeight: { configurable: true, value: 300 },
      scrollTop: { configurable: true, writable: true, value: 240 },
    });
    list.getBoundingClientRect = () => ({
      top: 0,
      bottom: 300,
      left: 0,
      right: 400,
      width: 400,
      height: 300,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    message.getBoundingClientRect = () => ({
      top: -20,
      bottom: 160,
      left: 0,
      right: 400,
      width: 400,
      height: 180,
      x: 0,
      y: -20,
      toJSON: () => ({}),
    });
    list.scrollTo = vi.fn();
    const scroll = createLayoutScroll(list);
    await nextTick();

    await scroll.preserveViewportAcrossLayoutChange(() => {
      message.remove();
      list.scrollTop = 0;
    });

    expect(list.scrollTop).toBe(240);
    scroll.dispose();
  });

  it("lets only the latest overlapping layout transaction restore the viewport", async () => {
    const list = document.createElement("div");
    const message = document.createElement("article");
    message.dataset.messageId = "message-latest";
    list.appendChild(message);
    let messageTop = 80;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 1800 },
      clientHeight: { configurable: true, value: 400 },
      scrollTop: { configurable: true, writable: true, value: 300 },
    });
    list.getBoundingClientRect = () => ({
      top: 100,
      bottom: 500,
      left: 0,
      right: 400,
      width: 400,
      height: 400,
      x: 0,
      y: 100,
      toJSON: () => ({}),
    });
    message.getBoundingClientRect = () => ({
      top: messageTop,
      bottom: messageTop + 180,
      left: 0,
      right: 400,
      width: 400,
      height: 180,
      x: 0,
      y: messageTop,
      toJSON: () => ({}),
    });
    list.scrollTo = vi.fn();
    const scroll = createLayoutScroll(list);
    await nextTick();

    let releaseFirst: (() => void) | undefined;
    const first = scroll.preserveViewportAcrossLayoutChange(
      () => new Promise<void>((resolve) => { releaseFirst = resolve; }),
    );
    const second = scroll.preserveViewportAcrossLayoutChange(() => {
      messageTop = 30;
    });

    await second;
    expect(list.scrollTop).toBe(250);

    releaseFirst?.();
    await first;
    expect(list.scrollTop).toBe(250);
    scroll.dispose();
  });

  it("does not schedule layout frames after disposal invalidates a pending transaction", async () => {
    const list = document.createElement("div");
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, value: 1000 },
      clientHeight: { configurable: true, value: 300 },
      scrollTop: { configurable: true, writable: true, value: 200 },
    });
    list.scrollTo = vi.fn();
    const scroll = createLayoutScroll(list);
    await nextTick();

    const animationFrame = vi.mocked(requestAnimationFrame);
    animationFrame.mockClear();
    let release: (() => void) | undefined;
    const transaction = scroll.preserveViewportAcrossLayoutChange(
      () => new Promise<void>((resolve) => { release = resolve; }),
    );

    scroll.dispose();
    release?.();
    await transaction;

    expect(animationFrame).not.toHaveBeenCalled();
  });

  it("triggers onLoadNewer near the bottom when hasMoreNewer is true and preserves anchor across eviction", async () => {
    const list = document.createElement("div");
    const firstMsg = document.createElement("article");
    firstMsg.dataset.messageId = "m-anchor";
    firstMsg.scrollIntoView = vi.fn();
    const secondMsg = document.createElement("article");
    secondMsg.dataset.messageId = "m-tail";
    list.append(firstMsg, secondMsg);
    document.body.appendChild(list);

    let scrollHeightValue = 1200;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeightValue },
      clientHeight: { configurable: true, value: 400 },
      scrollTop: { configurable: true, writable: true, value: 720 },
    });
    list.getBoundingClientRect = () => ({
      top: 0,
      bottom: 400,
      left: 0,
      right: 360,
      width: 360,
      height: 400,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    const anchorTop = 40;
    let anchorOffsetTop = 760;
    firstMsg.getBoundingClientRect = () => ({
      top: anchorTop,
      bottom: anchorTop + 120,
      left: 0,
      right: 360,
      width: 360,
      height: 120,
      x: 0,
      y: anchorTop,
      toJSON: () => ({}),
    });
    Object.defineProperty(firstMsg, "offsetTop", {
      configurable: true,
      get: () => anchorOffsetTop,
    });
    secondMsg.getBoundingClientRect = () => ({
      top: anchorTop + 130,
      bottom: anchorTop + 260,
      left: 0,
      right: 360,
      width: 360,
      height: 130,
      x: 0,
      y: anchorTop + 130,
      toJSON: () => ({}),
    });
    list.scrollTo = vi.fn();

    const messageListRef = ref<HTMLElement | null>(null);
    const hasMoreNewer = ref(true);
    const isLoadingHistory = ref(true);
    const onLoadNewer = vi.fn(async () => {
      // Simulate top eviction shifting anchor offsetTop upward while appending newer messages
      anchorOffsetTop = 500;
      scrollHeightValue = 1400;
      hasMoreNewer.value = false;
      return { addedCount: 2 };
    });

    const scroll = useChatScroll({
      messageListRef,
      messageCount: computed(() => 2),
      hasMoreHistory: ref(false),
      hasMoreNewer,
      isLoadingHistory,
      anchored: ref(true),
      onLoadMore: vi.fn(async () => ({ addedCount: 0 })),
      onLoadNewer,
    });

    messageListRef.value = list;
    await nextTick();
    isLoadingHistory.value = false;
    await settleInitialRendering();

    list.dispatchEvent(new Event("scroll"));
    await flushFrames();

    expect(onLoadNewer).toHaveBeenCalledTimes(1);
    await flushFrames();
    expect(list.scrollTop).toBe(460);

    // Explicit anchor navigation should immediately preserve anchored message id
    expect(scrollToMessageById("m-anchor", { flash: false, behavior: "instant" })).toBe(true);
    expect(scroll.activeViewportMessageId.value).toBe("m-anchor");
    scroll.dispose();
    list.remove();
  });

  it("switches to following and skips top load-more when scrollToBottom({ follow: true }) is invoked from scrollTop 0", async () => {
    const observer = installControllableResizeObserver();
    const list = document.createElement("div");
    const tailMsg = document.createElement("article");
    tailMsg.dataset.messageId = "m-latest";
    list.appendChild(tailMsg);

    let scrollHeightValue = 800;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeightValue },
      clientHeight: { configurable: true, value: 400 },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = scrollTopArgument(options, y);
    });

    const onLoadMore = vi.fn(async () => ({ addedCount: 0 }));
    const messageListRef = ref<HTMLElement | null>(null);
    const isLoadingHistory = ref(true);
    const scroll = useChatScroll({
      messageListRef,
      messageCount: computed(() => 1),
      hasMoreHistory: ref(true),
      hasMoreNewer: ref(false),
      isLoadingHistory,
      anchored: ref(false),
      onLoadMore,
    });

    try {
      messageListRef.value = list;
      await nextTick();
      isLoadingHistory.value = false;
      await settleInitialRendering();

      list.scrollTop = 0;
      scroll.scrollToBottom(false, { follow: true });
      // Even if a scroll event fires while scrollTop is still 0, following must not trigger top load-more
      list.scrollTop = 0;
      list.dispatchEvent(new Event("scroll"));
      await flushFrames();
      expect(onLoadMore).not.toHaveBeenCalled();
      expect(scroll.followingLatest.value).toBe(true);

      // Async content growth after returning to latest chases the new bottom
      scrollHeightValue = 1350;
      observer.trigger();
      await nextTick();
      expect(list.scrollTop).toBe(1350);
    } finally {
      scroll.dispose();
      observer.restore();
    }
  });

  it("locks readingAnchor at top edge (block: 'start') across async height growth above target", async () => {
    const observer = installControllableResizeObserver();
    const list = document.createElement("div");
    const aboveMsg = document.createElement("article");
    aboveMsg.dataset.messageId = "m-above";
    const targetMsg = document.createElement("article");
    targetMsg.dataset.messageId = "m-target";
    targetMsg.scrollIntoView = vi.fn(() => {
      list.scrollTop = 300;
    });
    list.append(aboveMsg, targetMsg);
    document.body.appendChild(list);

    let scrollHeightValue = 1200;
    let aboveHeight = 300;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeightValue },
      clientHeight: { configurable: true, value: 400 },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.getBoundingClientRect = () => ({
      top: 100,
      bottom: 500,
      left: 0,
      right: 360,
      width: 360,
      height: 400,
      x: 0,
      y: 100,
      toJSON: () => ({}),
    });
    aboveMsg.getBoundingClientRect = () => ({
      top: 100 - list.scrollTop,
      bottom: 100 - list.scrollTop + aboveHeight,
      left: 0,
      right: 360,
      width: 360,
      height: aboveHeight,
      x: 0,
      y: 100 - list.scrollTop,
      toJSON: () => ({}),
    });
    targetMsg.getBoundingClientRect = () => ({
      top: 100 - list.scrollTop + aboveHeight,
      bottom: 100 - list.scrollTop + aboveHeight + 180,
      left: 0,
      right: 360,
      width: 360,
      height: 180,
      x: 0,
      y: 100 - list.scrollTop + aboveHeight,
      toJSON: () => ({}),
    });
    list.scrollTo = vi.fn();

    const messageListRef = ref<HTMLElement | null>(null);
    const scroll = useChatScroll({
      messageListRef,
      messageCount: computed(() => 2),
      hasMoreHistory: ref(false),
      isLoadingHistory: ref(false),
      anchored: ref(true),
      onLoadMore: vi.fn(async () => ({ addedCount: 0 })),
    });

    try {
      messageListRef.value = list;
      await nextTick();

      expect(scrollToMessageById("m-target", { behavior: "instant", block: "start", flash: false })).toBe(true);
      await flushFrames();
      expect(scroll.activeViewportMessageId.value).toBe("m-target");

      // Simulate emoticon/image above target growing by 140px
      aboveHeight = 440;
      scrollHeightValue = 1340;
      observer.trigger();
      await flushFrames();

      expect(list.scrollTop).toBe(440);
      expect(targetMsg.getBoundingClientRect().top).toBe(100);
      expect(scroll.activeViewportMessageId.value).toBe("m-target");
    } finally {
      scroll.dispose();
      observer.restore();
      list.remove();
    }
  });
});
