import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { disposePinia, getActivePinia } from 'pinia';
import { defineComponent, nextTick } from 'vue';
import type { VueWrapper } from '@vue/test-utils';
import InputEnhancer from '@/features/chat/InputEnhancer.vue';
import { useAssistantStore } from '@/core/stores/assistant';
import { useChatSessionStore } from '@/core/stores/chatSessionStore';
import { invokeMock, mockInvoke } from '@/tests/mocks/tauri';
import { mountWithPinia } from '@/tests/utils/mount';

const ModelSelectorStub = defineComponent({
  name: 'ModelSelector',
  props: {
    modelValue: { type: Boolean, default: false },
    currentModel: { type: String, default: '' },
    title: { type: String, default: '' },
  },
  emits: ['update:modelValue', 'select'],
  template: `
    <div v-if="modelValue" class="model-selector-stub" :data-current="currentModel" :data-title="title">
      <button type="button" class="pick-new-model" @click="$emit('select', 'openai/gpt-5'); $emit('update:modelValue', false)">pick-new</button>
      <button type="button" class="pick-same-model" @click="$emit('select', currentModel); $emit('update:modelValue', false)">pick-same</button>
    </div>
  `,
});

let wrapper: VueWrapper;

async function settle() {
  await nextTick();
  await nextTick();
}

beforeEach(() => {
  vi.stubGlobal('ResizeObserver', class {
    observe() {}
    unobserve() {}
    disconnect() {}
  });
  wrapper = mountWithPinia(InputEnhancer, {
    attachTo: document.body,
    global: {
      directives: { longpress: {}, guide: {} },
      stubs: {
        GroupStopAllButton: true,
        GroupInviteBar: true,
        StagedAttachmentPreview: true,
        VcpAvatar: true,
        ModelSelector: ModelSelectorStub,
      },
    },
  });
});

afterEach(async () => {
  wrapper.unmount();
  await settle();
  const pinia = getActivePinia();
  if (pinia) disposePinia(pinia);
  vi.unstubAllGlobals();
});

