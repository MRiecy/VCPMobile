import {
  computed,
  getCurrentScope,
  nextTick,
  onScopeDispose,
  readonly,
  ref,
  watch,
  type ComputedRef,
  type Ref,
} from "vue";
import {
  applyViewportAnchor,
  captureViewportAnchor,
  computeMessageScrollTop,
  findMessageElement,
  flashMessageElement,
  hasScrollableOverflow,
  isNearBottom,
  isNearBottomForNewer,
  isNearTop,
  needsAutoLoadMore,
  resolveActiveViewportMessageId,
  type ScrollToMessageOptions,
  type ViewportAnchor,
} from "./chatScrollGeometry";

export type { ScrollToMessageOptions };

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

const TOUCH_DETACH_DISTANCE_PX = 8;
const PROGRAMMATIC_SCROLL_GRACE_MS = 80;
const PROGRAMMATIC_SMOOTH_SCROLL_GRACE_MS = 450;

/**
 * ChatView 滚动管理组合式函数
 *
 * 核心架构：单一场景状态机 + 统一视口锚点几何（chatScrollGeometry）+ ResizeObserver
 *
 * 所有 DOM 滚动测量、锚点恢复与消息定位均收敛于本模块及 chatScrollGeometry，
 * 以用户触摸意图驱动离底，以物理几何作为置底按钮与分页触发的唯一真相源。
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
  const followingLatest = computed(() =>
    !options.hasMoreNewer?.value
    && (scrollScene.value === "following"
      || (scrollScene.value === "initial" && !options.anchored?.value)),
  );
  let readingAnchor: ViewportAnchor | null = null;

  let lastScrollHeight = 0;
  let lastClientHeight = 0;
  let scrollThrottleId: number | null = null;
  let resizeObserver: ResizeObserver | null = null;
  let scrollRafId: number | null = null;
  let loadMoreDebounceId: number | null = null;
  let loadRequestGeneration = 0;
  let layoutChangeGeneration = 0;
  let isLayoutChanging = false;
  let jumpGuardCount = 0;
  let isUserDetaching = false;
  let isTouching = false;
  let pendingScrollSample = false;
  let lastObservedScrollTop = 0;
  let programmaticScrollActive = false;
  let programmaticScrollSmooth = false;
  let programmaticTargetTop: number | null = null;
  let programmaticScrollTimer: number | null = null;
  const layoutFrameResolvers = new Map<number, () => void>();

  const clearProgrammaticScroll = () => {
    programmaticScrollActive = false;
    programmaticScrollSmooth = false;
    programmaticTargetTop = null;
    if (programmaticScrollTimer !== null) {
      clearTimeout(programmaticScrollTimer);
      programmaticScrollTimer = null;
    }
  };

  const runProgrammaticScroll = (
    list: HTMLElement,
    smooth: boolean,
    apply: () => void,
  ) => {
    clearProgrammaticScroll();
    programmaticScrollActive = true;
    programmaticScrollSmooth = smooth;
    try {
      apply();
    } finally {
      programmaticTargetTop = list.scrollTop;
      programmaticScrollTimer = window.setTimeout(() => {
        programmaticScrollTimer = null;
        programmaticScrollActive = false;
        programmaticScrollSmooth = false;
        programmaticTargetTop = null;
      }, smooth ? PROGRAMMATIC_SMOOTH_SCROLL_GRACE_MS : PROGRAMMATIC_SCROLL_GRACE_MS);
    }
  };

  const syncScrollToBottom = (list: HTMLElement | null) => {
    showScrollToBottom.value = Boolean(
      list && scrollScene.value === "free" && !isNearBottom(list),
    );
  };

  const updateActiveViewportMessageId = (list: HTMLElement) => {
    const followTail =
      (scrollScene.value === "following" || isNearBottom(list))
      && !options.hasMoreNewer?.value;
    activeViewportMessageId.value = resolveActiveViewportMessageId(list, { followTail });
  };

  const scrollToBottom = (smooth = false, scrollOptions?: { follow?: boolean }) => {
    const list = messageListRef.value;
    if (!list) return;
    isUserDetaching = false;
    readingAnchor = null;
    if (scrollOptions?.follow && !options.hasMoreNewer?.value) {
      scrollScene.value = "following";
      showScrollToBottom.value = false;
    }
    runProgrammaticScroll(list, smooth, () => {
      list.scrollTo({
        top: list.scrollHeight,
        behavior: smooth ? "smooth" : "auto",
      });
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

  const captureAnchor = (allowStickToBottom: boolean): ViewportAnchor | null => {
    const list = messageListRef.value;
    if (!list) return null;
    return captureViewportAnchor(list, {
      allowStickToBottom:
        allowStickToBottom
        && !options.hasMoreNewer?.value
        && (scrollScene.value === "following" || !options.anchored?.value),
    });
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

    runProgrammaticScroll(list, false, () => {
      applyViewportAnchor(list, anchor);
    });
    lastObservedScrollTop = list.scrollTop;

    const nearBottom = isNearBottom(list);
    if (scrollScene.value !== "loading-top") {
      const nextScene = nearBottom && !options.hasMoreNewer?.value ? "following" : "free";
      scrollScene.value = nextScene;
      if (nextScene === "following") readingAnchor = null;
    }
    syncScrollToBottom(list);
  };

  const preserveViewportAcrossLayoutChange = async (
    change: () => void | Promise<void>,
  ): Promise<void> => {
    const anchor = captureAnchor(true);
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

  const requestLoadMore = async (pinOlder = true) => {
    const list = messageListRef.value;
    if (
      !list ||
      scrollScene.value === "loading-top" ||
      scrollScene.value === "loading-bottom" ||
      !hasMoreHistory.value ||
      isLoadingHistory.value
    ) {
      return;
    }

    const previousScene = scrollScene.value;
    const anchor = captureViewportAnchor(list, {
      allowStickToBottom: !pinOlder && previousScene === "following" && !options.anchored?.value,
    });
    const generation = ++loadRequestGeneration;
    scrollScene.value = "loading-top";
    try {
      await onLoadMore(pinOlder);
    } finally {
      await nextTick();
      if (generation === loadRequestGeneration) {
        const currentList = messageListRef.value;
        if (currentList && !anchor.stickToBottom && anchor.messageId) {
          runProgrammaticScroll(currentList, false, () => {
            applyViewportAnchor(currentList, anchor);
          });
          lastObservedScrollTop = currentList.scrollTop;
          scrollScene.value = "free";
          readingAnchor = captureViewportAnchor(currentList, { allowStickToBottom: false });
          syncScrollToBottom(currentList);
          updateActiveViewportMessageId(currentList);
        } else {
          if (!options.anchored?.value) scrollToBottom(false);
          scrollScene.value = options.anchored?.value ? "free" : "following";
          if (currentList) syncScrollToBottom(currentList);
        }
      }
    }
  };

  const requestLoadNewer = async () => {
    const list = messageListRef.value;
    if (
      !list ||
      scrollScene.value === "loading-top" ||
      scrollScene.value === "loading-bottom" ||
      !options.hasMoreNewer?.value ||
      isLoadingHistory.value ||
      !options.onLoadNewer
    ) {
      return;
    }

    const anchor = captureViewportAnchor(list, { allowStickToBottom: false });
    const generation = ++loadRequestGeneration;
    scrollScene.value = "loading-bottom";
    try {
      await options.onLoadNewer();
    } finally {
      await nextTick();
      if (generation === loadRequestGeneration) {
        const currentList = messageListRef.value;
        if (currentList && anchor.messageId) {
          runProgrammaticScroll(currentList, false, () => {
            applyViewportAnchor(currentList, anchor);
          });
          lastObservedScrollTop = currentList.scrollTop;
        }
        const reachedLiveTail = Boolean(
          currentList
          && !options.hasMoreNewer?.value
          && isNearBottom(currentList),
        );
        scrollScene.value = reachedLiveTail ? "following" : "free";
        if (reachedLiveTail) {
          readingAnchor = null;
          showScrollToBottom.value = false;
        } else if (currentList) {
          readingAnchor = captureViewportAnchor(currentList, { allowStickToBottom: false });
          syncScrollToBottom(currentList);
          updateActiveViewportMessageId(currentList);
        }
      }
    }
  };

  // --- 自动加载历史几何判定与防抖 ---
  const evaluateAutoLoadMore = () => {
    const list = messageListRef.value;
    if (!list) return;

    if (
      scrollScene.value !== "initial" &&
      needsAutoLoadMore(list) &&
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
    loadMoreDebounceId = window.setTimeout(() => {
      loadMoreDebounceId = null;
      evaluateAutoLoadMore();
    }, 200);
  };

  const settleInitialScene = () => {
    if (scrollScene.value !== "initial" || isLoadingHistory.value) return;
    const list = messageListRef.value;
    if (messageCount.value > 0) {
      const startFree = Boolean(options.anchored?.value || options.hasMoreNewer?.value);
      if (!startFree) scrollToBottom(false);
      scrollScene.value = startFree ? "free" : "following";
      if (list) syncScrollToBottom(list);
      triggerAutoLoadMoreWithDebounce();
    } else {
      scrollScene.value = "free";
      showScrollToBottom.value = false;
    }
  };

  /**
   * 跨窗口跳转保护锁：在 jumpToMessage -> nextTick -> scrollToMessage 之间
   * 暂停 ResizeObserver 对旧 readingAnchor 的回拉与自动续载调度，防止抢滚。
   */
  const beginJumpGuard = (): (() => void) => {
    jumpGuardCount += 1;
    readingAnchor = null;
    loadRequestGeneration += 1;
    if (loadMoreDebounceId) {
      clearTimeout(loadMoreDebounceId);
      loadMoreDebounceId = null;
    }
    if (scrollRafId) {
      cancelAnimationFrame(scrollRafId);
      scrollRafId = null;
    }
    let released = false;
    return () => {
      if (released) return;
      released = true;
      jumpGuardCount = Math.max(0, jumpGuardCount - 1);
      const list = messageListRef.value;
      if (list) {
        lastScrollHeight = list.scrollHeight;
        lastClientHeight = list.clientHeight;
      }
    };
  };

  // --- 内容变化处理（ResizeObserver 的布局稳定信号）---
  const handleContentChange = () => {
    const list = messageListRef.value;
    if (!list) return;
    if (isLayoutChanging || jumpGuardCount > 0) {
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
    if (scrollScene.value === "free" && readingAnchor?.messageId) {
      if (isTouching || pendingScrollSample) {
        // User is actively scrolling or scroll position hasn't been sampled yet;
        // refresh the anchor instead of pulling back to an outdated position.
        readingAnchor = captureAnchor(true);
      } else {
        restoreViewportAnchor(readingAnchor);
        readingAnchor = scrollScene.value === "free" ? captureAnchor(true) : null;
      }
    }

    // 场景1：首屏加载完成（initial → following/free）
    if (scrollScene.value === "initial") {
      settleInitialScene();
      return;
    }

    // 场景2：跟随模式下的新内容/流式追加
    if (scrollScene.value === "following" && !showScrollToBottom.value) {
      scrollToBottom(false);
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
      if (isLayoutChanging || jumpGuardCount > 0) {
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
    const immediateList = messageListRef.value;
    if (
      programmaticScrollActive
      && !programmaticScrollSmooth
      && programmaticTargetTop !== null
      && immediateList
      && Math.abs(immediateList.scrollTop - programmaticTargetTop) > 2
    ) {
      clearProgrammaticScroll();
    }
    if (!programmaticScrollActive) {
      options.onScrollActivity?.();
    }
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

      if (scrollScene.value === "free") {
        readingAnchor = captureAnchor(true);
      }
      updateActiveViewportMessageId(list);

      const nearTop = isNearTop(list);
      const nearBottom = isNearBottom(list);
      const nearBottomForNewer = isNearBottomForNewer(list);

      // following 表示用户仍希望跟随。程序置底后的延迟 scroll 事件，
      // 或下一批内容到达造成的几何偏离，都不得将它误判为 free。
      // 但若用户正在上滑惯性滚动（scrollTop 仍在减小），即使尚未离开 150px 缓冲区也不得抢先回正为 following。
      if (
        nearBottom
        && !options.hasMoreNewer?.value
        && scrollScene.value === "free"
        && !isUserDetaching
        && !movedTowardHistory
      ) {
        scrollScene.value = "following";
        readingAnchor = null;
      }
      syncScrollToBottom(list);

      // 触发顶部/底部加载（仅在 free 状态下，避免 following 模式误触）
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

  // --- 触摸手势与显式消息定位 ---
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

  /**
   * 精准滚动定位到指定消息并短暂高亮。
   * @returns 是否在当前已加载 DOM 窗口内找到目标元素
   */
  const scrollToMessage = (
    msgId: string,
    scrollOptions?: ScrollToMessageOptions,
  ): boolean => {
    const list = messageListRef.value;
    if (!list) return false;
    const el = findMessageElement(list, msgId);
    if (!el) return false;

    const block = scrollOptions?.block ?? "center";
    const behavior = scrollOptions?.behavior ?? "smooth";
    const { targetTop, relativeTop } = computeMessageScrollTop(list, el, block);

    // 显式消息跳转接管视口所有权，取消挂起的自动续载与旧分页回写
    isUserDetaching = false;
    loadRequestGeneration += 1;
    if (loadMoreDebounceId) {
      clearTimeout(loadMoreDebounceId);
      loadMoreDebounceId = null;
    }

    scrollScene.value = "free";
    activeViewportMessageId.value = msgId;

    runProgrammaticScroll(list, behavior === "smooth", () => {
      list.scrollTo({ top: targetTop, behavior });
    });
    if (behavior !== "smooth") {
      lastObservedScrollTop = list.scrollTop;
      readingAnchor = {
        stickToBottom: false,
        messageId: msgId,
        viewportOffset: relativeTop - targetTop,
        fallbackScrollTop: targetTop,
      };
    } else {
      readingAnchor = null;
    }
    syncScrollToBottom(list);

    if (scrollOptions?.flash !== false) {
      flashMessageElement(el);
    }
    return true;
  };

  const onTouchStart = (e: TouchEvent) => {
    clearProgrammaticScroll();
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
      && !options.hasMoreNewer?.value
    ) {
      scrollScene.value = "following";
      readingAnchor = null;
      showScrollToBottom.value = false;
    } else {
      syncScrollToBottom(list);
    }
  };

  // --- 监听 messageListRef 变化，自动绑定/解绑事件与 Observer ---
  const attachListListeners = (el: HTMLElement) => {
    startContentObserver();
    el.addEventListener("scroll", onScroll, { passive: true });
    el.addEventListener("touchstart", onTouchStart, { passive: true });
    el.addEventListener("touchmove", onTouchMove, { passive: true });
    el.addEventListener("touchend", onTouchEnd, { passive: true });
    el.addEventListener("touchcancel", onTouchEnd, { passive: true });
  };

  const detachListListeners = (el: HTMLElement) => {
    stopContentObserver();
    el.removeEventListener("scroll", onScroll);
    el.removeEventListener("touchstart", onTouchStart);
    el.removeEventListener("touchmove", onTouchMove);
    el.removeEventListener("touchend", onTouchEnd);
    el.removeEventListener("touchcancel", onTouchEnd);
  };

  watch(
    messageListRef,
    (el, oldEl) => {
      if (oldEl) detachListListeners(oldEl);
      if (el) attachListListeners(el);
    },
    { immediate: true },
  );

  // 首屏完成由 history loading 明确信号驱动；分页完成由 requestLoadMore 的 Promise 驱动。
  watch(isLoadingHistory, async (loading) => {
    if (loading || scrollScene.value !== "initial") return;
    await nextTick();
    settleInitialScene();
  });

  const reset = () => {
    readingAnchor = null;
    activeViewportMessageId.value = null;
    loadRequestGeneration += 1;
    layoutChangeGeneration += 1;
    isLayoutChanging = false;
    jumpGuardCount = 0;
    cancelLayoutFrames();
    clearProgrammaticScroll();
    scrollScene.value = "initial";
    showScrollToBottom.value = false;
    lastScrollHeight = 0;
    lastClientHeight = 0;
    isUserDetaching = false;
    isTouching = false;
    pendingScrollSample = false;
    lastObservedScrollTop = 0;
    lastTouchY = 0;
    lastTouchMovedTowardHistory = false;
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

  // --- 话题切换/消息清空时重置状态 ---
  watch(messageCount, (newCount) => {
    if (newCount === 0) reset();
  });

  const dispose = () => {
    reset();
    if (messageListRef.value) {
      detachListListeners(messageListRef.value);
    } else {
      stopContentObserver();
    }
  };

  if (getCurrentScope()) {
    onScopeDispose(dispose);
  }

  return {
    followingLatest,
    showScrollToBottom: readonly(showScrollToBottom),
    activeViewportMessageId: readonly(activeViewportMessageId),
    scrollToBottom,
    scrollToMessage,
    beginJumpGuard,
    preserveViewportAcrossLayoutChange,
    reset,
    dispose,
  };
}
