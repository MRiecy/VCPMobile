<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import type { ConfigSnapshot } from '../../../core/config/generated/config';
import { buildSettingsUpdate, cloneConfig } from '../../../core/config/fields';
import { useSettingsStore } from '../../../core/stores/settings';
import { useNotificationStore } from '../../../core/stores/notification';
import type { PermissionStatusDto } from '../../../core/types/native';
import { isAndroid, isIOS } from '../../../core/utils/platform';
import {
  isNotificationAuthorized,
  openNotificationSettings,
  readNotificationPermission,
  requestNotificationPermission,
} from '../../notification/nativeNotifications';
import { checkRootAccess } from '../../../../src-tauri/plugins/vcp-mobile/guest-js';
import SettingsCard from '../../../components/settings/SettingsCard.vue';
import SettingsTextField from '../../../components/settings/SettingsTextField.vue';
import type { DistributedStatus } from '../composables/useDistributed';
import type {
  AndroidTakeoverStatus,
  AndroidTakeoverTarget,
  ServiceConnectionStatus,
  ShizukuTakeoverStatus,
} from '../types';

const props = defineProps<{
  isOpen: boolean;
  status: DistributedStatus;
  totalPluginCount: number;
  isRootGranted: boolean | null;
}>();

const emit = defineEmits<{
  copy: [text: string, title?: string];
  'update:isRootGranted': [val: boolean | null];
}>();

const settingsStore = useSettingsStore();
const notificationStore = useNotificationStore();

// Connection configuration state
const deviceName = ref('VCPMobile');
const wsUrl = ref('');
const vcpKey = ref('');
const connectionSettingsLoading = ref(false);
const connectionSettingsReady = ref(false);
const connectionSettingsError = ref('');
const connectionSaving = ref(false);
const reconnecting = ref(false);
let connectionBaseline: ConfigSnapshot | null = null;
let panelGeneration = 0;
let refreshTimer: ReturnType<typeof setTimeout> | null = null;

const connectionSettingsRefreshing = computed(
  () => connectionSettingsLoading.value && connectionBaseline !== null,
);
const connectionFieldsDisabled = computed(
  () =>
    !connectionSettingsReady.value ||
    connectionSettingsLoading.value ||
    connectionSaving.value ||
    props.status.state !== 'disconnected',
);
const canSaveConnection = computed(
  () =>
    props.isOpen &&
    !connectionFieldsDisabled.value &&
    Boolean(wsUrl.value.trim() && vcpKey.value.trim()),
);
const connectionButtonDimmed = computed(
  () =>
    connectionSaving.value ||
    !wsUrl.value.trim() ||
    !vcpKey.value.trim() ||
    (!connectionSettingsReady.value && !connectionSettingsRefreshing.value),
);

const isCurrentPanel = (gen: number) => props.isOpen && gen === panelGeneration;

// Takeover permission base states
const takeoverLoading = ref(false);
const notificationGranted = ref<boolean | null>(null);
const notificationListenerGranted = ref<boolean | null>(null);
const accessibilityGranted = ref<boolean | null>(null);
const shizukuRunning = ref<boolean | null>(null);
const shizukuGranted = ref<boolean | null>(null);

const loadSettings = async (gen = panelGeneration) => {
  if (!isCurrentPanel(gen)) return;
  connectionSettingsLoading.value = true;
  connectionSettingsReady.value = false;
  connectionSettingsError.value = '';
  try {
    await settingsStore.fetchSettings();
    if (!isCurrentPanel(gen)) return;
    const settings = settingsStore.settings;
    if (!settings || !settingsStore.snapshot) throw new Error('连接配置为空');
    connectionBaseline = cloneConfig(settingsStore.snapshot);
    wsUrl.value = settings.log.url || '';
    vcpKey.value = settings.log.key || '';
    deviceName.value = 'VCPMobile';
    connectionSettingsReady.value = true;
  } catch (e) {
    console.error('[ConnectionPanel] Failed to load settings:', e);
    if (isCurrentPanel(gen)) {
      connectionSettingsError.value = '连接配置加载失败，请重试。';
    }
  } finally {
    if (isCurrentPanel(gen)) {
      connectionSettingsLoading.value = false;
    }
  }
};

