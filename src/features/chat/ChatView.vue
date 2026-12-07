<script setup lang="ts">
import { ref, computed, nextTick, onMounted, onUnmounted, watch } from "vue";
import { useChatSessionStore, type ConversationKey } from "../../core/stores/chatSessionStore";
import { useChatHistoryStore } from "../../core/stores/chatHistoryStore";
import { useTopicStore } from "../../core/stores/topicListManager";
import { useThemeStore } from "../../core/stores/theme";
import { useChatPreferencesStore } from "./preferences/store";
import { useOverlayStore } from "../../core/stores/overlay";
import { useAppLifecycleStore } from "../../core/stores/appLifecycle";
import { useLayoutStore } from "../../core/stores/layout";
import { useNotificationStore } from "../../core/stores/notification";
import MessageRenderer from "./MessageRenderer.vue";
import InputEnhancer from "./InputEnhancer.vue";
import TarvenSelector from "./components/TarvenSelector.vue";
import VcpAvatar from "../../components/ui/VcpAvatar.vue";
import CoreStatusIndicator from "../../components/ui/CoreStatusIndicator.vue";
import { ArrowDown, ListChecks, SlidersHorizontal } from "@lucide/vue";
import VoiceCallControls from "./voice/VoiceCallControls.vue";
import { useVoiceCallStore } from "./voice/voiceCallStore";
import { useKeyboardInsets } from "../../core/composables/useKeyboardInsets";
import { useChatScroll } from "../../core/composables/useChatScroll";
import { openPresentationMenu } from "./presentationMenu";
import TurnJumpRail from "./components/TurnJumpRail.vue";
import { useTopicTurnIndex } from "./composables/useTopicTurnIndex";

const emit = defineEmits<{
  (event: "content-settled", key: ConversationKey | null): void;
  (event: "content-pending", key: ConversationKey | null): void;
}>();
let contentGeneration = 0;
let viewDisposed = false;

const sessionStore = useChatSessionStore();
const historyStore = useChatHistoryStore();
const topicStore = useTopicStore();
const themeStore = useThemeStore();
const chatPreferences = useChatPreferencesStore();
const lifecycleStore = useAppLifecycleStore();
const layoutStore = useLayoutStore();
const notificationStore = useNotificationStore();
const overlayStore = useOverlayStore();
const voiceCall = useVoiceCallStore();
const { keyboardHeight, forceRecalculate } = useKeyboardInsets();

// 容器 refs
const messageListRef = ref<HTMLElement | null>(null);
const chatViewContainerRef = ref<HTMLElement | null>(null);
const inputRef = ref<InstanceType<typeof InputEnhancer> | null>(null);
const footerRef = ref<HTMLElement | null>(null);
const footerHeight = ref(0);
let footerObserver: ResizeObserver | null = null;

// Optimistic visual shell: responds on tap frame while Rust call/mic admission settles.
const voiceUiActive = computed(() => voiceCall.active || voiceCall.entering);
const voiceControlsMounted = ref(voiceUiActive.value);
const voiceControlsVisible = ref(voiceUiActive.value);
const voiceFooterTransitioning = ref(false);
let voiceRevealRaf: number | null = null;
let voiceUnmountTimer: ReturnType<typeof setTimeout> | null = null;

const clearVoicePanelTimers = () => {
  if (voiceRevealRaf !== null) {
    cancelAnimationFrame(voiceRevealRaf);
    voiceRevealRaf = null;
  }
  if (voiceUnmountTimer !== null) {
    clearTimeout(voiceUnmountTimer);
    voiceUnmountTimer = null;
  }
};

watch(voiceUiActive, active => {
  clearVoicePanelTimers();
  voiceFooterTransitioning.value = true;
  if (active) {
    voiceControlsMounted.value = true;
    voiceRevealRaf = requestAnimationFrame(() => {
      voiceRevealRaf = null;
      voiceControlsVisible.value = true;
    });
    voiceUnmountTimer = setTimeout(() => {
      voiceUnmountTimer = null;
      voiceFooterTransitioning.value = false;
    }, 260);
  } else {
    voiceControlsVisible.value = false;
    voiceUnmountTimer = setTimeout(() => {
      voiceUnmountTimer = null;
      voiceControlsMounted.value = false;
      voiceFooterTransitioning.value = false;
    }, 240);
  }
});

