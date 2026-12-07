export const BOTTOM_PROXIMITY_PX = 150;
export const TOP_LOAD_PROXIMITY_PX = 100;
export const NEWER_LOAD_PROXIMITY_PX = 180;
export const AUTO_LOAD_OVERFLOW_TOLERANCE_PX = 10;

const FLASH_CLASS = "vcp-message-anchor-flash";
const FLASH_DURATION_MS = 1500;

export interface ViewportAnchor {
  stickToBottom: boolean;
  messageId?: string;
  viewportOffset?: number;
  fallbackScrollTop: number;
}

export interface ScrollToMessageOptions {
  flash?: boolean;
  behavior?: ScrollBehavior;
  block?: ScrollLogicalPosition;
}

export const isNearBottom = (list: HTMLElement): boolean =>
  list.scrollHeight - list.scrollTop - list.clientHeight < BOTTOM_PROXIMITY_PX;

export const isNearTop = (list: HTMLElement): boolean =>
  list.scrollTop < TOP_LOAD_PROXIMITY_PX;

export const isNearBottomForNewer = (list: HTMLElement): boolean =>
  list.scrollHeight - list.scrollTop - list.clientHeight < NEWER_LOAD_PROXIMITY_PX;

export const hasScrollableOverflow = (list: HTMLElement): boolean =>
  list.scrollHeight - list.clientHeight > 1;

export const needsAutoLoadMore = (list: HTMLElement): boolean =>
  list.scrollHeight <= list.clientHeight + AUTO_LOAD_OVERFLOW_TOLERANCE_PX;

export const findMessageElement = (list: HTMLElement, msgId: string): HTMLElement | null =>
  list.querySelector<HTMLElement>(`[data-message-id="${CSS.escape(msgId)}"]`);

const findFirstMessageBelowY = (
  messages: NodeListOf<HTMLElement>,
  targetY: number,
): HTMLElement | null => {
  let first = 0;
  let last = messages.length;
  while (first < last) {
    const middle = Math.floor((first + last) / 2);
    if (messages[middle].getBoundingClientRect().bottom <= targetY) {
      first = middle + 1;
    } else {
      last = middle;
    }
  }
  return messages[first] ?? null;
};

/**
 * 找到当前视口中用于高亮/进度追踪的代表消息 ID。
 * 当处于跟随底部（或近底且没有更新消息待载）时直接取最后一条；否则取视口顶部下方 24px 处可见消息。
 */
export function resolveActiveViewportMessageId(
  list: HTMLElement,
  options: { followTail: boolean },
): string | null {
  const messages = list.querySelectorAll<HTMLElement>("[data-message-id]");
  if (messages.length === 0) return null;

  if (options.followTail) {
    return messages[messages.length - 1].getAttribute("data-message-id");
  }

  const listRect = list.getBoundingClientRect();
  const findVisible = (targetY: number): HTMLElement | null => {
    const candidate = findFirstMessageBelowY(messages, targetY);
    if (candidate && candidate.getBoundingClientRect().top < listRect.bottom) {
      return candidate;
    }
    return null;
  };

  const visible = findVisible(listRect.top + 24)
    ?? findVisible(listRect.top)
    ?? messages[messages.length - 1];
  return visible?.getAttribute("data-message-id") ?? null;
}

/**
 * 捕获当前视口锚点。
 * 统一用于分页加载（前插/后插历史）、布局变更保护与自由浏览态下的异步高度稳定：
 * - 用二分查找定位首条仍与视口相交的消息（即使单条超长消息占满整屏也能捕获到其负偏移）；
 * - 偏移量以相对容器顶部的 getBoundingClientRect 差值表示，不依赖 offsetParent。
 */
export function captureViewportAnchor(
  list: HTMLElement,
  options: { allowStickToBottom: boolean },
): ViewportAnchor {
  const fallbackScrollTop = list.scrollTop;
  if (options.allowStickToBottom && isNearBottom(list)) {
    return { stickToBottom: true, fallbackScrollTop };
  }

  const listRect = list.getBoundingClientRect();
  const messages = list.querySelectorAll<HTMLElement>("[data-message-id]");
  const candidate = findFirstMessageBelowY(messages, listRect.top + 2);
  const visible = candidate && candidate.getBoundingClientRect().top < listRect.bottom
    ? candidate
    : null;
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
}

/**
 * 将已捕获的视口锚点恢复到滚动容器上（不修改状态机，仅调整 scrollTop）。
 * 返回是否执行了元素锚点或 fallback 恢复（stickToBottom 由调用方决定是否置底）。
 */
export function applyViewportAnchor(list: HTMLElement, anchor: ViewportAnchor): void {
  const target = anchor.messageId ? findMessageElement(list, anchor.messageId) : null;
  if (target && anchor.viewportOffset !== undefined) {
    const currentOffset = target.getBoundingClientRect().top - list.getBoundingClientRect().top;
    list.scrollTop += currentOffset - anchor.viewportOffset;
    return;
  }

  const maximumScrollTop = Math.max(0, list.scrollHeight - list.clientHeight);
  list.scrollTop = Math.min(anchor.fallbackScrollTop, maximumScrollTop);
}

/**
 * 计算将目标消息对齐到容器指定位置（start / center / end / nearest）所需的目标 scrollTop。
 */
export function computeMessageScrollTop(
  list: HTMLElement,
  el: HTMLElement,
  block: ScrollLogicalPosition = "center",
): { targetTop: number; relativeTop: number } {
  const listRect = list.getBoundingClientRect();
  const elRect = el.getBoundingClientRect();
  const relativeTop = elRect.top - listRect.top + list.scrollTop;
  const maxScrollTop = Math.max(0, list.scrollHeight - list.clientHeight);

  let rawTop: number;
  switch (block) {
    case "start":
      rawTop = relativeTop;
      break;
    case "end":
      rawTop = relativeTop + elRect.height - list.clientHeight;
      break;
    case "nearest": {
      const viewTop = list.scrollTop;
      const viewBottom = viewTop + list.clientHeight;
      const elBottom = relativeTop + elRect.height;
      if (relativeTop < viewTop) {
        rawTop = relativeTop;
      } else if (elBottom > viewBottom) {
        rawTop = elBottom - list.clientHeight;
      } else {
        rawTop = viewTop;
      }
      break;
    }
    case "center":
    default:
      rawTop = relativeTop - (list.clientHeight - elRect.height) / 2;
      break;
  }

  return {
    targetTop: Math.min(maxScrollTop, Math.max(0, rawTop)),
    relativeTop,
  };
}

export function flashMessageElement(el: HTMLElement): void {
  el.classList.remove(FLASH_CLASS);
  // 强制 reflow 以重启动画
  void el.offsetWidth;
  el.classList.add(FLASH_CLASS);
  window.setTimeout(() => el.classList.remove(FLASH_CLASS), FLASH_DURATION_MS);
}
