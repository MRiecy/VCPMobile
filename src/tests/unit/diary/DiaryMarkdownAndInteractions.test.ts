import { beforeEach, describe, expect, it, vi } from "vitest";
import { openUrl } from "@tauri-apps/plugin-opener";
import {
  closeRenderedImageViewer,
  useRenderedImageViewer,
} from "@/core/composables/useRenderedImageViewer";
import { handleDiaryBodyClick, isDiaryImageUrl } from "@/features/diary/diaryBodyInteractions";
import {
  renderDiaryMarkdown,
  renderDiaryMarkdownWithHighlight,
} from "@/features/diary/diaryMarkdown";

vi.mock("@tauri-apps/plugin-opener", () => ({
  openUrl: vi.fn(() => Promise.resolve()),
}));

describe("diaryMarkdown KaTeX and highlight boundary", () => {
  it("renders inline and block LaTeX without mangling subscripts", () => {
    const html = renderDiaryMarkdown(
      "行内 $x_1 + x_2 = y$ 以及 \\(a^2 + b^2\\)\n\n$$\n\\frac{a_1 + b_1}{c_1}\n$$\n\n\\[E = mc^2\\]",
    );
    const root = document.createElement("div");
    root.innerHTML = html;

    const katexNodes = root.querySelectorAll(".katex");
    expect(katexNodes.length).toBe(4);
    expect(root.querySelectorAll(".katex-display").length).toBe(2);
    expect(root.querySelector("em")).toBeNull();
  });

  it("keeps code spans, fenced blocks, and currency figures untouched", () => {
    const html = renderDiaryMarkdown([
      "今天花了 $10 和 $20 买咖啡，代码 `$x+y$` 不应渲染。",
      "",
      "```bash",
      "echo $HOME $$PATH",
      "```",
    ].join("\n"));
    const root = document.createElement("div");
    root.innerHTML = html;

    expect(root.querySelector(".katex")).toBeNull();
    expect(root.textContent).toContain("$10 和 $20");
    expect(root.querySelector("pre code")?.textContent).toContain("$HOME $$PATH");
  });

  it("highlights search terms in prose without mutating KaTeX DOM", () => {
    const html = renderDiaryMarkdownWithHighlight("公式 $alpha + beta$ 与正文 alpha", "alpha");
    const root = document.createElement("div");
    root.innerHTML = html;

    expect(root.querySelectorAll(".katex mark.diary-search-mark")).toHaveLength(0);
    expect(root.querySelectorAll("mark.diary-search-mark")).toHaveLength(1);
    expect(root.querySelector("mark.diary-search-mark")?.textContent).toBe("alpha");
  });
});

describe("diaryBodyInteractions image viewer and link guards", () => {
  beforeEach(() => {
    closeRenderedImageViewer();
    vi.mocked(openUrl).mockClear();
  });

  it("recognizes image URLs and data URIs", () => {
    expect(isDiaryImageUrl("https://vcp.vcpmobile.cn/pw=abc/output.png")).toBe(true);
    expect(isDiaryImageUrl("https://vcp.vcpmobile.cn/images/foo")).toBe(true);
    expect(isDiaryImageUrl("data:image/webp;base64,AAAA")).toBe(true);
    expect(isDiaryImageUrl("https://example.com/docs/readme")).toBe(false);
  });

  it("opens shared image viewer on image click and image-link click", async () => {
    const container = document.createElement("article");
    container.innerHTML = `
      <p><img src="https://vcp.vcpmobile.cn/images/pic.png" alt="配图" /></p>
      <p><a href="https://vcp.vcpmobile.cn/pw=1/gallery.webp">查看原图</a></p>
    `;
    document.body.appendChild(container);
    const { state } = useRenderedImageViewer();

    const img = container.querySelector("img")!;
    const imgEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    Object.defineProperty(imgEvent, "target", { value: img });
    await handleDiaryBodyClick(imgEvent, container, { sourceLabel: "测试日记" });
    expect(imgEvent.defaultPrevented).toBe(true);
    expect(state.isOpen).toBe(true);
    expect(state.src).toBe("https://vcp.vcpmobile.cn/images/pic.png");
    expect(state.sourceLabel).toBe("测试日记");

    closeRenderedImageViewer();
    const link = container.querySelector("a")!;
    const linkEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    Object.defineProperty(linkEvent, "target", { value: link });
    await handleDiaryBodyClick(linkEvent, container, { sourceLabel: "测试日记" });
    expect(linkEvent.defaultPrevented).toBe(true);
    expect(state.isOpen).toBe(true);
    expect(state.src).toBe("https://vcp.vcpmobile.cn/pw=1/gallery.webp");
    expect(state.title).toBe("查看原图");
    expect(openUrl).not.toHaveBeenCalled();

    container.remove();
  });

  it("intercepts external links via plugin-opener and blocks unsafe/relative navigation", async () => {
    const container = document.createElement("article");
    container.innerHTML = `
      <a id="ext" href="https://example.com/article">外链</a>
      <a id="rel" href="/other-route">相对路径</a>
      <a id="hash" href="#section-1">页内锚点</a>
    `;
    document.body.appendChild(container);

    const extEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    Object.defineProperty(extEvent, "target", { value: container.querySelector("#ext") });
    await handleDiaryBodyClick(extEvent, container);
    expect(extEvent.defaultPrevented).toBe(true);
    expect(openUrl).toHaveBeenCalledWith("https://example.com/article");

    vi.mocked(openUrl).mockClear();
    const relEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    Object.defineProperty(relEvent, "target", { value: container.querySelector("#rel") });
    await handleDiaryBodyClick(relEvent, container);
    expect(relEvent.defaultPrevented).toBe(true);
    expect(openUrl).not.toHaveBeenCalled();

    const hashEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    Object.defineProperty(hashEvent, "target", { value: container.querySelector("#hash") });
    await handleDiaryBodyClick(hashEvent, container);
    expect(hashEvent.defaultPrevented).toBe(false);
    expect(openUrl).not.toHaveBeenCalled();

    container.remove();
  });
});