const handleVoiceControlsTransitionEnd = (event: TransitionEvent) => {
  if (event.target !== event.currentTarget || event.propertyName !== 'grid-template-rows') return;
  if (voiceUnmountTimer !== null) {
    clearTimeout(voiceUnmountTimer);
    voiceUnmountTimer = null;
  }
  voiceFooterTransitioning.value = false;
  if (!voiceUiActive.value) {
    voiceControlsMounted.value = false;
  }
};

const isConversationReady = computed(() => historyStore.ready);
const scrollActivityToken = ref(0);

// 滚动管理 composable（场景状态机 + 统一视口锚点几何 + ResizeObserver）
const {
  showScrollToBottom,
  followingLatest,
  activeViewportMessageId,
  scrollToBottom,
  scrollToMessage,
  preserveViewportAcrossLayoutChange,
  reset: resetChatScroll,
  dispose: disposeChatScroll,
} = useChatScroll({
  messageListRef,
  messageCount: computed(() => historyStore.currentChatHistory.length),
  hasMoreHistory: computed(() => historyStore.hasMoreHistory),
  hasMoreNewer: computed(() => historyStore.hasEvictedNewer),
  isLoadingHistory: computed(() => historyStore.isLoadingHistory),
  anchored: computed(() => historyStore.anchored || historyStore.pinned),
  onLoadMore: pin => historyStore.loadMoreHistory(pin),
  onLoadNewer: () => historyStore.loadNewerHistory(),
  onScrollActivity: () => {
    scrollActivityToken.value += 1;
  },
});
watch(followingLatest, following => { historyStore.followingLatest = following; }, { immediate: true });

const {
  turns: topicTurns,
  totalTurns: topicTotalTurns,
  truncated: topicTurnsTruncated,
  activeTurnIndex,
  jumpToTurn,
} = useTopicTurnIndex({ activeViewportMessageId, scrollToMessage });

const isPresentationMenuOpen = computed(
  () => overlayStore.contextMenuConfig?.title === "消息呈现",
);

// The pre-flush watcher captures the old geometry before Vue patches the data
// attribute. This protects both the long-press menu and the settings-page entry.
watch(
  () => chatPreferences.presentationMode,
  () => {
    void preserveViewportAcrossLayoutChange(() => undefined);
  },
  { flush: "pre" },
);

// Only wide layouts collapse persistent sidebars on voice call and change message
// wrapping width. On narrow phones, height-only footer growth is tracked directly by
// useChatScroll's ResizeObserver without introducing a 2-RAF jump freeze.
watch(() => voiceCall.active, () => {
  if (typeof window !== "undefined" && window.matchMedia("(min-width: 1024px)").matches) {
    void preserveViewportAcrossLayoutChange(() => undefined);
  }
}, { flush: 'pre' });

const startVoiceCall = () => {
  if (!isConversationReady.value || voiceUiActive.value) return;
  inputRef.value?.suspendComposer();
  layoutStore.setLeftDrawer(false);
  layoutStore.setRightDrawer(false);
  voiceCall.start();
};

const scrollToLatest = async (smooth = true) => {
  let swappedWindow = false;
  if (historyStore.isDetachedFromLatest && !historyStore.editingMessage) {
    const result = await historyStore.returnToLatest();
    if (result.error || result.aborted || historyStore.hasEvictedNewer) return;
    swappedWindow = true;
    await nextTick();
  }
  scrollToBottom(swappedWindow ? false : smooth, { follow: true });
};

// The same accepted window drives mount, navigation and WebView recovery.
watch(
  [() => sessionStore.currentConversationKey, () => sessionStore.acceptedWindow?.windowRevision],
  async ([key, revision], previous, onCleanup) => {
    let current = true;
    onCleanup(() => { current = false; });
    resetChatScroll();
    if (!key) {
      historyStore.resetHistoryForConversation();
    }
    if (!key || revision === undefined) return;
    const result = await historyStore.ensureWindow();
    await nextTick();
    if (!current || result.aborted || result.error || !sessionStore.isConversationCurrent(key)) return;
    const anchor = sessionStore.acceptedWindow?.anchorId;
    const target = historyStore.anchorRemoved ? historyStore.replacementAnchorId : anchor;
    if (target) scrollToMessage(target, { behavior: 'instant' });
    if (previous?.[0]?.epoch !== key.epoch) topicStore.markTopicAsRead(key.ownerId, key.ownerType, key.topicId);
  },
  { immediate: true }
);

