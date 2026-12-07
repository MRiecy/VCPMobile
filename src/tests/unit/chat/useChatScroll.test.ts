import process from "node:process";
import { computed, nextTick, ref } from "vue";
import { describe, expect, it, vi } from "vitest";
import { useChatScroll } from "@/core/composables/useChatScroll";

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

  it("does not show scroll-to-bottom on downward drag or wheel in empty or non-scrollable views", async () => {
    const observer = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    list.appendChild(inner);

    let scrollHeightValue = 400;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeightValue },
      clientHeight: { configurable: true, value: 400 },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    list.scrollTo = vi.fn();

    const messageListRef = ref<HTMLElement | null>(null);
    const count = ref(0);
    const isLoadingHistory = ref(false);
    const scroll = useChatScroll({
      messageListRef,
      messageCount: computed(() => count.value),
      hasMoreHistory: ref(false),
      hasMoreNewer: ref(false),
      isLoadingHistory,
      anchored: ref(false),
      onLoadMore: async () => ({ addedCount: 0 }),
    });

    try {
      messageListRef.value = list;
      await nextTick();
      // Exiting a topic or entering an empty topic triggers ResizeObserver -> scrollScene = "free"
      observer.trigger();
      await flushFrames();

      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 140));
      list.dispatchEvent(createTouchEvent("touchend"));
      list.dispatchEvent(new WheelEvent("wheel", { deltaY: -40 }));
      await flushFrames();
      expect(scroll.showScrollToBottom.value).toBe(false);

      // Short topic whose content fits inside the viewport (not scrollable)
      scroll.reset();
      count.value = 2;
      scrollHeightValue = 400;
      observer.trigger();
      await settleInitialRendering();

      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 140));
      list.dispatchEvent(createTouchEvent("touchend"));
      list.dispatchEvent(new WheelEvent("wheel", { deltaY: -40 }));
      await flushFrames();
      expect(scroll.showScrollToBottom.value).toBe(false);
      expect(scroll.followingLatest.value).toBe(true);
    } finally {
      scroll.dispose();
      observer.restore();
    }
  });

  it("reveals scroll-to-bottom when detached near bottom and streaming pushes the tail past threshold", async () => {
    const observer = installControllableResizeObserver();
    const list = document.createElement("div");
    const inner = document.createElement("div");
    inner.className = "messages-inner-container";
    list.appendChild(inner);

    let scrollHeightValue = 1000;
    const clientHeight = 400;
    Object.defineProperties(list, {
      scrollHeight: { configurable: true, get: () => scrollHeightValue },
      clientHeight: { configurable: true, get: () => clientHeight },
      scrollTop: { configurable: true, writable: true, value: 0 },
    });
    const scrollTo = vi.fn((options?: ScrollToOptions | number, y?: number) => {
      list.scrollTop = Math.min(
        scrollTopArgument(options, y),
        Math.max(0, scrollHeightValue - clientHeight),
      );
    });
    list.scrollTo = scrollTo;
    const scroll = createLayoutScroll(list);

    try {
      await nextTick();
      observer.trigger();
      await settleInitialRendering();
      scrollTo.mockClear();

      // Slight upward drag (< 150px) pauses following without flashing the button
      list.dispatchEvent(createTouchEvent("touchstart", 100));
      list.dispatchEvent(createTouchEvent("touchmove", 120));
      list.scrollTop = 580;
      list.dispatchEvent(new Event("scroll"));
      list.dispatchEvent(createTouchEvent("touchend"));
      await flushFrames();
      expect(scroll.followingLatest.value).toBe(false);
      expect(scroll.showScrollToBottom.value).toBe(false);

      // Streaming content growth pushes bottom past 150px without another scroll event
      scrollHeightValue = 1200;
      observer.trigger();
      await flushFrames();
      expect(scrollTo).not.toHaveBeenCalled();
      expect(scroll.showScrollToBottom.value).toBe(true);
    } finally {
      scroll.dispose();
      observer.restore();
    }
  });

});