const retryConnectionSettings = () => {
  if (connectionSettingsLoading.value || connectionSaving.value) return;
  void loadSettings(panelGeneration);
};

const handleConnect = async () => {
  if (!canSaveConnection.value) return;
  const gen = panelGeneration;
  connectionSaving.value = true;
  let configurationSaved = false;
  try {
    if (!connectionBaseline) throw new Error('连接配置尚未加载');
    const result = await settingsStore.updateSettings(
      buildSettingsUpdate(connectionBaseline, {
        'distributed.wsUrl': wsUrl.value,
        'distributed.vcpKey': vcpKey.value,
        'distributed.deviceName': deviceName.value,
        'distributed.enabled': true,
      }),
    );
    if (result.status === 'conflict') {
      connectionBaseline = cloneConfig(result.snapshot);
      throw new Error('连接配置已被其他操作修改。草稿已保留，请检查后再次连接。');
    }
    if (result.status === 'rejected') {
      throw new Error(result.issues.map((issue) => issue.message).join('；'));
    }
    connectionBaseline = cloneConfig(result.snapshot);
    configurationSaved = true;
    await invoke('reconcile_distributed_node_cmd');
  } catch (e: unknown) {
    console.error('[ConnectionPanel] Connection start failed:', e);
    if (isCurrentPanel(gen)) {
      notificationStore.addNotification({
        type: 'error',
        title: configurationSaved ? '设置已保存，连接未能启动' : '连接设置保存失败',
        message: configurationSaved ? '请检查网络与服务器状态后重试连接。' : String(e),
        toastOnly: true,
      });
    }
  } finally {
    connectionSaving.value = false;
  }
};

const handleDisconnect = async () => {
  if (connectionSaving.value) return;
  const gen = panelGeneration;
  connectionSaving.value = true;
  try {
    if (settingsStore.settings) {
      const result = await settingsStore.updateFields({ 'distributed.enabled': false });
      if (result.status === 'saved' && isCurrentPanel(gen) && connectionBaseline) {
        connectionBaseline.data.distributed.enabled = result.snapshot.data.distributed.enabled;
      }
    }
  } catch (e: unknown) {
    console.error('[ConnectionPanel] Connection stop failed:', e);
    notificationStore.addNotification({
      type: 'error',
      title: '断开连接失败',
      message: String(e),
      toastOnly: true,
    });
  } finally {
    connectionSaving.value = false;
  }
};

const handleReconnect = async () => {
  if (reconnecting.value || connectionSaving.value) return;
  reconnecting.value = true;
  try {
    await invoke('reconnect_distributed_client');
  } catch (e: unknown) {
    notificationStore.addNotification({
      type: 'error',
      title: '重连请求失败',
      message: String(e),
      toastOnly: true,
    });
  } finally {
    reconnecting.value = false;
  }
};

const shizukuReason = ref('');

const extractServiceGranted = (
  val: boolean | ServiceConnectionStatus | null | undefined,
): boolean | null => {
  if (typeof val === 'boolean') return val;
  if (val && typeof val === 'object') {
    return val.enabled === true;
  }
  return null;
};

