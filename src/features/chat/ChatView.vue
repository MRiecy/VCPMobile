<script setup lang="ts">
import { ref, computed, nextTick, onMounted, onUnmounted, watch } from "vue";
import { useChatSessionStore, type ConversationKey } from "../../core/stores/chatSessionStore";
import { useChatHistoryStore } from "../../core/stores/chatHistoryStore";
import { useTopicStore } from "../../core/stores/topicListManager";
import { useAssistantStore } from "../../core/stores/assistant";
import type { ConversationOwnerItem } from "../../core/types/assistant";
import { useThemeStore } from "../../core/stores/theme";
import { useChatPreferencesStore } from "./preferences/store";
import { useOverlayStore } from "../../core/stores/overlay";
import { useAppLifecycleStore } from "../../core/stores/appLifecycle";
import { useLayoutStore } from "../../core/stores/layout";
import { useHubStore } from "../../core/stores/hubStore";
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
import {
  computeMessageScrollTop,
  findMessageElement,
  flashMessageElement,
} from "../../core/composables/chatScrollGeometry";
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
const assistantStore = useAssistantStore();
const themeStore = useThemeStore();
const chatPreferences = useChatPreferencesStore();
const lifecycleStore = useAppLifecycleStore();
const layoutStore = useLayoutStore();
const hubStore = useHubStore();
const notificationStore = useNotificationStore();
const overlayStore = useOverlayStore();
const voiceCall = useVoiceCallStore();
const { keyboardHeight, forceRecalculate } = useKeyboardInsets();

// 容器 refs
const messageListRef = ref<HTMLElement | null>(null);
const archivedListRef = ref<HTMLElement | null>(null);
const chatViewContainerRef = ref<HTMLElement | null>(null);
const inputRef = ref<InstanceType<typeof InputEnhancer> | null>(null);
const footerRef = ref<HTMLElement | null>(null);
const footerHeight = ref(0);
let footerObserver: ResizeObserver | null = null;

const isConversationReady = computed(() => historyStore.ready);
const scrollActivityToken = ref(0);
const archivedPreview = computed(() => topicStore.archivedPreview);
const isArchivedPreview = computed(() => archivedPreview.value !== null);
const unarchivingPreview = ref(false);

const archivedPreviewOwner = computed<ConversationOwnerItem | null>(() => {
  const preview = archivedPreview.value;
  if (!preview) return null;
  const { ownerType, ownerId } = preview.topic;
  const owner = ownerType === "agent"
    ? assistantStore.agents.find((agent) => agent.id === ownerId)
    : assistantStore.groups.find((group) => group.id === ownerId);
  return {
    id: ownerId,
    type: ownerType,
    name: owner?.name || ownerId,
    avatarCalculatedColor: owner?.avatarCalculatedColor ?? null,
  };
});

const effectiveHeaderItem = computed<ConversationOwnerItem | null>(
  () => archivedPreviewOwner.value ?? sessionStore.currentSelectedItem,
);

const effectiveHeaderTitle = computed(() =>
  archivedPreview.value
    ? (archivedPreview.value.topic.name || archivedPreviewOwner.value?.name || "归档预览")
    : sessionStore.headerTitle,
);

watch(
  [
    () => archivedPreview.value?.topic.id,
    () => archivedPreview.value?.loading,
    () => archivedPreview.value?.targetMsgId,
  ],
  async ([, loading, targetMsgId], previous) => {
    const preview = archivedPreview.value;
    if (!preview || loading || preview.messages.length === 0) return;
    await nextTick();
    if (viewDisposed || !archivedPreview.value || archivedPreview.value.loading) return;
    const list = archivedListRef.value;
    if (!list) return;
    if (targetMsgId) {
      const el = findMessageElement(list, targetMsgId);
      if (el) {
        const { targetTop } = computeMessageScrollTop(list, el, "center");
        list.scrollTo({ top: targetTop, behavior: "auto" });
        flashMessageElement(el);
      }
      topicStore.clearArchivedPreviewTarget();
    } else if (previous?.[1] === true) {
      list.scrollTo({ top: list.scrollHeight, behavior: "auto" });
    }
  },
  { flush: "post" },
);

const handleUnarchivePreview = async () => {
  const preview = archivedPreview.value;
  if (!preview || unarchivingPreview.value) return;
  unarchivingPreview.value = true;
  try {
    await topicStore.unarchiveTopic(preview.topic, { openAfter: true });
  } catch {
    // Error toast handled inside topicStore.unarchiveTopic
  } finally {
    unarchivingPreview.value = false;
  }
};

watch(
  () => sessionStore.sessionEpoch,
  () => {
    if (topicStore.archivedPreview) {
      topicStore.closeArchivedPreview();
    }
  },
);