watch(() => historyStore.replacementAnchorId, (replacement, previous) => {
  // A live deletion can remove the original anchor after the initial positioning.
  if (replacement && previous !== undefined && historyStore.ready) {
    scrollToMessage(replacement, { behavior: 'instant', flash: false });
  }
}, { flush: 'post' });

// Follow the actual history owner, including a replacement load in the same
// conversation. An old aborted Promise cannot declare the new page ready.
watch(
  [() => historyStore.loading, isConversationReady, () => sessionStore.currentConversationKey?.epoch],
  async ([loading]) => {
    const generation = ++contentGeneration;
    const key = sessionStore.currentConversationKey;
    if (!isConversationReady.value) emit("content-pending", key);
    // Loading an older page retains the current visible window. Only a reset
    // current window revokes readiness, including a reload in the same epoch.
    if (loading && !isConversationReady.value) return;
    await nextTick();
    if (viewDisposed || generation !== contentGeneration
      || historyStore.loading && !isConversationReady.value) return;
    if (key ? !sessionStore.isConversationCurrent(key) : sessionStore.currentConversationKey !== null) return;
    // Load errors already have visible feedback and are a usable rendered state.
    emit("content-settled", key);
  },
  { immediate: true, flush: "sync" },
);

// --- 阻止非交互空白区域的 touchmove，防止 WebView viewport 被拖动 ---
const handleContainerTouchMove = (e: TouchEvent) => {
  // 系统滚动过程中事件不可取消，强行 preventDefault 会报错
  if (!e.cancelable) return;
  if (e.target instanceof Element) {
    const scrollable = e.target.closest(
      ".overflow-y-auto, .overflow-x-auto, textarea, input, .vcp-scrollable, button, a",
    );
    if (scrollable) return;
  }
  e.preventDefault();
};

const handleVcpButtonClick = (e: any) => {
  if (e.detail && e.detail.text) {
    historyStore.sendMessage(e.detail.text);
  }
};

// --- Keyboard Offset & Inset Handler ---
watch(keyboardHeight, (height) => {
  if (!chatViewContainerRef.value) return;

  chatViewContainerRef.value.style.setProperty(
    "--keyboard-offset",
    `${height}px`,
  );

});

onMounted(async () => {
  window.addEventListener("vcp-button-click", handleVcpButtonClick);

  if (chatViewContainerRef.value) {
    chatViewContainerRef.value.addEventListener("focusin", forceRecalculate);
  }

  if (footerRef.value) {
    footerHeight.value = footerRef.value.getBoundingClientRect().height;
    footerObserver = new ResizeObserver((entries) => {
      const entry = entries[0];
      const next = entry?.borderBoxSize?.[0]?.blockSize ?? entry?.contentRect.height;
      if (typeof next === "number" && Number.isFinite(next)) {
        footerHeight.value = next;
      }
    });
    footerObserver.observe(footerRef.value);
  }
});

onUnmounted(() => {
  clearVoicePanelTimers();
  footerObserver?.disconnect();
  viewDisposed = true;
  contentGeneration += 1;
  window.removeEventListener("vcp-button-click", handleVcpButtonClick);

  if (chatViewContainerRef.value) {
    chatViewContainerRef.value.removeEventListener("focusin", forceRecalculate);
  }

  disposeChatScroll();
});
</script>