const applyAndroidTakeoverDto = (dto: AndroidTakeoverStatus) => {
  if (typeof dto.notification === 'boolean') {
    notificationGranted.value = dto.notification;
  }
  const listener = extractServiceGranted(dto.notificationListener);
  if (listener !== null) {
    notificationListenerGranted.value = listener;
  }
  const acc = extractServiceGranted(dto.accessibility);
  if (acc !== null) {
    accessibilityGranted.value = acc;
  }
  if (typeof dto.shizuku === 'boolean') {
    shizukuRunning.value = dto.shizuku;
    shizukuGranted.value = dto.shizuku;
  } else if (dto.shizuku && typeof dto.shizuku === 'object') {
    const shz = dto.shizuku as ShizukuTakeoverStatus;
    shizukuRunning.value = shz.daemonRunning ?? shz.running ?? shz.installed ?? null;
    shizukuGranted.value = shz.available ?? shz.authorized ?? shz.granted ?? null;
    shizukuReason.value = typeof shz.reason === 'string' ? shz.reason : '';
  }
  if (typeof dto.root === 'boolean') {
    emit('update:isRootGranted', dto.root);
  } else if (dto.root && typeof dto.root === 'object' && typeof dto.root.isRoot === 'boolean') {
    emit('update:isRootGranted', dto.root.isRoot);
  } else if (typeof dto.isRoot === 'boolean') {
    emit('update:isRootGranted', dto.isRoot);
  }
};

const refreshTakeoverStatus = async (
  gen = panelGeneration,
  includeRuntimePermissions = false,
) => {
  if (!isCurrentPanel(gen)) return;
  takeoverLoading.value = true;
  try {
    if (isIOS) {
      const perm = await readNotificationPermission();
      if (isCurrentPanel(gen) && perm && typeof perm.authorization === 'string') {
        notificationGranted.value = isNotificationAuthorized(perm);
      }
      return;
    }

    if (isAndroid) {
      const takeoverPromise = invoke<AndroidTakeoverStatus>('get_android_takeover_status');
      const basePermPromise = includeRuntimePermissions
        ? invoke<PermissionStatusDto>('plugin:vcp-mobile|check_all_permissions')
        : Promise.resolve(null);
      const [takeoverRes, basePermRes] = await Promise.allSettled([
        takeoverPromise,
        basePermPromise,
      ]);
      if (!isCurrentPanel(gen)) return;

      if (basePermRes.status === 'fulfilled' && basePermRes.value) {
        if (typeof basePermRes.value.notification === 'boolean') {
          notificationGranted.value = basePermRes.value.notification;
        }
        if (typeof basePermRes.value.notificationListener === 'boolean') {
          notificationListenerGranted.value = basePermRes.value.notificationListener;
        }
      }
      if (takeoverRes.status === 'fulfilled' && takeoverRes.value) {
        applyAndroidTakeoverDto(takeoverRes.value);
      }
    }
  } catch (e) {
    console.warn('[ConnectionPanel] Takeover status probe warning:', e);
  } finally {
    if (isCurrentPanel(gen)) {
      takeoverLoading.value = false;
    }
  }
};

const explainAndroidOnly = (featureTitle: string, detail: string) => {
  notificationStore.addNotification({
    type: 'info',
    title: `${featureTitle}为 Android 专属能力`,
    message: isIOS ? detail : `请在 Android 客户端配置与使用${featureTitle}。`,
    toastOnly: true,
  });
};

const handleNotificationAction = async () => {
  const gen = panelGeneration;
  try {
    if (isIOS) {
      const current = await readNotificationPermission();
      if (!isCurrentPanel(gen)) return;
      if (current.authorization === 'notDetermined') {
        const updated = await requestNotificationPermission();
        if (isCurrentPanel(gen)) {
          notificationGranted.value = isNotificationAuthorized(updated);
        }
      } else {
        await openNotificationSettings();
      }
      return;
    }

    if (isAndroid) {
      await invoke('plugin:vcp-mobile|request_android_permission', {
        pType: 'notification',
      });
      if (isCurrentPanel(gen)) {
        await refreshTakeoverStatus(gen, true);
      }
      return;
    }

    explainAndroidOnly('系统通知权限', '请在移动设备客户端配置系统通知权限。');
  } catch (e: unknown) {
    notificationStore.addNotification({
      type: 'error',
      title: '通知权限操作失败',
      message: String(e),
      toastOnly: true,
    });
  }
};

