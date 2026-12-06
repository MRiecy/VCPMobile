import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { effectScope, nextTick, type EffectScope } from 'vue';
import { useAutoUpdate } from '@/core/composables/useAutoUpdate';
import { useAppLifecycleStore } from '@/core/stores/appLifecycle';
import { useUpdateStore } from '@/core/stores/update';
import { emitTauriEvent, invokeMock, listenMock, mockInvoke } from '@/tests/mocks/tauri';
import { UPDATE_STATUS_EVENT, type UpdateStatus } from '@/core/types/update';

const platform = vi.hoisted(() => ({ android: true }));
vi.mock('@/core/utils/platform', () => ({
  get nativePlatform() { return platform.android ? 'android' : 'ios'; },
  get isAndroid() { return platform.android; },
  get isIOS() { return !platform.android; },
}));
vi.mock('@/core/stores/appLifecycle', async () => {
  const { defineStore } = await import('pinia');
  const { ref } = await import('vue');
  return { useAppLifecycleStore: defineStore('appLifecycle', () => ({ state: ref('BOOTING') })) };
});

const idle: UpdateStatus = {
  state: 'idle', info: null, downloaded: 0, total: null, error: null,
};
const available: UpdateStatus = {
  ...idle,
  state: 'available',
  info: {
    hasUpdate: true,
    currentVersion: '1.1.6',
    latestVersion: '1.2.0',
    releasePageUrl: 'https://github.com/MRiecy/VCPMobile/releases/tag/v1.2.0',
    releaseNotes: 'notes',
    apkSize: 100,
    apkSha256: 'a'.repeat(64),
  },
};
const checkCalls = () => invokeMock.mock.calls.filter(([command]) => command === 'check_for_update');

describe('automatic update scheduling with the shared preference', () => {
  let pinia: Pinia;
  let scope: EffectScope;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-10-18T00:00:00Z'));
    localStorage.clear();
    platform.android = true;
    pinia = createPinia();
    setActivePinia(pinia);
    scope = effectScope();
    mockInvoke('get_update_status', () => idle);
    mockInvoke('check_for_update', () => available);
  });

  afterEach(() => {
    scope.stop();
    disposePinia(pinia);
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  const ready = async () => {
    useAppLifecycleStore().state = 'READY';
    await nextTick();
  };

  it('waits until READY plus two seconds and checks at most once in the current session', async () => {
    scope.run(() => useAutoUpdate());
    await vi.advanceTimersByTimeAsync(5000);
    expect(checkCalls()).toHaveLength(0);
    await ready();
    await vi.advanceTimersByTimeAsync(1999);
    expect(checkCalls()).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(1);
    expect(checkCalls()).toHaveLength(1);
    expect(localStorage.getItem('vcp_last_update_check')).toBe(String(Date.now()));
    expect(useUpdateStore().isPromptOpen).toBe(true);

    useAppLifecycleStore().state = 'CONNECTING';
    await nextTick();
    await ready();
    await vi.advanceTimersByTimeAsync(2000);
    expect(checkCalls()).toHaveLength(1);
  });

  it.each([
    [23 * 60 * 60 * 1000, 0],
    [25 * 60 * 60 * 1000, 1],
  ])('preserves the cooldown when the last successful check was %i milliseconds ago', async (elapsed, count) => {
    localStorage.setItem('vcp_last_update_check', String(Date.now() - elapsed));
    scope.run(() => useAutoUpdate());
    await ready();
    await vi.advanceTimersByTimeAsync(2000);
    expect(checkCalls()).toHaveLength(count);
  });

  it('keeps skipped-version suppression independent from the automatic check preference', async () => {
    localStorage.setItem('vcp_update_skipped_version', '1.2.0');
    scope.run(() => useAutoUpdate());
    await ready();
    await vi.advanceTimersByTimeAsync(2000);
    expect(checkCalls()).toHaveLength(1);
    expect(useUpdateStore().isPromptOpen).toBe(false);
    expect(useUpdateStore().autoCheckEnabled).toBe(true);
  });

  it('does not consume the cooldown after a failed check', async () => {
    mockInvoke('check_for_update', async () => { throw new Error('network offline'); });
    vi.spyOn(console, 'error').mockImplementation(() => {});
    scope.run(() => useAutoUpdate());
    await ready();
    await vi.advanceTimersByTimeAsync(2000);
    expect(checkCalls()).toHaveLength(1);
    expect(localStorage.getItem('vcp_last_update_check')).toBeNull();
    expect(useUpdateStore().isPromptOpen).toBe(false);
  });

  it('never initializes the APK updater on iOS even with automatic checking enabled', async () => {
    platform.android = false;
    scope.run(() => useAutoUpdate());
    await ready();
    await vi.advanceTimersByTimeAsync(5000);
    expect(useUpdateStore().autoCheckEnabled).toBe(true);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(listenMock).not.toHaveBeenCalled();
  });
});

describe('update store', () => {
  let pinia: Pinia;
  const availableWithTotal: UpdateStatus = {
    ...available,
    info: { ...available.info!, apkSize: 100 * 1024 * 1024 },
    total: 100 * 1024 * 1024,
  };

  beforeEach(() => {
    localStorage.clear();
    platform.android = true;
    pinia = createPinia();
    setActivePinia(pinia);
  });

  afterEach(() => {
    disposePinia(pinia);
    vi.unstubAllGlobals();
  });

  it('init pulls the current snapshot once and then follows broadcast events', async () => {
    mockInvoke('get_update_status', () => idle);
    const store = useUpdateStore();

    await store.init();
    await store.init();
    expect(store.state).toBe('idle');
    expect(
      invokeMock.mock.calls.filter(([command]) => command === 'get_update_status'),
    ).toHaveLength(1);

    emitTauriEvent(UPDATE_STATUS_EVENT, {
      ...availableWithTotal,
      state: 'downloading',
      downloaded: 50 * 1024 * 1024,
    });
    expect(store.state).toBe('downloading');
    expect(store.progressPercent).toBe(50);
    expect(store.isBusy).toBe(true);
  });

  it('retries a failed subscription and stops consuming events when disposed', async () => {
    mockInvoke('get_update_status', () => idle);
    listenMock.mockRejectedValueOnce(new Error('listener unavailable'));
    const store = useUpdateStore();

    await expect(store.init()).rejects.toThrow('listener unavailable');
    await store.init();
    expect(listenMock).toHaveBeenCalledTimes(2);
    emitTauriEvent(UPDATE_STATUS_EVENT, availableWithTotal);
    expect(store.state).toBe('available');

    store.$dispose();
    emitTauriEvent(UPDATE_STATUS_EVENT, idle);
    expect(store.state).toBe('available');
  });

});
