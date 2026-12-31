<script setup lang="ts">
import { computed, ref } from 'vue';
import { Eye, EyeOff, ArrowRight } from '@lucide/vue';
import { useAppLifecycleStore } from '../../core/stores/appLifecycle';
import { useHubStore } from '../../core/stores/hubStore';
import { useSettingsStore } from '../../core/stores/settings';
import type { LoginConflictPolicy } from '../../core/hub/contracts';

const lifecycleStore = useAppLifecycleStore();
const hubStore = useHubStore();
const settingsStore = useSettingsStore();

const vchatUrl = ref(settingsStore.settings?.hub.url ?? '');
const username = ref(settingsStore.settings?.server.adminUsername ?? '');
const password = ref(settingsStore.settings?.server.adminPassword ?? '');
const showPassword = ref(false);

const submitting = ref(false);
const skipping = ref(false);
const phaseHint = ref('');
const errorMsg = ref('');
const conflictCloudAt = ref<number | null>(null);

const canSubmit = computed(
  () =>
    !submitting.value
    && !skipping.value
    && vchatUrl.value.trim().length > 0
    && username.value.trim().length > 0
    && password.value.length > 0,
);

const formattedConflictTime = computed(() => {
  if (!conflictCloudAt.value) return '未知时间';
  try {
    return new Date(conflictCloudAt.value).toLocaleString();
  } catch {
    return String(conflictCloudAt.value);
  }
});

const runLogin = async (policy?: LoginConflictPolicy) => {
  if (submitting.value || skipping.value) return;
  errorMsg.value = '';
  conflictCloudAt.value = null;
  submitting.value = true;
  phaseHint.value = '正在校验身份并同步配置...';
  try {
    const outcome = await hubStore.accountLogin(
      vchatUrl.value.trim(),
      username.value.trim(),
      password.value,
      policy,
    );
    if (outcome.status === 'conflict') {
      conflictCloudAt.value = outcome.cloudUpdatedAt;
      return;
    }
    phaseHint.value = '同步就绪，正在进入应用...';
    await lifecycleStore.continueAfterLoginOnboarding();
  } catch (err) {
    errorMsg.value = err instanceof Error ? err.message : String(err);
  } finally {
    submitting.value = false;
    phaseHint.value = '';
  }
};

const handleSkip = async () => {
  if (submitting.value || skipping.value) return;
  errorMsg.value = '';
  conflictCloudAt.value = null;
  skipping.value = true;
  try {
    await hubStore.skipLoginOnboarding();
    await lifecycleStore.continueAfterLoginOnboarding();
  } catch (err) {
    errorMsg.value = err instanceof Error ? err.message : String(err);
  } finally {
    skipping.value = false;
  }
};
</script>

