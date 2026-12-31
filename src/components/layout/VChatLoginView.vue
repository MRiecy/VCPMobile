<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref } from 'vue';
import { Eye, EyeOff, LoaderCircle, CircleHelp } from '@lucide/vue';
import { useAppLifecycleStore } from '../../core/stores/appLifecycle';
import { useHubStore } from '../../core/stores/hubStore';
import { useSettingsStore } from '../../core/stores/settings';
import { useThemeStore } from '../../core/stores/theme';
import type { LoginConflictPolicy } from '../../core/hub/contracts';
import WebGLFluidBackground from '../ui/WebGLFluidBackground.vue';

const lifecycleStore = useAppLifecycleStore();
const hubStore = useHubStore();
const settingsStore = useSettingsStore();
const themeStore = useThemeStore();

const vSlotRef = ref<HTMLElement | null>(null);
const usernameInputRef = ref<HTMLInputElement | null>(null);
const passwordInputRef = ref<HTMLInputElement | null>(null);

const vchatUrl = ref(settingsStore.settings?.hub.url ?? '');
const username = ref(settingsStore.settings?.server.adminUsername ?? '');
const password = ref(settingsStore.settings?.server.adminPassword ?? '');
const showPassword = ref(false);
const showHelp = ref(false);

const submitting = ref(false);
const skipping = ref(false);
const errorMsg = ref('');
const conflictCloudAt = ref<number | null>(null);

/**
 * 启幕编排状态机（纯 GPU 合成层 transform / opacity / stroke-dashoffset）：
 * - measuring: 首帧前同步测量 [V] 落位点，避免任何位置跳变
 * - drawing:   112px 大号干净 V 字在视口黄金中心优雅自绘（~920ms）+ 青点轻落（~340ms）+ 240ms 呼吸停顿
 * - landing:   大号 V 丝滑缩小（1.0 -> 0.3214 超采样降缩）并飞入 [V]Chat 锁位，同时 Chat 与浮空登录框同步显现
 * - settled:   全部就位，归于零位移常态
 */
type IntroStage = 'measuring' | 'drawing' | 'landing' | 'settled';
const introStage = ref<IntroStage>('measuring');
const heroOffset = ref({ dx: 0, dy: 0 });

const introTimers: ReturnType<typeof setTimeout>[] = [];
let introRaf = 0;

const isDark = computed(() => themeStore.isDarkResolved);
const formVisible = computed(() => introStage.value === 'landing' || introStage.value === 'settled');

const canSubmit = computed(
  () =>
    !submitting.value
    && !skipping.value
    && vchatUrl.value.trim().length > 0
    && username.value.trim().length > 0
    && password.value.length > 0,
);

const formattedConflictTime = computed(() => {
  if (!conflictCloudAt.value) return '';
  try {
    return new Date(conflictCloudAt.value).toLocaleString();
  } catch {
    return String(conflictCloudAt.value);
  }
});

const vGlyphStyle = computed(() => ({
  '--v-dx': `${heroOffset.value.dx.toFixed(2)}px`,
  '--v-dy': `${heroOffset.value.dy.toFixed(2)}px`,
}));

const focusUsername = () => usernameInputRef.value?.focus();
const focusPassword = () => passwordInputRef.value?.focus();

const runLogin = async (policy?: LoginConflictPolicy) => {
  if (!canSubmit.value && !policy) return;
  if (submitting.value || skipping.value) return;
  errorMsg.value = '';
  conflictCloudAt.value = null;
  submitting.value = true;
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
    await lifecycleStore.continueAfterLoginOnboarding();
  } catch (err) {
    errorMsg.value = err instanceof Error ? err.message : String(err);
  } finally {
    submitting.value = false;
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

const schedule = (fn: () => void, ms: number) => {
  introTimers.push(setTimeout(fn, ms));
};

onMounted(async () => {
  if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
    introStage.value = 'settled';
    return;
  }

  await nextTick();
  const slot = vSlotRef.value;
  if (!slot) {
    introStage.value = 'settled';
    return;
  }

  // FLIP 测量：基于 [V] 在最终版式中的精确中心坐标，计算到视口视觉中心(50%, 42%)的精确位移
  const rect = slot.getBoundingClientRect();
  const finalCx = rect.left + rect.width / 2;
  const finalCy = rect.top + rect.height / 2;
  heroOffset.value = {
    dx: window.innerWidth / 2 - finalCx,
    dy: window.innerHeight * 0.42 - finalCy,
  };

  // 等一帧让初始坐标提交后再切 drawing，保证第一帧即从居中大号 V 从容启笔自绘
  introRaf = requestAnimationFrame(() => {
    introStage.value = 'drawing';
    // 0 -> 960ms V 描边自绘；780 -> 1160ms 青点轻落；1160 -> 1420ms 留白呼吸；1420ms 起缩飞入 [V]Chat 并展开登录框
    schedule(() => {
      introStage.value = 'landing';
    }, 1420);
    schedule(() => {
      introStage.value = 'settled';
    }, 2300);
  });
});

