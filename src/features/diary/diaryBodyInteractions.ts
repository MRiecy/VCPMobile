import { openUrl as openExternal } from "@tauri-apps/plugin-opener";
import { openRenderedImageViewer } from "../../core/composables/useRenderedImageViewer";
import { findRenderedImagePayload } from "../../core/utils/renderedImage";

const IMAGE_EXT_RE = /\.(?:png|jpe?g|gif|webp|svg|bmp|ico|avif)(?:[?#].*)?$/i;
const IMAGE_PATH_RE = /\/(?:images|image|comfyuigen|attachments)\//i;
const SAFE_EXTERNAL_URL_RE = /^(?:https?:|mailto:|tel:)/i;

export function isDiaryImageUrl(rawUrl: string): boolean {
  const trimmed = rawUrl.trim();
  if (!trimmed) return false;
  if (/^data:image\//i.test(trimmed)) return true;
  try {
    const parsed = new URL(trimmed, window.location.href);
    const fullPath = `${parsed.pathname}${parsed.search}${parsed.hash}`;
    return IMAGE_EXT_RE.test(parsed.pathname)
      || IMAGE_EXT_RE.test(fullPath)
      || IMAGE_PATH_RE.test(parsed.pathname);
  } catch {
    return IMAGE_EXT_RE.test(trimmed) || IMAGE_PATH_RE.test(trimmed);
  }
}

export interface DiaryBodyClickOptions {
  sourceLabel?: string;
  onError?: (message: string) => void;
}

export async function handleDiaryBodyClick(
  event: MouseEvent,
  container: HTMLElement | null,
  options: DiaryBodyClickOptions = {},
): Promise<void> {
  const target = event.target;
  if (!(target instanceof Element) || !container || !container.contains(target)) return;

  const sourceLabel = options.sourceLabel || "日记图片";

  // 1. Direct image clicks open the shared full-screen image viewer.
  const img = target.closest<HTMLImageElement>("img");
  if (img && container.contains(img) && !target.closest(".katex")) {
    event.preventDefault();
    event.stopPropagation();
    try {
      const payload = await findRenderedImagePayload(img, container);
      if (payload) {
        openRenderedImageViewer({ ...payload, sourceLabel });
      }
    } catch (error) {
      options.onError?.(error instanceof Error ? error.message : String(error));
    }
    return;
  }

  // 2. Intercept links so WebView never navigates away from the SPA.
  const anchor = target.closest<HTMLAnchorElement>("a[href]");
  if (!anchor || !container.contains(anchor)) return;

  const rawHref = (anchor.getAttribute("href") || "").trim();
  if (!rawHref || rawHref.startsWith("#")) return;

  event.preventDefault();
  event.stopPropagation();

  const resolvedHref = anchor.href || rawHref;
  if (isDiaryImageUrl(rawHref) || isDiaryImageUrl(resolvedHref)) {
    const linkText = (anchor.textContent || "").trim();
    const title = linkText && linkText !== rawHref && !/^https?:\/\//i.test(linkText)
      ? linkText
      : "";
    openRenderedImageViewer({
      src: resolvedHref,
      title,
      sourceLabel,
    });
    return;
  }

  if (SAFE_EXTERNAL_URL_RE.test(rawHref)) {
    try {
      await openExternal(rawHref);
    } catch (error) {
      options.onError?.(error instanceof Error ? error.message : "无法打开外部链接");
    }
  }
}
