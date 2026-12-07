<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import { openFileNative, shareFileNative } from "tauri-plugin-vcp-mobile";
import {
  ChevronRight,
  Copy,
  CornerLeftUp,
  ExternalLink,
  File,
  FileCode,
  FileImage,
  FileText,
  Folder,
  FolderPlus,
  MessageSquarePlus,
  Share2,
  Trash2,
  Upload,
} from "@lucide/vue";
import RefreshButton from "../../../components/ui/RefreshButton.vue";
import { useAttachmentStore } from "../../../core/stores/attachmentStore";
import { useNotificationStore } from "../../../core/stores/notification";
import { useOverlayStore } from "../../../core/stores/overlay";
import {
  type VcpCliWorkspaceEntry,
  useVcpCliStore,
} from "../vcpCliStore";

const emit = defineEmits<{
  "attached-to-chat": [];
}>();

const store = useVcpCliStore();
const overlayStore = useOverlayStore();
const attachmentStore = useAttachmentStore();
const notificationStore = useNotificationStore();

const {
  workspacePath,
  workspaceEntries,
  workspaceTotalBytes,
  workspaceBudgetBytes,
  workspaceLoading,
  workspaceBusy,
  workspaceError,
  selectedWorkspaceFile,
  workspaceFileLoading,
  workspaceFileError,
} = storeToRefs(store);

const creatingDir = ref(false);
const newDirName = ref("");
const newDirInputRef = ref<HTMLInputElement | null>(null);
const actionBusy = ref(false);
const actionFeedback = ref("");

// 文本预览 2s 自动渐隐覆盖层滚动条
const previewScrollRef = ref<HTMLElement | null>(null);
const scrollbarVisible = ref(false);
const vThumbHeight = ref(0);
const vThumbTop = ref(0);
const hThumbWidth = ref(0);
const hThumbLeft = ref(0);
let scrollbarTimer: ReturnType<typeof setTimeout> | null = null;

const SCROLLBAR_FADE_MS = 2000;
const SCROLLBAR_MIN_THUMB = 24;

const breadcrumbs = computed(() => {
  const parts = workspacePath.value.split("/").filter(Boolean);
  return parts.map((label, index) => ({
    label,
    path: parts.slice(0, index + 1).join("/"),
  }));
});

const usageLabel = computed(() => {
  const used = formatBytes(workspaceTotalBytes.value);
  if (!workspaceBudgetBytes.value) return used;
  return `${used} / ${formatBytes(workspaceBudgetBytes.value)}`;
});

const isDetailMode = computed(
  () =>
    selectedWorkspaceFile.value !== null ||
    workspaceFileLoading.value ||
    workspaceFileError.value !== null,
);

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  return index === 0 ? `${Math.round(value)} B` : `${value.toFixed(1)} ${units[index]}`;
}

function formatTime(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "—";
  const date = new Date(value);
  const now = new Date();
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  return new Intl.DateTimeFormat("zh-CN", {
    ...(sameDay ? {} : { month: "2-digit", day: "2-digit" }),
    hour: "2-digit",
    minute: "2-digit",
  }).format(date);
}

function fileIconKind(name: string): "image" | "code" | "text" | "generic" {
  const ext = name.split(".").pop()?.toLowerCase() ?? "";
  if (["png", "jpg", "jpeg", "webp", "gif", "svg", "avif"].includes(ext)) {
    return "image";
  }
  if (
    [
      "py",
      "sh",
      "bash",
      "js",
      "ts",
      "json",
      "rs",
      "c",
      "cpp",
      "h",
      "go",
      "html",
      "css",
      "vue",
      "yaml",
      "yml",
      "toml",
      "sql",
    ].includes(ext)
  ) {
    return "code";
  }
  if (["txt", "md", "markdown", "log", "csv", "tsv", "env", "conf"].includes(ext)) {
    return "text";
  }
  return "generic";
}

function clearScrollbarTimer(): void {
  if (scrollbarTimer !== null) {
    clearTimeout(scrollbarTimer);
    scrollbarTimer = null;
  }
}

