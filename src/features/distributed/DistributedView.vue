<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { LAYER_PAGE_BASE } from "../../core/constants/layers";
import type { PermissionStatusDto } from "../../core/types/native";
import { useNotificationStore } from "../../core/stores/notification";
import { isAndroid, isIOS } from "../../core/utils/platform";
import { useDistributed } from "./composables/useDistributed";
import {
  isNotificationAuthorized,
  openNotificationSettings,
  readNotificationPermission,
  requestNotificationPermission,
} from "../notification/nativeNotifications";
import SlidePage from "../../components/ui/SlidePage.vue";
import { checkRootAccess } from "../../../src-tauri/plugins/vcp-mobile/guest-js";
import ConnectionPanel from "./components/ConnectionPanel.vue";
import PluginManagerPanel from "./components/PluginManagerPanel.vue";
import PluginEditorSheet from "./components/PluginEditorSheet.vue";
import ApiReferencePanel from "./components/ApiReferencePanel.vue";
import {
  normalizePluginCatalog,
  normalizeToolConfigStatus,
  parseFoldBlocks,
  type FoldBlock,
  type InstalledPluginSummary,
  type ToolConfigStatus,
} from "./types";

const props = withDefaults(
  defineProps<{
    isOpen?: boolean;
    zIndex?: number;
  }>(),
  {
    isOpen: false,
    zIndex: LAYER_PAGE_BASE,
  },
);

const emit = defineEmits<{
  close: [];
}>();

const notificationStore = useNotificationStore();
const { status, activate, deactivate } = useDistributed();

const activeTab = ref<"connection" | "plugins" | "api">("connection");
const editorOpen = ref(false);
const editingPluginName = ref<string | null>(null);

// Reactively populated via get_registered_tools_metadata
const pluginsList = ref<InstalledPluginSummary[]>([]);
const toolConfigRecoveryNotified = ref(false);
const catalogLoading = ref(false);
const catalogError = ref("");
const toolConfigStatus = ref<ToolConfigStatus | null>(null);
const toolConfigStatusLoading = ref(false);
const toolConfigStatusError = ref("");
const pluginLoading = ref<Record<string, boolean>>({});
const pluginData = ref<Record<string, string>>({});
const pluginFoldBlocks = ref<Record<string, FoldBlock[]>>({});
const selectedFoldBlockIdx = ref<Record<string, number>>({});

interface AuthorizationMutationOwner {
  id: number;
  toolId: string;
  viewGeneration: number;
}

let viewGeneration = 0;
let scanGeneration = 0;
let nextAuthorizationMutationId = 0;
const authorizationMutationOwner = ref<AuthorizationMutationOwner | null>(null);

const authorizationMutationPending = computed(
  () => authorizationMutationOwner.value !== null,
);
const authorizationConfigReady = computed(
  () =>
    toolConfigStatus.value !== null &&
    toolConfigStatus.value.state !== "uninitialized" &&
    !toolConfigStatusError.value,
);
const authorizationSwitchesDisabled = computed(
  () =>
    catalogLoading.value ||
    toolConfigStatusLoading.value ||
    Boolean(catalogError.value) ||
    authorizationMutationPending.value ||
    !authorizationConfigReady.value,
);
const authorizationSwitchesDimmed = computed(
  () =>
    Boolean(catalogError.value) ||
    authorizationMutationPending.value ||
    !authorizationConfigReady.value,
);

const isCurrentView = (generation: number) =>
  props.isOpen && generation === viewGeneration;
const isCurrentScan = (view: number, scan: number) =>
  isCurrentView(view) && scan === scanGeneration;
const ownsAuthorizationMutation = (owner: AuthorizationMutationOwner) =>
  authorizationMutationOwner.value?.id === owner.id;

