import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { disposePinia, getActivePinia } from 'pinia';
import { nextTick } from 'vue';
import type { VueWrapper } from '@vue/test-utils';
import ModelSelector from '@/components/ModelSelector.vue';
import { useModelStore, type ModelInfo } from '@/core/stores/modelStore';
import { mockInvoke } from '@/tests/mocks/tauri';
import { mountWithPinia } from '@/tests/utils/mount';

function createModels(count: number): ModelInfo[] {
  const owners = ['openai', 'anthropic', 'google', 'deepseek'];
  return Array.from({ length: count }, (_, i) => ({
    id: `${owners[i % owners.length]}/model-${String(i).padStart(3, '0')}`,
    object: 'model',
    created: 1700000000 + i,
    owned_by: owners[i % owners.length],
  }));
}

let wrapper: VueWrapper | null = null;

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
  mockInvoke('get_cached_models', () => []);
  mockInvoke('refresh_models', () => []);
  mockInvoke('get_hot_models', () => []);
  mockInvoke('get_favorite_models', () => []);
  mockInvoke('stop_all_model_tests', () => undefined);
});

afterEach(async () => {
  wrapper?.unmount();
  wrapper = null;
  await settle();
  const pinia = getActivePinia();
  if (pinia) disposePinia(pinia);
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('ModelSelector', () => {
  it('renders only a virtualized window of items for large model lists', async () => {
    const models = createModels(200);
    wrapper = mountWithPinia(
      ModelSelector,
      {
        props: { modelValue: false, currentModel: models[0].id },
        global: { stubs: { Teleport: true } },
      },
      () => {
        const store = useModelStore();
        store.models = models;
        store.lastRefreshed = Date.now();
      },
    );

    await wrapper.setProps({ modelValue: true });
    await settle();

    const rows = wrapper.findAll('[role="dialog"] .cursor-pointer');
    expect(rows.length).toBeGreaterThan(0);
    expect(rows.length).toBeLessThan(35);
    expect(wrapper.text()).toContain('共 200 个可用模型');
  });

  it('filters models by search query and tag, and resets scrollTop', async () => {
    const models = createModels(60);
    wrapper = mountWithPinia(
      ModelSelector,
      {
        props: { modelValue: true },
        global: { stubs: { Teleport: true } },
      },
      () => {
        const store = useModelStore();
        store.models = models;
        store.favorites = [models[1].id];
        store.hotModels = [models[2].id];
        store.lastRefreshed = Date.now();
      },
    );
    await settle();

    const scroller = wrapper.get('.vcp-scrollable').element as HTMLElement;
    scroller.scrollTop = 280;
    await wrapper.get('.vcp-scrollable').trigger('scroll');

    const anthropicBtn = wrapper
      .findAll('button')
      .find((b) => b.text().trim() === 'anthropic');
    expect(anthropicBtn).toBeDefined();
    await anthropicBtn!.trigger('click');
    await settle();

    expect(scroller.scrollTop).toBe(0);
    const visibleText = wrapper.get('.vcp-scrollable').text();
    expect(visibleText).toContain('anthropic/');
    expect(visibleText).not.toContain('openai/');

    const favBtn = wrapper.findAll('button').find((b) => b.text().trim() === '收藏');
    await favBtn!.trigger('click');
    await settle();
    expect(wrapper.get('.vcp-scrollable').text()).toContain(models[1].id);

    const allBtn = wrapper.findAll('button').find((b) => b.text().trim() === '全部');
    await allBtn!.trigger('click');
    const searchInput = wrapper.get('input[type="text"]');
    scroller.scrollTop = 200;
    await searchInput.setValue('model-042');
    await settle();

    expect(scroller.scrollTop).toBe(0);
    expect(wrapper.findAll('[role="dialog"] .cursor-pointer')).toHaveLength(1);
    expect(wrapper.get('.vcp-scrollable').text()).toContain('model-042');
  });

  it('emits select and update:modelValue(false) when clicking a model row', async () => {
    const models = createModels(5);
    wrapper = mountWithPinia(
      ModelSelector,
      {
        props: { modelValue: true },
        global: { stubs: { Teleport: true } },
      },
      () => {
        const store = useModelStore();
        store.models = models;
        store.lastRefreshed = Date.now();
      },
    );
    await settle();

    const rows = wrapper.findAll('[role="dialog"] .cursor-pointer');
    const sortedSecondId = useModelStore().sortedModels[1].id;
    await rows[1].trigger('click');

    expect(wrapper.emitted('select')).toEqual([[sortedSecondId]]);
    expect(wrapper.emitted('update:modelValue')).toEqual([[false]]);
  });

  it('uses silent sync when opening with stale cache and force sync on manual refresh click', async () => {
    const models = createModels(10);
    let fetchSpy: ReturnType<typeof vi.spyOn> | null = null;

    wrapper = mountWithPinia(
      ModelSelector,
      {
        props: { modelValue: false },
        global: { stubs: { Teleport: true } },
      },
      () => {
        const store = useModelStore();
        store.models = models;
        store.lastRefreshed = Date.now() - 1000 * 60 * 10; // 10 minutes ago
        fetchSpy = vi.spyOn(store, 'fetchModels').mockResolvedValue(undefined);
      },
    );

    await wrapper.setProps({ modelValue: true });
    await settle();

    expect(fetchSpy).toHaveBeenCalledTimes(1);
    expect(fetchSpy).toHaveBeenCalledWith(false);

    const refreshBtn = wrapper.get('button[aria-label="同步模型列表"]');
    await refreshBtn.trigger('click');

    expect(fetchSpy).toHaveBeenCalledTimes(2);
    expect(fetchSpy).toHaveBeenLastCalledWith(true);
  });

  it('preserves modelStore.models reference when refresh returns identical models', async () => {
    const models = createModels(12);
    const cloned = models.map((m) => ({ ...m }));
    mockInvoke('refresh_models', () => cloned);

    wrapper = mountWithPinia(
      ModelSelector,
      {
        props: { modelValue: false },
        global: { stubs: { Teleport: true } },
      },
      () => {
        const store = useModelStore();
        store.models = models;
      },
    );

    const store = useModelStore();
    const initialRef = store.models;
    await store.fetchModels(true);

    expect(store.models).toBe(initialRef);
  });
});
