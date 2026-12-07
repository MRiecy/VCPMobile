import { computed, ref, watch, nextTick, type Ref, type ComputedRef } from "vue";
import { MESSAGE_ANCHOR_EVENT } from "../utils/scrollToMessage";

interface UseChatScrollOptions {
  /** 消息列表容器的 ref */
  messageListRef: Ref<HTMLElement | null>;
  /** 当前消息数量（用于检测话题切换/清空） */
  messageCount: ComputedRef<number>;
  /** 是否还有更多历史消息可加载 */
  hasMoreHistory: Ref<boolean>;
  /** 是否还有更新的消息可向下加载 */
  hasMoreNewer?: Ref<boolean>;
  /** 是否正在加载历史 */
  isLoadingHistory: Ref<boolean>;
  anchored?: Readonly<Ref<boolean>>;
  /** 加载更多历史的回调 */
  onLoadMore: (pinOlder?: boolean) => Promise<{
    addedCount: number;
    error?: unknown;
    aborted?: boolean;
  }>;
  /** 向下加载更新消息的回调 */
  onLoadNewer?: () => Promise<{
    addedCount: number;
    error?: unknown;
    aborted?: boolean;
  }>;
  /** 滚动活跃信号（用于唤醒快捷跳转轨等轻量 UI） */
  onScrollActivity?: () => void;
}

type ScrollScene = "initial" | "following" | "free" | "loading-top" | "loading-bottom";

const BOTTOM_PROXIMITY_PX = 150;
const NEWER_LOAD_PROXIMITY_PX = 180;
const TOUCH_DETACH_DISTANCE_PX = 8;

interface ViewportAnchor {
  stickToBottom: boolean;
  messageId?: string;
  viewportOffset?: number;
  fallbackScrollTop: number;
}

/**
 * ChatView 滚动管理组合式函数 —— 根治版
 *
 * 核心架构：场景状态机 + 锚定元素恢复 + RAF 节流
 *
 * 放弃 IntersectionObserver 的模糊 rootMargin 和 nextTick 的"猜时机"，
 * 改用用户滚动意图 + ResizeObserver 物理尺寸信号。内容增长不会被误判为
 * 用户离底，异步媒体与视口尺寸变化也能在布局后统一收口。
 */
