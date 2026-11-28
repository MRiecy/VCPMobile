import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, disposePinia, getActivePinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import { effectScope, nextTick, ref } from "vue";
import { useChatSessionStore } from "@/core/stores/chatSessionStore";
import { useChatHistoryStore } from "@/core/stores/chatHistoryStore";
import { useThemeStore } from "@/core/stores/theme";
import { useTopicTurnIndex, formatTurnTime, type TopicTurnIndexItem } from "@/features/chat/composables/useTopicTurnIndex";
import TurnJumpRail from "@/features/chat/components/TurnJumpRail.vue";
import {
  resetTurnJumpRailGuideState,
  setTurnJumpRailDemoMode,
  setTurnJumpRailForceAwake,
  turnJumpRailDemoLifted,
} from "@/features/chat/turnJumpRailController";
import { vGuide } from "@/features/guide/directives/vGuide";
import { triggerNativeHaptic } from "@/core/utils/nativeHaptics";
import { installWindow, mockWindowRead } from "@/tests/helpers/chatWindow";
import { invokeMock, mockInvoke } from "@/tests/mocks/tauri";
import { scrollToMessageById } from "@/core/utils/scrollToMessage";

vi.mock("@/core/utils/scrollToMessage", () => ({
  MESSAGE_ANCHOR_EVENT: "vcp-message-anchor",
  scrollToMessageById: vi.fn(() => true),
}));

vi.mock("@/core/utils/nativeHaptics", () => ({
  triggerNativeHaptic: vi.fn(async () => ({ submitted: true })),
  triggerMessageHaptic: vi.fn(),
}));

const owner = { id: "a", type: "agent" as const };

const makeTurns = (count: number): TopicTurnIndexItem[] =>
  Array.from({ length: count }, (_, i) => ({
    msgId: `u_${i + 1}`,
    turnIndex: i + 1,
    timestamp: 1_700_000_000_000 + i * 60_000,
    userPreview: `问题 ${i + 1}`,
    replyPreview: `回复 ${i + 1}`,
    attachmentCount: 0,
  }));

beforeEach(() => {
  setActivePinia(createPinia());
  vi.clearAllMocks();
});

afterEach(() => {
  vi.useRealTimers();
  resetTurnJumpRailGuideState();
  disposePinia(getActivePinia()!);
});

