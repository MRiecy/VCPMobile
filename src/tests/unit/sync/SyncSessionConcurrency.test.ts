import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useSyncSessionStore } from "@/core/stores/syncSession";
import { useOverlayStore } from "@/core/stores/overlay";
import {
  emitTauriEvent,
  invokeMock,
  listenMock,
  mockInvoke,
} from "@/tests/mocks/tauri";

const testPlatform = vi.hoisted(() => ({ value: 'android' as 'android' | 'ios' }));
vi.mock("@/core/utils/platform", () => ({
  get nativePlatform() { return testPlatform.value; },
  get isAndroid() { return testPlatform.value === 'android'; },
  get isIOS() { return testPlatform.value === 'ios'; },
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function syncError(
  code: string,
  message = "同步未完成",
  failedTopicIds: string[] = [],
  logFile: string | null = "20260813_120000_000_1_sync.log",
) {
  return {
    code,
    category: "data",
    origin: "desktop_plugin",
    stage: "messages",
    retryAction: "manual",
    message,
    guidance: "可重试一次；若仍失败，请保留最新同步日志。",
    failedTopicIds,
    logFile,
  };
}

describe("sync session ownership", () => {
  beforeEach(() => {
    testPlatform.value = 'android';
    const pinia = createPinia();
    setActivePinia(pinia);
    mockInvoke("stop_sync", () => undefined);
    mockInvoke("plugin:vcp-mobile|get_battery_status", () => ({
      level: 80,
      isPowerSaveMode: false,
    }));
    mockInvoke("start_manual_sync", () => 1);
    mockInvoke("list_sync_log_files", () => []);
    mockInvoke("get_assistants_snapshot", () => ({
      agents: [],
      groups: [],
      unreadCounts: {},
    }));
    mockInvoke("batch_get_avatars", () => []);
  });

  it.each([
    { platform: 'android', level: 20, isPowerSaveMode: false, code: 'BATTERY_TOO_LOW' },
    { platform: 'ios', level: null, isPowerSaveMode: true, code: 'POWER_SAVE_MODE' },
  ] as const)("uses observed battery state on $platform ($code)", async ({ platform, level, isPowerSaveMode, code }) => {
    testPlatform.value = platform;
    mockInvoke('plugin:vcp-mobile|get_battery_status', () => ({ level, isPowerSaveMode }));
    const store = useSyncSessionStore();
    store.open();
    await store.startSync();
    expect(store.terminalError?.code).toBe(code);
    expect(invokeMock.mock.calls.some(([command]) => command === 'start_manual_sync')).toBe(false);
    await store.close();
  });

  it("unlistens registrations that resolve after the panel closes", async () => {
    const registrations = Array.from({ length: 5 }, () =>
      deferred<() => void>(),
    );
    const unlisteners = registrations.map(() => vi.fn());
    registrations.forEach((registration) => {
      listenMock.mockImplementationOnce(() => registration.promise);
    });

    const store = useSyncSessionStore();
    store.open();
    const closing = store.close();
    registrations.forEach((registration, index) => {
      registration.resolve(unlisteners[index]);
    });

    await closing;
    await Promise.all(
      registrations.map((registration) => registration.promise),
    );
    await Promise.resolve();
    unlisteners.forEach((unlisten) => expect(unlisten).toHaveBeenCalledOnce());
  });

  it("waits for an older close receipt before starting from a reopened panel", async () => {
    let nextSession = 0;
    mockInvoke('start_manual_sync', () => ++nextSession);
    const stop = deferred<void>();
    mockInvoke('stop_sync', () => stop.promise);
    const store = useSyncSessionStore();
    store.open();
    await store.startSync();
    emitTauriEvent('vcp-sync-status', { sessionId: 1, status: 'error', error: syncError('END') });

    const closing = store.close();
    store.open();
    const restarting = store.startSync();
    await Promise.resolve();
    expect(nextSession).toBe(1);
    expect(invokeMock.mock.calls.filter(([command]) => command === 'stop_sync')).toHaveLength(1);
    stop.resolve();
    await Promise.all([closing, restarting]);

    expect(nextSession).toBe(2);
    expect(store.activeSessionId).toBe(2);
  });

  it("retains the reload requirement across STOP_PENDING and consumes it only after real shutdown", async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    let nextSession = 0;
    let drainFinished = false;
    let reloads = 0;
    mockInvoke('start_manual_sync', () => ++nextSession);
    mockInvoke('get_assistants_snapshot', () => {
      reloads += 1;
      return { agents: [], groups: [], unreadCounts: {} };
    });
    mockInvoke('stop_sync', async () => {
      if (!drainFinished) throw `SYNC_ERROR:${JSON.stringify({
        ...syncError('SYNC_STOP_PENDING', '同步仍在收尾'),
        origin: 'mobile_sync', stage: 'shutdown', category: 'storage',
      })}`;
    });
    const store = useSyncSessionStore();
    store.open();
    await store.startSync();
    emitTauriEvent('vcp-sync-status', { sessionId: 1, status: 'open' });
    emitTauriEvent('vcp-sync-status', { sessionId: 1, status: 'error', error: syncError('END') });
    await store.close();
    expect(store.needsReload).toBe(true);
    expect(reloads).toBe(0);

    store.open();
    await store.startSync();
    expect(store.terminalError?.code).toBe('SYNC_STOP_PENDING');
    expect(nextSession).toBe(1);
    expect(reloads).toBe(0);
    drainFinished = true;
    await store.retrySync();

    expect(store.needsReload).toBe(false);
    expect(reloads).toBe(1);
    expect(nextSession).toBe(2);
  });

  it("rejects sessionless events while battery detection is pending", async () => {
    const battery = deferred<{ level: number; isPowerSaveMode: boolean }>();
    mockInvoke("plugin:vcp-mobile|get_battery_status", () => battery.promise);
    mockInvoke("start_manual_sync", () => 7);

    const store = useSyncSessionStore();
    store.open();
    const starting = store.startSync();
    await vi.waitFor(() =>
      expect(
        invokeMock.mock.calls.some(
          ([command]) => command === "plugin:vcp-mobile|get_battery_status",
        ),
      ).toBe(true),
    );
    expect(
      invokeMock.mock.calls.some(
        ([command]) => command === "start_manual_sync",
      ),
    ).toBe(false);

    emitTauriEvent("vcp-sync-status", { status: "error" });
    expect(store.status).toBe("connecting");
    expect(store.canDismiss).toBe(false);
    battery.resolve({ level: 80, isPowerSaveMode: false });
    await starting;

    expect(
      invokeMock.mock.calls.some(
        ([command]) => command === "start_manual_sync",
      ),
    ).toBe(true);
    emitTauriEvent("vcp-sync-status", {
      sessionId: 7,
      status: "error",
      error: syncError("CURRENT"),
    });
    expect(store.canDismiss).toBe(true);
    await store.close();
  });

  it("keeps a connected sync page mounted when system back is pressed", async () => {
    const overlay = useOverlayStore();
    const store = useSyncSessionStore();
    overlay.openSyncSession();

    await vi.waitFor(() => expect(listenMock).toHaveBeenCalledTimes(5));
    const statusRegistration = listenMock.mock.calls.find(
      ([eventName]) => eventName === "vcp-sync-status",
    );
    expect(statusRegistration).toBeTruthy();
    store.activeSessionId = 11;
    statusRegistration?.[1]({ payload: { sessionId: 10, status: "open" } });
    expect(store.status).toBe("idle");
    statusRegistration?.[1]({ payload: { sessionId: 11, status: "open" } });
    expect(store.canDismiss).toBe(false);

    window.dispatchEvent(new PopStateEvent("popstate", { state: { vcpMain: true } }));

    expect(store.isOpen).toBe(true);
    expect(overlay.isSyncSessionOpen).toBe(true);
    expect(
      invokeMock.mock.calls.some(([command]) => command === "stop_sync"),
    ).toBe(false);

    statusRegistration?.[1]({
      payload: {
        sessionId: 11,
        status: "error",
        error: syncError("TEST"),
      },
    });
    await overlay.closeSyncSession();
  });

  it("buffers transfer snapshots until the start receipt identifies the owning session", async () => {
    const pendingStart = deferred<number>();
    mockInvoke("start_manual_sync", () => pendingStart.promise);
    const store = useSyncSessionStore();
    store.open();
    const starting = store.startSync();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("start_manual_sync"));

    const transfer = { uploadedBytes: 500, downloadedBytes: 1_500, activeDurationMs: 250.5 };
    emitTauriEvent("vcp-sync-transfer", { sessionId: 70, ...transfer, uploadedBytes: 9_000 });
    emitTauriEvent("vcp-sync-transfer", { sessionId: 71, ...transfer });
    emitTauriEvent("vcp-sync-transfer", transfer);
    expect(store.transfer).toBeNull();

    pendingStart.resolve(71);
    await starting;
    expect(store.transfer).toEqual(transfer);
    emitTauriEvent("vcp-sync-transfer", { sessionId: 70, ...transfer, uploadedBytes: 10_000 });
    expect(store.transfer).toEqual(transfer);
  });

  it("rejects malformed and regressing transfer snapshots without losing the last reading", () => {
    const store = useSyncSessionStore();
    store.open();
    store.activeSessionId = 72;
    const transfer = { uploadedBytes: 100, downloadedBytes: 900, activeDurationMs: 100.5 };
    emitTauriEvent("vcp-sync-transfer", { sessionId: 72, ...transfer });

    for (const patch of [
      { uploadedBytes: -1 },
      { uploadedBytes: Number.MAX_SAFE_INTEGER + 1 },
      { uploadedBytes: 100.1 },
      { downloadedBytes: "900" },
      { downloadedBytes: Number.NaN },
      { activeDurationMs: Number.POSITIVE_INFINITY },
      { activeDurationMs: -1 },
      { uploadedBytes: 99 },
      { downloadedBytes: 899 },
      { activeDurationMs: 100.4 },
    ]) {
      emitTauriEvent("vcp-sync-transfer", { sessionId: 72, ...transfer, ...patch });
      expect(store.transfer).toEqual(transfer);
    }
  });

  it("keeps error terminal when a late completion event arrives", () => {
    const store = useSyncSessionStore();
    store.open();
    store.activeSessionId = 41;

    emitTauriEvent("vcp-sync-status", {
      sessionId: 41,
      status: "error",
      error: syncError("DESKTOP_DB", "部分数据未能完成处理", ["topic-a"]),
    });
    emitTauriEvent("vcp-sync-completed", {
      sessionId: 41,
      status: "completed",
      summary: {
        successfulTopics: 1,
        totalTopics: 1,
        failedTopics: 0,
        legacyAttachmentWarnings: 0,
        failedTopicIds: [],
      },
    });

    expect(store.status).toBe("error");
    expect(store.needsReload).toBe(false);
    expect(store.terminalError?.code).toBe("DESKTOP_DB");
  });

  it("uses only the validated completed event as the success transition", () => {
    const store = useSyncSessionStore();
    store.open();
    store.activeSessionId = 43;

    emitTauriEvent("vcp-sync-status", {
      sessionId: 43,
      status: "completed",
    });
    expect(store.status).toBe("idle");
    expect(store.needsReload).toBe(false);

    emitTauriEvent("vcp-sync-completed", {
      sessionId: 43,
      status: "completed",
      summary: {
        successfulTopics: 2,
        totalTopics: 2,
        failedTopics: 0,
        legacyAttachmentWarnings: 0,
        failedTopicIds: [],
      },
    });
    expect(store.status).toBe("completed");
    expect(store.needsReload).toBe(true);
  });

  it("joins the old session before separating attempts and ignores its late logs", async () => {
    let nextSession = 0;
    const stopping = deferred<void>();
    mockInvoke("start_manual_sync", () => ++nextSession);
    const store = useSyncSessionStore();
    store.open();
    await store.startSync();
    emitTauriEvent("vcp-sync-status", {
      sessionId: 1,
      status: "error",
      error: syncError("RETRYABLE"),
    });
    mockInvoke("stop_sync", () => stopping.promise);

    const retrying = store.retrySync();
    await vi.waitFor(() =>
      expect(
        invokeMock.mock.calls.some(([command]) => command === "stop_sync"),
      ).toBe(true),
    );
    emitTauriEvent("vcp-log", {
      category: "sync",
      audience: "operator",
      sessionId: 1,
      level: "warning",
      message: "旧会话正在退出",
    });
    expect(store.logs.some((log) => log.message.includes("新同步尝试"))).toBe(
      false,
    );

    stopping.resolve();
    await retrying;
    const separatorIndex = store.logs.findIndex((log) =>
      log.message.includes("新同步尝试"),
    );
    expect(
      store.logs.some((log) => log.message === "旧会话正在退出"),
    ).toBe(false);
    expect(separatorIndex).toBeGreaterThanOrEqual(0);
  });

});
