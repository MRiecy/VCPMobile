<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { useChatSessionStore } from "../../../core/stores/chatSessionStore";
import { useHubStore } from "../../../core/stores/hubStore";
import { useOverlayStore } from "../../../core/stores/overlay";
import { useSettingsStore } from "../../../core/stores/settings";
import { useThemeStore } from "../../../core/stores/theme";
import type { LoginConflictPolicy } from "../../../core/hub/contracts";
import { convertFileSrc } from "@tauri-apps/api/core";
import { deleteTempFile } from "tauri-plugin-vcp-mobile";
import { cancelFileOperation, pickFile } from "../../../core/utils/nativeFilePicker";
import { useAssistantStore } from "../../../core/stores/assistant";
import { useNotificationStore } from "../../../core/stores/notification";
import { isAndroid, isIOS } from "../../../core/utils/platform";
import type { IdentityFields } from "../editing/fieldSets";
import SettingsCard from "../../../components/settings/SettingsCard.vue";
import SettingsTextField from "../../../components/settings/SettingsTextField.vue";
import AvatarCropper from "../../../components/ui/AvatarCropper.vue";
import VcpAvatar from "../../../components/ui/VcpAvatar.vue";

const props = defineProps<{
  settings: Readonly<IdentityFields>;
  active: boolean;
  disabled?: boolean;
  syncAccountBaseline?: () => void;
  flushProfileBeforeDisconnect?: () => Promise<void>;
}>();
const emit = defineEmits<{ edit: [patch: Partial<IdentityFields>] }>();

const assistantStore = useAssistantStore();
const notificationStore = useNotificationStore();
const chatSessionStore = useChatSessionStore();
const hubStore = useHubStore();
const overlayStore = useOverlayStore();
const settingsStore = useSettingsStore();
const themeStore = useThemeStore();

const isLoggedIn = computed(() => !(settingsStore.settings?.hub.standaloneMode ?? true));
const accountBusy = ref(false);
const accountError = ref("");
const conflictCloudAt = ref<number | null>(null);

const canLogin = computed(
  () =>
    !props.disabled
    && !accountBusy.value
    && !isLoggedIn.value
    && props.settings["hub.url"].trim().length > 0
    && props.settings["server.adminUsername"].trim().length > 0
    && props.settings["server.adminPassword"].length > 0,
);

const formattedConflictTime = computed(() => {
  if (!conflictCloudAt.value) return "未知时间";
  try {
    return new Date(conflictCloudAt.value).toLocaleString();
  } catch {
    return String(conflictCloudAt.value);
  }
});

const runLogin = async (policy?: LoginConflictPolicy) => {
  if (disposed || props.disabled || accountBusy.value || isLoggedIn.value) return;
  accountError.value = "";
  conflictCloudAt.value = null;
  accountBusy.value = true;
  try {
    const outcome = await hubStore.accountLogin(
      props.settings["hub.url"].trim(),
      props.settings["server.adminUsername"].trim(),
      props.settings["server.adminPassword"],
      policy,
    );
    if (disposed) return;
    if (outcome.status === "conflict") {
      conflictCloudAt.value = outcome.cloudUpdatedAt;
      return;
    }
    props.syncAccountBaseline?.();
    await Promise.all([
      assistantStore.fetchAgentsAndGroups(),
      themeStore.initTheme(),
    ]);
    if (disposed) return;
    chatSessionStore.reconcileCurrentConversation();
    notificationStore.addNotification({
      type: "success",
      title: "已登录 VChat",
      message: outcome.restoredFromCloud
        ? "已从 VChat 云端恢复配置并接入实时同步。"
        : "已绑定 VChat 账号并接入实时同步。",
      toastOnly: true,
    });
  } catch (error) {
    if (!disposed) {
      accountError.value = error instanceof Error ? error.message : String(error);
    }
  } finally {
    if (!disposed) accountBusy.value = false;
  }
};

const handleSwitchToStandalone = async () => {
  if (disposed || props.disabled || accountBusy.value || !isLoggedIn.value) return;
  accountError.value = "";
  const confirmed = await overlayStore.showConfirm({
    title: "切换至单机模式？",
    message: "将断开 VChat 实时同步与云配置同步，并清除本机登录凭据；现有聊天缓存与本机配置会保留。",
    isDanger: true,
  });
  if (!confirmed || disposed) return;
  accountBusy.value = true;
  try {
    await props.flushProfileBeforeDisconnect?.();
    await hubStore.switchToStandalone();
    if (disposed) return;
    props.syncAccountBaseline?.();
    notificationStore.addNotification({
      type: "info",
      title: "已切换至单机模式",
      message: "VChat 账号已断开，本机数据已保留。",
      toastOnly: true,
    });
  } catch (error) {
    if (!disposed) {
      accountError.value = error instanceof Error ? error.message : String(error);
    }
  } finally {
    if (!disposed) accountBusy.value = false;
  }
};