<template>
  <div class="vcp-viewport-surface vcp-safe-inline fixed inset-0 z-gate bg-[var(--primary-bg)] text-[var(--primary-text)] flex flex-col overflow-hidden select-none no-rubber-band">
    <!-- 顶部品牌区 -->
    <div class="vcp-login-hero w-full bg-[var(--secondary-bg)] border-b border-black/8 dark:border-white/8 px-6 pb-6 shrink-0">
      <div class="max-w-md mx-auto flex items-center gap-4">
        <div class="w-14 h-14 rounded-2xl bg-[var(--primary-bg)] border border-black/8 dark:border-white/10 flex items-center justify-center shrink-0">
          <img src="/vcpmobile.svg" alt="VCP Mobile" class="w-10 h-10" />
        </div>
        <div class="min-w-0">
          <div class="flex items-center gap-2">
            <h1 class="text-[18px] font-bold tracking-tight">登录 VChat</h1>
            <span class="font-mono text-[10px] px-1.5 py-0.5 rounded bg-black/6 dark:bg-white/10 text-[var(--secondary-text)]">
              SYNC
            </span>
          </div>
          <p class="text-[12.5px] text-[var(--secondary-text)] mt-1 leading-relaxed">
            绑定桌面端 VChat 账号，自动恢复配置、规则与会话。
          </p>
        </div>
      </div>
    </div>

    <!-- 主表单区 -->
    <div class="flex-1 min-h-0 overflow-y-auto px-6 py-6">
      <form class="max-w-md mx-auto space-y-5" @submit.prevent="runLogin()">
        <div class="space-y-1.5">
          <label for="vchat-login-url" class="block text-[12px] font-semibold text-[var(--secondary-text)]">
            VChat 地址
          </label>
          <input
            id="vchat-login-url"
            v-model="vchatUrl"
            type="url"
            inputmode="url"
            autocomplete="url"
            spellcheck="false"
            :disabled="submitting || skipping"
            placeholder="http://192.168.1.10:5976"
            class="w-full px-3.5 py-3 rounded-xl bg-[var(--secondary-bg)] border border-black/10 dark:border-white/12 font-mono text-[13.5px] text-[var(--primary-text)] placeholder:opacity-40 focus:outline-none focus:border-[var(--highlight-text)] transition-colors"
          />
        </div>

        <div class="space-y-1.5">
          <label for="vchat-login-username" class="block text-[12px] font-semibold text-[var(--secondary-text)]">
            管理员账号
          </label>
          <input
            id="vchat-login-username"
            v-model="username"
            type="text"
            autocomplete="username"
            spellcheck="false"
            :disabled="submitting || skipping"
            placeholder="输入桌面 VChat「用户身份」中的管理员账号"
            class="w-full px-3.5 py-3 rounded-xl bg-[var(--secondary-bg)] border border-black/10 dark:border-white/12 font-mono text-[13.5px] text-[var(--primary-text)] placeholder:opacity-40 focus:outline-none focus:border-[var(--highlight-text)] transition-colors"
          />
        </div>

        <div class="space-y-1.5">
          <label for="vchat-login-password" class="block text-[12px] font-semibold text-[var(--secondary-text)]">
            管理员密码
          </label>
          <div class="relative">
            <input
              id="vchat-login-password"
              v-model="password"
              :type="showPassword ? 'text' : 'password'"
              autocomplete="current-password"
              spellcheck="false"
              :disabled="submitting || skipping"
              placeholder="输入管理员密码"
              class="w-full pl-3.5 pr-11 py-3 rounded-xl bg-[var(--secondary-bg)] border border-black/10 dark:border-white/12 font-mono text-[13.5px] text-[var(--primary-text)] placeholder:opacity-40 focus:outline-none focus:border-[var(--highlight-text)] transition-colors"
            />
            <button
              type="button"
              :aria-label="showPassword ? '隐藏密码' : '显示密码'"
              class="absolute right-2 top-1/2 -translate-y-1/2 w-8 h-8 flex items-center justify-center rounded-lg text-[var(--secondary-text)] opacity-70 active:opacity-40 bg-transparent border-0 cursor-pointer"
              @click="showPassword = !showPassword"
            >
              <EyeOff v-if="showPassword" :size="16" />
              <Eye v-else :size="16" />
            </button>
          </div>
        </div>

        <div
          v-if="errorMsg"
          role="alert"
          class="relative pl-3 pr-2 py-2.5 bg-red-500/8 text-[12px] font-mono text-red-600 dark:text-red-400 break-words"
        >
          <span class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-red-500" aria-hidden="true" />
          {{ errorMsg }}
        </div>

        <div
          v-if="conflictCloudAt !== null"
          class="relative pl-3.5 pr-3 py-3 bg-[var(--secondary-bg)] border border-black/10 dark:border-white/12 rounded-xl space-y-3"
        >
          <span class="absolute left-0 top-2 bottom-2 w-[2px] rounded-r bg-[var(--highlight-text)]" aria-hidden="true" />
          <div class="space-y-1">
            <p class="text-[13px] font-semibold text-[var(--primary-text)]">检测到云端已有配置档案</p>
            <p class="text-[11.5px] text-[var(--secondary-text)] leading-relaxed">
              桌面 VChat 已保存手机云配置（更新于 <span class="font-mono">{{ formattedConflictTime }}</span>），且当前设备存在本地修改。请选择合并方向：
            </p>
          </div>
          <div class="flex flex-col gap-2">
            <button
              type="button"
              :disabled="submitting"
              class="w-full py-2.5 px-3 rounded-lg bg-[var(--primary-text)] text-[var(--primary-bg)] text-[13px] font-semibold active:opacity-80 transition-opacity cursor-pointer"
              @click="runLogin('use_cloud')"
            >
              使用 VChat 云端配置覆盖本机
            </button>
            <button
              type="button"
              :disabled="submitting"
              class="w-full py-2.5 px-3 rounded-lg border border-black/12 dark:border-white/15 bg-transparent text-[var(--primary-text)] text-[13px] font-semibold active:opacity-65 transition-opacity cursor-pointer"
              @click="runLogin('overwrite_cloud')"
            >
              以本机当前配置更新到云端
            </button>
          </div>
        </div>

        <p v-if="phaseHint" class="text-[12px] font-mono text-[var(--secondary-text)] text-center">
          {{ phaseHint }}
        </p>

        <div class="pt-2 space-y-3">
          <button
            type="submit"
            :disabled="!canSubmit"
            class="w-full py-3.5 px-4 rounded-xl bg-[var(--primary-text)] text-[var(--primary-bg)] text-[14.5px] font-bold flex items-center justify-center gap-2 active:opacity-80 disabled:opacity-35 transition-opacity cursor-pointer"
          >
            <span>{{ submitting ? '正在登录并同步...' : '登录并同步' }}</span>
            <ArrowRight v-if="!submitting" :size="16" />
          </button>

          <button
            type="button"
            :disabled="submitting || skipping"
            class="w-full py-3 px-4 rounded-xl bg-transparent border border-black/10 dark:border-white/12 text-[13px] font-semibold text-[var(--secondary-text)] active:opacity-60 disabled:opacity-35 transition-opacity cursor-pointer"
            @click="handleSkip"
          >
            {{ skipping ? '正在进入单机模式...' : '跳过（单机使用）' }}
          </button>
        </div>
      </form>
    </div>
  </div>
</template>

<style scoped>
.vcp-login-hero {
  padding-top: calc(var(--vcp-safe-top, 0px) + 2.25rem);
}
</style>