describe('InputEnhancer model quick bar', () => {
  it('displays raw agent model with 25%-75% width bounds, hollow four-point star icon, and no pill border/background', async () => {
    const assistant = useAssistantStore();
    assistant.agents = [
      {
        id: 'agent-1',
        name: 'Nova',
        model: 'anthropic/claude-3.7-sonnet:thinking',
        avatarCalculatedColor: null,
      },
    ];
    useChatSessionStore().setConversation({ id: 'agent-1', type: 'agent', name: 'Nova' }, 'topic-1');
    await settle();

    const bar = wrapper.get('.model-quick-bar');
    const button = bar.get('button');
    expect(button.classes()).toContain('min-w-[25%]');
    expect(button.classes()).toContain('max-w-[75%]');
    expect(button.classes()).not.toContain('border');
    expect(button.classes().some((cls) => cls.startsWith('bg-'))).toBe(false);
    const starIcon = button.get('.model-star-icon');
    expect(starIcon.attributes('fill')).toBe('none');
    expect(button.get('.model-name-label').classes()).toContain('leading-normal');
    expect(button.get('.model-chevron-icon').classes()).toContain('ml-auto');
    expect(button.text()).toContain('anthropic/claude-3.7-sonnet:thinking');
    expect(button.attributes('aria-label')).toBe('切换助手模型');

    mockInvoke('update_agent_config', (args) => ({
      id: args?.agentId,
      name: 'Nova',
      systemPrompt: '',
      mobileSystemPrompt: '',
      model: (args?.updates as { model: string })?.model,
      temperature: 1,
      contextTokenLimit: 1000000,
      maxOutputTokens: 8192,
      streamOutput: true,
      useTemperature: true,
      voice: { enabled: false, mode: 'preset', voice: '', cloneSampleId: '', stream: false },
      avatarCalculatedColor: null,
      topics: [],
    }));

    await button.trigger('click');
    await settle();

    const selector = wrapper.get('.model-selector-stub');
    expect(selector.attributes('data-current')).toBe('anthropic/claude-3.7-sonnet:thinking');
    expect(selector.attributes('data-title')).toBe('切换助手模型');

    await selector.get('.pick-new-model').trigger('click');
    await settle();

    expect(invokeMock).toHaveBeenCalledWith('update_agent_config', {
      agentId: 'agent-1',
      updates: { model: 'openai/gpt-5' },
    });
    expect(assistant.agents[0].model).toBe('openai/gpt-5');
    expect(wrapper.get('.model-quick-bar button').text()).toContain('openai/gpt-5');
  });

  it('skips persistence when selecting the already-active model', async () => {
    const assistant = useAssistantStore();
    assistant.agents = [
      { id: 'agent-1', name: 'Nova', model: 'gemini-2.5-pro', avatarCalculatedColor: null },
    ];
    useChatSessionStore().setConversation({ id: 'agent-1', type: 'agent', name: 'Nova' }, 'topic-1');
    await settle();

    await wrapper.get('.model-quick-bar button').trigger('click');
    await settle();
    await wrapper.get('.model-selector-stub .pick-same-model').trigger('click');
    await settle();

    expect(invokeMock).not.toHaveBeenCalledWith('update_agent_config', expect.anything());
  });

  it('shows unified model chip for unified-model group and persists via update_group_config', async () => {
    const assistant = useAssistantStore();
    assistant.groups = [
      {
        id: 'group-1',
        name: '核心群',
        members: ['agent-1'],
        mode: 'jev',
        avatarCalculatedColor: null,
        useUnifiedModel: true,
        unifiedModel: 'google/gemini-2.5-pro',
      },
    ];
    useChatSessionStore().setConversation({ id: 'group-1', type: 'group', name: '核心群' }, 'topic-1');
    await settle();

    const button = wrapper.get('.model-quick-bar button');
    expect(button.text()).toContain('统一');
    expect(button.text()).toContain('google/gemini-2.5-pro');
    expect(button.attributes('aria-label')).toBe('切换群组统一模型');

    mockInvoke('update_group_config', (args) => ({
      id: args?.groupId,
      name: '核心群',
      members: ['agent-1'],
      mode: 'jev',
      chatMode: 'jev',
      useUnifiedModel: true,
      unifiedModel: (args?.updates as { unifiedModel: string })?.unifiedModel,
      avatarCalculatedColor: null,
    }));

    await button.trigger('click');
    await settle();
    await wrapper.get('.model-selector-stub .pick-new-model').trigger('click');
    await settle();

    expect(invokeMock).toHaveBeenCalledWith('update_group_config', {
      groupId: 'group-1',
      updates: { unifiedModel: 'openai/gpt-5' },
    });
    expect(assistant.groups[0].unifiedModel).toBe('openai/gpt-5');
    expect(wrapper.get('.model-quick-bar button').text()).toContain('openai/gpt-5');
  });

  it('hides model quick bar when group does not use unified model', async () => {
    const assistant = useAssistantStore();
    assistant.groups = [
      {
        id: 'group-2',
        name: '自由群',
        members: ['agent-1'],
        mode: 'invite_only',
        avatarCalculatedColor: null,
        useUnifiedModel: false,
        unifiedModel: 'google/gemini-2.5-pro',
      },
    ];
    useChatSessionStore().setConversation({ id: 'group-2', type: 'group', name: '自由群' }, 'topic-1');
    await settle();

    expect(wrapper.find('.model-quick-bar').exists()).toBe(false);
  });

  it('closes model selector on conversation switch to prevent writing to wrong entity', async () => {
    const assistant = useAssistantStore();
    assistant.agents = [
      { id: 'agent-1', name: 'Nova', model: 'model-a', avatarCalculatedColor: null },
      { id: 'agent-2', name: 'Luna', model: 'model-b', avatarCalculatedColor: null },
    ];
    const session = useChatSessionStore();
    session.setConversation({ id: 'agent-1', type: 'agent', name: 'Nova' }, 'topic-1');
    await settle();

    await wrapper.get('.model-quick-bar button').trigger('click');
    await settle();
    expect(wrapper.find('.model-selector-stub').exists()).toBe(true);

    session.setConversation({ id: 'agent-2', type: 'agent', name: 'Luna' }, 'topic-2');
    await settle();

    expect(wrapper.find('.model-selector-stub').exists()).toBe(false);
    expect(wrapper.get('.model-quick-bar button').text()).toContain('model-b');
    expect(invokeMock).not.toHaveBeenCalledWith('update_agent_config', expect.anything());
  });
});