export function useChatScroll(options: UseChatScrollOptions) {
  const {
    messageListRef,
    messageCount,
    hasMoreHistory,
    isLoadingHistory,
    onLoadMore,
  } = options;

  const showScrollToBottom = ref(false);
  const scrollScene = ref<ScrollScene>("initial");
  const activeViewportMessageId = ref<string | null>(null);
  const followingLatest = computed(() => !options.anchored?.value
    && (scrollScene.value === 'following' || scrollScene.value === 'initial'));
  let readingAnchor: ViewportAnchor | null = null;

  // 高性能测量与安全保护罩状态
  let lastScrollHeight = 0;
  let lastClientHeight = 0;
  const isInitialRendering = ref(true);

  // 加载锚点：记录加载前视口中最顶部可见消息
  let loadAnchor: { messageId: string; offsetFromTop: number } | null = null;
  let scrollThrottleId: number | null = null;
  let resizeObserver: ResizeObserver | null = null;
  let scrollRafId: number | null = null;
  let loadMoreDebounceId: number | null = null;
  let loadRequestGeneration = 0;
  let loadInFlight = false;
  let layoutChangeGeneration = 0;
  let isLayoutChanging = false;
  let isUserDetaching = false;
  let isTouching = false;
  let pendingScrollSample = false;
  let lastObservedScrollTop = 0;
  const layoutFrameResolvers = new Map<number, () => void>();

  const isNearBottom = (list: HTMLElement) =>
    list.scrollHeight - list.scrollTop - list.clientHeight < BOTTOM_PROXIMITY_PX;

  const hasScrollableOverflow = (list: HTMLElement) =>
    list.scrollHeight - list.clientHeight > 1;

  const syncScrollToBottom = (list: HTMLElement | null) => {
    showScrollToBottom.value = Boolean(
      list && scrollScene.value === "free" && !isNearBottom(list),
    );
  };

  const scrollToBottom = (smooth = false, scrollOptions?: { follow?: boolean }) => {
    const list = messageListRef.value;
    if (!list) return;
    isUserDetaching = false;
    readingAnchor = null;
    if (scrollOptions?.follow && !options.anchored?.value && !options.hasMoreNewer?.value) {
      scrollScene.value = "following";
      showScrollToBottom.value = false;
    }
    list.scrollTo({
      top: list.scrollHeight,
      behavior: smooth ? "smooth" : "auto",
    });
    if (!smooth) lastObservedScrollTop = list.scrollTop;
    updateActiveViewportMessageId(list);
  };

  const waitForLayoutFrame = () => new Promise<void>((resolve) => {
    const id = requestAnimationFrame(() => {
      layoutFrameResolvers.delete(id);
      resolve();
    });
    layoutFrameResolvers.set(id, resolve);
  });

  const cancelLayoutFrames = () => {
    for (const [id, resolve] of layoutFrameResolvers) {
      cancelAnimationFrame(id);
      resolve();
    }
    layoutFrameResolvers.clear();
  };

  const findMessageAtViewportY = (list: HTMLElement, targetY: number): HTMLElement | null => {
    const messages = list.querySelectorAll<HTMLElement>("[data-message-id]");
    let first = 0;
    let last = messages.length;
    while (first < last) {
      const middle = Math.floor((first + last) / 2);
      if (messages[middle].getBoundingClientRect().bottom <= targetY) first = middle + 1;
      else last = middle;
    }
    const candidate = messages[first];
    const listRect = list.getBoundingClientRect();
    if (candidate && candidate.getBoundingClientRect().top < listRect.bottom) return candidate;
    return messages.length > 0 ? messages[messages.length - 1] : null;
  };

  const updateActiveViewportMessageId = (list: HTMLElement) => {
    const listRect = list.getBoundingClientRect();
    const nearBottom = isNearBottom(list);
    if (
      (scrollScene.value === "following" || nearBottom)
      && !options.hasMoreNewer?.value
    ) {
      const messages = list.querySelectorAll<HTMLElement>("[data-message-id]");
      const lastEl = messages.length > 0 ? messages[messages.length - 1] : null;
      activeViewportMessageId.value = lastEl?.getAttribute("data-message-id") ?? null;
      return;
    }
    const focalY = listRect.top + 24;
    const visible = findMessageAtViewportY(list, focalY) ?? findMessageAtViewportY(list, listRect.top);
    activeViewportMessageId.value = visible?.getAttribute("data-message-id") ?? null;
  };

  const captureViewportAnchor = (): ViewportAnchor | null => {
    const list = messageListRef.value;
    if (!list) return null;

    const fallbackScrollTop = list.scrollTop;
    const stickToBottom = !options.anchored?.value && isNearBottom(list);
    if (stickToBottom) return { stickToBottom: true, fallbackScrollTop };

    const listRect = list.getBoundingClientRect();
    const messages = list.querySelectorAll<HTMLElement>("[data-message-id]");
    let first = 0;
    let last = messages.length;
    while (first < last) {
      const middle = Math.floor((first + last) / 2);
      if (messages[middle].getBoundingClientRect().bottom <= listRect.top + 2) first = middle + 1;
      else last = middle;
    }
    const candidate = messages[first];
    const visible = candidate && candidate.getBoundingClientRect().top < listRect.bottom ? candidate : null;

    const messageId = visible?.getAttribute("data-message-id");
    if (!visible || !messageId) {
      return { stickToBottom: false, fallbackScrollTop };
    }

    return {
      stickToBottom: false,
      messageId,
      viewportOffset: visible.getBoundingClientRect().top - listRect.top,
      fallbackScrollTop,
    };
  };

  const restoreViewportAnchor = (anchor: ViewportAnchor | null) => {
    const list = messageListRef.value;
    if (!list || !anchor) return;

    if (anchor.stickToBottom) {
      scrollToBottom(false);
      showScrollToBottom.value = false;
      if (scrollScene.value !== "loading-top") scrollScene.value = "following";
      return;
    }

    const target = anchor.messageId
      ? list.querySelector<HTMLElement>(`[data-message-id="${CSS.escape(anchor.messageId)}"]`)
      : undefined;

    if (target && anchor.viewportOffset !== undefined) {
      const currentOffset = target.getBoundingClientRect().top - list.getBoundingClientRect().top;
      list.scrollTop += currentOffset - anchor.viewportOffset;
    } else {
      const maximumScrollTop = Math.max(0, list.scrollHeight - list.clientHeight);
      list.scrollTop = Math.min(anchor.fallbackScrollTop, maximumScrollTop);
    }

    const nearBottom = isNearBottom(list);
    lastObservedScrollTop = list.scrollTop;
    showScrollToBottom.value = !nearBottom;
    if (scrollScene.value !== "loading-top") {
      const nextScene = nearBottom && !options.anchored?.value ? "following" : "free";
      scrollScene.value = nextScene;
      if (nextScene === "following") readingAnchor = null;
    }
  };

  const preserveViewportAcrossLayoutChange = async (
    change: () => void | Promise<void>,
  ): Promise<void> => {
    const anchor = captureViewportAnchor();
    const generation = ++layoutChangeGeneration;
    isLayoutChanging = true;

    try {
      await change();
      if (generation !== layoutChangeGeneration) return;
      await nextTick();
      if (generation !== layoutChangeGeneration) return;
      await waitForLayoutFrame();
      if (generation !== layoutChangeGeneration) return;
      await waitForLayoutFrame();
      if (generation !== layoutChangeGeneration) return;
      restoreViewportAnchor(anchor);
    } finally {
      if (generation === layoutChangeGeneration) {
        isLayoutChanging = false;
        lastScrollHeight = messageListRef.value?.scrollHeight || 0;
        lastClientHeight = messageListRef.value?.clientHeight || 0;
      }
    }
  };

  // --- 锚定元素 ---
  const prepareLoadAnchor = () => {
    const list = messageListRef.value;
    if (!list) return;
    const messages = list.querySelectorAll("[data-message-id]");
    const listRect = list.getBoundingClientRect();
    for (const el of Array.from(messages)) {
      const rect = el.getBoundingClientRect();
      if (rect.top >= listRect.top) {
        loadAnchor = {
          messageId: el.getAttribute("data-message-id")!,
          offsetFromTop: rect.top - listRect.top,
        };
        break;
      }
    }
  };

  const restoreScrollByAnchor = () => {
    if (!loadAnchor || !messageListRef.value) return;
    const el = messageListRef.value.querySelector(
      `[data-message-id="${loadAnchor.messageId}"]`,
    );
    if (el) {
      messageListRef.value.scrollTop =
        (el as HTMLElement).offsetTop - loadAnchor.offsetFromTop;
      lastObservedScrollTop = messageListRef.value.scrollTop;
    }
    loadAnchor = null;
  };

  const requestLoadMore = async (pinOlder = true) => {
    if (
      loadInFlight ||
      scrollScene.value === "loading-top" ||
      scrollScene.value === "loading-bottom" ||
      !hasMoreHistory.value ||
      isLoadingHistory.value
    ) {
      return;
    }

    loadAnchor = null;
    prepareLoadAnchor();
    const hadAnchor = Boolean(loadAnchor);
    const generation = ++loadRequestGeneration;
    loadInFlight = true;
    scrollScene.value = "loading-top";
    try {
      await onLoadMore(pinOlder);
    } finally {
      await nextTick();
      if (generation === loadRequestGeneration) {
        if (hadAnchor) {
          restoreScrollByAnchor();
          scrollScene.value = "free";
        } else {
          loadAnchor = null;
          if (!options.anchored?.value) scrollToBottom(false);
          scrollScene.value = options.anchored?.value ? "free" : "following";
        }
        loadInFlight = false;
      }
    }
  };

  const requestLoadNewer = async () => {
    if (
      loadInFlight ||
      scrollScene.value === "loading-top" ||
      scrollScene.value === "loading-bottom" ||
      !options.hasMoreNewer?.value ||
      isLoadingHistory.value ||
      !options.onLoadNewer
    ) {
      return;
    }

    loadAnchor = null;
    prepareLoadAnchor();
    const hadAnchor = Boolean(loadAnchor);
    const generation = ++loadRequestGeneration;
    loadInFlight = true;
    scrollScene.value = "loading-bottom";
    try {
      await options.onLoadNewer();
    } finally {
      await nextTick();
      if (generation === loadRequestGeneration) {
        if (hadAnchor) {
          restoreScrollByAnchor();
        } else {
          loadAnchor = null;
        }
        const list = messageListRef.value;
        const reachedLiveTail = Boolean(
          list
          && !options.hasMoreNewer?.value
          && !options.anchored?.value
          && isNearBottom(list),
        );
        scrollScene.value = reachedLiveTail ? "following" : "free";
        if (reachedLiveTail) {
          readingAnchor = null;
          showScrollToBottom.value = false;
        } else if (list) {
          showScrollToBottom.value = !isNearBottom(list);
          updateActiveViewportMessageId(list);
        }
        loadInFlight = false;
      }
    }
  };

  // --- 自动加载历史几何判定与防抖 ---
  const evaluateAutoLoadMore = () => {
    const list = messageListRef.value;
    if (!list) return;

    // 首屏防抖稳定后，关闭首屏渲染保护罩
    isInitialRendering.value = false;

    if (
      scrollScene.value !== "initial" &&
      list.scrollHeight <= list.clientHeight + 10 &&
      hasMoreHistory.value &&
      !isLoadingHistory.value
    ) {
      console.log(
        `[useChatScroll] Auto loading more because height (${list.scrollHeight}) <= clientHeight (${list.clientHeight}) + 10`,
      );
      void requestLoadMore(false);
    }
  };

  const triggerAutoLoadMoreWithDebounce = () => {
    if (loadMoreDebounceId) {
      clearTimeout(loadMoreDebounceId);
    }
    loadMoreDebounceId = setTimeout(() => {
      loadMoreDebounceId = null;
      evaluateAutoLoadMore();
    }, 200) as unknown as number; // 200ms 防抖，完美等待图片、头像与异步排版彻底稳定
  };

  // --- 内容变化处理（等效于 ResizeObserver 的布局稳定信号）---
  const handleContentChange = () => {
    const list = messageListRef.value;
    if (!list) return;
    if (isLayoutChanging) {
      lastScrollHeight = list.scrollHeight;
      lastClientHeight = list.clientHeight;
      return;
    }

    const currentScrollHeight = list.scrollHeight;
    const currentClientHeight = list.clientHeight;
    // 内容高度和视口高度均未变化时才拦截，避免空转。
    if (
      currentScrollHeight === lastScrollHeight
      && currentClientHeight === lastClientHeight
    ) return;
    lastScrollHeight = currentScrollHeight;
    lastClientHeight = currentClientHeight;
    if (scrollScene.value === 'free' && readingAnchor?.messageId) {
      if (isTouching || pendingScrollSample) {
        // User is actively scrolling or scroll position hasn't been sampled yet;
        // refresh the anchor instead of pulling back to an outdated position.
        readingAnchor = captureViewportAnchor();
      } else {
        restoreViewportAnchor(readingAnchor);
        readingAnchor = scrollScene.value === 'free' ? captureViewportAnchor() : null;
      }
    }

    // 场景1：首屏加载完成（initial → following/free）
    if (scrollScene.value === "initial") {
      if (!isLoadingHistory.value) {
        if (messageCount.value > 0) {
          if (!options.anchored?.value) scrollToBottom(false);
          scrollScene.value = options.anchored?.value ? "free" : "following";
          // 状态迁移后，触发防抖续载判定，防抖时间内的高频高度增长（如头像加载）会重定位滚动位置并推迟加载
          triggerAutoLoadMoreWithDebounce();
        } else {
          // 首屏无消息，切换到 free，允许用户上滑尝试加载
          scrollScene.value = "free";
          isInitialRendering.value = false; // 空状态直接解除首屏保护罩
        }
      }
      return;
    }

    // 场景2：跟随模式下的新内容/流式追加
    if (scrollScene.value === "following" && !showScrollToBottom.value) {
      scrollToBottom(false);
      // 随着内容变动，持续评估并推迟可能的自动续载
      triggerAutoLoadMoreWithDebounce();
      return;
    }

    // 场景3：自由浏览态下内容增长（如流式追加）将底部推离视口时，同步置底按钮状态
    if (scrollScene.value === "free") {
      syncScrollToBottom(list);
    }

    // 场景4：其他高度变化引起的续载评估
    triggerAutoLoadMoreWithDebounce();
  };

  // --- ResizeObserver：监听 DOM 物理渲染尺寸变化 ---
  const startContentObserver = () => {
    const list = messageListRef.value;
    if (!list) return;

    if (resizeObserver) return;

    // 优先监听专门用于测量高度的内部容器，它是无条件渲染的，100% 存在
    const target = list.querySelector(".messages-inner-container") || list;

    resizeObserver = new ResizeObserver(() => {
      if (isLayoutChanging) {
        lastScrollHeight = list.scrollHeight;
        lastClientHeight = list.clientHeight;
        return;
      }
      // 🌟 流式跟随状态下，或正在加载历史消息时，必须同步处理滚动，以防止 DOM 重排和滚动条设置跨帧引发的上下跳变。
      if (
        scrollScene.value === "following" ||
        scrollScene.value === "loading-top" ||
        scrollScene.value === "loading-bottom"
      ) {
        if (scrollRafId) {
          cancelAnimationFrame(scrollRafId);
          scrollRafId = null;
        }
        handleContentChange();
      } else {
        // 其他初始/非流式跟随场景，继续使用 RAF 节流以保证能耗和页面初载的稳定性
        if (scrollRafId) cancelAnimationFrame(scrollRafId);
        scrollRafId = requestAnimationFrame(() => {
          scrollRafId = null;
          handleContentChange();
        });
      }
    });

    resizeObserver.observe(target);
    if (target !== list) {
      resizeObserver.observe(list);
    }
  };

  const stopContentObserver = () => {
    if (resizeObserver) {
      resizeObserver.disconnect();
      resizeObserver = null;
    }
    if (scrollRafId) {
      cancelAnimationFrame(scrollRafId);
      scrollRafId = null;
    }
  };

  // --- scroll 事件 ---
  const onScroll = () => {
    if (isLayoutChanging) return;
    options.onScrollActivity?.();
    pendingScrollSample = true;
    if (scrollThrottleId) return; // 已调度，节流中
    scrollThrottleId = requestAnimationFrame(() => {
      scrollThrottleId = null;
      pendingScrollSample = false;
      const list = messageListRef.value;
      if (!list) return;
      const currentScrollTop = list.scrollTop;
      const movedTowardHistory = currentScrollTop < lastObservedScrollTop - 1;
      lastObservedScrollTop = currentScrollTop;

      if (scrollScene.value === 'free') readingAnchor = captureViewportAnchor();
      updateActiveViewportMessageId(list);

      // 如果首屏渲染尚未彻底完成稳定（高度还在持续图片加载增长），屏蔽自由滚动，防止状态机提前叛逃
      if (isInitialRendering.value && !options.anchored?.value) {
        showScrollToBottom.value = false;
        scrollScene.value = "following";
        readingAnchor = null;
        return;
      }

      const nearTop = currentScrollTop < 100;
      const nearBottom = isNearBottom(list);
      const nearBottomForNewer = list.scrollHeight - currentScrollTop - list.clientHeight < NEWER_LOAD_PROXIMITY_PX;

      // following 表示用户仍希望跟随。程序置底后的延迟 scroll 事件，
      // 或下一批内容到达造成的几何偏离，都不得将它误判为 free。
      // 但若用户正在上滑惯性滚动（scrollTop 仍在减小），即使尚未离开 150px 缓冲区也不得抢先回正为 following。
      if (
        nearBottom
        && !options.anchored?.value
        && scrollScene.value === "free"
        && !isUserDetaching
        && !movedTowardHistory
      ) {
        scrollScene.value = "following";
        readingAnchor = null;
      }
      syncScrollToBottom(list);

      // 触发顶部加载（仅在 free 状态下，避免 following 模式误触）
      if (
        nearTop &&
        scrollScene.value === "free" &&
        hasMoreHistory.value &&
        !isLoadingHistory.value
      ) {
        void requestLoadMore();
      } else if (
        nearBottomForNewer &&
        scrollScene.value === "free" &&
        options.hasMoreNewer?.value &&
        !isLoadingHistory.value
      ) {
        void requestLoadNewer();
      }
    });
  };

  // --- 手势与鼠标滚轮物理置顶继续滑动判定 ---
  let startY = 0;
  let lastTouchY = 0;
  let lastTouchMovedTowardHistory = false;

  const detachFromBottom = () => {
    const list = messageListRef.value;
    if (!list || !hasScrollableOverflow(list)) return;
    if (scrollScene.value !== "following") return;
    readingAnchor = null;
    scrollScene.value = "free";
    syncScrollToBottom(list);
  };

  // Explicit message navigation takes ownership of the viewport, even on
  // first paint or while an older top-pagination request is settling.
  const onMessageAnchor = (event: Event) => {
    const anchorEl = event.target instanceof Element
      ? event.target.closest<HTMLElement>("[data-message-id]")
      : null;
    const anchorMsgId = anchorEl?.getAttribute("data-message-id") ?? null;
    const alignBlock = (event as CustomEvent<{ block?: ScrollLogicalPosition }>).detail?.block ?? "center";
    reset();
    if (anchorMsgId) {
      activeViewportMessageId.value = anchorMsgId;
    }
    isInitialRendering.value = false;
    scrollScene.value = "free";
    const list = messageListRef.value;
    if (list && anchorEl && anchorMsgId && alignBlock === "start") {
      readingAnchor = {
        stickToBottom: false,
        messageId: anchorMsgId,
        viewportOffset: 0,
        fallbackScrollTop: list.scrollTop,
      };
    }
    const generation = layoutChangeGeneration;
    void waitForLayoutFrame().then(() => {
      if (generation !== layoutChangeGeneration || scrollScene.value !== 'free') return;
      const currentList = messageListRef.value;
      if (alignBlock === "start" && anchorMsgId && anchorEl?.isConnected && currentList) {
        const settledOffset = anchorEl.getBoundingClientRect().top - currentList.getBoundingClientRect().top;
        readingAnchor = {
          stickToBottom: false,
          messageId: anchorMsgId,
          viewportOffset: Math.abs(settledOffset) < 4 ? 0 : Math.max(0, settledOffset),
          fallbackScrollTop: currentList.scrollTop,
        };
      } else {
        readingAnchor = captureViewportAnchor();
      }
    });
  };

  const onTouchStart = (e: TouchEvent) => {
    isTouching = true;
    isUserDetaching = false;
    lastTouchMovedTowardHistory = false;
    if (e.touches.length > 0) {
      startY = e.touches[0].pageY;
      lastTouchY = startY;
    }
  };

  const onTouchMove = (e: TouchEvent) => {
    const list = messageListRef.value;
    if (!list) return;

    const currentY = e.touches.length > 0 ? e.touches[0].pageY : startY;
    const deltaY = e.touches.length > 0 ? currentY - startY : 0;
    const stepY = e.touches.length > 0 ? currentY - lastTouchY : 0;
    if (e.touches.length > 0) {
      lastTouchY = currentY;
      if (stepY > 0) lastTouchMovedTowardHistory = true;
      else if (stepY < 0) lastTouchMovedTowardHistory = false;
    }
    if (deltaY > TOUCH_DETACH_DISTANCE_PX && hasScrollableOverflow(list)) {
      isUserDetaching = true;
      detachFromBottom();
    }

    // 如果已经在最顶部，且用户手指继续向下拉（deltaY > 10px）
    if (list.scrollTop <= 2 && e.touches.length > 0) {
      if (deltaY > 10 && hasMoreHistory.value && !isLoadingHistory.value) {
        void requestLoadMore();
      }
    }

    // 如果已经在最底部，且用户手指继续向上拉（deltaY < -10px）
    if (
      list.scrollHeight - list.scrollTop - list.clientHeight <= 2
      && e.touches.length > 0
      && deltaY < -10
      && options.hasMoreNewer?.value
      && !isLoadingHistory.value
    ) {
      void requestLoadNewer();
    }
  };

  const onTouchEnd = () => {
    isTouching = false;
    const wasDetaching = isUserDetaching;
    isUserDetaching = false;
    if (!wasDetaching) return;

    const list = messageListRef.value;
    if (!list) return;
    if (
      scrollScene.value === "free"
      && !lastTouchMovedTowardHistory
      && isNearBottom(list)
      && !options.anchored?.value
    ) {
      scrollScene.value = "following";
      readingAnchor = null;
      showScrollToBottom.value = false;
    } else {
      syncScrollToBottom(list);
    }
  };

  const onWheel = (e: WheelEvent) => {
    const list = messageListRef.value;
    if (!list) return;

    if (e.deltaY < 0 && hasScrollableOverflow(list)) {
      isUserDetaching = true;
      detachFromBottom();
    } else if (e.deltaY > 0) {
      isUserDetaching = false;
    }

    // 如果已经在最顶部，且鼠标滚轮继续向上滚（试图拉出顶部）
    if (list.scrollTop <= 2 && e.deltaY < 0) {
      if (hasMoreHistory.value && !isLoadingHistory.value) {
        void requestLoadMore();
      }
    }

    // 如果已经在最底部，且鼠标滚轮继续向下滚
    if (
      list.scrollHeight - list.scrollTop - list.clientHeight <= 2
      && e.deltaY > 0
      && options.hasMoreNewer?.value
      && !isLoadingHistory.value
    ) {
      void requestLoadNewer();
    }
  };

  // --- 监听 messageListRef 变化，自动设置/清理事件与 Observer ---
  const stopWatchListRef = watch(messageListRef, (el, oldEl) => {
    if (oldEl) {
      oldEl.removeEventListener(MESSAGE_ANCHOR_EVENT, onMessageAnchor);
      oldEl.removeEventListener("scroll", onScroll);
      oldEl.removeEventListener("touchstart", onTouchStart);
      oldEl.removeEventListener("touchmove", onTouchMove);
      oldEl.removeEventListener("touchend", onTouchEnd);
      oldEl.removeEventListener("touchcancel", onTouchEnd);
      oldEl.removeEventListener("wheel", onWheel);
    }
    if (el) {
      startContentObserver();
      el.addEventListener(MESSAGE_ANCHOR_EVENT, onMessageAnchor);
      el.addEventListener("scroll", onScroll, { passive: true });
      el.addEventListener("touchstart", onTouchStart, { passive: true });
      el.addEventListener("touchmove", onTouchMove, { passive: true });
      el.addEventListener("touchend", onTouchEnd, { passive: true });
      el.addEventListener("touchcancel", onTouchEnd, { passive: true });
      el.addEventListener("wheel", onWheel, { passive: true });
      stopWatchListRef();
    }
  });

  // 首屏完成由 history loading 明确信号驱动；分页完成由 requestLoadMore 的 Promise 驱动。
  watch(isLoadingHistory, async (loading) => {
    if (loading || scrollScene.value !== "initial") return;
    await nextTick();
    if (scrollScene.value !== "initial") return;
    if (messageCount.value > 0) {
      if (!options.anchored?.value) scrollToBottom(false);
      scrollScene.value = options.anchored?.value ? "free" : "following";
      triggerAutoLoadMoreWithDebounce();
    } else {
      scrollScene.value = "free";
      isInitialRendering.value = false;
    }
  });

  // --- 话题切换/消息清空时重置状态 ---
  watch(messageCount, (newCount) => {
    if (newCount === 0) {
      readingAnchor = null;
      activeViewportMessageId.value = null;
      scrollScene.value = "initial";
      showScrollToBottom.value = false;
      loadAnchor = null;
      lastScrollHeight = 0;
      lastClientHeight = 0;
      isUserDetaching = false;
      isTouching = false;
      pendingScrollSample = false;
      lastObservedScrollTop = 0;
      isInitialRendering.value = true;
    }
  });

  // --- 兼容旧 API（调用方 ChatView.vue 无需改动）---
  const reset = () => {
    readingAnchor = null;
    activeViewportMessageId.value = null;
    loadRequestGeneration += 1;
    layoutChangeGeneration += 1;
    loadInFlight = false;
    isLayoutChanging = false;
    cancelLayoutFrames();
    scrollScene.value = "initial";
    showScrollToBottom.value = false;
    loadAnchor = null;
    lastScrollHeight = 0;
    lastClientHeight = 0;
    isUserDetaching = false;
    isTouching = false;
    pendingScrollSample = false;
    lastObservedScrollTop = 0;
    lastTouchY = 0;
    lastTouchMovedTowardHistory = false;
    isInitialRendering.value = true;
    if (scrollRafId) {
      cancelAnimationFrame(scrollRafId);
      scrollRafId = null;
    }
    if (scrollThrottleId) {
      cancelAnimationFrame(scrollThrottleId);
      scrollThrottleId = null;
    }
    if (loadMoreDebounceId) {
      clearTimeout(loadMoreDebounceId);
      loadMoreDebounceId = null;
    }
  };

  const startAutoScroll = () => {
    // 新架构中由 ResizeObserver 自动处理，此函数保留以保持调用方兼容
  };

  const stopAutoScroll = () => {
    // 新架构中不再需要显式停止，此函数保留以保持调用方兼容
  };

  const checkAndLoadMore = () => {
    triggerAutoLoadMoreWithDebounce();
  };

  const dispose = () => {
    loadRequestGeneration += 1;
    layoutChangeGeneration += 1;
    loadInFlight = false;
    isLayoutChanging = false;
    cancelLayoutFrames();
    stopContentObserver();
    if (scrollThrottleId) {
      cancelAnimationFrame(scrollThrottleId);
      scrollThrottleId = null;
    }
    if (loadMoreDebounceId) {
      clearTimeout(loadMoreDebounceId);
      loadMoreDebounceId = null;
    }
    if (messageListRef.value) {
      const list = messageListRef.value;
      list.removeEventListener(MESSAGE_ANCHOR_EVENT, onMessageAnchor);
      list.removeEventListener("scroll", onScroll);
      list.removeEventListener("touchstart", onTouchStart);
      list.removeEventListener("touchmove", onTouchMove);
      list.removeEventListener("touchend", onTouchEnd);
      list.removeEventListener("touchcancel", onTouchEnd);
      list.removeEventListener("wheel", onWheel);
    }
    isUserDetaching = false;
    isTouching = false;
    pendingScrollSample = false;
    lastObservedScrollTop = 0;
    loadAnchor = null;
  };

  return {
    followingLatest,
    showScrollToBottom,
    activeViewportMessageId,
    scrollToBottom,
    startAutoScroll,
    stopAutoScroll,
    checkAndLoadMore,
    preserveViewportAcrossLayoutChange,
    reset,
    dispose,
  };
}