<template>
  <div ref="chatViewContainerRef" class="chat-view-container flex flex-col h-full w-full min-w-0 relative bg-transparent overflow-hidden"
    :data-presentation-mode="chatPreferences.presentationMode"
    @touchmove="handleContainerTouchMove">
    <!-- 1. Header (强制保底高度 80px，确保刘海屏可见) -->
    <header class="vcp-header-fixed shrink-0 flex items-center justify-between gap-3 px-4 border-b border-white/5">
      <div class="flex items-center gap-3 min-w-0 flex-1">
        <!-- 侧边栏按钮 (使用内联 SVG 确保 100% 可见) -->
        <button @click="voiceCall.active ? overlayStore.openVoiceStyleGuidance() : (!voiceUiActive && layoutStore.toggleLeftDrawer())"
          class="w-10 h-10 shrink-0 flex items-center justify-center rounded-xl bg-black/5 dark:bg-white/10 active:opacity-60 transition-opacity border border-black/5 dark:border-white/5"
          :class="{ 'vcp-left-drawer-trigger': !voiceUiActive }"
          :aria-label="voiceUiActive ? '风格指导' : '打开助手与话题侧栏'"
          :aria-controls="voiceUiActive ? undefined : 'agent-sidebar'"
          :aria-expanded="voiceUiActive ? undefined : layoutStore.leftDrawerOpen">
          <Transition name="voice-icon" mode="out-in">
          <ListChecks v-if="voiceUiActive" :size="21" :stroke-width="1.8" aria-hidden="true" />
          <svg v-else width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"
            stroke-linecap="round">
            <line x1="3" y1="12" x2="21" y2="12"></line>
            <line x1="3" y1="6" x2="21" y2="6"></line>
            <line x1="3" y1="18" x2="21" y2="18"></line>
          </svg>
          </Transition>
        </button>

        <!-- 头像展示 -->
        <VcpAvatar 
          v-if="sessionStore.currentSelectedItem"
          :target="sessionStore.currentSelectedItem"
          size="w-10 h-10"
          rounded="rounded-full"
          class="shrink-0"
        />

        <div class="flex flex-col min-w-0 flex-1">
          <span 
            class="font-bold text-sm truncate"
            :style="{ color: sessionStore.currentSelectedItem?.avatarCalculatedColor || 'var(--primary-text)' }"
          >
            {{ sessionStore.headerTitle }}
          </span>
  <div class="flex items-center gap-1" :title="lifecycleStore.errorMsg || undefined">
    <CoreStatusIndicator />
  </div>
</div>
</div>

