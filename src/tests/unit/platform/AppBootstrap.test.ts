import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { flushPromises } from '@vue/test-utils';
import { selectLatestLifecycleSnapshot, type LifecycleSnapshotDto } from '../../../core/types/lifecycle';
import { useAppLifecycleStore } from '../../../core/stores/appLifecycle';
import { useNotificationStore } from '../../../core/stores/notification';
import { useNotificationProcessor } from '../../../core/composables/useNotificationProcessor';
import { invokeMock, mockInvoke } from '../../mocks/tauri';

const testPlatform = vi.hoisted(() => ({ value: null as 'android' | 'ios' | null }));
vi.mock('../../../core/utils/platform', () => ({
  get nativePlatform() { return testPlatform.value; },
  get isAndroid() { return testPlatform.value === 'android'; },
  get isIOS() { return testPlatform.value === 'ios'; },
}));

vi.mock('../../../core/stores/assistant', () => ({
  useAssistantStore: () => ({ fetchAgentsAndGroups: async () => {} }),
}));
vi.mock('../../../core/stores/settings', () => ({
  useSettingsStore: () => ({ fetchSettings: async () => {} }),
}));
vi.mock('../../../core/stores/theme', () => ({
  useThemeStore: () => ({ initTheme: async () => {} }),
}));
vi.mock('../../../core/stores/chatSessionStore', () => ({
  useChatSessionStore: () => ({
    currentSelectedItem: null,
    currentTopicId: null,
    reconcileCurrentConversation: () => {},
    restoreFocus: async () => {},
  }),
}));
vi.mock('../../../core/stores/chatHistoryStore', () => ({
  useChatHistoryStore: () => ({ preloadHistory: async () => {} }),
}));
vi.mock('../../../core/stores/topicListManager', () => ({
  useTopicStore: () => ({ loadTopicList: async () => {} }),
}));
vi.mock('../../../core/stores/avatar', () => ({
  useAvatarStore: () => ({ preloadMetadata: async () => {} }),
}));
vi.mock('../../../core/utils/bootTrace', () => ({
  bootMark: () => {},
  reportBootTrace: async () => {},
  trackBootStage: (_name: string, promise: Promise<unknown>) => promise,
}));