function updateScrollThumbs(): boolean {
  const el = previewScrollRef.value;
  if (!el) return false;
  const maxScrollY = el.scrollHeight - el.clientHeight;
  const maxScrollX = el.scrollWidth - el.clientWidth;
  if (maxScrollY > 1) {
    const height = Math.max(
      SCROLLBAR_MIN_THUMB,
      (el.clientHeight / el.scrollHeight) * el.clientHeight,
    );
    vThumbHeight.value = height;
    vThumbTop.value = (el.scrollTop / maxScrollY) * (el.clientHeight - height);
  } else {
    vThumbHeight.value = 0;
  }
  if (maxScrollX > 1) {
    const width = Math.max(
      SCROLLBAR_MIN_THUMB,
      (el.clientWidth / el.scrollWidth) * el.clientWidth,
    );
    hThumbWidth.value = width;
    hThumbLeft.value = (el.scrollLeft / maxScrollX) * (el.clientWidth - width);
  } else {
    hThumbWidth.value = 0;
  }
  return vThumbHeight.value > 0 || hThumbWidth.value > 0;
}

function handlePreviewScroll(): void {
  if (!updateScrollThumbs()) {
    scrollbarVisible.value = false;
    clearScrollbarTimer();
    return;
  }
  scrollbarVisible.value = true;
  clearScrollbarTimer();
  scrollbarTimer = setTimeout(() => {
    scrollbarVisible.value = false;
    scrollbarTimer = null;
  }, SCROLLBAR_FADE_MS);
}

async function startCreateDir(): Promise<void> {
  creatingDir.value = !creatingDir.value;
  newDirName.value = "";
  if (creatingDir.value) {
    await nextTick();
    newDirInputRef.value?.focus();
  }
}

async function submitCreateDir(): Promise<void> {
  const ok = await store.createWorkspaceDir(newDirName.value);
  if (ok) {
    creatingDir.value = false;
    newDirName.value = "";
  }
}

async function handleImport(): Promise<void> {
  const created = await store.importFileToWorkspace();
  if (created) {
    notificationStore.addNotification({
      type: "success",
      title: "已导入工作区",
      message: `/workspace/${created.relative_path}`,
      toastOnly: true,
    });
  }
}

async function handleShare(hostPath: string | null | undefined, name: string): Promise<void> {
  if (!hostPath || actionBusy.value) return;
  actionBusy.value = true;
  actionFeedback.value = "";
  try {
    await shareFileNative(hostPath, name);
  } catch (error) {
    actionFeedback.value = `分享失败：${error instanceof Error ? error.message : String(error)}`;
  } finally {
    actionBusy.value = false;
  }
}

async function handleOpenNative(hostPath: string | null | undefined, name: string): Promise<void> {
  if (!hostPath || actionBusy.value) return;
  actionBusy.value = true;
  actionFeedback.value = "";
  try {
    await openFileNative(hostPath, name);
  } catch (error) {
    actionFeedback.value = `打开失败：${error instanceof Error ? error.message : String(error)}`;
  } finally {
    actionBusy.value = false;
  }
}

async function handleSendToChat(relativePath: string): Promise<void> {
  if (actionBusy.value) return;
  actionBusy.value = true;
  actionFeedback.value = "";
  try {
    const staged = await store.stageWorkspaceFileForChat(relativePath);
    const attached = await attachmentStore.attachStagedFile({
      stagedPath: staged.staged_path,
      name: staged.name,
      mimeType: staged.mime_type,
      sizeBytes: staged.size_bytes,
    });
    if (attached) {
      notificationStore.addNotification({
        type: "success",
        title: "已添加到聊天附件",
        message: staged.name,
        toastOnly: true,
      });
      emit("attached-to-chat");
    }
  } catch (error) {
    actionFeedback.value = `发回聊天失败：${error instanceof Error ? error.message : String(error)}`;
  } finally {
    actionBusy.value = false;
  }
}

async function handleCopyPreview(): Promise<void> {
  const text = selectedWorkspaceFile.value?.content;
  if (!text) return;
  actionFeedback.value = "";
  try {
    await navigator.clipboard.writeText(text);
    actionFeedback.value = "文本内容已复制";
  } catch (error) {
    actionFeedback.value = `复制失败：${error instanceof Error ? error.message : String(error)}`;
  }
}