const scheduleStatusRecheck = () => {
  if (refreshTimer) clearTimeout(refreshTimer);
  const gen = panelGeneration;
  refreshTimer = setTimeout(() => {
    void refreshTakeoverStatus(gen);
  }, 2500);
};

const openTakeoverTarget = async (
  target: AndroidTakeoverTarget,
  label: string,
  iosExplanation: string,
) => {
  if (!isAndroid) {
    explainAndroidOnly(label, iosExplanation);
    return;
  }
  try {
    await invoke('open_android_takeover_settings', { target });
    scheduleStatusRecheck();
  } catch (e: unknown) {
    notificationStore.addNotification({
      type: 'error',
      title: `无法打开${label}设置`,
      message: String(e),
      toastOnly: true,
    });
  }
};

const handleShizukuAction = async () => {
  if (!isAndroid) {
    explainAndroidOnly(
      'Shizuku 桥接',
      'iOS 系统沙盒不存在 Android Binder / ADB 级 Shizuku 服务，无需配置此项。',
    );
    return;
  }
  await refreshTakeoverStatus(panelGeneration);
  if (shizukuGranted.value !== true) {
    notificationStore.addNotification({
      type: 'info',
      title: 'Shizuku 授权指引',
      message:
        shizukuRunning.value === false
          ? '未检测到运行中的 Shizuku 服务。请先启动 Shizuku（无线调试或 ADB 激活），再为 VCPMobile 授权。'
          : '请在 Shizuku 应用中开启 VCPMobile 授权开关，返回后点击刷新即可生效。',
      toastOnly: true,
    });
  }
};

const checkRootState = async () => {
  if (!isAndroid) {
    explainAndroidOnly(
      'Root 特权通道',
      'iOS 不提供 Root 检测、特权命令执行或授权管理器，无需寻找对应权限开关。',
    );
    return;
  }
  try {
    const res = await checkRootAccess();
    emit('update:isRootGranted', res.isRoot);
  } catch (e: unknown) {
    emit('update:isRootGranted', null);
    notificationStore.addNotification({
      type: 'error',
      title: '无法确认 Root 状态',
      message: String(e),
      toastOnly: true,
    });
  }
};

const handleOpenRootManager = async () => {
  await openTakeoverTarget(
    'root_manager',
    'Root 授权管理器',
    'iOS 不提供 Root 检测或 Magisk / KernelSU 授权管理器。',
  );
};

const statusLabel = (granted: boolean | null, androidExclusive = false): string => {
  if (androidExclusive && !isAndroid) return 'ANDROID ONLY';
  if (granted === true) return 'GRANTED';
  if (granted === false) return 'NOT GRANTED';
  return 'UNCHECKED';
};

const statusAccentClass = (granted: boolean | null, androidExclusive = false): string => {
  if (androidExclusive && !isAndroid) return 'border-l-black/15 dark:border-l-white/15';
  if (granted === true) return 'border-l-emerald-500';
  if (granted === false) return 'border-l-amber-500';
  return 'border-l-black/15 dark:border-l-white/15';
};

const shizukuStatusText = computed(() => {
  if (!isAndroid) return 'ANDROID ONLY';
  if (shizukuGranted.value === true) return 'AUTHORIZED';
  if (shizukuRunning.value === true) return 'RUNNING · UNAUTHORIZED';
  if (shizukuRunning.value === false) return 'NOT RUNNING';
  return 'UNCHECKED';
});

watch(
  () => props.isOpen,
  (open) => {
    panelGeneration += 1;
    if (refreshTimer) {
      clearTimeout(refreshTimer);
      refreshTimer = null;
    }
    if (open) {
      void loadSettings(panelGeneration);
      void refreshTakeoverStatus(panelGeneration);
    } else {
      connectionSettingsReady.value = false;
      connectionSettingsLoading.value = false;
      connectionSettingsError.value = '';
    }
  },
  { immediate: true },
);