onUnmounted(() => {
  if (introRaf) cancelAnimationFrame(introRaf);
  for (const timer of introTimers) clearTimeout(timer);
  introTimers.length = 0;
});
</script>

<template>
  <div
    class="vcp-login vcp-viewport-surface vcp-safe-inline fixed inset-0 z-gate overflow-hidden select-none no-rubber-band"
    :class="[isDark ? 'is-dark' : 'is-light', `stage-${introStage}`]"
  >
    <!-- 极光动态背景：进入即开始异步编译与流动渲染，6 槽独立涟漪支持快速连点叠加 -->
    <WebGLFluidBackground
      auto-active
      layout="ambient"
      :warm-delay-ms="60"
      class="z-0"
    />

    <!-- 顶栏：独立悬浮右上角「跳过」，绝不挤占主锚点空间 -->
    <header class="vcp-login-bar" :class="{ 'is-visible': formVisible }">
      <button
        type="button"
        :disabled="submitting || skipping || !formVisible"
        class="vcp-skip-btn min-h-11 px-2 text-[14px] font-medium bg-transparent border-0 cursor-pointer"
        @click="handleSkip"
      >
        {{ skipping ? '跳过中…' : '跳过' }}
      </button>
    </header>

    <!-- 固定锚点浮空登录区：位置锁死在中上部视觉焦点，软键盘弹起绝不位移 -->
    <main class="vcp-login-main relative z-10 h-full overflow-y-auto no-rubber-band">
      <div class="vcp-login-anchor w-full max-w-[392px] mx-auto px-5">
        <!-- [V]Chat 合体雕塑字标：同一个 112px 矢量 SVG 从屏中自绘后超采样缩飞至此锁合 -->
        <div class="vcp-monogram" aria-label="VChat">
          <span ref="vSlotRef" class="vcp-v-slot" aria-hidden="true">
            <svg
              class="vcp-v-glyph"
              :style="vGlyphStyle"
              viewBox="24 20 152 156"
              xmlns="http://www.w3.org/2000/svg"
            >
              <defs>
                <linearGradient id="vcp-login-v-grad" x1="0%" y1="0%" x2="100%" y2="100%">
                  <stop offset="0%" stop-color="#00e5ff" />
                  <stop offset="50%" stop-color="#3b82f6" />
                  <stop offset="100%" stop-color="#ff3366" />
                </linearGradient>
                <filter id="vcp-login-v-shadow" x="-16%" y="-16%" width="132%" height="132%">
                  <feDropShadow dx="0" dy="4" stdDeviation="4" flood-color="#ff3366" flood-opacity="0.30" />
                </filter>
              </defs>
              <path
                class="vcp-v-stroke"
                pathLength="100"
                d="M 45 55 L 100 155 L 155 55"
                fill="none"
                stroke="url(#vcp-login-v-grad)"
                stroke-width="31"
                stroke-linecap="round"
                stroke-linejoin="round"
                filter="url(#vcp-login-v-shadow)"
              />
              <g class="vcp-v-dot">
                <path
                  d="M 86 40 A 14 14 0 0 1 100 26 A 14 14 0 0 1 114 40 A 14 14 0 0 1 100 54 L 89 54 A 3 3 0 0 1 86 51 Z"
                  fill="#00e5ff"
                  transform="rotate(-15 100 40)"
                  filter="url(#vcp-login-v-shadow)"
                />
              </g>
            </svg>
          </span>
          <span class="vcp-word-chat" :class="{ 'is-visible': formVisible }">Chat</span>
        </div>

        <!-- 保持当前清透浮空材质的登录表单（无大盒套娃，直接浮于极光之上） -->
        <form
          class="vcp-auth-form space-y-3.5"
          :class="{ 'is-visible': formVisible }"
          :inert="!formVisible"
          @submit.prevent="runLogin()"
        >
          <div class="vcp-field-group rounded-2xl overflow-hidden">
            <div class="vcp-field-row pr-2">
              <label class="vcp-field-key" for="vchat-login-url">地址</label>
              <input
                id="vchat-login-url"
                v-model="vchatUrl"
                type="url"
                inputmode="url"
                enterkeyhint="next"
                autocomplete="url"
                autocapitalize="off"
                autocorrect="off"
                spellcheck="false"
                :disabled="submitting || skipping"
                placeholder="http://192.168.1.10:5976"
                class="vcp-field-input font-mono"
                @keydown.enter.prevent="focusUsername"
              />
              <button
                type="button"
                aria-label="填写说明"
                :aria-expanded="showHelp"
                :class="{ 'is-active': showHelp }"
                class="vcp-row-icon-btn w-9 h-9 flex items-center justify-center rounded-[10px] bg-transparent border-0 cursor-pointer shrink-0"
                @click="showHelp = !showHelp"
              >
                <CircleHelp :size="16" />
              </button>
            </div>

            <div class="vcp-row-divider" aria-hidden="true" />

            <label class="vcp-field-row" for="vchat-login-username">
              <span class="vcp-field-key">账号</span>
              <input
                id="vchat-login-username"
                ref="usernameInputRef"
                v-model="username"
                type="text"
                enterkeyhint="next"
                autocomplete="username"
                autocapitalize="off"
                autocorrect="off"
                spellcheck="false"
                :disabled="submitting || skipping"
                placeholder="管理员账号"
                class="vcp-field-input font-mono"
                @keydown.enter.prevent="focusPassword"
              />
            </label>

            <div class="vcp-row-divider" aria-hidden="true" />

            <div class="vcp-field-row pr-2">
              <label class="vcp-field-key" for="vchat-login-password">密码</label>
              <input
                id="vchat-login-password"
                ref="passwordInputRef"
                v-model="password"
                :type="showPassword ? 'text' : 'password'"
                enterkeyhint="go"
                autocomplete="current-password"
                spellcheck="false"
                :disabled="submitting || skipping"
                placeholder="管理员密码"
                class="vcp-field-input font-mono"
              />
              <button
                type="button"
                :aria-label="showPassword ? '隐藏密码' : '显示密码'"
                class="vcp-row-icon-btn w-9 h-9 flex items-center justify-center rounded-[10px] bg-transparent border-0 cursor-pointer shrink-0"
                @click="showPassword = !showPassword"
              >
                <EyeOff v-if="showPassword" :size="16" />
                <Eye v-else :size="16" />
              </button>
            </div>
          </div>

          <div class="vcp-collapsible" :class="{ 'is-open': Boolean(errorMsg) }">
            <div class="vcp-collapsible-inner">
              <p
                v-if="errorMsg"
                role="alert"
                class="px-1 pt-0.5 text-[12px] font-mono text-red-500 dark:text-red-400 break-words"
              >
                {{ errorMsg }}
              </p>
            </div>
          </div>

          <div class="vcp-collapsible" :class="{ 'is-open': conflictCloudAt !== null }">
            <div class="vcp-collapsible-inner">
              <div
                v-if="conflictCloudAt !== null"
                class="vcp-conflict-box rounded-2xl p-4 space-y-3"
              >
                <p class="text-[12.5px] leading-relaxed vcp-muted">
                  云端已有配置（<span class="font-mono">{{ formattedConflictTime }}</span>），请选择合并方向：
                </p>
                <div class="flex flex-col gap-2">
                  <button
                    type="button"
                    :disabled="submitting"
                    class="vcp-btn-primary is-ready w-full h-11 rounded-xl text-[13.5px] font-semibold cursor-pointer"
                    @click="runLogin('use_cloud')"
                  >
                    使用云端覆盖本机
                  </button>
                  <button
                    type="button"
                    :disabled="submitting"
                    class="vcp-btn-ghost w-full h-11 rounded-xl text-[13.5px] font-medium cursor-pointer"
                    @click="runLogin('overwrite_cloud')"
                  >
                    使用本机更新云端
                  </button>
                </div>
              </div>
            </div>
          </div>

          <button
            type="submit"
            :disabled="!canSubmit"
            :class="{ 'is-ready': canSubmit || submitting }"
            class="vcp-btn-primary w-full h-[50px] rounded-2xl text-[15px] font-semibold flex items-center justify-center gap-2 cursor-pointer"
          >
            <LoaderCircle v-if="submitting" :size="16" class="animate-spin" />
            <span>{{ submitting ? '登录中…' : '登录' }}</span>
          </button>

          <!-- 填写说明：点击地址栏右侧问号在按钮下方就地平滑展开 -->
          <div class="vcp-help-wrap" :class="{ 'is-open': showHelp }">
            <div class="vcp-help-inner">
              <div class="vcp-help-card" data-fluid-ignore>
                <div class="vcp-help-item">
                  <span class="vcp-help-key">地址</span>
                  <p class="vcp-help-desc">
                    打开桌面端 VChat「设置 → 服务器连接 → VCP Mobile 中枢」，开启后复制底部地址（默认端口 <code>5976</code>，非 VCP 主服务端口）；公网访问填反代或穿透地址。
                  </p>
                </div>
                <div class="vcp-help-item">
                  <span class="vcp-help-key">账密</span>
                  <p class="vcp-help-desc">
                    填写桌面端 VChat「设置 → 用户身份」中的管理员账号与密码；如尚未设置，请先在桌面端填写并保存。
                  </p>
                </div>
                <p class="vcp-help-foot">
                  暂不连接可点右上角「跳过」以单机模式进入，日后随时可在设置中登录。
                </p>
              </div>
            </div>
          </div>
        </form>
      </div>
    </main>
  </div>
