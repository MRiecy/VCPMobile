/**
 * 稳态代码块轻量复制装饰与单例显隐控制。
 *
 * - 仅作用于 `[data-message-render-region="stable"]` 内的 `pre.vcp-code-block`，不碰流式 tail。
 * - 将复制按钮挂在包裹层 `.vcp-code-block-shell` 上作为 `<pre>` 兄弟节点，避免横向滚动时按钮滚走，
 *   也保证 `code.textContent` 与原生划词选区零污染。
 * - 按钮携带 `data-vcp-code-copy` 与 `data-longpress-native`，点击由 `useMessageEvents` 统一委托处理。
 */
export const CODE_BLOCK_SHELL_CLASS = 'vcp-code-block-shell';
export const CODE_COPY_BUTTON_SELECTOR = '[data-vcp-code-copy]';

const COPY_ICON_SVG = '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>';
const CHECK_ICON_SVG = '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5"/></svg>';

const AUTO_HIDE_MS = 4000;
const COPIED_HOLD_MS = 1600;

let activeShell: HTMLElement | null = null;
let autoHideTimer: ReturnType<typeof setTimeout> | null = null;
const copiedTimers = new WeakMap<HTMLButtonElement, ReturnType<typeof setTimeout>>();

function clearAutoHideTimer(): void {
  if (autoHideTimer !== null) {
    clearTimeout(autoHideTimer);
    autoHideTimer = null;
  }
}

function createCopyButton(doc: Document): HTMLButtonElement {
  const btn = doc.createElement('button');
  btn.type = 'button';
  btn.className = 'vcp-code-copy-btn';
  btn.setAttribute('data-vcp-code-copy', 'true');
  btn.setAttribute('data-longpress-native', 'true');
  btn.setAttribute('aria-label', '复制代码');
  btn.title = '复制代码';
  btn.innerHTML = COPY_ICON_SVG;
  return btn;
}

export function ensureCodeBlockShell(pre: HTMLPreElement): HTMLElement | null {
  if (pre.querySelector('[data-vcp-stream-code]')) return null;
  const parent = pre.parentElement;
  if (!parent) return null;
  if (parent.classList.contains(CODE_BLOCK_SHELL_CLASS)) {
    if (!parent.querySelector(`:scope > ${CODE_COPY_BUTTON_SELECTOR}`)) {
      parent.appendChild(createCopyButton(pre.ownerDocument));
    }
    return parent;
  }

  const scrollLeft = pre.scrollLeft;
  const shell = pre.ownerDocument.createElement('div');
  shell.className = CODE_BLOCK_SHELL_CLASS;
  parent.insertBefore(shell, pre);
  shell.appendChild(pre);
  shell.appendChild(createCopyButton(pre.ownerDocument));
  if (scrollLeft > 0) {
    pre.scrollLeft = scrollLeft;
  }
  return shell;
}

export function decorateCodeBlocksInRoot(regions: HTMLElement[]): void {
  for (const region of regions) {
    const blocks = region.querySelectorAll<HTMLPreElement>('pre.vcp-code-block');
    for (const pre of blocks) {
      ensureCodeBlockShell(pre);
    }
  }
}

export function hideActiveCodeBlockCopy(within?: HTMLElement | null): void {
  if (!activeShell) return;
  if (within && !within.contains(activeShell)) return;
  clearAutoHideTimer();
  activeShell.removeAttribute('data-copy-visible');
  activeShell = null;
}

function scheduleAutoHide(shell: HTMLElement, delayMs: number): void {
  clearAutoHideTimer();
  autoHideTimer = setTimeout(() => {
    autoHideTimer = null;
    if (activeShell === shell) {
      shell.removeAttribute('data-copy-visible');
      activeShell = null;
    }
  }, delayMs);
}

export function toggleCodeBlockCopyReveal(shell: HTMLElement): void {
  if (activeShell === shell && shell.getAttribute('data-copy-visible') === 'true') {
    hideActiveCodeBlockCopy();
    return;
  }
  hideActiveCodeBlockCopy();
  shell.setAttribute('data-copy-visible', 'true');
  activeShell = shell;
  scheduleAutoHide(shell, AUTO_HIDE_MS);
}

export async function copyCodeFromShell(shell: HTMLElement, btn: HTMLButtonElement): Promise<void> {
  const pre = shell.querySelector<HTMLPreElement>(':scope > pre.vcp-code-block');
  const codeText = pre?.querySelector('code')?.textContent ?? pre?.textContent ?? '';
  if (!navigator.clipboard?.writeText) {
    throw new Error('当前环境无法访问剪贴板');
  }
  await navigator.clipboard.writeText(codeText);

  const prevTimer = copiedTimers.get(btn);
  if (prevTimer !== undefined) clearTimeout(prevTimer);

  btn.setAttribute('data-copy-state', 'copied');
  btn.setAttribute('aria-label', '已复制');
  btn.innerHTML = CHECK_ICON_SVG;

  if (activeShell !== shell) {
    hideActiveCodeBlockCopy();
    shell.setAttribute('data-copy-visible', 'true');
    activeShell = shell;
  }
  scheduleAutoHide(shell, COPIED_HOLD_MS);

  const resetTimer = setTimeout(() => {
    copiedTimers.delete(btn);
    btn.removeAttribute('data-copy-state');
    btn.setAttribute('aria-label', '复制代码');
    btn.innerHTML = COPY_ICON_SVG;
  }, COPIED_HOLD_MS);
  copiedTimers.set(btn, resetTimer);
}