onBeforeUnmount(() => {
  panelGeneration += 1;
  if (refreshTimer) clearTimeout(refreshTimer);
});
</script>

<template>
  <div
    class="flex-1 min-h-0 overflow-y-auto no-rubber-band px-4 py-3.5 pb-[calc(var(--vcp-safe-bottom,48px)+16px)] space-y-3.5"
  >
    <p
      v-if="isIOS"
      class="border-l-2 border-black/20 dark:border-white/20 pl-3 text-xs leading-relaxed opacity-65"
    >
      节点在前台保持连接，进入后台后自动挂起并在回到前台时按配置恢复。工具仅返回 iOS 系统实际授权的数据；无障碍语义树、通知监听、Shizuku、PRoot 与 Root 属于 Android 专属能力。
    </p>

    <!-- 1. Distributed WebSocket Status Bar -->
    <div
      class="bg-black/3 dark:bg-white/3 border border-black/6 dark:border-white/6 px-3.5 py-3 rounded-xl flex items-center justify-between gap-3"
    >
      <div class="flex items-center gap-2.5 min-w-0">
        <span class="relative flex h-2.5 w-2.5 shrink-0">
          <span
            class="animate-ping absolute inline-flex h-full w-full rounded-full opacity-70"
            :class="
              props.status.connected
                ? 'bg-emerald-400'
                : props.status.state === 'connecting' || props.status.state === 'disconnecting'
                  ? 'bg-amber-400'
                  : 'bg-rose-400'
            "
          />
          <span
            class="relative inline-flex rounded-full h-2.5 w-2.5"
            :class="
              props.status.connected
                ? 'bg-emerald-500'
                : props.status.state === 'connecting' || props.status.state === 'disconnecting'
                  ? 'bg-amber-500'
                  : 'bg-rose-500'
            "
          />
        </span>
        <div class="flex flex-col min-w-0">
          <span class="text-xs font-bold text-primary-text truncate">分布式节点链路</span>
          <span class="text-[9px] opacity-50 font-mono uppercase tracking-wider truncate">
            {{
              props.status.connected
                ? 'CONNECTED'
                : props.status.state === 'connecting'
                  ? 'CONNECTING...'
                  : props.status.state === 'disconnecting'
                    ? 'DISCONNECTING...'
                    : 'DISCONNECTED'
            }}
          </span>
        </div>
      </div>

      <div class="flex items-center gap-1.5 shrink-0">
        <template v-if="props.status.state !== 'disconnected'">
          <button
            type="button"
            :disabled="reconnecting || connectionSaving || props.status.state === 'disconnecting'"
            class="px-2.5 py-1.5 border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[11px] font-bold rounded-lg transition-colors hover:bg-black/8 dark:hover:bg-white/8 disabled:opacity-40"
            @click="handleReconnect"
          >
            {{ reconnecting ? '重连中' : '重连' }}
          </button>
          <button
            type="button"
            :disabled="connectionSaving || props.status.state === 'disconnecting'"
            class="px-3 py-1.5 bg-red-500/15 text-red-500 border border-red-500/25 text-[11px] font-bold rounded-lg transition-colors hover:bg-red-500/25 disabled:opacity-40"
            @click="handleDisconnect"
          >
            断开连接
          </button>
        </template>
        <button
          v-else
          type="button"
          :disabled="!canSaveConnection"
          class="px-3.5 py-1.5 text-white text-[11px] font-bold rounded-lg transition-opacity"
          :class="{ 'opacity-45': connectionButtonDimmed }"
          style="background-color: var(--highlight-text)"
          @click="handleConnect"
        >
          {{ connectionSaving ? '保存中...' : '连接' }}
        </button>
      </div>
    </div>

    <!-- Active Session Telemetry -->
    <div
      v-if="props.status.connected"
      class="bg-black/2 dark:bg-white/2 border border-black/6 dark:border-white/6 px-3.5 py-2.5 rounded-xl divide-y divide-black/5 dark:divide-white/5"
    >
      <div class="flex justify-between items-center py-1.5 text-xs gap-2">
        <span class="opacity-50 shrink-0">本地客户端 ID</span>
        <button
          type="button"
          class="font-mono bg-black/6 dark:bg-white/6 px-2 py-0.5 rounded text-[10px] truncate hover:bg-black/12 dark:hover:bg-white/12 transition-colors"
          @click="emit('copy', props.status.client_id || '', '客户端 ID 已复制')"
        >
          {{ props.status.client_id || 'N/A' }}
        </button>
      </div>
      <div class="flex justify-between items-center py-1.5 text-xs gap-2">
        <span class="opacity-50 shrink-0">服务端连接 ID</span>
        <button
          type="button"
          class="font-mono bg-black/6 dark:bg-white/6 px-2 py-0.5 rounded text-[10px] truncate hover:bg-black/12 dark:hover:bg-white/12 transition-colors"
          @click="emit('copy', props.status.server_id || '', '服务端 ID 已复制')"
        >
          {{ props.status.server_id || 'N/A' }}
        </button>
      </div>
      <div class="flex justify-between items-center py-1.5 text-xs">
        <span class="opacity-50">本次已发布插件</span>
        <span class="font-mono text-[11px] font-bold">
          {{ props.status.registered_tools }} / {{ props.totalPluginCount }}
        </span>
      </div>
    </div>

    <!-- Connection Failure Log -->
    <div
      v-if="props.status.last_error"
      class="border-l-2 border-l-red-500 bg-red-500/8 border-y border-r border-red-500/20 px-3.5 py-2.5 rounded-lg space-y-1"
    >
      <div class="text-red-500 text-[11px] font-bold font-mono uppercase tracking-wider">
        CONNECTION_ERROR
      </div>
      <p class="text-[10px] font-mono text-red-500/90 whitespace-pre-wrap leading-relaxed break-all">
        {{ props.status.last_error }}
      </p>
    </div>

    <!-- 2. Endpoint Configuration -->
    <SettingsCard>
      <div class="space-y-3.5 py-0.5">
        <p
          v-if="connectionSettingsLoading && !connectionSettingsRefreshing"
          class="text-xs opacity-60"
          role="status"
        >
          正在读取连接配置...
        </p>
        <div
          v-else-if="connectionSettingsError"
          class="flex items-center justify-between gap-3 text-xs"
        >
          <span class="text-red-500" role="alert">{{ connectionSettingsError }}</span>
          <button
            type="button"
            class="shrink-0 rounded-lg border border-black/10 dark:border-white/10 px-3 py-1.5 text-[11px] font-bold disabled:opacity-40"
            :disabled="connectionSaving"
            @click="retryConnectionSettings"
          >
            重新加载
          </button>
        </div>
        <SettingsTextField
          v-model="deviceName"
          label="节点名称 / Device Name"
          placeholder="固定为 VCPMobile"
          :disabled="true"
        />
        <SettingsTextField
          v-model="wsUrl"
          label="WS 服务地址 / WebSocket URL"
          placeholder="读取自服务器连接"
          mono
          :disabled="true"
        />
        <SettingsTextField
          v-model="vcpKey"
          label="VCP 鉴权密钥 / VCP API Key"
          placeholder="读取自服务器连接"
          is-secure
          :disabled="true"
        />
      </div>
    </SettingsCard>

    <!-- 3. Mobile Takeover Permission Base -->
    <section class="space-y-2 pt-1">
      <div class="flex items-center justify-between px-0.5">
        <div class="flex items-center gap-2 min-w-0">
          <span class="text-xs font-bold text-primary-text tracking-tight">移动端接管权限基座</span>
          <span class="text-[9px] font-mono uppercase opacity-45">L0–L2 TIERS</span>
        </div>
        <button
          type="button"
          :disabled="takeoverLoading"
          class="px-2 py-1 rounded-md border border-black/8 dark:border-white/8 bg-black/3 dark:bg-white/3 text-[10px] font-mono font-bold opacity-75 hover:opacity-100 transition-opacity disabled:opacity-35"
          @click="refreshTakeoverStatus(undefined, true)"
        >
          {{ takeoverLoading ? 'PROBING...' : '刷新状态' }}
        </button>
      </div>

      <div class="space-y-1.5">
        <!-- Row 1: Notification (L0 Dual-Platform) -->
        <div
          class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 bg-black/2 dark:bg-white/2 rounded-lg px-3 py-2.5 flex items-center justify-between gap-3"
          :class="statusAccentClass(notificationGranted)"
        >
          <div class="flex flex-col min-w-0 gap-0.5">
            <div class="flex items-center gap-1.5 flex-wrap">
              <span class="text-xs font-bold text-primary-text">系统通知推送</span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono font-bold bg-blue-500/10 text-blue-600 dark:text-blue-400 border border-blue-500/20">
                L0
              </span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono opacity-55 border border-black/10 dark:border-white/10">
                双端
              </span>
            </div>
            <span class="text-[10px] font-mono opacity-50 truncate">
              {{ statusLabel(notificationGranted) }} · device.notification.*
            </span>
          </div>
          <button
            type="button"
            class="px-2.5 py-1 rounded-md border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold shrink-0 hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
            @click="handleNotificationAction"
          >
            {{ notificationGranted === true ? '系统设置' : '请求授权' }}
          </button>
        </div>

        <!-- Row 2: Android Notification Listener (L1) -->
        <div
          class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 bg-black/2 dark:bg-white/2 rounded-lg px-3 py-2.5 flex items-center justify-between gap-3"
          :class="statusAccentClass(notificationListenerGranted, true)"
        >
          <div class="flex flex-col min-w-0 gap-0.5">
            <div class="flex items-center gap-1.5 flex-wrap">
              <span class="text-xs font-bold text-primary-text">通知监听服务</span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono font-bold bg-amber-500/10 text-amber-600 dark:text-amber-400 border border-amber-500/20">
                L1
              </span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono opacity-55 border border-black/10 dark:border-white/10">
                Android
              </span>
            </div>
            <span class="text-[10px] font-mono opacity-50 truncate">
              {{ statusLabel(notificationListenerGranted, true) }} · android.notifications.*
            </span>
          </div>
          <button
            type="button"
            class="px-2.5 py-1 rounded-md border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold shrink-0 hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
            @click="
              openTakeoverTarget(
                'notification_listener',
                '通知监听服务',
                'iOS 系统不开放跨应用全局通知队列读取与清除权限。',
              )
            "
          >
            {{ isAndroid ? '前往设置' : '平台说明' }}
          </button>
        </div>

        <!-- Row 3: Android Accessibility UI Semantic Tree (L1) -->
        <div
          class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 bg-black/2 dark:bg-white/2 rounded-lg px-3 py-2.5 flex items-center justify-between gap-3"
          :class="statusAccentClass(accessibilityGranted, true)"
        >
          <div class="flex flex-col min-w-0 gap-0.5">
            <div class="flex items-center gap-1.5 flex-wrap">
              <span class="text-xs font-bold text-primary-text">无障碍 UI 语义树</span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono font-bold bg-amber-500/10 text-amber-600 dark:text-amber-400 border border-amber-500/20">
                L1
              </span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono opacity-55 border border-black/10 dark:border-white/10">
                Android
              </span>
            </div>
            <span class="text-[10px] font-mono opacity-50 truncate">
              {{ statusLabel(accessibilityGranted, true) }} · android.accessibility.*
            </span>
          </div>
          <button
            type="button"
            class="px-2.5 py-1 rounded-md border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold shrink-0 hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
            @click="
              openTakeoverTarget(
                'accessibility',
                '无障碍 UI 语义树',
                'iOS 系统不允许应用读取第三方界面无障碍节点树或注入全局触控手势。',
              )
            "
          >
            {{ isAndroid ? '前往设置' : '平台说明' }}
          </button>
        </div>

        <!-- Row 4: Shizuku Binder (L1) -->
        <div
          class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 bg-black/2 dark:bg-white/2 rounded-lg px-3 py-2.5 flex items-center justify-between gap-3"
          :class="statusAccentClass(shizukuGranted, true)"
        >
          <div class="flex flex-col min-w-0 gap-0.5">
            <div class="flex items-center gap-1.5 flex-wrap">
              <span class="text-xs font-bold text-primary-text">Shizuku 系统桥接</span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono font-bold bg-amber-500/10 text-amber-600 dark:text-amber-400 border border-amber-500/20">
                L1
              </span>
              <span class="px-1.5 py-0.2 rounded text-[9px] font-mono opacity-55 border border-black/10 dark:border-white/10">
                Android
              </span>
            </div>
            <span class="text-[10px] font-mono opacity-50 truncate">
              {{ shizukuStatusText }} · android.shizuku.*
            </span>
          </div>
          <button
            type="button"
            class="px-2.5 py-1 rounded-md border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold shrink-0 hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
            @click="handleShizukuAction"
          >
            {{ isAndroid ? '检测状态' : '平台说明' }}
          </button>
        </div>

        <!-- Row 5: Root UID 0 Access (L2) -->
        <div
          class="border-l-2 border-y border-r border-y-black/6 border-r-black/6 dark:border-y-white/6 dark:border-r-white/6 bg-black/2 dark:bg-white/2 rounded-lg px-3 py-2.5 flex flex-col gap-2"
          :class="
            !isAndroid
              ? 'border-l-black/15 dark:border-l-white/15'
              : props.isRootGranted === true
                ? 'border-l-emerald-500'
                : props.isRootGranted === false
                  ? 'border-l-rose-500'
                  : 'border-l-black/15 dark:border-l-white/15'
          "
        >
          <div class="flex items-center justify-between gap-3">
            <div class="flex flex-col min-w-0 gap-0.5">
              <div class="flex items-center gap-1.5 flex-wrap">
                <span class="text-xs font-bold text-primary-text">超级用户 Root 通道</span>
                <span class="px-1.5 py-0.2 rounded text-[9px] font-mono font-bold bg-rose-500/10 text-rose-600 dark:text-rose-400 border border-rose-500/20">
                  L2
                </span>
                <span class="px-1.5 py-0.2 rounded text-[9px] font-mono opacity-55 border border-black/10 dark:border-white/10">
                  Android
                </span>
              </div>
              <span class="text-[10px] font-mono opacity-50 truncate">
                {{ statusLabel(props.isRootGranted, true) }} · android.root.*
              </span>
            </div>

            <div class="flex items-center gap-1.5 shrink-0">
              <button
                type="button"
                class="px-2.5 py-1 rounded-md border border-black/10 dark:border-white/10 bg-black/4 dark:bg-white/4 text-[10px] font-bold hover:bg-black/8 dark:hover:bg-white/8 transition-colors"
                @click="checkRootState"
              >
                {{ !isAndroid ? '平台说明' : props.isRootGranted === null ? '检测 Root' : '重检' }}
              </button>
              <button
                v-if="isAndroid && props.isRootGranted === false"
                type="button"
                class="px-2.5 py-1 rounded-md text-white text-[10px] font-bold transition-opacity hover:opacity-90"
                style="background-color: var(--highlight-text)"
                @click="handleOpenRootManager"
              >
                管理器授权
              </button>
            </div>
          </div>

          <p v-if="isAndroid && props.isRootGranted === false" class="text-[10px] opacity-60 leading-relaxed">
            未取得 UID 0 授权。若已安装 Magisk、KernelSU 或 APatch，可点击“管理器授权”授予超级用户权限。
          </p>
        </div>
      </div>
    </section>
  </div>
</template>