watch(
  () => voiceCall.active,
  (active) => {
    if (active && topicStore.archivedPreview) {
      topicStore.closeArchivedPreview();
    }
  },
);

// 滚动管理 composable（场景状态机 + 统一视口锚点几何 + ResizeObserver）
const {
  showScrollToBottom,
  followingLatest,
  activeViewportMessageId,
  scrollToBottom,
  scrollToMessage,
  beginJumpGuard,
  preserveViewportAcrossLayoutChange,
  reset: resetChatScroll,
  dispose: disposeChatScroll,
} = useChatScroll({
  messageListRef,
  messageCount: computed(() => historyStore.currentChatHistory.length),
  hasMoreHistory: computed(() => historyStore.hasMoreHistory),
  hasMoreNewer: computed(() => historyStore.hasEvictedNewer),
  isLoadingHistory: computed(() => historyStore.isLoadingHistory),
  anchored: computed(() => historyStore.anchored),
  onLoadMore: pin => historyStore.loadMoreHistory(pin),
  onLoadNewer: () => historyStore.loadNewerHistory(),
  onScrollActivity: () => {
    scrollActivityToken.value += 1;
  },
});
watch(followingLatest, following => { historyStore.setFollowingLatest(following); }, { immediate: true });

const {
  turns: topicTurns,
  totalTurns: topicTotalTurns,
  truncated: topicTurnsTruncated,
  fullySynced: topicTurnsFullySynced,
  activeTurnIndex,
  jumpToTurn,
} = useTopicTurnIndex({ activeViewportMessageId, scrollToMessage, beginJumpGuard });

