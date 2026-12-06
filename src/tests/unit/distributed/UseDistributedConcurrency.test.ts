import { flushPromises } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import DistributedView from "@/features/distributed/DistributedView.vue";
import {
  useDistributed,
  type DistributedStatus,
} from "@/features/distributed/composables/useDistributed";
import {
  emitTauriEvent,
  invokeMock,
  listenMock,
  mockInvoke,
} from "@/tests/mocks/tauri";
import { makeConfigSnapshot, makeSettings } from "@/tests/helpers/config";
import { mountWithPinia } from "@/tests/utils/mount";

const testPlatform = vi.hoisted(() => ({ value: "android" as "android" | "ios" }));
vi.mock("@/core/utils/platform", () => ({
  get nativePlatform() { return testPlatform.value; },
  get isAndroid() { return testPlatform.value === "android"; },
  get isIOS() { return testPlatform.value === "ios"; },
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function distributedStatus(
  sessionId: number,
  state: DistributedStatus["state"],
): DistributedStatus {
  return {
    state,
    connected: state === "connected",
    server_id: state === "connected" ? `server-${sessionId}` : null,
    client_id: state === "connected" ? `client-${sessionId}` : null,
    registered_tools: 0,
    last_error: null,
    session_id: sessionId,
  };
}

describe("distributed listener ownership", () => {
  beforeEach(() => {
    testPlatform.value = "android";
    const pinia = createPinia();
    setActivePinia(pinia);
  });

  it("allows listener setup to retry after a rejected registration", async () => {
    listenMock.mockRejectedValueOnce(new Error("registration failed"));
    mockInvoke("get_distributed_status", () =>
      distributedStatus(0, "disconnected"),
    );

    const distributed = useDistributed();
    await distributed.activate();
    await distributed.activate();

    expect(listenMock).toHaveBeenCalledTimes(2);
    distributed.deactivate();
  });

  it("unlistens a registration that resolves after the last consumer leaves", async () => {
    const registration = deferred<() => void>();
    const unlisten = vi.fn();
    listenMock.mockImplementationOnce(() => registration.promise);

    const distributed = useDistributed();
    const activating = distributed.activate();
    distributed.deactivate();
    registration.resolve(unlisten);

    await activating;
    expect(unlisten).toHaveBeenCalledOnce();
  });

  it("keeps one shared pending listener until the last consumer leaves", async () => {
    const registration = deferred<() => void>();
    const unlisten = vi.fn();
    listenMock.mockImplementationOnce(() => registration.promise);
    mockInvoke("get_distributed_status", () =>
      distributedStatus(0, "disconnected"),
    );

    const first = useDistributed();
    const second = useDistributed();
    const firstActivation = first.activate();
    const secondActivation = second.activate();

    expect(listenMock).toHaveBeenCalledTimes(1);
    registration.resolve(unlisten);
    await Promise.all([firstActivation, secondActivation]);

    expect(unlisten).not.toHaveBeenCalled();
    first.deactivate();
    expect(unlisten).not.toHaveBeenCalled();

    second.deactivate();
    expect(unlisten).toHaveBeenCalledOnce();
  });

  it("does not let an older snapshot overwrite a newer status event", async () => {
    const snapshot = deferred<DistributedStatus>();
    mockInvoke("get_distributed_status", () => snapshot.promise);

    const distributed = useDistributed();
    const activating = distributed.activate();
    await vi.waitFor(() => {
      expect(
        invokeMock.mock.calls.some(
          ([command]) => command === "get_distributed_status",
        ),
      ).toBe(true);
    });

    emitTauriEvent("vcp-distributed-status", distributedStatus(2, "connected"));
    snapshot.resolve(distributedStatus(1, "connecting"));
    await activating;

    expect(distributed.status.value.session_id).toBe(2);
    expect(distributed.status.value.state).toBe("connected");
    distributed.deactivate();
  });
});

interface ToolFixture {
  name: string;
  display_name?: string;
  description?: string;
  category?: "oneshot" | "interactive" | "streaming";
  enabled?: boolean;
  requiresRoot?: boolean;
}

describe("DistributedView explicit tool authorization", () => {
  function installBaseMocks(tools: ToolFixture[]) {
    const snapshot = makeConfigSnapshot(makeSettings({
      "identity.userName": "tester",
      "server.url": "https://legacy.invalid",
      "server.apiKey": "legacy-api-key",
      "log.url": "wss://log.invalid",
      "log.key": "legacy-log-key",
      "conversation.topicSummaryModel": "",
      "distributed.wsUrl": "wss://log.invalid",
      "distributed.vcpKey": "legacy-log-key",
      "distributed.deviceName": "VCPMobile",
    }));
    mockInvoke("read_settings", () => snapshot);
    mockInvoke("get_distributed_status", () => distributedStatus(0, "disconnected"));
    mockInvoke("get_registered_tools_metadata", () => tools);
    mockInvoke("get_distributed_tool_config_status", () => ({
      state: "ready",
      message: null,
    }));
  }

  async function mountOpenView() {
    const wrapper = mountWithPinia(DistributedView, { props: { isOpen: true } });
    await wrapper.get('[data-distributed-tab="plugins"]').trigger("click");
    await vi.waitFor(() => {
      expect(
        invokeMock.mock.calls.some(([command]) => command === "get_registered_tools_metadata"),
      ).toBe(true);
    });
    await flushPromises();
    return wrapper;
  }

  beforeEach(() => {
    testPlatform.value = "android";
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("uses one mutation owner, does not optimistically flip, and rescans after success", async () => {
    const update = deferred<void>();
    let catalogReads = 0;
    installBaseMocks([]);
    mockInvoke("get_registered_tools_metadata", () => {
      catalogReads += 1;
      return catalogReads === 1
        ? [
            { name: "Alpha", category: "streaming", enabled: false },
            { name: "Beta", category: "streaming", enabled: true },
          ]
        : [
            { name: "Alpha", category: "streaming", enabled: true },
            { name: "Beta", category: "streaming", enabled: true },
          ];
    });
    mockInvoke("update_enabled_tools", () => update.promise);

    const wrapper = await mountOpenView();
    const alpha = wrapper.get('[data-tool-switch="Alpha"]');
    await alpha.trigger("click");

    expect(alpha.attributes("aria-checked")).toBe("false");
    expect(
      wrapper.findAll('[role="switch"]').every((item) => item.attributes().disabled !== undefined),
    ).toBe(true);
    expect(
      invokeMock.mock.calls.filter(([command]) => command === "update_enabled_tools"),
    ).toEqual([["update_enabled_tools", { enabledNames: ["Alpha", "Beta"] }]]);

    await wrapper.get('[data-tool-switch="Beta"]').trigger("click");
    expect(
      invokeMock.mock.calls.filter(([command]) => command === "update_enabled_tools"),
    ).toHaveLength(1);

    update.resolve();
    await vi.waitFor(() => {
      expect(wrapper.get('[data-tool-switch="Alpha"]').attributes("aria-checked")).toBe("true");
      expect(catalogReads).toBe(2);
    });
    wrapper.unmount();
  });

  it("drops a late scan after the view is closed and reopened", async () => {
    const staleScan = deferred<ToolFixture[]>();
    let catalogReads = 0;
    installBaseMocks([]);
    mockInvoke("get_registered_tools_metadata", () => {
      catalogReads += 1;
      if (catalogReads === 1) return [{ name: "Initial", category: "streaming", enabled: false }];
      if (catalogReads === 2) return staleScan.promise;
      return [{ name: "Current", category: "streaming", enabled: false }];
    });

    const wrapper = await mountOpenView();
    await wrapper.get("[data-tool-catalog-retry]").trigger("click");
    await vi.waitFor(() => expect(catalogReads).toBe(2));

    await wrapper.setProps({ isOpen: false });
    await wrapper.setProps({ isOpen: true });
    await wrapper.get('[data-distributed-tab="plugins"]').trigger("click");
    await vi.waitFor(() => {
      expect(wrapper.find('[data-tool-row="Current"]').exists()).toBe(true);
    });

    staleScan.resolve([{ name: "Stale", category: "streaming", enabled: true }]);
    await flushPromises();
    expect(wrapper.find('[data-tool-row="Current"]').exists()).toBe(true);
    expect(wrapper.find('[data-tool-row="Stale"]').exists()).toBe(false);
    wrapper.unmount();
  });

  it("preserves the system permission check before granting sensitive tools", async () => {
    installBaseMocks([{ name: "MobileLocation", category: "streaming", enabled: false }]);
    let permissionChecks = 0;
    mockInvoke("plugin:vcp-mobile|check_all_permissions", () => {
      permissionChecks += 1;
      return { location: false, notification: false };
    });
    mockInvoke("plugin:vcp-mobile|request_android_permission", () => undefined);
    mockInvoke("update_enabled_tools", () => undefined);

    const wrapper = await mountOpenView();
    await wrapper.get('[data-tool-switch="MobileLocation"]').trigger("click");
    await flushPromises();

    expect(permissionChecks).toBe(2);
    expect(invokeMock).toHaveBeenCalledWith("plugin:vcp-mobile|request_android_permission", { pType: "location" });
    expect(invokeMock.mock.calls.some(([command]) => command === "update_enabled_tools")).toBe(false);
    expect(wrapper.get('[data-tool-switch="MobileLocation"]').attributes("aria-checked")).toBe("false");
    wrapper.unmount();
  });

  it("drops a sample that finishes after the tool was disabled", async () => {
    testPlatform.value = "ios";
    const tool = { name: "MobileMotionSensor", category: "streaming" as const, enabled: true };
    installBaseMocks([tool]);
    const sample = deferred<string>();
    mockInvoke("execute_distributed_tool", () => sample.promise);
    mockInvoke("update_enabled_tools", () => { tool.enabled = false; });

    const wrapper = await mountOpenView();
    try {
      await wrapper.get('[data-tool-details="MobileMotionSensor"]').trigger("click");
      await wrapper.get('[data-tool-read="MobileMotionSensor"]').trigger("click");
      await wrapper.get('[data-tool-switch="MobileMotionSensor"]').trigger("click");
      await flushPromises();
      sample.resolve("late sensor success");
      await flushPromises();
      expect(wrapper.text()).not.toContain("late sensor success");
      expect(wrapper.text()).toContain("授权后可读取样本");
    } finally {
      wrapper.unmount();
    }
  });
});