const notifyRecoveredToolConfig = (cfgStatus: ToolConfigStatus) => {
  if (
    toolConfigRecoveryNotified.value ||
    (cfgStatus.state !== "recovered_disabled" &&
      cfgStatus.state !== "persistence_error")
  ) {
    return;
  }
  toolConfigRecoveryNotified.value = true;
  notificationStore.addNotification({
    type: "warning",
    title: "分布式工具已安全关闭",
    message:
      cfgStatus.message ||
      "工具配置不可用，已恢复为全部禁用。可在此页重新启用需要的能力。",
    toastOnly: true,
  });
};

const loadToolCatalog = async (view: number, scan: number) => {
  try {
    const rawCatalog = await invoke<unknown[]>("get_registered_tools_metadata");
    if (!isCurrentScan(view, scan)) return;
    try {
      pluginsList.value = normalizePluginCatalog(rawCatalog);
    } catch (error) {
      catalogError.value = "工具目录格式异常，请重新扫描。";
      console.error("[DistributedView] Invalid tool catalog:", error);
    }
  } catch (error) {
    if (!isCurrentScan(view, scan)) return;
    catalogError.value = "工具目录扫描失败，请重试。";
    console.error(
      "[DistributedView] Failed to load tool metadata from backend:",
      error,
    );
  } finally {
    if (isCurrentScan(view, scan)) catalogLoading.value = false;
  }
};

const loadToolConfigStatus = async (view: number, scan: number) => {
  try {
    const rawStatus = await invoke<ToolConfigStatus>(
      "get_distributed_tool_config_status",
    );
    if (!isCurrentScan(view, scan)) return;
    try {
      const normalized = normalizeToolConfigStatus(rawStatus);
      toolConfigStatus.value = normalized;
      notifyRecoveredToolConfig(normalized);
    } catch (error) {
      toolConfigStatus.value = null;
      toolConfigStatusError.value = "授权状态不可用；当前仅可浏览目录。";
      console.error("[DistributedView] Invalid tool config status:", error);
    }
  } catch (error) {
    if (!isCurrentScan(view, scan)) return;
    toolConfigStatus.value = null;
    toolConfigStatusError.value = "授权状态读取失败；当前仅可浏览目录。";
    console.error(
      "[DistributedView] Failed to load tool config status:",
      error,
    );
  } finally {
    if (isCurrentScan(view, scan)) toolConfigStatusLoading.value = false;
  }
};

const loadPluginsMetadata = async (view = viewGeneration) => {
  const scan = ++scanGeneration;
  if (!isCurrentView(view)) return;
  catalogLoading.value = true;
  catalogError.value = "";
  toolConfigStatusLoading.value = true;
  toolConfigStatusError.value = "";

  await Promise.allSettled([
    loadToolCatalog(view, scan),
    loadToolConfigStatus(view, scan),
  ]);
};

const retryToolCatalog = () => {
  if (!props.isOpen || authorizationMutationPending.value) return;
  void loadPluginsMetadata(viewGeneration);
};

