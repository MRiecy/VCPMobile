<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import { ChevronLeft, Info, SquareTerminal } from "@lucide/vue";
import SlidePage from "../../../components/ui/SlidePage.vue";
import { useKeyboardInsets } from "../../../core/composables/useKeyboardInsets";
import { useModalHistory } from "../../../core/composables/useModalHistory";
import { type VcpCliTab, useVcpCliStore } from "../vcpCliStore";
import VcpCliManifestPanel from "./VcpCliManifestPanel.vue";
import VcpCliRunPanel from "./VcpCliRunPanel.vue";
import VcpCliTerminalPanel from "./VcpCliTerminalPanel.vue";
import VcpCliWorkspacePanel from "./VcpCliWorkspacePanel.vue";

const props = defineProps<{
  isOpen: boolean;
  zIndex: number;
}>();

const emit = defineEmits<{
  close: [];
}>();

const store = useVcpCliStore();
const {
  activeTab,
  hasInternalDetail,
  selectedJobId,
  selectedWorkspaceFile,
  workspaceFileLoading,
  workspaceFileError,
  runtimeGenerationRefreshing,
  runtimeError,
} = storeToRefs(store);
const { keyboardHeight } = useKeyboardInsets();
const { registerModal, unregisterModal } = useModalHistory();
const showInfo = ref(false);
const internalRegistered = ref(false);
const hasPageDetail = computed(
  () => hasInternalDetail.value || showInfo.value,
);

const hasWorkspaceDetail = computed(
  () =>
    selectedWorkspaceFile.value !== null ||
    workspaceFileLoading.value ||
    workspaceFileError.value !== null,
);

const pageTitle = computed(() => {
  if (selectedJobId.value) return "Job 输出";
  if (hasWorkspaceDetail.value) return "工作区文件";
  if (showInfo.value) return "工具说明";
  return "VCP CLI";
});

const pageEyebrow = computed(() => {
  if (selectedJobId.value) return "执行日志";
  if (hasWorkspaceDetail.value) return "文件预览";
  if (showInfo.value) return "Manifest 清单";
  if (activeTab.value === "terminal") return "本地交互终端";
  if (activeTab.value === "jobs") return "命令任务";
  return "工作区 /workspace";
});

function registerInternalDetail(): void {
  if (!props.isOpen || !hasPageDetail.value || internalRegistered.value)
    return;
  internalRegistered.value = true;
  registerModal("VcpCli:Internal", () => {
    internalRegistered.value = false;
    if (hasInternalDetail.value) store.closeInternalDetail();
    else showInfo.value = false;
    return true;
  });
}

function releaseInternalDetail(): void {
  if (!internalRegistered.value) return;
  internalRegistered.value = false;
  unregisterModal("VcpCli:Internal");
}

function closeCurrentDetail(): void {
  if (hasInternalDetail.value) store.closeInternalDetail();
  else showInfo.value = false;
  releaseInternalDetail();
}

function handleNavigation(): void {
  if (hasPageDetail.value) {
    closeCurrentDetail();
    return;
  }
  emit("close");
}

function selectTab(tab: VcpCliTab): void {
  showInfo.value = false;
  store.setActiveTab(tab);
  if (tab === "workspace") void store.loadWorkspace();
}

watch(
  () => props.isOpen,
  (isOpen) => {
    if (isOpen) {
      showInfo.value = false;
      void store.openView().then(() => {
        if (props.isOpen && activeTab.value === "workspace") {
          void store.loadWorkspace();
        }
      });
      return;
    }
    releaseInternalDetail();
    store.closeView();
  },
  { immediate: true },
);

watch(hasPageDetail, (hasDetail) => {
  if (hasDetail) registerInternalDetail();
  else releaseInternalDetail();
});

onBeforeUnmount(() => {
  releaseInternalDetail();
  store.closeView();
});
</script>