async function confirmDelete(entry: {
  name: string;
  relative_path: string;
  is_dir?: boolean;
}): Promise<void> {
  const confirmed = await overlayStore.showConfirm({
    title: entry.is_dir ? "删除此目录？" : "删除此文件？",
    message: entry.is_dir
      ? `将永久删除 /workspace/${entry.relative_path} 及其中的全部文件。`
      : `将永久删除 /workspace/${entry.relative_path}。`,
    isDanger: true,
  });
  if (!confirmed) return;
  await store.deleteWorkspaceEntry(entry.relative_path);
}

function handleRowClick(entry: VcpCliWorkspaceEntry): void {
  void store.openWorkspaceFile(entry);
}

watch(selectedWorkspaceFile, () => {
  actionFeedback.value = "";
  scrollbarVisible.value = false;
  clearScrollbarTimer();
});

onBeforeUnmount(() => {
  clearScrollbarTimer();
});
</script>

<template>
  <section
    v-if="isDetailMode"
    class="flex min-h-0 flex-1 flex-col"
    aria-label="工作区文件预览"
    data-vcp-cli-role="workspace-detail"
  >
    <div
      class="shrink-0 border-b border-black/10 px-3 py-2.5 dark:border-white/10"
    >
      <div
        class="flex items-start gap-2 border-l-2 border-[var(--highlight-text)] pl-3"
      >
        <div class="min-w-0 flex-1">
          <h2 class="truncate text-[12px] font-bold">
            {{ selectedWorkspaceFile?.name || "正在读取…" }}
          </h2>
          <p
            v-if="selectedWorkspaceFile"
            class="mt-0.5 truncate font-mono text-[8px] opacity-50"
          >
            /workspace/{{ selectedWorkspaceFile.relative_path }} ·
            {{ formatBytes(selectedWorkspaceFile.size_bytes) }}
          </p>
        </div>
      </div>

      <div
        v-if="selectedWorkspaceFile"
        class="mt-2.5 flex flex-wrap items-center gap-1.5"
      >
        <button
          type="button"
          class="inline-flex min-h-8 items-center gap-1 rounded-lg bg-[var(--highlight-text)] px-2.5 text-[10px] font-bold text-white active:opacity-80 disabled:opacity-40"
          :disabled="actionBusy"
          data-vcp-cli-action="workspace-send-chat"
          @click="handleSendToChat(selectedWorkspaceFile.relative_path)"
        >
          <MessageSquarePlus :size="13" />发回聊天
        </button>
        <button
          type="button"
          class="inline-flex min-h-8 items-center gap-1 rounded-lg border border-black/10 px-2.5 text-[10px] font-semibold active:opacity-70 disabled:opacity-40 dark:border-white/10"
          :disabled="actionBusy"
          data-vcp-cli-action="workspace-share"
          @click="
            handleShare(
              selectedWorkspaceFile.host_path,
              selectedWorkspaceFile.name,
            )
          "
        >
          <Share2 :size="13" />分享
        </button>
        <button
          type="button"
          class="inline-flex min-h-8 items-center gap-1 rounded-lg border border-black/10 px-2.5 text-[10px] font-semibold active:opacity-70 disabled:opacity-40 dark:border-white/10"
          :disabled="actionBusy"
          data-vcp-cli-action="workspace-open-native"
          @click="
            handleOpenNative(
              selectedWorkspaceFile.host_path,
              selectedWorkspaceFile.name,
            )
          "
        >
          <ExternalLink :size="13" />打开
        </button>
        <button
          v-if="!selectedWorkspaceFile.is_binary && selectedWorkspaceFile.content"
          type="button"
          class="inline-flex min-h-8 items-center gap-1 rounded-lg border border-black/10 px-2.5 text-[10px] font-semibold active:opacity-70 dark:border-white/10"
          data-vcp-cli-action="workspace-copy"
          @click="handleCopyPreview"
        >
          <Copy :size="13" />复制
        </button>
        <button
          type="button"
          class="ml-auto inline-flex min-h-8 items-center gap-1 rounded-lg border border-red-500/25 px-2 text-[10px] font-semibold text-red-500 active:opacity-70 disabled:opacity-40"
          :disabled="workspaceBusy"
          data-vcp-cli-action="workspace-delete-detail"
          @click="confirmDelete(selectedWorkspaceFile)"
        >
          <Trash2 :size="13" />删除
        </button>
      </div>

      <p
        v-if="actionFeedback"
        class="mt-2 text-[9px] opacity-70"
        role="status"
      >
        {{ actionFeedback }}
      </p>
      <p
        v-if="workspaceFileError"
        class="mt-2 whitespace-pre-wrap font-mono text-[9px] leading-4 text-red-500"
        role="status"
      >
        {{ workspaceFileError.code }} · {{ workspaceFileError.message }}
      </p>
    </div>

    <div
      v-if="workspaceFileLoading"
      class="flex min-h-0 flex-1 items-center justify-center text-[10px] opacity-45"
      role="status"
    >
      正在读取文件内容…
    </div>
    <div
      v-else-if="selectedWorkspaceFile?.is_binary"
      class="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-6 text-center"
    >
      <File :size="26" class="opacity-30" />
      <p class="text-[11px] font-semibold opacity-70">
        二进制文件，暂不支持文本预览
      </p>
      <p class="font-mono text-[9px] opacity-45">
        {{ selectedWorkspaceFile.name }} ·
        {{ formatBytes(selectedWorkspaceFile.size_bytes) }}
      </p>
      <p class="text-[10px] opacity-45">
        可使用上方「发回聊天」「分享」或「打开」直接处理此文件。
      </p>
    </div>
    <div
      v-else-if="selectedWorkspaceFile"
      class="relative min-h-0 flex-1 overflow-hidden bg-black/[0.025] dark:bg-white/[0.025]"
    >
      <pre
        ref="previewScrollRef"
        class="workspace-preview-scroll no-swipe h-full w-full overflow-auto whitespace-pre-wrap break-words px-3 py-3 font-mono text-[10px] leading-[1.6] select-text"
        data-vcp-cli-role="workspace-preview"
        @scroll.passive="handlePreviewScroll"
        >{{ selectedWorkspaceFile.content || "(空文件)" }}</pre
      >
      <div
        v-if="vThumbHeight > 0"
        aria-hidden="true"
        class="pointer-events-none absolute right-[2px] top-0 w-[3px] rounded-full bg-black/25 transition-opacity duration-300 ease-out dark:bg-white/30"
        :class="scrollbarVisible ? 'opacity-100' : 'opacity-0'"
        :style="{
          height: `${vThumbHeight}px`,
          transform: `translate3d(0, ${vThumbTop}px, 0)`,
        }"
      />
      <div
        v-if="hThumbWidth > 0"
        aria-hidden="true"
        class="pointer-events-none absolute bottom-[2px] left-0 h-[3px] rounded-full bg-black/25 transition-opacity duration-300 ease-out dark:bg-white/30"
        :class="scrollbarVisible ? 'opacity-100' : 'opacity-0'"
        :style="{
          width: `${hThumbWidth}px`,
          transform: `translate3d(${hThumbLeft}px, 0, 0)`,
        }"
      />
    </div>

    <footer
      v-if="selectedWorkspaceFile?.truncated"
      class="shrink-0 border-t border-black/10 bg-[var(--primary-bg)] px-3 pb-[calc(var(--vcp-safe-bottom,48px)+8px)] pt-2 text-[9px] dark:border-white/10"
    >
      <span
        class="border-l-2 border-amber-500 pl-2 font-bold text-amber-600 dark:text-amber-400"
      >
        预览已截断至前 256 KB，完整文件可通过分享或终端查看。
      </span>
    </footer>
  </section>

  <section v-else class="flex min-h-0 flex-1 flex-col" aria-label="CLI 工作区">
    <div
      class="shrink-0 border-b border-black/10 px-3 py-2 dark:border-white/10"
    >
      <div class="flex items-center gap-1.5">
        <div
          class="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto font-mono text-[10px]"
        >
          <button
            type="button"
            class="shrink-0 rounded px-1 py-0.5 font-semibold active:opacity-70"
            :class="
              breadcrumbs.length === 0
                ? 'text-[var(--highlight-text)]'
                : 'opacity-55'
            "
            @click="store.openWorkspaceDir('')"
          >
            /workspace
          </button>
          <template v-for="(crumb, index) in breadcrumbs" :key="crumb.path">
            <span class="shrink-0 opacity-30">/</span>
            <button
              type="button"
              class="shrink-0 rounded px-1 py-0.5 font-semibold active:opacity-70"
              :class="
                index === breadcrumbs.length - 1
                  ? 'text-[var(--highlight-text)]'
                  : 'opacity-55'
              "
              @click="store.openWorkspaceDir(crumb.path)"
            >
              {{ crumb.label }}
            </button>
          </template>
        </div>
        <RefreshButton
          bare
          class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg opacity-45 active:opacity-100"
          label="刷新工作区"
          :size="14"
          :loading="workspaceLoading"
          :disabled="workspaceLoading"
          @refresh="store.loadWorkspace(workspacePath, true)"
        />
      </div>

      <div class="mt-1.5 flex items-center gap-2">
        <span class="font-mono text-[9px] opacity-45">{{ usageLabel }}</span>
        <div class="ml-auto flex items-center gap-1.5">
          <button
            type="button"
            class="inline-flex h-8 items-center gap-1 rounded-lg border border-black/10 px-2.5 text-[10px] font-semibold active:opacity-70 disabled:opacity-35 dark:border-white/10"
            :disabled="workspaceBusy"
            data-vcp-cli-action="workspace-mkdir-toggle"
            @click="startCreateDir"
          >
            <FolderPlus :size="13" />新建目录
          </button>
          <button
            type="button"
            class="inline-flex h-8 items-center gap-1 rounded-lg bg-[var(--highlight-text)] px-2.5 text-[10px] font-bold text-white active:opacity-80 disabled:opacity-35"
            :disabled="workspaceBusy"
            data-vcp-cli-action="workspace-import"
            @click="handleImport"
          >
            <Upload :size="13" />导入文件
          </button>
        </div>
      </div>

      <form
        v-if="creatingDir"
        class="mt-2 flex items-center gap-1.5 rounded-lg border border-[var(--highlight-text)]/50 bg-[var(--secondary-bg)] p-1 pl-2.5"
        @submit.prevent="submitCreateDir"
      >
        <input
          ref="newDirInputRef"
          v-model="newDirName"
          type="text"
          spellcheck="false"
          autocomplete="off"
          placeholder="输入目录名…"
          class="min-h-7 min-w-0 flex-1 bg-transparent font-mono text-[11px] text-[var(--primary-text)] outline-none placeholder:opacity-45"
          data-vcp-cli-role="workspace-mkdir-input"
        />
        <button
          type="submit"
          class="h-7 shrink-0 rounded-md bg-[var(--highlight-text)] px-2.5 text-[10px] font-bold text-white disabled:opacity-35"
          :disabled="!newDirName.trim() || workspaceBusy"
        >
          创建
        </button>
        <button
          type="button"
          class="h-7 shrink-0 rounded-md px-2 text-[10px] opacity-55"
          @click="creatingDir = false"
        >
          取消
        </button>
      </form>
    </div>

    <p
      v-if="workspaceError"
      class="shrink-0 border-b border-red-500/20 px-3 py-2 font-mono text-[9px] leading-4 text-red-500"
      role="status"
    >
      {{ workspaceError.code }} · {{ workspaceError.message }}
    </p>
    <p
      v-if="actionFeedback"
      class="shrink-0 border-b border-black/10 px-3 py-1.5 text-[9px] opacity-65 dark:border-white/10"
      role="status"
    >
      {{ actionFeedback }}
    </p>

    <div
      v-if="workspaceLoading && workspaceEntries.length === 0"
      class="flex min-h-0 flex-1 items-center justify-center text-[10px] opacity-45"
      role="status"
    >
      正在读取工作区…
    </div>
    <div
      v-else-if="workspaceEntries.length === 0 && !workspacePath"
      class="flex min-h-0 flex-1 flex-col items-center justify-center gap-1.5 px-6 text-center"
    >
      <p class="text-[11px] font-semibold opacity-55">工作区暂无文件</p>
      <p class="text-[10px] leading-5 opacity-40">
        可点击上方「导入文件」将手机文件放入 /workspace，供终端脚本或 Agent
        任务直接处理。
      </p>
    </div>
    <div
      v-else
      class="min-h-0 flex-1 overflow-y-auto divide-y divide-black/10 pb-[calc(var(--vcp-safe-bottom,48px)+12px)] no-rubber-band dark:divide-white/10"
    >
      <button
        v-if="workspacePath"
        type="button"
        class="flex min-h-12 w-full items-center gap-3 px-3 py-2 text-left active:bg-black/[0.035] dark:active:bg-white/[0.035]"
        data-vcp-cli-action="workspace-up"
        @click="store.navigateWorkspaceUp()"
      >
        <CornerLeftUp :size="15" class="shrink-0 opacity-50" />
        <span class="font-mono text-[11px] opacity-65">..</span>
      </button>

      <div
        v-if="workspaceEntries.length === 0 && workspacePath"
        class="flex min-h-28 items-center justify-center px-6 text-center text-[10px] opacity-40"
      >
        此目录为空
      </div>

      <div
        v-for="entry in workspaceEntries"
        :key="entry.relative_path"
        class="flex min-h-13 items-center gap-2 border-l-2 border-transparent pr-2 active:border-[var(--highlight-text)] active:bg-black/[0.035] dark:active:bg-white/[0.035]"
        data-vcp-cli-role="workspace-row"
      >
        <button
          type="button"
          class="flex min-h-13 min-w-0 flex-1 items-center gap-2.5 pl-3 py-2 text-left"
          @click="handleRowClick(entry)"
        >
          <Folder
            v-if="entry.is_dir"
            :size="16"
            class="shrink-0 text-[var(--highlight-text)]"
          />
          <FileImage
            v-else-if="fileIconKind(entry.name) === 'image'"
            :size="16"
            class="shrink-0 opacity-55"
          />
          <FileCode
            v-else-if="fileIconKind(entry.name) === 'code'"
            :size="16"
            class="shrink-0 opacity-55"
          />
          <FileText
            v-else-if="fileIconKind(entry.name) === 'text'"
            :size="16"
            class="shrink-0 opacity-55"
          />
          <File v-else :size="16" class="shrink-0 opacity-45" />

          <span class="min-w-0 flex-1">
            <span class="block truncate text-[11px] font-semibold">
              {{ entry.name }}
            </span>
            <span class="mt-0.5 flex gap-2 font-mono text-[8px] opacity-45">
              <span>{{ entry.is_dir ? "目录" : formatBytes(entry.size_bytes) }}</span>
              <span>{{ formatTime(entry.modified_ms) }}</span>
            </span>
          </span>
        </button>

        <button
          v-if="!entry.is_dir && entry.host_path"
          type="button"
          class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg opacity-45 active:opacity-100"
          aria-label="分享文件"
          :disabled="actionBusy"
          @click.stop="handleShare(entry.host_path, entry.name)"
        >
          <Share2 :size="14" />
        </button>
        <button
          type="button"
          class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg text-red-500/60 active:text-red-500"
          aria-label="删除条目"
          :disabled="workspaceBusy"
          @click.stop="confirmDelete(entry)"
        >
          <Trash2 :size="14" />
        </button>
        <ChevronRight
          v-if="entry.is_dir"
          :size="14"
          class="shrink-0 opacity-25"
        />
      </div>
    </div>
  </section>
</template>

<style scoped>
.workspace-preview-scroll {
  scrollbar-width: none;
  -ms-overflow-style: none;
}
.workspace-preview-scroll::-webkit-scrollbar {
  display: none;
}
</style>