</template>

<style scoped>
.vcp-login.is-dark {
  color-scheme: dark;
  --lg-fg: #f8fafc;
  --lg-muted: rgba(226, 232, 240, 0.64);
  --lg-sub: rgba(203, 213, 225, 0.78);
  --lg-placeholder: rgba(148, 163, 184, 0.48);
  --lg-surface: rgba(15, 23, 42, 0.60);
  --lg-surface-focus: rgba(255, 255, 255, 0.045);
  --lg-border: rgba(255, 255, 255, 0.11);
  --lg-rim: inset 0 1px 0 rgba(255, 255, 255, 0.09), 0 20px 48px -20px rgba(0, 0, 0, 0.56);
  --lg-divider: rgba(255, 255, 255, 0.08);
  --lg-accent: #38bdf8;
  --lg-code-bg: rgba(255, 255, 255, 0.08);
  --lg-btn-idle-bg: rgba(255, 255, 255, 0.09);
  --lg-btn-idle-fg: rgba(248, 250, 252, 0.58);
  --lg-btn-idle-border: rgba(255, 255, 255, 0.14);
  --lg-btn-ready-bg: #f8fafc;
  --lg-btn-ready-fg: #090c16;
  --lg-btn-ready-shadow: 0 10px 28px -10px rgba(56, 189, 248, 0.36);
  --lg-ghost-border: rgba(255, 255, 255, 0.16);
}