const isJumpRailWaitingForSync = computed(
  () => hubStore.isOnline && !topicTurnsFullySynced.value,
);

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
  if (!isConversationReady.value || voiceCall.active) return;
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
  if (isArchivedPreview.value) return;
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
        <!-- 侧边栏按钮 (原地双层交叉形变，避免 out-in 空白闪灭) -->
        <button @click="voiceCall.active ? overlayStore.openVoiceStyleGuidance() : layoutStore.toggleLeftDrawer()"
          class="w-10 h-10 shrink-0 flex items-center justify-center rounded-xl bg-black/5 dark:bg-white/10 active:opacity-60 transition-opacity border border-black/5 dark:border-white/5 relative"
          :class="{ 'vcp-left-drawer-trigger': !voiceCall.active }"
          :aria-label="voiceCall.active ? '风格指导' : '打开助手与话题侧栏'"
          :aria-controls="voiceCall.active ? undefined : 'agent-sidebar'"
          :aria-expanded="voiceCall.active ? undefined : layoutStore.leftDrawerOpen">
          <span class="voice-header-icon-stack" aria-hidden="true">
            <svg class="voice-header-icon" :class="{ 'is-active': !voiceCall.active }"
              width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"
              stroke-linecap="round">
              <line x1="3" y1="12" x2="21" y2="12"></line>
              <line x1="3" y1="6" x2="21" y2="6"></line>
              <line x1="3" y1="18" x2="21" y2="18"></line>
            </svg>
            <ListChecks class="voice-header-icon" :class="{ 'is-active': voiceCall.active }"
              :size="21" :stroke-width="1.8" />
          </span>
        </button>

        <!-- 头像展示（归档预览时展示该归档话题自身归属的助手/群组头像） -->
        <VcpAvatar 
          v-if="effectiveHeaderItem"
          :target="effectiveHeaderItem"
          size="w-10 h-10"
          rounded="rounded-full"
          class="shrink-0"
        />

        <CoreStatusIndicator
          class="min-w-0 flex-1"
          :error-tooltip="lifecycleStore.errorMsg || undefined"
        >
          <span
            class="font-bold text-sm truncate w-full leading-tight"
            :style="{ color: effectiveHeaderItem?.avatarCalculatedColor || 'var(--primary-text)' }"
          >
            {{ effectiveHeaderTitle }}
          </span>
        </CoreStatusIndicator>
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
        <button @click="voiceCall.active ? overlayStore.openVoiceSettings() : layoutStore.toggleRightDrawer()"
          class="w-10 h-10 flex items-center justify-center rounded-xl bg-black/5 dark:bg-white/10 active:opacity-60 transition-opacity border border-black/5 dark:border-white/5 relative"
          :class="{ 'vcp-right-drawer-trigger': !voiceCall.active }"
          :aria-label="voiceCall.active ? '语音设置' : '打开通知与工具侧栏'"
          :aria-controls="voiceCall.active ? undefined : 'notification-sidebar'"
          :aria-expanded="voiceCall.active ? undefined : layoutStore.rightDrawerOpen">
          <span class="voice-header-icon-stack" aria-hidden="true">
            <svg class="voice-header-icon" :class="{ 'is-active': !voiceCall.active }"
              width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
              stroke-linecap="round" stroke-linejoin="round">
              <path d="M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9"></path>
              <path d="M13.73 21a2 2 0 0 1-3.46 0"></path>
            </svg>
            <SlidersHorizontal class="voice-header-icon" :class="{ 'is-active': voiceCall.active }"
              :size="21" :stroke-width="1.8" />
          </span>
          <!-- 当有未读通知时显示绿色指示点 -->
          <div v-if="notificationStore.unreadCount > 0"
            class="absolute top-1.5 right-1.5 w-2 h-2 bg-emerald-500 rounded-full border-2 border-[var(--secondary-bg)] shadow-[0_0_8px_rgba(16,185,129,0.5)] transition-[opacity,transform] duration-150 ease-out"
            :class="voiceCall.active ? 'opacity-0 scale-0 pointer-events-none' : 'opacity-100 scale-100'">
          </div>
        </button>
      </div>
    </header>

    <div class="chat-conversation-surface flex-1 min-h-0 min-w-0 flex flex-col relative"
      :data-voice-active="voiceCall.active || undefined">
    <!-- 归档话题只读预览顶部提示条（零毛玻璃 / 紧凑等宽 / 一键取消归档） -->
    <div
      v-if="archivedPreview"
      data-testid="archived-preview-banner"
      class="shrink-0 flex items-center justify-between gap-2 px-4 py-2 border-b border-black/10 dark:border-white/10 border-l-2 border-l-amber-500 bg-[var(--secondary-bg)] text-[var(--primary-text)] select-none"
    >
      <div class="flex items-center gap-2 min-w-0">
        <span class="px-1.5 py-0.5 rounded font-mono text-[10px] font-bold bg-black/5 dark:bg-white/10 text-secondary-text shrink-0">
          归档
        </span>
        <span class="text-[11px] font-mono text-secondary-text truncate">
          {{ archivedPreviewOwner?.name ? `${archivedPreviewOwner.name} · 归档话题 · 只读预览` : '归档话题 · 只读预览' }}
        </span>
      </div>
      <div class="flex items-center gap-1.5 shrink-0">
        <button
          type="button"
          :disabled="unarchivingPreview"
          class="px-2.5 py-1 rounded-md text-[11px] font-bold bg-primary text-white active:opacity-80 disabled:opacity-40 transition-opacity cursor-pointer"
          @click="handleUnarchivePreview"
        >
          {{ unarchivingPreview ? '恢复中...' : '取消归档' }}
        </button>
        <button
          type="button"
          class="px-2 py-1 rounded-md text-[11px] font-mono text-secondary-text border border-black/10 dark:border-white/15 bg-transparent active:opacity-70 transition-opacity cursor-pointer"
          @click="topicStore.closeArchivedPreview()"
        >
          返回
        </button>
      </div>
    </div>

    <!-- 2A. 归档只读预览消息区 -->
    <div
      v-if="archivedPreview"
      ref="archivedListRef"
      data-testid="archived-preview-list"
      class="flex-1 min-h-0 overflow-y-auto relative no-rubber-band"
    >
      <div v-if="archivedPreview.loading" class="h-full flex flex-col items-center justify-center gap-2 text-secondary-text opacity-60">
        <svg class="animate-spin h-5 w-5" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle class="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" stroke-width="4"></circle>
          <path class="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z"></path>
        </svg>
        <span class="text-[11px] font-mono">正在加载归档预览...</span>
      </div>

      <div v-else-if="archivedPreview.error" class="h-full flex flex-col items-center justify-center gap-3 px-8 text-center">
        <span class="text-xs font-mono text-red-500 dark:text-red-400 break-words">
          {{ archivedPreview.error }}
        </span>
        <button
          type="button"
          class="px-3 py-1.5 rounded-md text-xs font-mono border border-black/10 dark:border-white/15 bg-transparent text-primary-text active:opacity-70 cursor-pointer"
          @click="topicStore.openArchivedPreview(archivedPreview.topic)"
        >
          重试加载
        </button>
      </div>

      <div v-else-if="archivedPreview.messages.length === 0" class="h-full flex flex-col items-center justify-center gap-2 px-8 text-center text-secondary-text opacity-60">
        <span class="text-xs font-mono">该归档话题暂无可预览消息</span>
      </div>

      <div v-else class="messages-inner-container py-4 space-y-2 flex flex-col min-h-full">
        <div v-if="archivedPreview.hasMoreOlder" class="px-4 pb-2 flex justify-center">
          <button
            type="button"
            :disabled="archivedPreview.loadingOlder"
            class="px-3 py-1 rounded-md text-[11px] font-mono text-secondary-text border border-black/10 dark:border-white/15 bg-transparent active:opacity-70 disabled:opacity-40 cursor-pointer"
            @click="topicStore.loadOlderArchivedMessages()"
          >
            {{ archivedPreview.loadingOlder ? '正在加载更早消息...' : '加载更早消息' }}
          </button>
        </div>
        <MessageRenderer
          v-for="msg in archivedPreview.messages"
          :key="msg.id"
          :message="msg"
          :agent-id="archivedPreview.topic.ownerId"
          :is-background="lifecycleStore.isBackground"
          :read-only="true"
          :data-message-id="msg.id"
        />
        <div class="h-[calc(var(--vcp-safe-bottom,24px)+16px)]"></div>
      </div>
    </div>

    <!-- 2B. 活跃会话消息展示区 (确保 flex-1 撑开) -->
    <div v-show="!isArchivedPreview" ref="messageListRef" class="flex-1 min-h-0 overflow-y-auto relative no-rubber-band">
      <!-- 零数据引导状态 -->
      <div v-if="historyStore.currentChatHistory.length === 0 && !historyStore.offlineGapBefore"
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
        <div
          v-if="historyStore.offlineGapBefore && !historyStore.hasMoreHistory"
          data-testid="offline-segment-gap-hint"
          class="px-4 pt-1 pb-2 text-center select-none"
        >
          <span class="text-[10px] font-mono tracking-tight text-[var(--secondary-text)] opacity-55">
            更早消息需连接 VChat 中枢
          </span>
        </div>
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
      <button v-if="!isArchivedPreview && (showScrollToBottom || historyStore.isDetachedFromLatest)" @click="scrollToLatest(true)"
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
      :fully-synced="topicTurnsFullySynced"
      :active-turn-index="activeTurnIndex"
      :scroll-activity-token="scrollActivityToken"
      :footer-height="footerHeight"
      :disabled="isArchivedPreview || voiceCall.active || keyboardHeight > 0 || isJumpRailWaitingForSync"
      @jump="jumpToTurn"
    />

    <!-- 3. 输入增强区 (固定底部：底边锚定双向柔和淡入淡出，零叠影、零溢截、零重排循环) -->
    <footer v-show="!isArchivedPreview" :inert="isArchivedPreview" :aria-hidden="isArchivedPreview || undefined" ref="footerRef" class="vcp-input-footer relative px-4 py-1.5 shrink-0"
      :class="voiceCall.active ? 'voice-footer' : 'border-t border-white/5'">
      <div class="voice-footer-stage relative">
        <Transition name="voice-fade">
          <div v-show="!voiceCall.active" :inert="voiceCall.active" :aria-hidden="voiceCall.active || undefined">
            <InputEnhancer ref="inputRef"
              :disabled="!sessionStore.currentTopicId || !isConversationReady"
              :suspended="voiceCall.active"
              @send="historyStore.sendMessage"
              @start-call="startVoiceCall"
            />
          </div>
        </Transition>
        <Transition name="voice-fade">
          <VoiceCallControls v-if="voiceCall.active"
            :microphone-state="voiceCall.microphoneState"
            :microphone-starting="voiceCall.microphoneStarting"
            :error-message="voiceCall.errorMessage"
            :service-state="voiceCall.serviceState" :service-message="voiceCall.serviceMessage" :partial-text="voiceCall.partialText"
            @toggle-microphone="voiceCall.toggleMicrophone" @hangup="voiceCall.end" />
        </Transition>
      </div>
      <div class="no-swipe pointer-events-none" :style="{ height: voiceCall.active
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
}

.vcp-input-footer.voice-footer {
  background: transparent;
  border: 0;
}

.voice-fade-enter-active {
  transition: opacity 180ms ease-out;
}
.voice-fade-leave-active {
  position: absolute;
  left: 0;
  right: 0;
  bottom: 0;
  pointer-events: none;
  transition: opacity 120ms ease-in;
}
.voice-fade-enter-from,
.voice-fade-leave-to {
  opacity: 0;
}

.voice-header-icon-stack {
  position: relative;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 22px;
  height: 22px;
}
.voice-header-icon {
  position: absolute;
  opacity: 0;
  transform: scale(0.72);
  pointer-events: none;
  transition:
    opacity 160ms ease,
    transform 180ms cubic-bezier(0.22, 1, 0.36, 1);
}
.voice-header-icon.is-active {
  opacity: 1;
  transform: scale(1);
}

@media (prefers-reduced-motion: reduce) {
  .voice-fade-enter-active, .voice-fade-leave-active,
  .voice-header-icon { transition-duration: 0ms; }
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