<div class="flex items-center gap-2 shrink-0">
        <!-- 黑白模式切换 (内联 SVG) -->
        <button @click="themeStore.toggleTheme()" v-longpress.suppress-click="openPresentationMenu"
          v-guide="'chat-theme-button'"
          class="w-10 h-10 flex items-center justify-center rounded-xl bg-black/5 dark:bg-white/10 active:scale-90 transition-transform border border-black/5 dark:border-white/5"
          :class="themeStore.isDarkResolved ? 'text-blue-300/80' : 'text-yellow-500'
            " aria-label="切换深浅模式，长按切换消息呈现" aria-haspopup="dialog"
          :aria-expanded="isPresentationMenuOpen">
          <svg v-if="themeStore.isDarkResolved" width="18" height="18" viewBox="0 0 24 24" fill="none"
            stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"></path>
          </svg>
          <svg v-else width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
            stroke-linecap="round" stroke-linejoin="round">
            <circle cx="12" cy="12" r="5"></circle>
            <line x1="12" y1="1" x2="12" y2="3"></line>
            <line x1="12" y1="21" x2="12" y2="23"></line>
            <line x1="4.22" y1="4.22" x2="5.64" y2="5.64"></line>
            <line x1="18.36" y1="18.36" x2="19.78" y2="19.78"></line>
            <line x1="1" y1="12" x2="3" y2="12"></line>
            <line x1="21" y1="12" x2="23" y2="12"></line>
            <line x1="4.22" y1="19.78" x2="5.64" y2="18.36"></line>
            <line x1="18.36" y1="5.64" x2="19.78" y2="4.22"></line>
          </svg>
        </button>
        <!-- 通知中心按钮 -->
        <button @click="voiceCall.active ? overlayStore.openVoiceSettings() : (!voiceUiActive && layoutStore.toggleRightDrawer())"
          class="w-10 h-10 flex items-center justify-center rounded-xl bg-black/5 dark:bg-white/10 active:opacity-60 transition-opacity border border-black/5 dark:border-white/5 relative"
          :class="{ 'vcp-right-drawer-trigger': !voiceUiActive }"
          :aria-label="voiceUiActive ? '语音设置' : '打开通知与工具侧栏'"
          :aria-controls="voiceUiActive ? undefined : 'notification-sidebar'"
          :aria-expanded="voiceUiActive ? undefined : layoutStore.rightDrawerOpen">
          <Transition name="voice-icon" mode="out-in">
          <SlidersHorizontal v-if="voiceUiActive" :size="21" :stroke-width="1.8" aria-hidden="true" />
          <svg v-else width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
            stroke-linecap="round" stroke-linejoin="round">
            <path d="M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9"></path>
            <path d="M13.73 21a2 2 0 0 1-3.46 0"></path>
          </svg>
          </Transition>
          <!-- 当有未读通知时显示绿色指示点 -->
          <div v-if="!voiceUiActive && notificationStore.unreadCount > 0"
            class="absolute top-1.5 right-1.5 w-2 h-2 bg-emerald-500 rounded-full border-2 border-[var(--secondary-bg)] shadow-[0_0_8px_rgba(16,185,129,0.5)]">
          </div>
        </button>
      </div>
    </header>

    <div class="chat-conversation-surface flex-1 min-h-0 min-w-0 flex flex-col relative"
      :data-voice-active="voiceUiActive || undefined">
    <!-- 2. 消息展示区 (确保 flex-1 撑开) -->
    <div ref="messageListRef" class="flex-1 min-h-0 overflow-y-auto relative no-rubber-band">
      <!-- 零数据引导状态 -->
      <div v-if="historyStore.currentChatHistory.length === 0"
        class="absolute inset-0 flex flex-col items-center justify-center text-center px-10">
        <div
          class="w-24 h-24 rounded-[2.5rem] bg-gradient-to-br from-primary/20 to-blue-500/20 flex-center mb-8 border border-white/10 shadow-2xl rotate-3">
          <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5"
            class="text-primary opacity-60">
            <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"></path>
          </svg>
        </div>
        <h3 class="text-xl font-bold text-primary-text mb-3">开启智能对话</h3>
        <p class="text-sm opacity-50 leading-relaxed max-w-[260px]">
          {{
            sessionStore.currentSelectedItem
              ? "当前话题暂无消息，开始发送第一条吧！"
              : "请从左侧列表选择一个助手，或前往助手市场发现更多可能。"
          }}
        </p>
        <button v-if="!sessionStore.currentSelectedItem" @click="layoutStore.toggleLeftDrawer()"
          class="vcp-left-drawer-trigger mt-10 px-8 py-4 bg-primary text-white rounded-2xl text-sm font-bold shadow-lg shadow-primary/20 active:scale-95 transition-all"
          aria-controls="agent-sidebar"
          :aria-expanded="layoutStore.leftDrawerOpen">
          立即开始
        </button>
      </div>

      <div class="messages-inner-container py-4 space-y-2 flex flex-col min-h-full">
        <MessageRenderer
          v-for="msg in historyStore.currentChatHistory"
          :key="msg.id"
          :message="msg"
          :agent-id="sessionStore.currentSelectedItem?.id"
          :is-background="lifecycleStore.isBackground"
          :data-message-id="msg.id"
        />
        <!-- 底部留白，避免最后一条消息被输入框遮挡 -->
        <div class="h-20"></div>
      </div>
    </div>

    <!-- 一键置底按钮 -->
    <Transition name="fade-slide-up">
      <button v-if="showScrollToBottom || historyStore.isDetachedFromLatest" @click="scrollToLatest(true)"
        class="absolute right-4 w-10 h-10 bg-white/80 dark:bg-gray-800/80 rounded-full shadow-lg border border-black/10 dark:border-white/10 flex items-center justify-center text-primary-text z-local active:scale-90 transition-[transform,opacity] duration-200 ease-out"
        :style="{ bottom: `${footerHeight + 12}px` }"
      >
        <ArrowDown :size="20" />
      </button>
    </Transition>

    <!-- 右侧悬浮轮次跳转轨 -->
    <TurnJumpRail
      :turns="topicTurns"
      :total-turns="topicTotalTurns"
      :truncated="topicTurnsTruncated"
      :active-turn-index="activeTurnIndex"
      :scroll-activity-token="scrollActivityToken"
      :footer-height="footerHeight"
      :disabled="voiceUiActive || keyboardHeight > 0"
      @jump="jumpToTurn"
    />

    <!-- 3. 输入增强区 (固定底部，双轨平滑高度过渡，消除叠影与硬跳变) -->
    <footer ref="footerRef" class="vcp-input-footer relative px-4 py-1.5 shrink-0"
      :class="voiceUiActive ? 'voice-footer' : 'border-t border-white/5'">
      <div class="voice-composer-slot"
        :class="{ 'is-collapsed': voiceControlsVisible, 'is-clipping': voiceControlsVisible || voiceFooterTransitioning }"
        :inert="voiceUiActive" :aria-hidden="voiceUiActive || undefined">
        <div class="voice-composer-slot-inner">
          <InputEnhancer ref="inputRef"
            :disabled="!sessionStore.currentTopicId || !isConversationReady"
            :suspended="voiceUiActive"
            @send="historyStore.sendMessage"
            @start-call="startVoiceCall"
          />
        </div>
      </div>
      <div class="voice-controls-slot"
        :class="{ 'is-open': voiceControlsVisible }"
        @transitionend="handleVoiceControlsTransitionEnd">
        <div class="voice-controls-slot-inner">
          <VoiceCallControls v-if="voiceControlsMounted"
            :microphone-state="voiceCall.microphoneState"
            :error-message="voiceCall.errorMessage"
            :service-state="voiceCall.serviceState" :service-message="voiceCall.serviceMessage" :partial-text="voiceCall.partialText"
            @toggle-microphone="voiceCall.toggleMicrophone" @hangup="voiceCall.end" />
        </div>
      </div>
      <div class="no-swipe pointer-events-none" :style="{ height: voiceUiActive
        ? 'var(--vcp-safe-bottom, 0px)'
        : 'calc(var(--vcp-safe-bottom, 48px) + var(--keyboard-offset, 0px))' }"></div>
    </footer>
    </div>

    <!-- VCPChatTarven 规则快捷选择器 -->
    <TarvenSelector />
  </div>