.vcp-login.is-light {
  color-scheme: light;
  --lg-fg: #0f172a;
  --lg-muted: rgba(15, 23, 42, 0.56);
  --lg-sub: rgba(15, 23, 42, 0.74);
  --lg-placeholder: rgba(100, 116, 139, 0.58);
  --lg-surface: rgba(255, 255, 255, 0.78);
  --lg-surface-focus: rgba(15, 23, 42, 0.03);
  --lg-border: rgba(15, 23, 42, 0.08);
  --lg-rim: inset 0 1px 0 rgba(255, 255, 255, 0.92), 0 14px 36px -18px rgba(15, 23, 42, 0.14);
  --lg-divider: rgba(15, 23, 42, 0.07);
  --lg-accent: #2563eb;
  --lg-code-bg: rgba(15, 23, 42, 0.06);
  --lg-btn-idle-bg: rgba(255, 255, 255, 0.66);
  --lg-btn-idle-fg: rgba(15, 23, 42, 0.46);
  --lg-btn-idle-border: rgba(15, 23, 42, 0.10);
  --lg-btn-ready-bg: #0f172a;
  --lg-btn-ready-fg: #ffffff;
  --lg-btn-ready-shadow: 0 10px 24px -10px rgba(15, 23, 42, 0.28);
  --lg-ghost-border: rgba(15, 23, 42, 0.14);
}

