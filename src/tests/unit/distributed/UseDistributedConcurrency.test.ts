import { flushPromises } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import DistributedView from "@/features/distributed/DistributedView.vue";
import TarvenSettings from "@/features/chat/components/TarvenSettings.vue";
import { useTarvenStore, type TarvenRule } from "@/core/stores/tarvenStore";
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

  it("executes synchronous user plugins with interactive JSON args and installs via PluginEditorSheet", async () => {
    const installedPlugins: Array<Record<string, unknown>> = [
      {
        name: "VCPMobileCLI",
        displayName: "VCP 移动端 CLI",
        version: "1.0.0",
        description: "内置 PRoot CLI 工具套件",
        author: "VCP",
        pluginType: "synchronous",
        runtimeKind: "builtin",
        protocol: "direct",
        source: "builtin",
        enabled: true,
        publishable: true,
        placeholders: [],
        commands: [
          {
            commandIdentifier: "exec",
            description: "执行命令",
            example: '{"command":"exec","cmd":"pwd"}',
            parameters: [{ name: "cmd", type: "string", required: true, description: "Shell", default: "pwd" }],
          },
        ],
        permissions: [],
        configSchema: {},
        configValues: {},
        editable: false,
      },
    ];
    installBaseMocks([]);
    mockInvoke("get_registered_tools_metadata", () => installedPlugins);
    mockInvoke("execute_distributed_tool", (payload) =>
      JSON.stringify({ echoed: payload }),
    );
    mockInvoke("upsert_user_plugin", (payload) => {
      const req = (payload as { request: { manifestJson: string } }).request;
      const manifest = JSON.parse(req.manifestJson) as { name: string; displayName: string };
      const created = {
        name: manifest.name,
        displayName: manifest.displayName,
        version: "1.0.0",
        description: "custom user plugin",
        author: "User",
        pluginType: "synchronous",
        runtimeKind: "js",
        protocol: "direct",
        source: "user",
        enabled: false,
        publishable: true,
        placeholders: [],
        commands: [],
        permissions: ["device.battery.get"],
        configSchema: {},
        configValues: {},
        editable: true,
      };
      installedPlugins.push(created);
      return created;
    });

    const wrapper = await mountOpenView();
    try {
      // Guidance hint appears when only built-in plugins exist
      expect(wrapper.text()).toContain("可编程插件宿主工作台");

      // Expand VCPMobileCLI and run JSON args debugger
      await wrapper.get('[data-tool-details="VCPMobileCLI"]').trigger("click");
      const argsBox = wrapper.get('[data-tool-args="VCPMobileCLI"]');
      await argsBox.setValue('{"command":"exec","cmd":"uname -a"}');
      await wrapper.get('[data-tool-read="VCPMobileCLI"]').trigger("click");
      await flushPromises();

      expect(invokeMock).toHaveBeenCalledWith("execute_distributed_tool", {
        name: "VCPMobileCLI",
        args: { command: "exec", cmd: "uname -a" },
      });
      expect(wrapper.text()).toContain("uname -a");

      // Open PluginEditorSheet and install starter JS plugin
      await wrapper.get("[data-plugin-create]").trigger("click");
      await flushPromises();
      const saveBtn = document.querySelector("[data-plugin-editor-save]") as HTMLButtonElement | null;
      expect(saveBtn).not.toBeNull();
      saveBtn!.click();
      await flushPromises();

      expect(
        invokeMock.mock.calls.some(([command]) => command === "upsert_user_plugin"),
      ).toBe(true);
      expect(wrapper.find('[data-tool-row="DeviceQuickInspect"]').exists()).toBe(true);
    } finally {
      wrapper.unmount();
    }
  });

  it("filters Host API Reference catalog and runs Live API Try-It", async () => {
    installBaseMocks([]);
    mockInvoke("get_host_api_catalog", () => [
      {
        id: "device.battery.get",
        domain: "device",
        category: "battery",
        title: "读取电池与省电状态",
        summary: "返回当前电量与充电状态。",
        tier: "l0_sandbox",
        platforms: ["android", "ios"],
        permissions: ["device.battery"],
        params: [],
        returnsSchema: { type: "object" },
        jsExample: 'const res = await vcp.call("device.battery.get", {});',
        cliExample: "curl -X POST $VCP_BRIDGE_ADDR ...",
      },
      {
        id: "android.accessibility.dump_tree",
        domain: "android",
        category: "accessibility",
        title: "抓取当前窗口无障碍语义树",
        summary: "提取活动窗口 UI 节点树。",
        tier: "l1_system",
        platforms: ["android"],
        permissions: ["android.accessibility"],
        params: [
          {
            name: "maxDepth",
            type: "integer",
            required: false,
            description: "最大遍历深度",
            defaultValue: 12,
          },
        ],
        returnsSchema: { type: "object" },
        jsExample: 'const tree = await vcp.call("android.accessibility.dump_tree", {"maxDepth":12});',
        cliExample: "curl -X POST $VCP_BRIDGE_ADDR -d '{\"method\":\"android.accessibility.dump_tree\"}'",
      },
    ]);
    mockInvoke("call_host_api", (payload) => ({
      ok: true,
      data: { nodeCount: 42, echoedRequest: payload },
      durationMs: 17,
    }));

    const wrapper = mountWithPinia(DistributedView, { props: { isOpen: true } });
    try {
      await wrapper.get('[data-distributed-tab="api"]').trigger("click");
      await flushPromises();

      expect(wrapper.find('[data-api-row="device.battery.get"]').exists()).toBe(true);
      expect(wrapper.find('[data-api-row="android.accessibility.dump_tree"]').exists()).toBe(true);

      // Domain filter to 'android'
      await wrapper.get('[data-api-domain="android"]').trigger("click");
      expect(wrapper.find('[data-api-row="device.battery.get"]').exists()).toBe(false);
      expect(wrapper.find('[data-api-row="android.accessibility.dump_tree"]').exists()).toBe(true);

      // Expand & run Live Try-It
      await wrapper.get('[data-api-toggle="android.accessibility.dump_tree"]').trigger("click");
      await wrapper.get('[data-api-try-toggle="android.accessibility.dump_tree"]').trigger("click");
      await wrapper.get('[data-api-try-run="android.accessibility.dump_tree"]').trigger("click");
      await flushPromises();

      expect(invokeMock).toHaveBeenCalledWith("call_host_api", {
        request: {
          method: "android.accessibility.dump_tree",
          params: { maxDepth: 12 },
        },
      });
      expect(wrapper.text()).toContain("17ms");
      expect(wrapper.text()).toContain('"nodeCount": 42');
    } finally {
      wrapper.unmount();
    }
  });
});

