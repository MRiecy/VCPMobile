import { defineComponent, nextTick, reactive } from 'vue';
import { mount } from '@vue/test-utils';
import { createPinia, setActivePinia, type Pinia } from 'pinia';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import MessageRenderer from '@/features/chat/MessageRenderer.vue';
import type { ChatMessage, StreamBlock } from '@/core/types/chat';
import { useChatSessionStore } from '@/core/stores/chatSessionStore';
import { useChatStreamStore } from '@/core/stores/chatStreamStore';
import { invokeMock, mockInvoke } from '@/tests/mocks/tauri';
import * as astRenderer from '@/core/utils/astRenderer';

const { mermaidRenderMock } = vi.hoisted(() => ({
  mermaidRenderMock: vi.fn(() => ({ svg: '<svg viewBox="0 0 10 10"></svg>' })),
}));

vi.mock('pele', () => ({
  render: mermaidRenderMock,
}));


const markerStub = (marker: string) => defineComponent({
  template: `<div data-strong-block="${marker}">${marker}</div>`,
});

const streamRendererStubs = {
  VcpAvatar: markerStub('avatar'),
  ToolBlock: markerStub('tool'),
  ThoughtBlock: markerStub('thought'),
  HtmlPreviewBlock: markerStub('html-preview'),
  ToolSummaryBlock: markerStub('tool-summary'),
  DiaryBlock: markerStub('diary'),
  AttachmentPreview: markerStub('attachment'),
  MermaidFullScreenViewer: markerStub('mermaid-viewer'),
  ThinkingIndicator: markerStub('thinking'),
  StreamingTag: markerStub('streaming'),
};

function mountStreamRenderer(message: ChatMessage, pinia: Pinia) {
  return mount(MessageRenderer, {
    props: { message },
    global: {
      plugins: [pinia],
      directives: { longpress: {} },
      stubs: streamRendererStubs,
    },
  });
}


beforeEach(() => {
  localStorage.removeItem('vcp-smooth-streaming-enabled');
  localStorage.removeItem('vcp-tool-presentation');
  localStorage.removeItem('vcp-tool-expansion');
});

async function seedRemountTail(
  streamStore: ReturnType<typeof useChatStreamStore>,
  messageId: string,
  streamId: number,
) {
  const context = {
    ownerId: 'agent-a',
    ownerType: 'agent' as const,
    topicId: 'topic-a',
    agentId: 'agent-a',
  };
  const eventBase = {
    chunk: null,
    finishReason: null,
    error: null,
    blocks: null,
    timestamp: null,
    topicUpdatedAt: null,
  };
  await streamStore.processStreamEvent({
    consumerRevision: 1,
    ...eventBase,
    type: 'thinking',
    messageId,
    context,
    aurora: null,
  });

  let fullContent = '';
  for (let frameSeq = 1; frameSeq <= 5; frameSeq += 1) {
    const chunk = String.fromCharCode(96 + frameSeq);
    fullContent += chunk;
    await streamStore.processStreamEvent({
      consumerRevision: 1,
      ...eventBase,
      type: 'aurora',
      messageId,
      context,
      aurora: {
        kind: 'delta',
        streamId,
        chunk,
        tailOp: {
          op: 'replace',
          content: fullContent,
          hash: `${messageId}-${frameSeq}`,
          mode: 'ast',
          blockType: 'markdown',
        },
        tailFrame: {
          streamId,
          epoch: 1,
          revision: frameSeq,
          frameSeq,
          mutations: frameSeq === 1
            ? [{
                op: 'add',
                id: 't0',
                parent: 'root',
                node: {
                  type: 'paragraph',
                  children: [{ type: 'text', value: chunk }],
                },
              }]
            : [{ op: 'append', id: 't0.i0', chunk }],
        },
      },
    });
  }
  await vi.waitFor(() => {
    expect(streamStore.getActiveStreamMessage(
      'agent-a',
      'agent',
      'topic-a',
      messageId,
    )?.tailFrame?.frameSeq).toBe(5);
  });

  return {
    context,
    eventBase,
    message: streamStore.getActiveStreamMessage(
      'agent-a',
      'agent',
      'topic-a',
      messageId,
    )!,
  };
}