// Avatar Logic
const isCropping = ref(false);
const isPickingAvatar = ref(false);
const isSavingAvatar = ref(false);
const cropImg = ref("");
const avatarWorkingPath = ref<string | null>(null);
let disposed = false;
let avatarOperationId: string | null = null;

const releaseAvatarWorkingCopy = async () => {
  const filePath = avatarWorkingPath.value;
  avatarWorkingPath.value = null;
  cropImg.value = "";
  if (!filePath) return;
  try {
    await deleteTempFile(filePath);
  } catch (error) {
    console.warn("Failed to delete user avatar working copy:", error);
  }
};

const triggerFileInput = async () => {
  if (disposed || !props.active || props.disabled || isPickingAvatar.value || isCropping.value || isSavingAvatar.value) return;
  if (!isAndroid && !isIOS) {
    notificationStore.addNotification({
      type: "info",
      title: "头像选图暂不可用",
      message: "当前预览环境不提供原生头像选图。",
      toastOnly: true,
    });
    return;
  }
  isPickingAvatar.value = true;
  const operationId = `avatar_${crypto.randomUUID()}`;
  avatarOperationId = operationId;
  try {
    await releaseAvatarWorkingCopy();
    if (disposed || avatarOperationId !== operationId) return;
    const picked = await pickFile("avatar", { operationId });
    if (disposed || avatarOperationId !== operationId) {
      await deleteTempFile(picked.path);
      return;
    }
    avatarWorkingPath.value = picked.path;
    cropImg.value = convertFileSrc(picked.path);
    isCropping.value = true;
  } catch (error) {
    if (disposed) return;
    if (!String(error).toLowerCase().includes("cancel")) {
      console.error("Failed to prepare user avatar image:", error);
      notificationStore.addNotification({
        type: "error",
        title: "头像读取失败",
        message: String(error) || "请选择其他图片后重试",
        toastOnly: true,
      });
    }
  } finally {
    if (avatarOperationId === operationId) avatarOperationId = null;
    if (!disposed) isPickingAvatar.value = false;
  }
};

const cancelAvatarCrop = () => {
  isCropping.value = false;
  void releaseAvatarWorkingCopy();
};

// Removed avatarUrl computed as we use avatarDisplayUrl via IPC

const onCropConfirm = async (blob: Blob) => {
  if (disposed || !props.active || props.disabled) return;
  isCropping.value = false;
  isSavingAvatar.value = true;
  
  try {
    await releaseAvatarWorkingCopy();
    const arrayBuffer = await blob.arrayBuffer();
    const bytes = new Uint8Array(arrayBuffer);
    
    // Use assistantStore to save avatar and get notification
    await assistantStore.saveAvatar("user", "user_avatar", blob.type, bytes);

  } catch (err) {
    console.error("Failed to save user avatar:", err);
  } finally {
    if (!disposed) isSavingAvatar.value = false;
  }
};

const deactivate = () => {
  disposed = true;
  isCropping.value = false;
  isPickingAvatar.value = false;
  if (avatarOperationId) {
    const operationId = avatarOperationId;
    avatarOperationId = null;
    void cancelFileOperation(operationId).catch(console.warn);
  }
  void releaseAvatarWorkingCopy();
};
watch(() => props.active, (active) => { if (!active) deactivate(); }, { flush: 'sync' });
onUnmounted(deactivate);
</script>