describe('platform-aware bootstrap', () => {
  let pinia: Pinia;

  beforeEach(() => {
    testPlatform.value = null;
    localStorage.clear();
    pinia = createPinia();
    setActivePinia(pinia);
    mockInvoke('allocate_voice_document', () => '42');
    mockInvoke('get_system_snapshot', () => ({
      lifecycle: null,
      core: 'ready',
      message: 'ready',
      log: 'connected',
      logConfigurationError: null,
      sync: 'disconnected',
      databaseRecovery: null,
      backgroundServiceFailures: [],
    }));
  });

  afterEach(() => {
    disposePinia(pinia);
    vi.useRealTimers();
  });

  it.each([
    ['ready', 'initializing'],
    ['error', 'optimizing'],
  ] as const)('preserves core %s when an earlier %s snapshot arrives during bootstrap', async (terminal, stale) => {
    let releaseSnapshot!: () => void;
    mockInvoke('get_system_snapshot', () => new Promise(resolve => {
      releaseSnapshot = () => resolve({
        core: stale, message: stale, log: 'connected', sync: 'disconnected',
        lifecycle: null, databaseRecovery: null, backgroundServiceFailures: [],
      });
    }));
    mockInvoke('get_last_error', () => 'database unavailable');
    const lifecycle = useAppLifecycleStore();
    const boot = lifecycle.bootstrap();
    await flushPromises();
    useNotificationProcessor().processPayload({ type: 'vcp-core-status', status: terminal, message: terminal });
    releaseSnapshot();

    if (terminal === 'ready') {
      await boot;
      expect(lifecycle.state).toBe('READY');
    } else {
      await expect(boot).rejects.toThrow('database unavailable');
      expect(lifecycle.state).toBe('ERROR');
    }
    expect(useNotificationStore().vcpCoreStatus.status).toBe(terminal);
    expect(useNotificationStore().vcpStatus.status).toBe('connected');
  });

  it('starts voice document admission without blocking READY on physical release', async () => {
    let release!: () => void;
    mockInvoke('connect_voice_document', () => new Promise<void>(resolve => { release = resolve; }));
    const lifecycle = useAppLifecycleStore();
    const boot = lifecycle.bootstrap();
    await flushPromises();
    expect(lifecycle.state).toBe('READY');
    expect(invokeMock).toHaveBeenCalledWith('connect_voice_document', { documentId: '42' });
    release();
    await boot;
    expect(lifecycle.state).toBe('READY');
    await lifecycle.hydrateSystemStatus();
    await lifecycle.bootstrap(true);
    expect(invokeMock.mock.calls.filter(([command]) => command === 'connect_voice_document')).toHaveLength(1);
    expect(invokeMock.mock.calls.some(([command]) => command === 'connect_tts_document')).toBe(false);
  });

  it('keeps a live VCPLog status delivered while a foreground snapshot was in flight', async () => {
    let finish!: () => void;
    mockInvoke('get_system_snapshot', () => new Promise(resolve => {
      finish = () => resolve({
        core: 'ready', log: 'closed', lifecycle: null, backgroundServiceFailures: [],
      });
    }));
    const read = useAppLifecycleStore().hydrateSystemStatus();
    useNotificationProcessor().processPayload({ type: 'vcp-log-status', status: 'connected', source: 'VCPLog' });
    finish();
    await read;
    expect(useNotificationStore().vcpStatus.status).toBe('connected');
  });

  it('gates iOS bootstrap until notification authorization is granted, ignoring legacy dismissal', async () => {
    testPlatform.value = 'ios';
    localStorage.setItem('vcp_ios_notification_intro_v1', 'seen');
    mockInvoke('plugin:vcp-mobile|get_notification_permission', () => ({ authorization: 'denied' }));
    const lifecycle = useAppLifecycleStore();
    await lifecycle.bootstrap();
    expect(lifecycle.state).toBe('PERMISSIONS');
    await lifecycle.continueFromPermissionGuide();
    expect(lifecycle.state).toBe('PERMISSIONS');
    expect(invokeMock).not.toHaveBeenCalledWith('get_system_snapshot');

    mockInvoke('plugin:vcp-mobile|get_notification_permission', () => ({ authorization: 'authorized' }));
    await lifecycle.continueFromPermissionGuide();
    expect(lifecycle.state).toBe('READY');
  });

  it('blocks Android startup while a required permission is denied and continues once granted', async () => {
    testPlatform.value = 'android';
    const permissions = { notification: null, battery: null, backgroundAllowed: null, notificationListener: null };
    mockInvoke('plugin:vcp-mobile|check_all_permissions', () => ({ ...permissions, notification: false }));
    const lifecycle = useAppLifecycleStore();

    await lifecycle.bootstrap();
    expect(lifecycle.state).toBe('PERMISSIONS');
    await lifecycle.continueFromPermissionGuide();
    expect(lifecycle.state).toBe('PERMISSIONS');

    mockInvoke('plugin:vcp-mobile|check_all_permissions', () => ({ ...permissions, notification: true }));
    await lifecycle.continueFromPermissionGuide();
    expect(lifecycle.state).toBe('READY');
  });

  it('retains the Android foreground fallback with an explicit warning when its permission query fails', async () => {
    testPlatform.value = 'android';
    mockInvoke('plugin:vcp-mobile|check_all_permissions', async () => { throw new Error('permission query failed'); });

    await useAppLifecycleStore().bootstrap();

    expect(useAppLifecycleStore().state).toBe('READY');
    expect(useNotificationStore().historyList.some((item) => item.id === 'startup_permission_check_failed')).toBe(true);
  });

  it('does not roll back a live background event when an older lifecycle snapshot finishes later', () => {
    const active: LifecycleSnapshotDto = {
      phase: 'active', nativeSequence: 0, snapshot: true, transitionEpoch: 1,
    };
    const background: LifecycleSnapshotDto = {
      phase: 'background', nativeSequence: 1, snapshot: false, transitionEpoch: 2,
    };
    let current = selectLatestLifecycleSnapshot(null, active);
    current = selectLatestLifecycleSnapshot(current, background);
    expect(selectLatestLifecycleSnapshot(current, active)).toBe(background);
    expect(selectLatestLifecycleSnapshot(current, { ...background, snapshot: true })).toBe(background);
    expect(selectLatestLifecycleSnapshot(current, null)).toBe(background);
  });
});