const ensureAndroidToolPermission = async (
  plugin: InstalledPluginSummary,
  view: number,
): Promise<boolean> => {
  let requiredAlias: "location" | "notification" | null = null;
  if (plugin.name === "MobileLocation") requiredAlias = "location";
  else if (
    plugin.name === "MobileNotification" ||
    plugin.permissions.includes("device.notification") ||
    plugin.permissions.includes("device.notification.send")
  ) {
    requiredAlias = "notification";
  }
  if (!requiredAlias) return true;

  try {
    const permissions = await invoke<PermissionStatusDto>(
      "plugin:vcp-mobile|check_all_permissions",
    );
    if (!isCurrentView(view)) return false;
    if (!permissions || permissions[requiredAlias] === undefined) {
      throw new Error(`权限状态缺少 ${requiredAlias}`);
    }
    if (permissions[requiredAlias]) return true;

    notificationStore.addNotification({
      type: "info",
      title: "权限请求",
      message: `${plugin.displayName} 需要系统权限，请在系统对话框中确认。`,
      toastOnly: true,
    });
    await invoke("plugin:vcp-mobile|request_android_permission", {
      pType: requiredAlias,
    });
    if (!isCurrentView(view)) return false;
    const verified = await invoke<PermissionStatusDto>(
      "plugin:vcp-mobile|check_all_permissions",
    );
    if (!isCurrentView(view)) return false;
    if (!verified || verified[requiredAlias] !== true) {
      notificationStore.addNotification({
        type: "warning",
        title: "未获得权限",
        message: `${plugin.displayName} 保持未授权。`,
        toastOnly: true,
      });
      return false;
    }
    return true;
  } catch (error) {
    console.error("[DistributedView] Failed to verify system permissions:", error);
    if (!isCurrentView(view)) return false;
    notificationStore.addNotification({
      type: "error",
      title: "权限校验失败",
      message: `${plugin.displayName} 保持未授权，请重试。`,
      toastOnly: true,
    });
    return false;
  }
};

const ensureIOSToolPermission = async (
  plugin: InstalledPluginSummary,
  view: number,
): Promise<boolean> => {
  if (
    plugin.name !== "MobileNotification" &&
    !plugin.permissions.includes("device.notification") &&
    !plugin.permissions.includes("device.notification.send")
  ) {
    return true;
  }
  try {
    let permission = await readNotificationPermission();
    if (!isCurrentView(view)) return false;
    if (permission.authorization === "notDetermined") {
      permission = await requestNotificationPermission();
    }
    if (!isCurrentView(view)) return false;
    if (isNotificationAuthorized(permission)) return true;
    if (permission.authorization === "denied") await openNotificationSettings();
    if (!isCurrentView(view)) return false;
    notificationStore.addNotification({
      type: "info",
      title: "通知权限未开启",
      message: "工具保持未启用；在系统设置允许通知后，可返回这里再次启用。",
      toastOnly: true,
    });
  } catch (error) {
    if (!isCurrentView(view)) return false;
    notificationStore.addNotification({
      type: "error",
      title: "无法确认通知权限",
      message: String(error),
      toastOnly: true,
    });
  }
  return false;
};

const toggleToolEnabled = async (plugin: InstalledPluginSummary) => {
  if (authorizationSwitchesDisabled.value) return;
  if (isIOS && plugin.name === "VCPMobileCLI" && !plugin.enabled) {
    notificationStore.addNotification({
      type: "info",
      title: "Android CLI 未迁移",
      message: "iOS 不提供此 Android 终端运行环境；其他分布式工具可独立启用。",
      toastOnly: true,
    });
    return;
  }

  const owner: AuthorizationMutationOwner = {
    id: ++nextAuthorizationMutationId,
    toolId: plugin.name,
    viewGeneration,
  };
  authorizationMutationOwner.value = owner;
  const targetState = !plugin.enabled;
  const enabledNames = new Set(
    pluginsList.value.filter((tool) => tool.enabled).map((tool) => tool.name),
  );
  if (targetState) enabledNames.add(plugin.name);
  else enabledNames.delete(plugin.name);

  let mutationSucceeded = false;
  try {
    if (
      targetState &&
      isAndroid &&
      !(await ensureAndroidToolPermission(plugin, owner.viewGeneration))
    ) {
      return;
    }
    if (
      targetState &&
      isIOS &&
      !(await ensureIOSToolPermission(plugin, owner.viewGeneration))
    ) {
      return;
    }
    if (!ownsAuthorizationMutation(owner) || !isCurrentView(owner.viewGeneration)) {
      return;
    }

    await invoke("update_enabled_tools", {
      enabledNames: [...enabledNames].sort((left, right) =>
        left.localeCompare(right, "en"),
      ),
    });
    mutationSucceeded = true;

    if (isCurrentView(owner.viewGeneration)) {
      pluginsList.value = pluginsList.value.map((tool) => ({
        ...tool,
        enabled: enabledNames.has(tool.name),
      }));
      if (!targetState) {
        delete pluginData.value[plugin.name];
        delete pluginFoldBlocks.value[plugin.name];
        delete selectedFoldBlockIdx.value[plugin.name];
      }
    }
  } catch (error) {
    console.error(
      "[DistributedView] Failed to sync enabled tool allowlist to backend:",
      error,
    );
    notificationStore.addNotification({
      type: "error",
      title: "工具授权未保存",
      message: `${plugin.displayName} 仍保持原状态，请重试。`,
      toastOnly: true,
    });
  } finally {
    if (ownsAuthorizationMutation(owner)) authorizationMutationOwner.value = null;
    if (mutationSucceeded && props.isOpen) {
      await loadPluginsMetadata(viewGeneration);
    }
  }
};