describe("useTopicTurnIndex", () => {
  it("loads turn index non-blockingly and discards stale topic responses", async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    const activeViewportMessageId = ref<string | null>(null);

    let resolveFirst!: (val: unknown) => void;
    mockInvoke("get_topic_turn_index", (args) => {
      if (args?.topicId === "t1") {
        return new Promise((resolve) => {
          resolveFirst = resolve;
        });
      }
      return { totalTurns: 2, truncated: false, items: makeTurns(2) };
    });

    const scope = effectScope();
    const composable = scope.run(() => useTopicTurnIndex({ activeViewportMessageId }))!;

    installWindow(session, owner, "t1");
    mockWindowRead([{ id: "u_1", timestamp: 100, role: "user", content: "hi" }]);
    await history.ensureWindow();
    await nextTick();

    // Switch to t2 before t1 turn index resolves
    installWindow(session, owner, "t2");
    mockWindowRead([{ id: "u_2", timestamp: 200, role: "user", content: "hi 2" }]);
    await history.ensureWindow();
    await nextTick();

    resolveFirst({ totalTurns: 5, truncated: false, items: makeTurns(5) });
    await Promise.resolve();
    await nextTick();

    expect(composable.totalTurns.value).toBe(2);
    expect(composable.turns.value).toHaveLength(2);
    scope.stop();
  });

  it("jumps via scrollToMessageById in-window and atomic jumpToMessage out-of-window", async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    const activeViewportMessageId = ref<string | null>("a_1");
    const turns = makeTurns(3);

    mockInvoke("get_topic_turn_index", () => ({
      totalTurns: 3,
      truncated: false,
      items: turns,
    }));

    const scope = effectScope();
    const composable = scope.run(() => useTopicTurnIndex({ activeViewportMessageId }))!;
    installWindow(session, owner, "t1");
    mockWindowRead([
      { id: "u_1", timestamp: turns[0].timestamp, role: "user", content: "q1" },
      { id: "a_1", timestamp: turns[0].timestamp + 500, role: "assistant", content: "r1" },
    ]);
    await history.ensureWindow();
    await nextTick();
    await Promise.resolve();

    expect(composable.activeTurnIndex.value).toBe(0);

    await composable.jumpToTurn(turns[0]);
    expect(scrollToMessageById).toHaveBeenCalledWith("u_1", { behavior: "instant", block: "start", flash: true });

    const selectSpy = vi.spyOn(session, "selectTopicById");
    mockWindowRead([
      { id: "u_3", timestamp: turns[2].timestamp, role: "user", content: "q3" },
    ], { pinned: true, hasMoreOlder: true, anchorId: "u_3" });
    await composable.jumpToTurn(turns[2]);
    expect(selectSpy).not.toHaveBeenCalled();
    expect(invokeMock).toHaveBeenCalledWith("read_chat_window", expect.objectContaining({ around: "u_3" }));
    expect(history.ready).toBe(true);
    expect(scrollToMessageById).toHaveBeenLastCalledWith("u_3", { behavior: "instant", block: "start", flash: true });
    scope.stop();
  });

  it("keeps history.ready true and avoids redundant turn index IPC during out-of-window jump", async () => {
    const session = useChatSessionStore();
    const history = useChatHistoryStore();
    const activeViewportMessageId = ref<string | null>("a_1");
    const turns = makeTurns(5);

    mockInvoke("get_topic_turn_index", () => ({
      totalTurns: 5,
      truncated: false,
      items: turns,
    }));

    const scope = effectScope();
    const composable = scope.run(() => useTopicTurnIndex({ activeViewportMessageId }))!;

    installWindow(session, owner, "t1");
    mockWindowRead([
      { id: "u_1", timestamp: turns[0].timestamp, role: "user", content: "q1" },
      { id: "a_1", timestamp: turns[0].timestamp + 500, role: "assistant", content: "r1" },
    ]);
    await history.ensureWindow();
    await nextTick();
    await Promise.resolve();

    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "get_topic_turn_index")).toHaveLength(1);

    let resolveAround!: (page: unknown) => void;
    mockInvoke("read_chat_window", () => new Promise((resolve) => {
      resolveAround = resolve;
    }));

    const jumpPromise = composable.jumpToTurn(turns[2]);
    // While fetching the new window, ready stays true and activeTurnIndex stays on current turn (0), never jumping to stale state
    expect(history.ready).toBe(true);
    expect(composable.activeTurnIndex.value).toBe(0);

    resolveAround({
      messages: [{ id: "u_3", timestamp: turns[2].timestamp, role: "user", content: "q3" }],
      memberIds: ["u_3"],
      hasMoreOlder: true,
      hasMoreNewer: true,
      pinned: true,
      anchorId: "u_3",
      anchorRemoved: false,
      replacementAnchorId: null,
      topicActivity: { msgCount: 5, updatedAt: 0, unread: false, unreadCount: 0 },
    });
    await jumpPromise;

    expect(history.ready).toBe(true);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "get_topic_turn_index")).toHaveLength(1);
    scope.stop();
  });

  it("formats same-day and cross-day timestamps consistently", () => {
    const base = new Date(2026, 10, 28, 15, 30).getTime();
    const sameDay = new Date(2026, 10, 28, 9, 5).getTime();
    const earlierDay = new Date(2026, 10, 26, 21, 8).getTime();
    expect(formatTurnTime(sameDay, base)).toBe("09:05");
    expect(formatTurnTime(earlierDay, base)).toBe("11-26 21:08");
  });
});