<template>
  <SettingsCard variant="glass">
    <div class="flex items-center gap-5">
      <div @click="triggerFileInput" class="group cursor-pointer active:scale-95 transition-all relative">
        <VcpAvatar 
          owner-type="user" 
          owner-id="user_avatar" 
          :fallback-name="settings['identity.userName']"
          size="w-16 h-16"
          rounded="rounded-full"
          dominant-color="var(--primary)"
        />
        <div class="absolute inset-0 rounded-full bg-black/40 opacity-0 group-hover:opacity-100 flex items-center justify-center z-20 transition-opacity">
          <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="white" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M23 19a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4l2-3h6l2 3h4a2 2 0 0 1 2 2z"></path><circle cx="12" cy="13" r="4"></circle></svg>
        </div>
      </div>
      <div class="flex-1 min-w-0">
        <div v-if="isLoggedIn" class="flex items-center justify-end mb-1.5">
          <span class="inline-flex items-center gap-1.5 font-mono text-[10.5px] font-semibold px-2 py-0.5 rounded bg-emerald-500/12 text-emerald-600 dark:text-emerald-400">
            <span class="w-1.5 h-1.5 rounded-full bg-emerald-500" aria-hidden="true" />
            VCHAT 已登录
          </span>
        </div>
        <SettingsTextField :model-value="settings['identity.userName']" :disabled="disabled" label="用户名" placeholder="输入你的名字..."
          @update:model-value="emit('edit', { 'identity.userName': $event })" />
      </div>
    </div>
    
    <div class="mt-4 pt-4 border-t border-black/5 dark:border-white/5 space-y-4">
      <SettingsTextField
        :model-value="settings['hub.url']"
        :disabled="disabled || isLoggedIn || accountBusy"
        @update:model-value="emit('edit', { 'hub.url': $event })"
        label="VChat 地址"
        placeholder="http://192.168.1.10:5976"
        mono
      />

      <div class="flex gap-4">
        <div class="flex-1">
          <SettingsTextField 
            :model-value="settings['server.adminUsername']"
            :disabled="disabled || isLoggedIn || accountBusy"
            @update:model-value="emit('edit', { 'server.adminUsername': $event })"
            label="管理员账号" 
            placeholder="VCP 管理员用户名" 
            mono
          />
        </div>
        <div class="flex-1">
          <SettingsTextField 
            :model-value="settings['server.adminPassword']"
            :disabled="disabled || isLoggedIn || accountBusy"
            @update:model-value="emit('edit', { 'server.adminPassword': $event })"
            label="管理员密码" 
            placeholder="鉴权密码" 
            is-secure 
            mono
          />
        </div>
      </div>

      <p
        v-if="accountError"
        role="alert"
        class="relative pl-3 pr-2 py-2 bg-red-500/8 text-[11px] font-mono text-red-600 dark:text-red-400 break-words"
      >
        <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500" aria-hidden="true" />
        {{ accountError }}
      </p>

      <div
        v-if="conflictCloudAt !== null"
        class="relative pl-3.5 pr-3 py-3 bg-black/3 dark:bg-white/5 border border-black/10 dark:border-white/12 rounded-xl space-y-2.5"
      >
        <span class="absolute left-0 top-2 bottom-2 w-[2px] rounded-r bg-[var(--highlight-text)]" aria-hidden="true" />
        <p class="text-[12px] font-semibold text-[var(--primary-text)]">检测到 VChat 云端已有配置档案</p>
        <p class="text-[11px] text-[var(--secondary-text)] leading-relaxed">
          云端更新于 <span class="font-mono">{{ formattedConflictTime }}</span>，当前设备存在本地修改，请选择合并方向：
        </p>
        <div class="flex flex-col gap-2">
          <button
            type="button"
            :disabled="accountBusy"
            class="w-full py-2 px-3 rounded-lg bg-[var(--primary-text)] text-[var(--primary-bg)] text-[12px] font-semibold active:opacity-80 cursor-pointer"
            @click="runLogin('use_cloud')"
          >
            使用 VChat 云端配置覆盖本机
          </button>
          <button
            type="button"
            :disabled="accountBusy"
            class="w-full py-2 px-3 rounded-lg border border-black/12 dark:border-white/15 bg-transparent text-[var(--primary-text)] text-[12px] font-semibold active:opacity-65 cursor-pointer"
            @click="runLogin('overwrite_cloud')"
          >
            以本机当前配置更新到云端
          </button>
        </div>
      </div>

      <div class="pt-1">
        <button
          v-if="!isLoggedIn"
          type="button"
          :disabled="!canLogin"
          class="w-full py-2.5 px-4 rounded-xl bg-[var(--primary-text)] text-[var(--primary-bg)] text-[13px] font-semibold active:opacity-80 disabled:opacity-35 transition-opacity cursor-pointer"
          @click="runLogin()"
        >
          {{ accountBusy ? "正在登录并同步..." : "登录 VChat" }}
        </button>
        <button
          v-else
          type="button"
          :disabled="disabled || accountBusy"
          class="w-full py-2.5 px-4 rounded-xl border border-black/12 dark:border-white/15 bg-transparent text-[13px] font-semibold text-[var(--secondary-text)] active:opacity-60 disabled:opacity-35 transition-opacity cursor-pointer"
          @click="handleSwitchToStandalone"
        >
          {{ accountBusy ? "正在切换..." : "切换至单机模式" }}
        </button>
      </div>
    </div>

  </SettingsCard>

  <!-- 头像裁剪器 -->
  <AvatarCropper v-if="active && isCropping" :img="cropImg" @cancel="cancelAvatarCrop" @confirm="onCropConfirm" />
</template>