</template>

<style scoped>
.vcp-header-fixed {
  /* 强制适配刘海屏，增加保底 padding */
  padding-top: calc(var(--vcp-safe-top, 24px));
  padding-bottom: 12px;
  background-color: var(--vcp-panel-bg-97, var(--secondary-bg));
  border-bottom: 1px solid transparent;
}

.vcp-input-footer {
  background-color: var(--vcp-panel-bg-90, var(--secondary-bg));
  transition: background-color 200ms ease, border-color 200ms ease;
}

.vcp-input-footer.voice-footer {
  background-color: transparent;
  border-color: transparent;
}

.voice-composer-slot {
  display: grid;
  grid-template-rows: 1fr;
  opacity: 1;
  transition:
    grid-template-rows 210ms cubic-bezier(0.22, 1, 0.36, 1),
    opacity 130ms ease;
}

.voice-composer-slot.is-collapsed {
  grid-template-rows: 0fr;
  opacity: 0;
  pointer-events: none;
}

.voice-composer-slot-inner {
  min-height: 0;
  overflow: visible;
}

.voice-composer-slot.is-clipping > .voice-composer-slot-inner {
  overflow: hidden;
}

.voice-controls-slot {
  display: grid;
  grid-template-rows: 0fr;
  opacity: 0;
  pointer-events: none;
  transition:
    grid-template-rows 220ms cubic-bezier(0.22, 1, 0.36, 1),
    opacity 180ms ease;
}

.voice-controls-slot.is-open {
  grid-template-rows: 1fr;
  opacity: 1;
  pointer-events: auto;
}

.voice-controls-slot-inner {
  min-height: 0;
  overflow: hidden;
  transform: translate3d(0, 10px, 0);
  transition: transform 220ms cubic-bezier(0.22, 1, 0.36, 1);
}

.voice-controls-slot.is-open > .voice-controls-slot-inner {
  transform: translate3d(0, 0, 0);
}

.voice-icon-enter-from, .voice-icon-leave-to {
  opacity: 0;
}
.voice-icon-enter-active, .voice-icon-leave-active {
  transition: opacity 100ms ease;
}
@media (prefers-reduced-motion: reduce) {
  .vcp-input-footer,
  .voice-composer-slot,
  .voice-controls-slot,
  .voice-controls-slot-inner,
  .voice-icon-enter-active, .voice-icon-leave-active { transition-duration: 0ms; }
}

@media (min-width: 1024px) {
  .vcp-left-drawer-trigger {
    display: none;
  }
}

@media (min-width: 1280px) {
  .vcp-right-drawer-trigger {
    display: none;
  }
}

/* 隐藏滚动条 */
.overflow-y-auto {
  scrollbar-width: none;
  -ms-overflow-style: none;
}

.overflow-y-auto::-webkit-scrollbar {
  display: none;
}

.fade-slide-up-enter-active,
.fade-slide-up-leave-active {
  transition: opacity 0.3s cubic-bezier(0.4, 0, 0.2, 1), transform 0.3s cubic-bezier(0.4, 0, 0.2, 1);
}

.fade-slide-up-enter-from,
.fade-slide-up-leave-to {
  opacity: 0;
  transform: translateY(10px) scale(0.9);
}

.core-glow-red {
  box-shadow: 0 0 6px 1px rgba(239, 68, 68, 0.6);
}
</style>