/* 顶栏绝对悬浮，不推挤下方固定锚点 */
.vcp-login-bar {
  position: absolute;
  top: calc(var(--vcp-safe-top, 24px) + 6px);
  right: 20px;
  z-index: 20;
  opacity: 0;
  transition: opacity 420ms ease 280ms;
}

.vcp-login-bar.is-visible {
  opacity: 1;
}

/* 固定中上部视觉焦点锚点：完全不消费 --vcp-ime-offset，软键盘弹起纹丝不动 */
.vcp-login-anchor {
  padding-top: calc(var(--vcp-safe-top, 24px) + clamp(96px, 16vh, 164px));
  padding-bottom: calc(var(--vcp-safe-bottom, 0px) + 32px);
}

/* ==========================================================================
   [V]Chat 雕塑合体字标 + 112px 超采样 FLIP 缩飞编排
   ========================================================================== */
.vcp-monogram {
  display: flex;
  align-items: baseline;
  justify-content: center;
  margin-bottom: 28px;
}

/* 36px 最终占位槽位：内部 112px 原生矢量通过 scale(0.3214) 超采样降缩，全程无模糊 */
.vcp-v-slot {
  position: relative;
  display: inline-block;
  width: 36px;
  height: 36px;
  margin-bottom: -5px;
  margin-right: -3px;
  flex-shrink: 0;
  overflow: visible;
}

.vcp-v-glyph {
  position: absolute;
  left: 50%;
  top: 50%;
  width: 112px;
  height: 112px;
  margin-left: -56px;
  margin-top: -56px;
  overflow: visible;
  pointer-events: none;
  transform-origin: center center;
}

/* Stage 0: 首帧测量期隐藏，杜绝闪烁 */
.stage-measuring .vcp-v-glyph {
  opacity: 0;
  transform: translate3d(var(--v-dx, 0px), var(--v-dy, 0px), 0) scale(1);
}

/* Stage 1: 居中 112px 原寸优雅自绘 */
.stage-drawing .vcp-v-glyph {
  opacity: 1;
  transform: translate3d(var(--v-dx, 0px), var(--v-dy, 0px), 0) scale(1);
}

.stage-measuring .vcp-v-stroke {
  stroke-dasharray: 100;
  stroke-dashoffset: 101;
  stroke-opacity: 0;
}

.stage-drawing .vcp-v-stroke {
  stroke-dasharray: 100;
  animation: vcp-draw-v 960ms cubic-bezier(0.36, 0.06, 0.22, 1) forwards;
}

.stage-measuring .vcp-v-dot {
  opacity: 0;
}

.stage-drawing .vcp-v-dot {
  transform-box: fill-box;
  transform-origin: center center;
  animation: vcp-bloom-dot 380ms cubic-bezier(0.22, 1, 0.36, 1) 780ms both;
}

/* Stage 2 & 3: 从屏幕中心丝滑缩飞进 [V]Chat（800ms 舒展减速率，精准对位零跳帧） */
.stage-landing .vcp-v-glyph {
  opacity: 1;
  transform: translate3d(0, 0, 0) scale(0.3214);
  transition: transform 800ms cubic-bezier(0.22, 1, 0.36, 1);
  will-change: transform;
}

.stage-settled .vcp-v-glyph {
  opacity: 1;
  transform: translate3d(0, 0, 0) scale(0.3214);
}