describe("Tarven pure-text preset rule authoring", () => {
  it("saves pure-text prompt presets with <vcp_injection> wrap disabled by default", async () => {
    const savedRules: TarvenRule[] = [];
    mockInvoke("get_tarven_rules", () => savedRules);
    mockInvoke("preview_tarven_injection", () => []);
    mockInvoke("save_tarven_rule", (payload) => {
      const rule = (payload as { rule: TarvenRule }).rule;
      savedRules.splice(0, savedRules.length, rule);
    });

    const wrapper = mountWithPinia(TarvenSettings, { props: { isOpen: true } });
    try {
      await flushPromises();
      const createBtn = wrapper.findAll("button").find((b) => b.text().includes("创建自定义注入规则"));
      expect(createBtn).toBeDefined();
      await createBtn!.trigger("click");
      await flushPromises();

      const nameInput = wrapper.get('input[type="text"]');
      await nameInput.setValue("终端协同预制词");

      const saveBtn = wrapper.get("[data-tarven-save-rule]");
      expect(saveBtn.attributes("disabled")).toBeDefined();

      const contentInput = wrapper.get("textarea");
      await contentInput.setValue("你可使用 {{VCPVCPMobileCLI}} 在本地沙箱执行命令。");
      await flushPromises();
      expect(saveBtn.attributes("disabled")).toBeUndefined();

      await saveBtn.trigger("click");
      await flushPromises();

      expect(savedRules).toHaveLength(1);
      expect(savedRules[0].content).toBe("你可使用 {{VCPVCPMobileCLI}} 在本地沙箱执行命令。");
      expect(savedRules[0].wrap).toBe(false);

      const store = useTarvenStore();
      expect(store.customRules).toHaveLength(1);
      expect(store.hasActiveCustomRules).toBe(true);
    } finally {
      wrapper.unmount();
    }
  });
});