const selectFoldTab = (pluginName: string, index: number) => {
  selectedFoldBlockIdx.value[pluginName] = index;
  const blocks = pluginFoldBlocks.value[pluginName];
  if (blocks && blocks[index]) {
    pluginData.value[pluginName] = blocks[index].content;
  }
};

// Clipboard copy helper
const copyText = (text: string, title = "已复制到剪贴板") => {
  if (!text) return;
  navigator.clipboard.writeText(text)
    .then(() => {
      notificationStore.addNotification({
        type: "success",
        title,
        message: text,
        toastOnly: true
      });
    })
    .catch((err) => {
      console.error("[DistributedView] Copy failed:", err);
      notificationStore.addNotification({
        type: "error",
        title: "复制失败",
        message: String(err),
        toastOnly: true
      });
    });
};

const executePluginTool = async (
  plugin: InstalledPluginSummary,
  args?: unknown,
) => {
  if (
    !plugin.enabled ||
    pluginLoading.value[plugin.name] ||
    authorizationMutationPending.value
  ) {
    return;
  }
  const view = viewGeneration;
  const scan = scanGeneration;
  pluginLoading.value[plugin.name] = true;

  try {
    const payload =
      args === undefined
        ? { name: plugin.name }
        : { name: plugin.name, args };
    const res = await invoke<string>("execute_distributed_tool", payload);
    if (
      !isCurrentScan(view, scan) ||
      !pluginsList.value.some((tool) => tool.name === plugin.name && tool.enabled)
    ) {
      return;
    }

    const blocks = parseFoldBlocks(res);
    if (blocks.length > 0) {
      pluginFoldBlocks.value[plugin.name] = blocks;
      selectedFoldBlockIdx.value[plugin.name] = 0;
      pluginData.value[plugin.name] = blocks[0].content;
    } else {
      pluginFoldBlocks.value[plugin.name] = [];
      try {
        const parsed = JSON.parse(res);
        if (parsed && typeof parsed === "object") {
          pluginData.value[plugin.name] = JSON.stringify(parsed, null, 2);
        } else {
          pluginData.value[plugin.name] = res;
        }
      } catch {
        pluginData.value[plugin.name] = res;
      }
    }
  } catch (e: unknown) {
    console.error(
      `[DistributedView] Failed to execute plugin ${plugin.name}:`,
      e,
    );
    if (isCurrentScan(view, scan)) {
      pluginData.value[plugin.name] = `执行异常:\n${String(e)}`;
    }
  } finally {
    if (isCurrentView(view)) pluginLoading.value[plugin.name] = false;
  }
};

// Root Access States & Functions
const isRootGranted = ref<boolean | null>(null);
let rootCheckTimer: ReturnType<typeof setTimeout> | null = null;

const explainRootSupport = () => {
  notificationStore.addNotification({
    type: "info",
    title: "Root 为 Android 专属功能",
    message: isIOS
      ? "iOS 不提供此处的 Root 检测、命令执行或授权管理器，无需寻找对应权限开关。"
      : "请在 Android 客户端使用 Root 检测和授权管理器。",
    toastOnly: true,
  });
};