describe("TurnJumpRail", () => {
  it("wakes on scroll activity, caps wave bars at 36, uses Option C+ trigger, fades after 2.5s, and scrubs/jumps or cancels", async () => {
    vi.useFakeTimers();
    const themeStore = useThemeStore();
    themeStore.isDarkResolved = false;
    const turns = makeTurns(45);
    const wrapper = mount(TurnJumpRail, {
      props: {
        turns,
        totalTurns: 45,
        truncated: false,
        activeTurnIndex: 5,
        scrollActivityToken: 0,
        footerHeight: 64,
        disabled: false,
      },
      global: {
        directives: {
          guide: vGuide,
        },
      },
    });

    const rail = wrapper.find(".turn-jump-rail");
    expect(rail.exists()).toBe(true);
    expect(rail.attributes("data-theme")).toBe("light");
    expect(rail.classes()).toContain("opacity-0");

    themeStore.isDarkResolved = true;
    await nextTick();
    expect(rail.attributes("data-theme")).toBe("dark");

    const bars = wrapper.findAll(".turn-wave-bar");
    expect(bars).toHaveLength(36);
    for (const bar of bars) {
      expect(bar.classes()).not.toContain("bg-primary");
      expect(bar.classes()).not.toContain("bg-primary-text");
    }

    const trigger = wrapper.find(".turn-dir-trigger");
    expect(trigger.exists()).toBe(true);
    expect(trigger.findAll(".turn-dir-line")).toHaveLength(3);
    expect(trigger.find(".turn-dir-index").text()).toBe("6");
    expect(trigger.text()).not.toContain("/");

    await wrapper.setProps({ scrollActivityToken: 1 });
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-100");

    const track = wrapper.find(".turn-wave-track");
    Object.defineProperty(track.element, "getBoundingClientRect", {
      value: () => ({ top: 100, left: 310, width: 32, height: 348, bottom: 448, right: 342 }),
    });

    await track.trigger("mousedown", { button: 0, clientX: 326, clientY: 448 });
    expect(wrapper.find(".turn-preview-card").exists()).toBe(true);
    expect(wrapper.find(".turn-preview-card").text()).toContain("问题 45");
    expect(wrapper.find(".turn-preview-card").text()).toContain("45 of 45");
    expect(wrapper.find(".turn-dir-index").text()).toBe("45");

    // Drag left past cancel threshold (310 - 72 = 238)
    window.dispatchEvent(new MouseEvent("mousemove", { clientX: 200, clientY: 270 }));
    await nextTick();
    expect(wrapper.find(".turn-preview-card").text()).toContain("松手取消");

    window.dispatchEvent(new MouseEvent("mouseup", { clientX: 200, clientY: 270 }));
    await nextTick();
    expect(wrapper.emitted("jump")).toBeUndefined();

    // Scrub cleanly to top and release to jump to turn 1
    await track.trigger("mousedown", { button: 0, clientX: 326, clientY: 100 });
    window.dispatchEvent(new MouseEvent("mouseup", { clientX: 326, clientY: 100 }));
    await nextTick();
    expect(wrapper.emitted("jump")?.[0]?.[0]).toMatchObject({ msgId: "u_1", turnIndex: 1 });

    // Still visible at 2400ms, auto-fades at 2500ms
    vi.advanceTimersByTime(2400);
    await nextTick();
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-100");
    vi.advanceTimersByTime(100);
    await nextTick();
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-0");
    expect(invokeMock).not.toThrow();
    wrapper.unmount();
  });

  it("renders compactly for few turns and opens directory sheet from Option C+ trigger", async () => {
    const turns = makeTurns(4);
    const wrapper = mount(TurnJumpRail, {
      props: {
        turns,
        totalTurns: 4,
        truncated: false,
        activeTurnIndex: 1,
        scrollActivityToken: 1,
        footerHeight: 64,
        disabled: false,
      },
      global: {
        directives: {
          guide: vGuide,
        },
        stubs: {
          Teleport: true,
        },
      },
    });

    expect(wrapper.findAll(".turn-wave-bar")).toHaveLength(4);
    const track = wrapper.find(".turn-wave-track");
    expect(track.classes()).not.toContain("flex-1");
    expect(track.classes()).not.toContain("justify-between");

    const trigger = wrapper.find(".turn-dir-trigger");
    expect(trigger.find(".turn-dir-index").text()).toBe("2");
    await trigger.trigger("click");
    await nextTick();

    const dialog = wrapper.find("[role='dialog'][aria-label='对话轮次目录']");
    expect(dialog.exists()).toBe(true);
    const rows = dialog.findAll("button[data-turn-active], button:not([aria-label='关闭目录'])");
    const turnButtons = rows.filter((btn) => btn.text().includes("问题 3"));
    expect(turnButtons).toHaveLength(1);
    await turnButtons[0].trigger("click");
    await nextTick();

    expect(wrapper.emitted("jump")?.[0]?.[0]).toMatchObject({ msgId: "u_3", turnIndex: 3 });
    wrapper.unmount();
  });

  it("stays awake when forceAwake is enabled and emits jump to turn 1 on scrub-to-top without haptics", async () => {
    vi.useFakeTimers();
    const turns = makeTurns(8);
    const wrapper = mount(TurnJumpRail, {
      props: {
        turns,
        totalTurns: 8,
        truncated: false,
        activeTurnIndex: 5,
        scrollActivityToken: 0,
        footerHeight: 64,
        disabled: false,
      },
      global: {
        directives: {
          guide: vGuide,
        },
      },
    });

    setTurnJumpRailForceAwake(true);
    await nextTick();
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-100");

    vi.advanceTimersByTime(4000);
    await nextTick();
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-100");

    setTurnJumpRailDemoMode("scrub-to-top");
    await nextTick();
    vi.advanceTimersByTime(1500);
    await nextTick();

    expect(turnJumpRailDemoLifted.value).toBe(true);
    expect(wrapper.emitted("jump")?.[0]?.[0]).toMatchObject({ msgId: "u_1", turnIndex: 1 });
    expect(triggerNativeHaptic).not.toHaveBeenCalled();

    setTurnJumpRailForceAwake(false);
    await nextTick();
    vi.advanceTimersByTime(2600);
    await nextTick();
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-0");

    wrapper.unmount();
  });
});