.stage-landing .vcp-v-stroke,
.stage-settled .vcp-v-stroke {
  stroke-dasharray: 100;
  stroke-dashoffset: 0;
  stroke-opacity: 1;
}

.stage-landing .vcp-v-dot,
.stage-settled .vcp-v-dot {
  opacity: 1;
}

/* Chat 字标：在 V 飞抵落位中段从右侧柔和滑合锁定 */
.vcp-word-chat {
  font-size: 32px;
  font-weight: 700;
  letter-spacing: -0.04em;
  line-height: 1;
  color: var(--lg-fg);
  opacity: 0;
  transform: translate3d(-12px, 0, 0);
  transition:
    opacity 460ms ease 240ms,
    transform 620ms cubic-bezier(0.22, 1, 0.36, 1) 200ms;
}

.vcp-word-chat.is-visible {
  opacity: 1;
  transform: translate3d(0, 0, 0);
}

/* 浮空登录框：与 Logo 缩飞同步轻盈浮现 */
.vcp-auth-form {
  opacity: 0;
  transform: translate3d(0, 18px, 0);
  transition:
    opacity 500ms ease 220ms,
    transform 680ms cubic-bezier(0.22, 1, 0.36, 1) 200ms;
}

.vcp-auth-form.is-visible {
  opacity: 1;
  transform: translate3d(0, 0, 0);
}

@keyframes vcp-draw-v {
  0% {
    stroke-dashoffset: 101;
    stroke-opacity: 0;
  }
  5% {
    stroke-opacity: 1;
  }
  100% {
    stroke-dashoffset: 0;
    stroke-opacity: 1;
  }
}

@keyframes vcp-bloom-dot {
  from {
    opacity: 0;
    transform: translateY(-10px) scale(0.4);
  }
  to {
    opacity: 1;
    transform: translateY(0) scale(1);
  }
}

/* ==========================================================================
   浮空清透表单与按钮材质（保留当前清透风格，零 backdrop-blur）
   ========================================================================== */
.vcp-muted,
.vcp-skip-btn {
  color: var(--lg-muted);
  transition: opacity 150ms ease;
}

.vcp-skip-btn:active:not(:disabled) {
  opacity: 0.45;
}

.vcp-skip-btn:disabled {
  opacity: 0.35;
}

.vcp-field-group {
  background: var(--lg-surface);
  border: 1px solid var(--lg-border);
  box-shadow: var(--lg-rim);
}

.vcp-field-row {
  display: flex;
  align-items: center;
  height: 54px;
  padding: 0 16px;
  gap: 12px;
  transition: background-color 150ms ease;
}

.vcp-field-row:focus-within {
  background: var(--lg-surface-focus);
}

.vcp-row-divider {
  height: 1px;
  margin-left: 16px;
  background: var(--lg-divider);
}

.vcp-field-key {
  width: 36px;
  flex-shrink: 0;
  font-size: 13.5px;
  font-weight: 500;
  color: var(--lg-muted);
}

.vcp-field-input {
  flex: 1;
  min-width: 0;
  height: 100%;
  background: transparent;
  border: 0;
  outline: none;
  font-size: 14px;
  color: var(--lg-fg);
}

.vcp-field-input::placeholder {
  color: var(--lg-placeholder);
}

.vcp-field-input:disabled {
  opacity: 0.5;
}

/* 抑制系统自动填充的刺眼实色底块，保持通透质感 */
.vcp-field-input:-webkit-autofill,
.vcp-field-input:-webkit-autofill:focus {
  -webkit-text-fill-color: var(--lg-fg);
  transition: background-color 99999s ease-out 0s;
}

.vcp-row-icon-btn {
  color: var(--lg-muted);
  transition: color 180ms ease, background-color 180ms ease, opacity 150ms ease;
}

.vcp-row-icon-btn:active {
  opacity: 0.4;
}

.vcp-row-icon-btn.is-active {
  color: var(--lg-accent);
  background: color-mix(in srgb, var(--lg-accent) 12%, transparent);
}