const checkRootState = async () => {
  if (!isAndroid) {
    explainRootSupport();
    return;
  }
  try {
    const res = await checkRootAccess();
    isRootGranted.value = res.isRoot;
  } catch (e) {
    console.error("[DistributedView] Failed to check root access:", e);
    isRootGranted.value = null;
    notificationStore.addNotification({
      type: "error",
      title: "无法确认 Root 状态",
      message: String(e),
      toastOnly: true,
    });
  }
};

const handleOpenRootManager = async () => {
  if (!isAndroid) {
    explainRootSupport();
    return;
  }
  try {
    await invoke("open_android_takeover_settings", { target: "root_manager" });
    if (rootCheckTimer) clearTimeout(rootCheckTimer);
    rootCheckTimer = setTimeout(checkRootState, 3000);
  } catch (e: unknown) {
    console.error("[DistributedView] Failed to open root manager:", e);
    notificationStore.addNotification({
      type: "error",
      title: "启动管理器失败",
      message: String(e),
      toastOnly: true,
    });
  }
};

const openCreatePluginEditor = () => {
  editingPluginName.value = null;
  editorOpen.value = true;
};

const openEditPluginEditor = (name: string) => {
  editingPluginName.value = name;
  editorOpen.value = true;
};

const handlePluginCatalogChanged = () => {
  if (props.isOpen) {
    void loadPluginsMetadata(viewGeneration);
  }
};

const openView = () => {
  const generation = ++viewGeneration;
  activate();
  void loadPluginsMetadata(generation);
};

const closeView = () => {
  viewGeneration += 1;
  scanGeneration += 1;
  editorOpen.value = false;
  editingPluginName.value = null;
  catalogLoading.value = false;
  deactivate();
  if (rootCheckTimer) {
    clearTimeout(rootCheckTimer);
    rootCheckTimer = null;
  }
  pluginsList.value = [];
  pluginLoading.value = {};
  pluginData.value = {};
  pluginFoldBlocks.value = {};
  selectedFoldBlockIdx.value = {};
  toolConfigStatus.value = null;
  toolConfigStatusLoading.value = false;
  catalogError.value = "";
  toolConfigStatusError.value = "";
};

// Initialization
onMounted(() => {
  if (props.isOpen) openView();
});

watch(
  () => props.isOpen,
  (val: boolean) => {
    if (val) {
      openView();
    } else {
      closeView();
    }
  }
);

onBeforeUnmount(() => {
  viewGeneration += 1;
  scanGeneration += 1;
  if (rootCheckTimer) clearTimeout(rootCheckTimer);
});
</script>