<template>
  <SlidePage :is-open="props.isOpen" :z-index="props.zIndex">
    <main
      class="flex h-full min-h-0 w-full flex-col bg-[var(--primary-bg)] text-[var(--primary-text)]"
      aria-labelledby="vcp-cli-title"
    >
      <header
        class="shrink-0 border-b border-black/10 bg-[var(--primary-bg)] pt-[calc(var(--vcp-safe-top,24px)+6px)] dark:border-white/10"
      >
        <div class="flex min-h-13 min-w-0 items-center gap-2 px-2">
          <button
            type="button"
            class="flex h-11 w-11 shrink-0 items-center justify-center rounded-xl opacity-60 active:bg-black/5 active:opacity-100 dark:active:bg-white/5"
            :aria-label="hasPageDetail ? '返回 VCP CLI' : '关闭 VCP CLI'"
            data-vcp-cli-action="navigate-back"
            @click="handleNavigation"
          >
            <ChevronLeft :size="21" />
          </button>
          <SquareTerminal
            :size="18"
            class="shrink-0 text-[var(--highlight-text)]"
            aria-hidden="true"
          />
          <div class="min-w-0 flex-1">
            <p
              class="truncate text-[9px] font-semibold tracking-[0.04em] opacity-50"
            >
              {{ pageEyebrow }}
            </p>
            <h1 id="vcp-cli-title" class="truncate text-[16px] font-bold">
              {{ pageTitle }}
            </h1>
          </div>
          <button
            v-if="!hasInternalDetail && !showInfo"
            type="button"
            class="flex h-11 w-11 shrink-0 items-center justify-center opacity-55 active:opacity-100"
            aria-label="打开 VCP CLI 工具说明"
            data-vcp-cli-action="open-info"
            @click="showInfo = !showInfo"
          >
            <Info :size="18" />
          </button>
        </div>
        <nav
          v-if="!hasInternalDetail && !showInfo"
          class="grid grid-cols-3 border-t border-black/5 px-2 dark:border-white/5"
          aria-label="VCP CLI 页面"
        >
          <button
            v-for="tab in [
              { id: 'terminal', label: '终端' },
              { id: 'jobs', label: 'Jobs' },
              { id: 'workspace', label: '工作区' },
            ] as const"
            :key="tab.id"
            type="button"
            class="min-h-10 border-b-2 text-[10px] font-bold"
            :class="
              activeTab === tab.id
                ? 'border-[var(--highlight-text)] text-[var(--highlight-text)]'
                : 'border-transparent opacity-45'
            "
            :aria-current="activeTab === tab.id ? 'page' : undefined"
            :data-vcp-cli-tab="tab.id"
            @click="selectTab(tab.id)"
          >
            {{ tab.label }}
          </button>
        </nav>
      </header>

      <div
        v-if="activeTab !== 'jobs' && runtimeGenerationRefreshing"
        class="shrink-0 border-b border-blue-500/15 px-3 py-1.5 font-mono text-[9px] text-blue-600 dark:text-blue-400"
        role="status"
      >
        正在重新同步 Rust Runtime 代际…
      </div>
      <div
        v-else-if="activeTab !== 'jobs' && runtimeError"
        class="flex shrink-0 items-center gap-2 border-b border-red-500/20 px-3 py-1.5 text-[9px] text-red-500"
        role="alert"
      >
        <span class="min-w-0 flex-1 truncate font-mono">
          {{ runtimeError.code }} · {{ runtimeError.message }}
        </span>
        <button
          type="button"
          class="min-h-8 shrink-0 rounded-lg border border-red-500/25 px-2 font-bold"
          @click="store.refreshView()"
        >
          重试状态
        </button>
      </div>

      <VcpCliRunPanel
        v-if="
          selectedJobId || (!hasWorkspaceDetail && !showInfo && activeTab === 'jobs')
        "
        :keyboard-height="keyboardHeight"
      />
      <VcpCliWorkspacePanel
        v-else-if="
          hasWorkspaceDetail || (!showInfo && activeTab === 'workspace')
        "
        @attached-to-chat="emit('close')"
      />
      <VcpCliManifestPanel
        v-else-if="showInfo"
        :is-open="props.isOpen && showInfo"
      />
      <VcpCliTerminalPanel
        v-else
        :keyboard-height="keyboardHeight"
      />
    </main>
  </SlidePage>
</template>
