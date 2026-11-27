import { describe, expect, it } from 'vitest';
import { nextTick, reactive } from 'vue';
import { mount } from '@vue/test-utils';
import { createPinia, setActivePinia } from 'pinia';
import type { ChatMessage, ContentBlock } from '@/core/types/chat';
import { extractRequestSummary, extractResultMeta, normalizeToolStatus, shouldExpandByDefault } from '@/features/chat/tool-presentation/metadata';
import { projectBubbleBlocks } from '@/features/chat/tool-presentation/projector';
import { useChatPreferencesStore } from '@/features/chat/preferences/store';
import { useChatSessionStore } from '@/core/stores/chatSessionStore';
import { useChatStreamStore } from '@/core/stores/chatStreamStore';
import MessageRenderer from '@/features/chat/MessageRenderer.vue';

describe('tool presentation metadata and projector', () => {
  it('normalizes statuses and parses batch request summaries', () => {
    expect(normalizeToolStatus('✅ 成功')).toBe('success');
    expect(normalizeToolStatus('❌ failed')).toBe('failed');
    expect(normalizeToolStatus('PendingApproval')).toBe('waiting');
    expect(normalizeToolStatus('in_progress')).toBe('running');
    expect(normalizeToolStatus('cancelled')).toBe('stopped');

    const req: ContentBlock = {
      type: 'tool-use',
      tool_name: 'GitSearch',
      content: [
        'tool_name:「始」GitSearch「末」,',
        'command1:「始」repo_get「末」,',
        'path1:「始」README.md「末」,',
        'command2:「始」issue_list「末」,',
        'path2:「始」docs/api.md「末」',
      ].join('\n'),
    };
    const meta = extractRequestSummary(req);
    expect(meta.batchCount).toBe(2);
    expect(meta.action).toContain('2 项');
    expect(meta.kind).toBe('read');

    const imgRes: ContentBlock = {
      type: 'tool-result',
      tool_name: 'Flux',
      status: '成功',
      details: [{ key: '可访问URL', value: 'https://example.com/out.png' }],
      footer: '',
    };
    expect(extractResultMeta(imgRes).hasRichMedia).toBe(true);
    expect(shouldExpandByDefault('attention', 'success', false)).toBe(false);
    expect(shouldExpandByDefault('attention', 'success', true)).toBe(true);
    expect(shouldExpandByDefault('attention', 'failed', false)).toBe(true);
    expect(shouldExpandByDefault('none', 'failed', true)).toBe(false);
    expect(shouldExpandByDefault('all', 'success', false)).toBe(true);
  });

  it('hides only result-wrapper role dividers while preserving true role dividers', () => {
    const blocks: ContentBlock[] = [
      { type: 'role-divider', role: 'user', is_end: false },
      { type: 'tool-result', tool_name: 'ReadFile', status: '成功', details: [{ key: '返回内容', value: 'ok' }], footer: '' },
      { type: 'role-divider', role: 'user', is_end: true },
      { type: 'role-divider', role: 'system', is_end: false },
      { type: 'markdown', content: '真正系统插播' },
      { type: 'role-divider', role: 'system', is_end: true },
    ];
    const projected = projectBubbleBlocks(blocks, {
      style: 'inline',
      isStreaming: false,
      getBlockKey: (_, index) => `b-${index}`,
    });
    expect(projected.map((item) => item.kind)).toEqual(['tool-call', 'block', 'block', 'block']);
  });

  it('merges adjacent request+result and groups read/search families in inline mode', () => {
    const blocks: ContentBlock[] = [
      { type: 'tool-use', tool_name: 'FileTool', content: 'command:「始」ReadFile「末」\npath:「始」a.ts「末」' },
      { type: 'tool-result', tool_name: 'FileTool', status: '成功', details: [{ key: '返回内容', value: 'a' }], footer: '' },
      { type: 'tool-use', tool_name: 'SearchTool', content: 'command:「始」SearchProjects「末」\nquery:「始」foo「末」' },
      { type: 'tool-result', tool_name: 'SearchTool', status: '成功', details: [{ key: '返回内容', value: 'b' }], footer: '' },
    ];
    const projected = projectBubbleBlocks(blocks, {
      style: 'inline',
      isStreaming: false,
      getBlockKey: (_, index) => `b-${index}`,
    });
    expect(projected).toHaveLength(1);
    expect(projected[0]).toMatchObject({
      kind: 'tool-group',
      variant: 'inline-family',
      title: '查阅',
      stats: '1 个文件，1 次搜索',
    });
  });

  it('folds entire tool process into one turn group after stream ends in process mode', () => {
    const blocks: ContentBlock[] = [
      { type: 'tool-use', tool_name: 'FileTool', content: 'command:「始」ReadFile「末」\npath:「始」a.ts「末」' },
      { type: 'tool-result', tool_name: 'FileTool', status: '成功', details: [{ key: '返回内容', value: 'a' }], footer: '' },
      { type: 'markdown', content: '中间过渡说明' },
      { type: 'tool-use', tool_name: 'Shell', content: 'command:「始」ExecutePowerShell「末」\npowershell:「始」echo 1「末」' },
      { type: 'tool-result', tool_name: 'Shell', status: '失败', details: [{ key: '返回内容', value: 'err' }], footer: '' },
      { type: 'markdown', content: '最终回答' },
    ];
    const streaming = projectBubbleBlocks(blocks, {
      style: 'process',
      isStreaming: true,
      getBlockKey: (_, index) => `b-${index}`,
    });
    expect(streaming.some((item) => item.kind === 'tool-group')).toBe(false);

    const settled = projectBubbleBlocks(blocks, {
      style: 'process',
      isStreaming: false,
      getBlockKey: (_, index) => `b-${index}`,
    });
    expect(settled).toHaveLength(2);
    expect(settled[0]).toMatchObject({
      kind: 'tool-group',
      variant: 'turn',
      title: '已处理 · 2 次工具调用',
      stats: '1 个失败',
    });
    expect(settled[1]).toMatchObject({ kind: 'block' });
  });

  it('mounts and unmounts verb shimmer strictly with streaming pending state in inline mode', async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    useChatSessionStore().setConversation({ id: 'agent-a', type: 'agent' }, 'topic-a');
    const stream = useChatStreamStore();
    stream.addSessionStream('agent-a', 'agent', 'topic-a', 'shimmer-msg');
    const prefs = useChatPreferencesStore();
    prefs.setToolPresentation('inline');

    const message = reactive<ChatMessage>({
      id: 'shimmer-msg',
      role: 'assistant',
      timestamp: 1,
      shell: { avatarColor: '#64748b', displayName: 'Agent', isUser: false },
      blocks: [
        { type: 'tool-use', tool_name: 'FileTool', content: 'command:「始」ReadFile「末」\npath:「始」a.ts「末」', hash: 1 },
      ],
    });
    const wrapper = mount(MessageRenderer, {
      props: { message },
      global: { plugins: [pinia], directives: { longpress: {} }, stubs: { VcpAvatar: true } },
    });

    expect(wrapper.find('.vcp-tool-verb-shimmer').exists()).toBe(true);
    message.blocks = [
      { type: 'tool-use', tool_name: 'FileTool', content: 'command:「始」ReadFile「末」\npath:「始」a.ts「末」', hash: 1 },
      { type: 'tool-result', tool_name: 'FileTool', status: '成功', details: [{ key: '返回内容', value: 'ok' }], footer: '', hash: 2 },
    ];
    await nextTick();
    expect(wrapper.find('.vcp-tool-verb-shimmer').exists()).toBe(false);
    wrapper.unmount();
  });
});