<template>
  <SlidePage :is-open="props.isOpen" :z-index="props.zIndex">
    <div class="distributed-view flex flex-col h-full w-full bg-[var(--primary-bg)] text-primary-text pointer-events-auto">
      <!-- Header -->
      <header class="px-4 pt-[calc(var(--vcp-safe-top,24px)+12px)] pb-3 flex items-center justify-between border-b border-black/5 dark:border-white/5 shrink-0">
        <h2 class="text-xl font-bold tracking-tight text-primary-text">分布式设备面板</h2>
        <button
          type="button"
          aria-label="关闭分布式设备面板"
          @click="emit('close')"
          class="p-2 transition-colors flex items-center justify-center opacity-70 active:opacity-100 rounded-lg hover:bg-black/5 dark:hover:bg-white/5"
        >
          <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
            <line x1="18" y1="6" x2="6" y2="18"></line>
            <line x1="6" y1="6" x2="18" y2="18"></line>
          </svg>
        </button>
      </header>

      <!-- Sub Tabs navigation -->
      <div class="px-4 py-2 shrink-0 border-b border-black/5 dark:border-white/5 flex gap-2">
        <button
          type="button"
          data-distributed-tab="connection"
          @click="activeTab = 'connection'"
          class="flex-1 py-1.5 text-xs font-bold rounded-lg border transition-colors tracking-wider text-center"
          :class="activeTab === 'connection' ? 'bg-black/5 dark:bg-white/5 text-[var(--highlight-text)] border-[var(--highlight-text)]/25' : 'border-transparent opacity-60 text-primary-text hover:opacity-85'"
        >
          基础连接
        </button>
        <button
          type="button"
          data-distributed-tab="plugins"
          @click="activeTab = 'plugins'"
          class="flex-1 py-1.5 text-xs font-bold rounded-lg border transition-colors tracking-wider text-center"
          :class="activeTab === 'plugins' ? 'bg-black/5 dark:bg-white/5 text-[var(--highlight-text)] border-[var(--highlight-text)]/25' : 'border-transparent opacity-60 text-primary-text hover:opacity-85'"
        >
          插件中心
        </button>
        <button
          type="button"
          data-distributed-tab="api"
          @click="activeTab = 'api'"
          class="flex-1 py-1.5 text-xs font-bold rounded-lg border transition-colors tracking-wider text-center"
          :class="activeTab === 'api' ? 'bg-black/5 dark:bg-white/5 text-[var(--highlight-text)] border-[var(--highlight-text)]/25' : 'border-transparent opacity-60 text-primary-text hover:opacity-85'"
        >
          API 手册
        </button>
      </div>

      <!-- Tab Content Area -->
      <div class="flex-1 min-h-0 overflow-hidden relative flex flex-col">
        <ConnectionPanel
          v-if="activeTab === 'connection'"
          :is-open="props.isOpen"
          :status="status"
          :total-plugin-count="pluginsList.length"
          :is-root-granted="isRootGranted"
          @copy="copyText"
          @update:is-root-granted="isRootGranted = $event"
        />

        <PluginManagerPanel
          v-if="activeTab === 'plugins'"
          :plugins="pluginsList"
          :catalog-loading="catalogLoading"
          :catalog-error="catalogError"
          :tool-config-status="toolConfigStatus"
          :tool-config-status-loading="toolConfigStatusLoading"
          :tool-config-status-error="toolConfigStatusError"
          :authorization-mutation-pending="authorizationMutationPending"
          :mutation-tool-id="authorizationMutationOwner?.toolId ?? null"
          :authorization-switches-disabled="authorizationSwitchesDisabled"
          :authorization-switches-dimmed="authorizationSwitchesDimmed"
          :plugin-loading="pluginLoading"
          :plugin-data="pluginData"
          :plugin-fold-blocks="pluginFoldBlocks"
          :selected-fold-block-idx="selectedFoldBlockIdx"
          :is-root-granted="isRootGranted"
          @retry-catalog="retryToolCatalog"
          @toggle-enabled="toggleToolEnabled"
          @execute-tool="executePluginTool"
          @select-fold-tab="selectFoldTab"
          @create-plugin="openCreatePluginEditor"
          @edit-plugin="openEditPluginEditor"
          @plugin-deleted="handlePluginCatalogChanged"
          @plugin-config-updated="handlePluginCatalogChanged"
          @open-api-reference="activeTab = 'api'"
          @check-root="checkRootState"
          @open-root-manager="handleOpenRootManager"
          @copy="copyText"
        />

        <ApiReferencePanel
          v-if="activeTab === 'api'"
          :is-open="props.isOpen"
          :active="activeTab === 'api'"
          @copy="copyText"
        />
      </div>

      <PluginEditorSheet
        v-model="editorOpen"
        :editing-plugin-name="editingPluginName"
        @saved="handlePluginCatalogChanged"
      />
    </div>
  </SlidePage>
</template>


<style scoped>
[data-tool-row] button {
  -webkit-tap-highlight-color: transparent;
}
</style>
