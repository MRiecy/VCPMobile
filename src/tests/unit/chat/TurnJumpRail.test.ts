import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, disposePinia, getActivePinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import { effectScope, nextTick, ref } from "vue";
import { useChatSessionStore } from "@/core/stores/chatSessionStore";
import { useChatHistoryStore } from "@/core/stores/chatHistoryStore";
import { useTopicTurnIndex, formatTurnTime, type TopicTurnIndexItem } from "@/features/chat/composables/useTopicTurnIndex";
import TurnJumpRail from "@/features/chat/components/TurnJumpRail.vue";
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

  it("jumps via scrollToMessageById in-window and selectTopicById out-of-window", async () => {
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
    expect(scrollToMessageById).toHaveBeenCalledWith("u_1", { behavior: "smooth", flash: true });

    const selectSpy = vi.spyOn(session, "selectTopicById").mockResolvedValue("accepted");
    await composable.jumpToTurn(turns[2]);
    expect(selectSpy).toHaveBeenCalledWith("a", "agent", "t1", expect.any(Number), "u_3");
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
  it("wakes on scroll activity, caps wave bars at 32, fades after 2.5s, and scrubs/jumps or cancels", async () => {
    vi.useFakeTimers();
    const turns = makeTurns(40);
    const wrapper = mount(TurnJumpRail, {
      props: {
        turns,
        totalTurns: 40,
        truncated: false,
        activeTurnIndex: 5,
        scrollActivityToken: 0,
        footerHeight: 64,
        disabled: false,
      },
    });

    const rail = wrapper.find(".turn-jump-rail");
    expect(rail.exists()).toBe(true);
    expect(rail.classes()).toContain("opacity-0");
    expect(wrapper.findAll(".turn-wave-bar")).toHaveLength(32);

    await wrapper.setProps({ scrollActivityToken: 1 });
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-100");

    const track = wrapper.find(".turn-wave-track");
    Object.defineProperty(track.element, "getBoundingClientRect", {
      value: () => ({ top: 100, left: 320, width: 32, height: 300, bottom: 400, right: 352 }),
    });

    await track.trigger("mousedown", { button: 0, clientX: 336, clientY: 400 });
    expect(wrapper.find(".turn-preview-card").exists()).toBe(true);
    expect(wrapper.find(".turn-preview-card").text()).toContain("问题 40");
    expect(wrapper.find(".turn-preview-card").text()).toContain("40 of 40");

    // Drag left past cancel threshold (320 - 72 = 248)
    window.dispatchEvent(new MouseEvent("mousemove", { clientX: 200, clientY: 250 }));
    await nextTick();
    expect(wrapper.find(".turn-preview-card").text()).toContain("松手取消");

    window.dispatchEvent(new MouseEvent("mouseup", { clientX: 200, clientY: 250 }));
    await nextTick();
    expect(wrapper.emitted("jump")).toBeUndefined();

    // Scrub cleanly to top and release to jump to turn 1
    await track.trigger("mousedown", { button: 0, clientX: 336, clientY: 100 });
    window.dispatchEvent(new MouseEvent("mouseup", { clientX: 336, clientY: 100 }));
    await nextTick();
    expect(wrapper.emitted("jump")?.[0]?.[0]).toMatchObject({ msgId: "u_1", turnIndex: 1 });

    // Auto-fades after 2500ms idle
    vi.advanceTimersByTime(2500);
    await nextTick();
    expect(wrapper.find(".turn-jump-rail").classes()).toContain("opacity-0");
    expect(invokeMock).not.toThrow();
    wrapper.unmount();
  });
});