/* 登录按钮下方就地平滑展开提示卡（与输入组同源清透材质，零 backdrop-blur） */
.vcp-help-wrap {
  display: grid;
  grid-template-rows: 0fr;
  opacity: 0;
  transform: translate3d(0, -6px, 0);
  margin-top: -2px;
  transition:
    grid-template-rows 300ms cubic-bezier(0.22, 1, 0.36, 1),
    opacity 220ms ease,
    transform 300ms cubic-bezier(0.22, 1, 0.36, 1);
}

.vcp-help-wrap.is-open {
  grid-template-rows: 1fr;
  opacity: 1;
  transform: translate3d(0, 0, 0);
}

.vcp-help-inner {
  overflow: hidden;
}

.vcp-help-card {
  margin-top: 2px;
  border-radius: 16px;
  background: var(--lg-surface);
  border: 1px solid var(--lg-border);
  box-shadow: var(--lg-rim);
  overflow: hidden;
}

.vcp-help-item {
  padding: 12px 15px;
  display: flex;
  align-items: flex-start;
  gap: 12px;
}

.vcp-help-item + .vcp-help-item {
  border-top: 1px solid var(--lg-divider);
}

.vcp-help-key {
  width: 36px;
  flex-shrink: 0;
  font-size: 12px;
  font-weight: 600;
  color: var(--lg-fg);
  padding-top: 1px;
}

.vcp-help-desc {
  flex: 1;
  min-width: 0;
  font-size: 12px;
  line-height: 1.58;
  color: var(--lg-sub);
}

.vcp-help-desc code {
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11px;
  padding: 1px 5px;
  border-radius: 5px;
  background: var(--lg-code-bg);
  color: var(--lg-fg);
}

.vcp-help-foot {
  padding: 9px 15px 11px;
  border-top: 1px solid var(--lg-divider);
  font-size: 11px;
  line-height: 1.5;
  color: var(--lg-muted);
}

.vcp-conflict-box {
  background: var(--lg-surface);
  border: 1px solid var(--lg-border);
  box-shadow: var(--lg-rim);
}

/* 主按钮：未填全时与浮空输入组同源的协调材质；填全后平滑点亮为高对比实体 */
.vcp-btn-primary {
  background: var(--lg-btn-idle-bg);
  color: var(--lg-btn-idle-fg);
  border: 1px solid var(--lg-btn-idle-border);
  box-shadow: none;
  transition:
    background-color 240ms cubic-bezier(0.22, 1, 0.36, 1),
    color 240ms ease,
    border-color 240ms ease,
    box-shadow 240ms ease,
    opacity 150ms ease;
}

.vcp-btn-primary.is-ready {
  background: var(--lg-btn-ready-bg);
  color: var(--lg-btn-ready-fg);
  border-color: transparent;
  box-shadow: var(--lg-btn-ready-shadow);
}

.vcp-btn-primary:active:not(:disabled) {
  opacity: 0.84;
}

.vcp-btn-primary:disabled {
  cursor: default;
}

.vcp-btn-ghost {
  background: transparent;
  color: var(--lg-fg);
  border: 1px solid var(--lg-ghost-border);
  transition: opacity 150ms ease;
}

.vcp-btn-ghost:active:not(:disabled) {
  opacity: 0.6;
}

/* 纯 CSS 高度平滑展开，避免报错/冲突出现时布局硬跳 */
.vcp-collapsible {
  display: grid;
  grid-template-rows: 0fr;
  opacity: 0;
  transition:
    grid-template-rows 260ms cubic-bezier(0.22, 1, 0.36, 1),
    opacity 220ms ease;
}

.vcp-collapsible.is-open {
  grid-template-rows: 1fr;
  opacity: 1;
}

.vcp-collapsible-inner {
  overflow: hidden;
}

@media (max-height: 600px) {
  .vcp-login-anchor {
    padding-top: calc(var(--vcp-safe-top, 16px) + 52px);
  }
}

@media (prefers-reduced-motion: reduce) {
  .vcp-v-glyph,
  .vcp-v-stroke,
  .vcp-v-dot,
  .vcp-word-chat,
  .vcp-auth-form,
  .vcp-login-bar {
    animation: none !important;
    transition: none !important;
    opacity: 1 !important;
    transform: none !important;
  }

  .vcp-v-glyph {
    transform: scale(0.3214) !important;
  }
}
</style>
