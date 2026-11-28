import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { nextTick } from 'vue';
import { createPinia, setActivePinia } from 'pinia';
import { mount, type VueWrapper } from '@vue/test-utils';
import RightSidebar from '@/components/layout/RightSidebar.vue';
import { useDeveloperSettingsStore } from '@/features/settings/developer/store';

vi.mock('@/core/composables/useNotificationProcessor', () => ({
  useNotificationProcessor: () => ({ processPayload: vi.fn() }),
}));
vi.mock('@/core/composables/useSidebarSwipe', () => ({
  useSidebarSwipe: vi.fn(),
}));
vi.mock('@/core/utils/platform', () => ({
  isAndroid: false,
}));

describe('RightSidebar debug notifications button', () => {
  let wrapper: VueWrapper | null = null;

  beforeEach(() => {
    const storage = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      getItem: vi.fn((key: string) => storage.get(key) ?? null),
      setItem: vi.fn((key: string, value: string) => {
        storage.set(key, value);
      }),
      clear: vi.fn(() => storage.clear()),
    });
    setActivePinia(createPinia());
  });

  afterEach(() => {
    wrapper?.unmount();
    wrapper = null;
    vi.unstubAllGlobals();
  });

  it('shows the debug button only when developer mode is enabled', async () => {
    wrapper = mount(RightSidebar, {
      props: { isOpen: false },
      global: {
        stubs: {
          NotificationStatusBar: true,
          NotificationList: true,
        },
      },
    });

    const developer = useDeveloperSettingsStore();
    expect(developer.enabled).toBe(false);
    expect(wrapper.find('button[title="Push debug notifications"]').exists()).toBe(false);

    developer.setEnabled(true);
    await nextTick();
    expect(wrapper.find('button[title="Push debug notifications"]').exists()).toBe(true);

    developer.setEnabled(false);
    await nextTick();
    expect(wrapper.find('button[title="Push debug notifications"]').exists()).toBe(false);
  });
});
