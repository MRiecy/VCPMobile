import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useChatStreamStore } from "@/core/stores/chatStreamStore";
import { invokeMock, mockInvoke } from "@/tests/mocks/tauri";
import type { ContentBlock, MarkdownNode, StreamEventDto } from "@/core/types/chat";

const streamEvent = (
  event: Pick<StreamEventDto, "type" | "messageId"> & Partial<StreamEventDto>,
): StreamEventDto => ({
  consumerRevision: 1,
  chunk: null,
  context: null,
  finishReason: null,
  error: null,
  aurora: null,
  blocks: null,
  timestamp: null,
  topicUpdatedAt: null,
  ...event,
});

const streamContext = {
  ownerId: "agent-a",
  ownerType: "agent" as const,
  topicId: "topic-a",
  agentId: "agent-a",
};

const tailEvent = (
  streamId: number,
  frameSeq: number,
  text: string,
  options: {
    epoch?: number;
    reset?: boolean;
    chunk?: string;
    mutationChunk?: string;
  } = {},
): StreamEventDto => {
  const snapshot: MarkdownNode[] = [{
    type: "paragraph",
    children: [{ type: "text", value: text }],
  }];
  return streamEvent({
    type: "aurora",
    messageId: "assistant-1",
    context: streamContext,
    aurora: {
      kind: "delta",
      streamId,
      chunk: options.chunk ?? text,
      tailOp: {
        op: "replace",
        content: text,
        hash: `${streamId}:${frameSeq}`,
        mode: "ast",
        blockType: "markdown",
      },
      tailFrame: {
        streamId,
        epoch: options.epoch ?? 1,
        revision: frameSeq,
        frameSeq,
        reset: options.reset,
        snapshot: options.reset ? snapshot : undefined,
        mutations: options.reset
          ? []
          : [{
              op: "append",
              id: "t0.i0",
              chunk: options.mutationChunk ?? text,
            }],
      },
    },
  });
};

const installManualRaf = () => {
  const originalRaf = window.requestAnimationFrame;
  const originalCancelRaf = window.cancelAnimationFrame;
  const callbacks = new Map<number, FrameRequestCallback>();
  let nextId = 1;
  let now = 100;
  const nowSpy = vi.spyOn(performance, "now").mockImplementation(() => now);
  window.requestAnimationFrame = vi.fn((callback: FrameRequestCallback) => {
    const id = nextId++;
    callbacks.set(id, callback);
    return id;
  });
  window.cancelAnimationFrame = vi.fn((id: number) => {
    callbacks.delete(id);
  });

  return {
    flush: () => {
      now += 100;
      const queued = [...callbacks.values()];
      callbacks.clear();
      queued.forEach((callback) => callback(now));
    },
    restore: () => {
      nowSpy.mockRestore();
      window.requestAnimationFrame = originalRaf;
      window.cancelAnimationFrame = originalCancelRaf;
    },
  };
};