describe('MessageRenderer presentation shell', () => {
  it('does not re-render stable Markdown in other bubbles while the tail advances', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const stream = useChatStreamStore();
    useChatSessionStore().setConversation({ id: 'agent-a', type: 'agent' }, 'topic-a');
    stream.addSessionStream('agent-a', 'agent', 'topic-a', 'split-stream');
    const markdown = (content: string): StreamBlock => ({
      type: 'markdown', content, hash: content,
      nodes: [{ type: 'paragraph', children: [{ type: 'text', value: content }] }],
    });
    const brk: StreamBlock = { type: 'markdown', content: '<!--brk-->', hash: 'brk' };
    const message = reactive<ChatMessage>({
      id: 'split-stream', role: 'assistant', timestamp: 1,
      shell: { avatarColor: '', displayName: 'Agent', isUser: false },
      blocks: [markdown('first'), brk, markdown('second'), brk],
      tailBlock: { type: 'markdown', content: 'tail', hash: 'tail', render_mode: 'plain' },
    });
    const render = vi.spyOn(astRenderer, 'renderMarkdownNodes');
    const wrapper = mountStreamRenderer(message, pinia);
    try {
      await nextTick();
      expect(render).toHaveBeenCalledTimes(2);
      const stableElements = wrapper.findAll('[data-message-render-region="stable"]').map(block => block.element);
      for (const content of ['tail a', 'tail ab', 'tail abc']) {
        message.tailBlock = { type: 'markdown', content, hash: content, render_mode: 'plain' };
        await nextTick();
        expect(wrapper.get('.streaming-tail').text()).toBe(content);
        expect(render).toHaveBeenCalledTimes(2);
      }
      // A new stable bubble changes the outer list, but existing ASTs still have
      // their own cached HTML instead of contending for a nested v-memo slot.
      message.blocks = [...message.blocks!, markdown('third'), brk];
      await nextTick();
      expect(render).toHaveBeenCalledTimes(3);
      expect(wrapper.findAll('[data-message-render-region="stable"]').slice(0, 2).map(block => block.element))
        .toEqual(stableElements);
    } finally {
      wrapper.unmount();
      stream.$dispose();
      render.mockRestore();
    }
  });

  it.each([false, true])('keeps stable text and the tail visible after terminal rendering (failed=%s)', async failed => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const sessionStore = useChatSessionStore();
    const streamStore = useChatStreamStore();
    sessionStore.setConversation({ id: 'agent-a', type: 'agent' }, 'topic-a');
    mockInvoke('reconnect_chat_streams', () => ({ generations: [], groupTurns: [], activeRequests: [] }));
    await streamStore.checkAndRecoverInterruptedStreams();
    const context = { ownerId: 'agent-a', ownerType: 'agent' as const, topicId: 'topic-a', agentId: 'agent-a' };
    const base = {
      consumerRevision: 1, messageId: 'terminal-tail', context, chunk: null,
      finishReason: null, error: null, blocks: null, timestamp: null, topicUpdatedAt: null,
    };
    await streamStore.processStreamEvent({
      ...base, type: 'aurora',
      aurora: {
        kind: 'snapshot', streamId: 1, content: 'stable prefix\nvisible tail',
        stableBlocks: [{ type: 'markdown', content: 'stable prefix', hash: 'prefix', nodes: [{
          type: 'paragraph', children: [{ type: 'text', value: 'stable prefix' }],
        }] }],
        tailBlock: { type: 'markdown', content: 'visible tail', hash: 'tail' },
        tailMode: 'ast',
        tailFrame: {
          streamId: 1, epoch: 1, revision: 1, frameSeq: 1, reset: true, mutations: [],
          snapshot: [{ type: 'paragraph', children: [{ type: 'text', value: 'visible tail' }] }],
        },
      },
    });
    await vi.waitFor(() => expect(streamStore.getActiveStreamMessage(
      'agent-a', 'agent', 'topic-a', 'terminal-tail',
    )?.tailFrame).toBeDefined());
    const message = streamStore.getActiveStreamMessage('agent-a', 'agent', 'topic-a', 'terminal-tail')!;
    const wrapper = mountStreamRenderer(message, pinia);
    const errorLog = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      await vi.waitFor(() => {
        expect(wrapper.text()).toContain('stable prefix');
        expect(wrapper.get('.vcp-ast-sandbox').text()).toContain('visible tail');
      });
      const originalSandbox = wrapper.get('.vcp-ast-sandbox').element;
      mockInvoke('process_message_content', () => failed
        ? Promise.reject(new Error('renderer unavailable'))
        : [{ type: 'markdown', content: 'stable prefix\nvisible tail', nodes: [{
            type: 'paragraph', children: [{ type: 'text', value: 'stable prefix\nvisible tail' }],
          }] }]);
      await streamStore.processStreamEvent({
        ...base, type: 'end', aurora: null, finishReason: 'completed', content: 'stable prefix\nvisible tail',
      });
      await vi.waitFor(() => expect(streamStore.isMessageActive('agent-a', 'agent', 'topic-a', 'terminal-tail')).toBe(false));
      await nextTick();
      expect(wrapper.text()).toContain('stable prefix');
      expect(wrapper.text().match(/visible tail/g)).toHaveLength(1);
      expect(wrapper.find('[data-strong-block="streaming"]').exists()).toBe(false);
      expect(streamStore.isConversationBusy('agent-a', 'agent', 'topic-a')).toBe(false);
      if (failed) {
        expect(wrapper.get('.vcp-ast-sandbox').element).toBe(originalSandbox);
      } else {
        expect(wrapper.find('.streaming-tail').exists()).toBe(false);
        expect(message.tailFrame).toBeUndefined();
        expect(message.tailSnapshot).toBeUndefined();
      }
    } finally {
      wrapper.unmount();
      streamStore.$dispose();
      errorLog.mockRestore();
    }
  });

  it('lets a new Aurora stream reset a lower frame sequence from the previous stream', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const sessionStore = useChatSessionStore();
    const streamStore = useChatStreamStore();
    sessionStore.setConversation({
      id: 'agent-a',
      type: 'agent',
      name: 'Agent A',
    } as any, 'topic-a');
    streamStore.addSessionStream('agent-a', 'agent', 'topic-a', 'stream-message');

    const oldNodes = [{
      type: 'paragraph' as const,
      children: [{ type: 'text' as const, value: 'old tail' }],
    }];
    const message = reactive<ChatMessage>({
      id: 'stream-message',
      role: 'assistant',
      timestamp: 1,
      agentId: 'agent-a',
      shell: {
        avatarColor: '#64748b',
        displayName: 'Agent A',
        isUser: false,
      },
      blocks: [],
      tailContent: 'old tail',
      tailBlock: {
        type: 'markdown',
        content: 'old tail',
        nodes: oldNodes,
        hash: 'old',
      },
      tailSnapshot: oldNodes,
      tailFrame: {
        streamId: 1,
        epoch: 1,
        revision: 100,
        frameSeq: 100,
        reset: true,
        snapshot: oldNodes,
        mutations: [],
      },
    });

    const wrapper = mount(MessageRenderer, {
      props: { message },
      global: {
        plugins: [pinia],
        directives: { longpress: {} },
        stubs: {
          VcpAvatar: markerStub('avatar'),
          ToolBlock: markerStub('tool'),
          ThoughtBlock: markerStub('thought'),
          HtmlPreviewBlock: markerStub('html-preview'),
          ToolSummaryBlock: markerStub('tool-summary'),
          DiaryBlock: markerStub('diary'),
          AttachmentPreview: markerStub('attachment'),
          MermaidFullScreenViewer: markerStub('mermaid-viewer'),
          ThinkingIndicator: markerStub('thinking'),
          StreamingTag: markerStub('streaming'),
        },
      },
    });
    await nextTick();
    await nextTick();
    expect(wrapper.get('.vcp-ast-sandbox').text()).toContain('old tail');

    const newNodes = [{
      type: 'paragraph' as const,
      children: [{ type: 'text' as const, value: 'new tail' }],
    }];
    message.tailContent = 'new tail';
    message.tailBlock = {
      type: 'markdown',
      content: 'new tail',
      nodes: newNodes,
      hash: 'new',
    };
    message.tailSnapshot = newNodes;
    message.tailFrame = {
      streamId: 2,
      epoch: 1,
      revision: 1,
      frameSeq: 1,
      mutations: [],
    };
    await nextTick();
    await nextTick();

    expect(wrapper.get('.vcp-ast-sandbox').text()).toContain('new tail');
    wrapper.unmount();
  });

  it('applies mutations that were coalesced behind a reset snapshot', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const sessionStore = useChatSessionStore();
    const streamStore = useChatStreamStore();
    sessionStore.setConversation({
      id: 'agent-a',
      type: 'agent',
      name: 'Agent A',
    } as any, 'topic-a');
    streamStore.addSessionStream('agent-a', 'agent', 'topic-a', 'reset-batch');

    const message = reactive<ChatMessage>({
      id: 'reset-batch',
      role: 'assistant',
      timestamp: 1,
      agentId: 'agent-a',
      shell: {
        avatarColor: '#64748b',
        displayName: 'Agent A',
        isUser: false,
      },
      blocks: [],
      tailContent: 'base!',
      tailBlock: {
        type: 'markdown',
        content: 'base!',
        hash: 'base-next',
        render_mode: 'ast',
      },
      tailFrame: {
        streamId: 3,
        epoch: 1,
        revision: 2,
        frameSeq: 2,
        reset: true,
        snapshot: [{
          type: 'paragraph',
          children: [{ type: 'text', value: 'base' }],
        }],
        mutations: [{ op: 'append', id: 't0.i0', chunk: '!' }],
      },
    });

    const wrapper = mount(MessageRenderer, {
      props: { message },
      global: {
        plugins: [pinia],
        directives: { longpress: {} },
        stubs: {
          VcpAvatar: markerStub('avatar'),
          ToolBlock: markerStub('tool'),
          ThoughtBlock: markerStub('thought'),
          HtmlPreviewBlock: markerStub('html-preview'),
          ToolSummaryBlock: markerStub('tool-summary'),
          DiaryBlock: markerStub('diary'),
          AttachmentPreview: markerStub('attachment'),
          MermaidFullScreenViewer: markerStub('mermaid-viewer'),
          ThinkingIndicator: markerStub('thinking'),
          StreamingTag: markerStub('streaming'),
        },
      },
    });
    await nextTick();
    await nextTick();
    expect(wrapper.get('.vcp-ast-sandbox').text()).toContain('base!');
    wrapper.unmount();
  });

  it('downgrades to the canonical text fallback after repeated snapshot failures', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const sessionStore = useChatSessionStore();
    const streamStore = useChatStreamStore();
    sessionStore.setConversation({
      id: 'agent-a',
      type: 'agent',
      name: 'Agent A',
    } as any, 'topic-a');
    const seeded = await seedRemountTail(streamStore, 'failed-recovery', 30);
    mockInvoke('rebuild_aurora_snapshot', () => Promise.reject(new Error('offline')));

    const wrapper = mount(MessageRenderer, {
      props: { message: seeded.message },
      global: {
        plugins: [pinia],
        directives: { longpress: {} },
        stubs: {
          VcpAvatar: markerStub('avatar'),
          ToolBlock: markerStub('tool'),
          ThoughtBlock: markerStub('thought'),
          HtmlPreviewBlock: markerStub('html-preview'),
          ToolSummaryBlock: markerStub('tool-summary'),
          DiaryBlock: markerStub('diary'),
          AttachmentPreview: markerStub('attachment'),
          MermaidFullScreenViewer: markerStub('mermaid-viewer'),
          ThinkingIndicator: markerStub('thinking'),
          StreamingTag: markerStub('streaming'),
        },
      },
    });

    await vi.waitFor(() => {
      expect(invokeMock.mock.calls.filter(
        ([command]) => command === 'rebuild_aurora_snapshot',
      )).toHaveLength(2);
      expect(wrapper.get('.streaming-tail').text()).toContain('abcde');
    });
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(invokeMock.mock.calls.filter(
      ([command]) => command === 'rebuild_aurora_snapshot',
    )).toHaveLength(2);
    wrapper.unmount();
  });

  it('renders an AST-less streaming tail as literal plaintext', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const sessionStore = useChatSessionStore();
    const streamStore = useChatStreamStore();
    sessionStore.setConversation({
      id: 'agent-a',
      type: 'agent',
      name: 'Agent A',
    } as any, 'topic-a');
    streamStore.addSessionStream('agent-a', 'agent', 'topic-a', 'plain-tail-message');

    const literalTail = '<div>unfinished\n<script>alert("x")</script>';
    const message = reactive<ChatMessage>({
      id: 'plain-tail-message',
      role: 'assistant',
      timestamp: 1,
      agentId: 'agent-a',
      shell: {
        avatarColor: '#64748b',
        displayName: 'Agent A',
        isUser: false,
      },
      blocks: [],
      tailContent: literalTail,
      tailBlock: {
        type: 'markdown',
        content: literalTail,
        hash: 'plain-tail',
      },
    });

    const wrapper = mount(MessageRenderer, {
      props: { message },
      global: {
        plugins: [pinia],
        directives: { longpress: {} },
        stubs: {
          VcpAvatar: markerStub('avatar'),
          ToolBlock: markerStub('tool'),
          ThoughtBlock: markerStub('thought'),
          HtmlPreviewBlock: markerStub('html-preview'),
          ToolSummaryBlock: markerStub('tool-summary'),
          DiaryBlock: markerStub('diary'),
          AttachmentPreview: markerStub('attachment'),
          MermaidFullScreenViewer: markerStub('mermaid-viewer'),
          ThinkingIndicator: markerStub('thinking'),
          StreamingTag: markerStub('streaming'),
        },
      },
    });
    await nextTick();

    const plaintext = wrapper.get('[data-tail-render-mode="plaintext"]');
    expect(plaintext.text()).toBe(literalTail);
    expect(plaintext.find('script').exists()).toBe(false);
    expect(wrapper.find('.vcp-ast-sandbox').exists()).toBe(false);
    wrapper.unmount();
  });

});