describe("stream render backpressure", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    mockInvoke("process_message_content", () => []);
    mockInvoke("rebuild_aurora_snapshot", (args) => {
      const content = String(args?.content ?? "");
      const tailSnapshot: MarkdownNode[] = content
        ? [{
            type: "paragraph",
            children: [{ type: "text", value: content }],
          }]
        : [];
      return {
        stableBlocks: [],
        tailBlock: content
          ? { type: "markdown", content, hash: `tail:${content.length}` }
          : undefined,
        tailMode: "ast",
        tailSnapshot,
      };
    });
  });

  it("rejects old-consumer plain deltas and terminals after a replacement snapshot", async () => {
    const raf = installManualRaf();
    try {
      const store = useChatStreamStore();
      await store.processStreamEvent(streamEvent({
        type: "aurora", messageId: "assistant-1", context: streamContext,
        consumerRevision: 10,
        aurora: { kind: "delta", streamId: 40, chunk: "old pending" },
      }));
      await store.processStreamEvent(streamEvent({
        type: "aurora", messageId: "assistant-1", context: streamContext,
        consumerRevision: 11,
        aurora: {
          kind: "snapshot", streamId: 40, content: "<think>current",
          stableBlocks: [], tailMode: "plain",
          tailBlock: { type: "thought", content: "current", hash: "current", theme: "default", is_complete: false },
        },
      }));
      await store.processStreamEvent(streamEvent({
        type: "aurora", messageId: "assistant-1", context: streamContext,
        consumerRevision: 10,
        aurora: { kind: "delta", streamId: 40, chunk: "old late" },
      }));
      await store.processStreamEvent(streamEvent({
        type: "end", messageId: "assistant-1", context: streamContext,
        consumerRevision: 10, content: "old terminal", finishReason: "completed", blocks: [],
      }));
      await store.processStreamEvent(streamEvent({
        type: "error", messageId: "assistant-1", context: streamContext,
        consumerRevision: 10, content: "old failure", error: "old consumer",
      }));
      raf.flush();
      const message = store.getActiveStreamMessage("agent-a", "agent", "topic-a", "assistant-1");
      expect(message?.content).toBe("<think>current");
      expect(message?.isReconnecting).toBe(false);
      expect(store.isMessageActive("agent-a", "agent", "topic-a", "assistant-1")).toBe(true);
    } finally {
      raf.restore();
    }
  });

  it("turns a forward frame gap into the latest snapshot after an earlier rAF flush", async () => {
    const manualRaf = installManualRaf();
    try {
      const store = useChatStreamStore();
      await store.processStreamEvent(streamEvent({
        type: "thinking",
        messageId: "assistant-1",
        context: streamContext,
      }));

      await store.processStreamEvent(tailEvent(20, 1, "one", { reset: true }));
      manualRaf.flush();
      await store.processStreamEvent(tailEvent(20, 3, "three"));
      await vi.waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          "rebuild_aurora_snapshot",
          { content: "onethree" },
        );
      });
      manualRaf.flush();

      const frame = store.getActiveStreamMessage(
        "agent-a",
        "agent",
        "topic-a",
        "assistant-1",
      )?.tailFrame;
      expect(frame).toMatchObject({
        streamId: 20,
        frameSeq: 3,
        reset: true,
        mutations: [],
      });
      expect(frame?.snapshot?.[0]).toMatchObject({
        type: "paragraph",
        children: [{ type: "text", value: "onethree" }],
      });
    } finally {
      manualRaf.restore();
    }
  });

  it("keeps contiguous frames as one ordered mutation batch inside a pending rAF", async () => {
    const manualRaf = installManualRaf();
    try {
      const store = useChatStreamStore();
      await store.processStreamEvent(streamEvent({
        type: "thinking",
        messageId: "assistant-1",
        context: streamContext,
      }));

      await store.processStreamEvent(tailEvent(25, 1, "one"));
      await store.processStreamEvent(tailEvent(25, 2, "two"));
      manualRaf.flush();

      const frame = store.getActiveStreamMessage(
        "agent-a",
        "agent",
        "topic-a",
        "assistant-1",
      )?.tailFrame;
      expect(frame?.reset).not.toBe(true);
      expect(frame?.frameSeq).toBe(2);
      expect(frame?.mutations).toEqual([
        { op: "append", id: "t0.i0", chunk: "one" },
        { op: "append", id: "t0.i0", chunk: "two" },
      ]);
    } finally {
      manualRaf.restore();
    }
  });

  it("drops a duplicate frame event before its chunk can be appended twice", async () => {
    const manualRaf = installManualRaf();
    try {
      const store = useChatStreamStore();
      await store.processStreamEvent(streamEvent({
        type: "thinking",
        messageId: "assistant-1",
        context: streamContext,
      }));

      await store.processStreamEvent(tailEvent(30, 1, "once", {
        reset: true,
        chunk: "once",
      }));
      manualRaf.flush();
      await store.processStreamEvent(tailEvent(30, 1, "duplicate", {
        chunk: "duplicate",
      }));

      const message = store.getActiveStreamMessage(
        "agent-a",
        "agent",
        "topic-a",
        "assistant-1",
      );
      expect(message?.content).toBe("once");
      expect(message?.tailFrame?.frameSeq).toBe(1);
    } finally {
      manualRaf.restore();
    }
  });

  it("keeps a commit error recoverable and accepts the later durable end", async () => {
    const store = useChatStreamStore();
    await store.processStreamEvent(streamEvent({
      type: "thinking",
      messageId: "assistant-1",
      context: streamContext,
    }));

    await store.processStreamEvent(streamEvent({
      type: "error",
      messageId: "assistant-1",
      context: streamContext,
      finishReason: "error",
      error: "terminal commit failed",
      content: "candidate partial",
    }));

    let message = store.getActiveStreamMessage(
      "agent-a",
      "agent",
      "topic-a",
      "assistant-1",
    );
    expect(message?.content).toBe("candidate partial");
    expect(message?.isReconnecting).toBe(false);
    expect(message?.streamRecoveryState).toBe("waiting_retry");
    expect(message?.finishReason).toBeUndefined();
    expect(store.isMessageActive("agent-a", "agent", "topic-a", "assistant-1")).toBe(true);

    await store.processStreamEvent(streamEvent({
      type: "end",
      messageId: "assistant-1",
      context: streamContext,
      finishReason: "error",
      content: "committed partial\n\n> VCP流式错误: network failed",
      blocks: [],
      timestamp: 123,
    }));

    message = store.getActiveStreamMessage(
      "agent-a",
      "agent",
      "topic-a",
      "assistant-1",
    );
    expect(message?.content).toBe("committed partial\n\n> VCP流式错误: network failed");
    expect(message?.finishReason).toBe("error");
    expect(message?.timestamp).toBe(123);
    expect(message?.isReconnecting).toBe(false);
    expect(store.isMessageActive("agent-a", "agent", "topic-a", "assistant-1")).toBe(false);

    await store.processStreamEvent(streamEvent({
      type: "error",
      messageId: "assistant-1",
      context: streamContext,
      error: "late error",
      content: "must not replace committed content",
    }));
    expect(message?.content).toBe("committed partial\n\n> VCP流式错误: network failed");
  });

  it("collapses a hidden WebView's pending AST diffs into the latest snapshot", async () => {
    const originalRaf = window.requestAnimationFrame;
    const hiddenDescriptor = Object.getOwnPropertyDescriptor(document, "hidden");
    Object.defineProperty(document, "hidden", {
      configurable: true,
      value: true,
    });
    window.requestAnimationFrame = vi.fn(() => 1);

    try {
      const store = useChatStreamStore();
      await store.processStreamEvent(streamEvent({
        type: "thinking",
        messageId: "assistant-1",
        context: {
          ownerId: "agent-a",
          ownerType: "agent",
          topicId: "topic-a",
          agentId: "agent-a",
        },
      }));

      for (let index = 1; index <= 700; index += 1) {
        await store.processStreamEvent(streamEvent({
          type: "aurora",
          messageId: "assistant-1",
          context: {
            ownerId: "agent-a",
            ownerType: "agent",
            topicId: "topic-a",
            agentId: "agent-a",
          },
          aurora: {
            kind: "delta",
            streamId: 1,
            chunk: "x",
            tailOp: {
              op: "replace",
              content: `tail-${index}`,
              hash: String(index),
              mode: "ast",
              blockType: "markdown",
            },
            tailFrame: {
              streamId: 1,
              epoch: 1,
              revision: index,
              frameSeq: index,
              mutations: [
                { op: "append", id: "node", chunk: String(index) },
              ],
            },
          },
        }));
      }

      Object.defineProperty(document, "hidden", {
        configurable: true,
        value: false,
      });
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          "rebuild_aurora_snapshot",
          { content: "x".repeat(700) },
        );
      });

      await vi.waitFor(() => expect(store.getActiveStreamMessage(
        "agent-a", "agent", "topic-a", "assistant-1",
      )?.tailFrame?.reset).toBe(true));

      const frame = store.getActiveStreamMessage(
        "agent-a",
        "agent",
        "topic-a",
        "assistant-1",
      )?.tailFrame;
      expect(frame?.reset).toBe(true);
      expect(frame?.mutations).toEqual([]);
      expect(frame?.snapshot).toEqual([{
        type: "paragraph",
        children: [{ type: "text", value: "x".repeat(700) }],
      }]);
    } finally {
      window.requestAnimationFrame = originalRaf;
      if (hiddenDescriptor) {
        Object.defineProperty(document, "hidden", hiddenDescriptor);
      }
    }
  });

  it("commits pending tail fields on stopping, clears tail on empty recovery, and rejects late frames after terminal blocks", async () => {
    const raf = installManualRaf();
    try {
      const store = useChatStreamStore();
      const messageId = "projection-commit";
      const snap = (content = "A", frameSeq = 1): StreamEventDto => streamEvent({
        type: "aurora",
        messageId,
        context: streamContext,
        aurora: {
          kind: "snapshot",
          streamId: 1,
          content: `<think>${content}`,
          stableBlocks: [{ type: "markdown", content: "prefix", hash: "prefix" }],
          tailBlock: { type: "thought", content, hash: content, theme: "思维链", is_complete: false },
          tailMode: "plain",
          tailFrame: { streamId: 1, epoch: 1, revision: frameSeq, frameSeq, reset: true, snapshot: [], mutations: [] },
        },
      });
      await store.processStreamEvent(snap());
      raf.flush();
      const msg = store.getActiveStreamMessage("agent-a", "agent", "topic-a", messageId)!;

      mockInvoke("rebuild_aurora_snapshot", () => ({
        stableBlocks: [{ type: "markdown", content: "complete", hash: "complete" }],
        tailSnapshot: [],
      }));
      await store.requestAuroraSnapshot("agent-a", "agent", "topic-a", messageId);
      expect(msg.tailContent).toBe("");
      expect(msg.tailBlock).toBeUndefined();
      expect(msg.tailOp).toEqual({ op: "clear" });

      await store.processStreamEvent(snap("B", 2));
      await store.processStreamEvent(streamEvent({ type: "stopping", messageId, context: streamContext }));
      expect(msg).toMatchObject({
        content: "<think>B",
        tailContent: "B",
        tailBlock: { type: "thought", content: "B", render_mode: "plain" },
        isStopping: true,
      });

      const blocks: ContentBlock[] = [{ type: "markdown", content: "authoritative", hash: 42 }];
      await store.processStreamEvent(streamEvent({
        type: "end",
        messageId,
        context: streamContext,
        content: "authoritative",
        finishReason: "completed",
        blocks,
      }));
      await store.processStreamEvent(streamEvent({
        type: "aurora",
        messageId,
        context: streamContext,
        aurora: {
          kind: "delta",
          streamId: 1,
          chunk: "late",
          tailOp: { op: "append", content: "late", previousHash: "A", hash: "late", mode: "plain", blockType: "thought", thoughtTheme: "思维链" },
          tailFrame: { streamId: 1, epoch: 1, revision: 2, frameSeq: 2, mutations: [] },
        },
      }));
      raf.flush();
      expect(msg.content).toBe("authoritative");
      expect(msg.blocks).toEqual(blocks);
      expect(msg.tailFrame).toBeUndefined();
      expect(invokeMock.mock.calls.some(([command]) => command === "process_message_content")).toBe(false);
      expect(store.isMessageActive("agent-a", "agent", "topic-a", messageId)).toBe(false);
    } finally {
      raf.restore();
    }
  });
});

