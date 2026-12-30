import { defineStore } from "pinia";
import { ref, nextTick, onScopeDispose, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useNotificationStore } from "./notification";
import { useChatSessionStore } from "./chatSessionStore";
import { isAndroid, isIOS } from "../utils/platform";
import { cancelFileOperation, pickFile, pickFiles } from "../utils/nativeFilePicker";
import type { PickedFile } from "tauri-plugin-vcp-mobile";
import type {
  NativeFileProgressDetail,
  NativeFileStartDetail,
} from "../types/native";
import type {
  Attachment,
  AttachmentData,
  AttachmentRegisterProgressDto,
  HubAttachmentDownloadProgress,
  HubAttachmentDownloadResult,
  HubAttachmentUploadStatusEvent,
} from "../types/chat";



export const useAttachmentStore = defineStore("attachment", () => {
  // 暂存的附件列表，准备随下一条消息发送
  const stagedAttachments = ref<Attachment[]>([]);
  // 桌面附件按需下载中的实时进度，按小写 SHA-256 哈希索引（跨气泡共享进度）
  const hubDownloads = ref<Record<string, HubAttachmentDownloadProgress>>({});
  // 附件向 VChat 中枢上传的实时状态，按小写 SHA-256 哈希索引
  const hubUploads = ref<Record<string, HubAttachmentUploadStatusEvent>>({});
  const inflightHubDownloads = new Map<string, Promise<HubAttachmentDownloadResult>>();
  const notificationStore = useNotificationStore();
  let disposed = false;

  const clearHubDownloadState = (hash: string) => {
    const key = hash.trim().toLowerCase();
    if (key in hubDownloads.value) {
      const next = { ...hubDownloads.value };
      delete next[key];
      hubDownloads.value = next;
    }
  };

  const clearHubUploadState = (hash: string) => {
    const key = hash.trim().toLowerCase();
    if (key in hubUploads.value) {
      const next = { ...hubUploads.value };
      delete next[key];
      hubUploads.value = next;
    }
  };

  // 全局监听 Rust 端发出的注册进度，用于大文件哈希/移动等Phase 2流程
  const progressListener = listen<AttachmentRegisterProgressDto>("vcp-file-register-progress", (event) => {
    const { progress, stableId } = event.payload;
    if (stableId) {
      const idx = stagedAttachments.value.findIndex((a) => a.id === stableId);
      if (idx !== -1 && stagedAttachments.value[idx].status === "loading") {
        if (progress >= 99) {
          // 进度达到 99% 说明物理传输/Hash已完毕，开始进入后端同步文本提取的 processing 阶段
          stagedAttachments.value[idx].status = "processing";
          stagedAttachments.value[idx].progress = undefined;
        } else {
          const currentProgress = stagedAttachments.value[idx].progress || 0;
          // 防抖/防回退：仅在进度增加时更新
          if (progress > currentProgress) {
            stagedAttachments.value[idx].progress = progress;
          }
        }
      }
    }
  });

  const hubDownloadProgressListener = listen<HubAttachmentDownloadProgress>(
    "vcp-hub-attachment-download-progress",
    (event) => {
      const payload = event.payload;
      if (!payload?.hash) return;
      const key = payload.hash.trim().toLowerCase();
      // Ignore late/reordered progress events once the download promise has settled
      // so a failed or finished attachment can never stay stuck in downloading state.
      if (!inflightHubDownloads.has(key)) return;
      hubDownloads.value = {
        ...hubDownloads.value,
        [key]: {
          ...payload,
          hash: key,
        },
      };
    },
  );

  const hubAttachmentReadyListener = listen<HubAttachmentDownloadResult>(
    "vcp-hub-attachment-ready",
    (event) => {
      if (!disposed && event.payload?.hash) {
        clearHubDownloadState(event.payload.hash);
      }
    },
  );

  const hubUploadStatusListener = listen<HubAttachmentUploadStatusEvent>(
    "vcp-hub-attachment-upload-status",
    (event) => {
      if (disposed) return;
      const payload = event.payload;
      if (!payload?.hash || notificationStore.hubStatus.standaloneMode) return;
      const key = payload.hash.trim().toLowerCase();
      if (!key) return;
      if (payload.status === "uploaded") {
        clearHubUploadState(key);
        return;
      }
      if (payload.status === "uploading" || payload.status === "error") {
        hubUploads.value = {
          ...hubUploads.value,
          [key]: {
            ...payload,
            hash: key,
          },
        };
      }
    },
  );

  const stopStandaloneUploadWatch = watch(
    () => notificationStore.hubStatus.standaloneMode,
    (standalone) => {
      if (standalone) {
        hubUploads.value = {};
      }
    },
    { flush: "sync" },
  );

  /**
   * 按需从 VChat 中枢下载 `desktop_only` 附件并升级为本机 CAS `ready`。
   * 同哈希并发点击复用同一在途 Promise（前后端双层 Single-Flight）。
   */
  const downloadHubAttachment = (att: Attachment): Promise<HubAttachmentDownloadResult> => {
    const hash = att.hash?.trim().toLowerCase() ?? "";
    if (!hash) {
      return Promise.reject(new Error("附件缺少内容哈希，无法从 VChat 中枢下载"));
    }
    const existing = inflightHubDownloads.get(hash);
    if (existing) {
      return existing;
    }

    hubDownloads.value = {
      ...hubDownloads.value,
      [hash]: {
        hash,
        phase: "downloading",
        downloadedBytes: 0,
        totalBytes: att.size > 0 ? att.size : null,
        progress: 0,
      },
    };

    const task = invoke<HubAttachmentDownloadResult>("hub_download_attachment", {
      hash,
      originalName: att.name || hash,
      mimeType: att.type || null,
    }).finally(() => {
      inflightHubDownloads.delete(hash);
      clearHubDownloadState(hash);
    });

    inflightHubDownloads.set(hash, task);
    return task;
  };

  // The card identity is also the native/Rust operation identity. Removing a card
  // invalidates its consumer immediately; the resource owners finish cancellation.
  const activeOperations = new Set<string>();
  let picking = false;
  let cachedSupportedExtensions: string[] | null = null;

  const getAllowedExtensions = async (): Promise<string[] | undefined> => {
    if (cachedSupportedExtensions) return cachedSupportedExtensions;
    try {
      const result = await invoke<unknown>("get_supported_attachment_extensions");
      if (Array.isArray(result) && result.every((item): item is string => typeof item === "string")) {
        cachedSupportedExtensions = result;
        return result;
      }
    } catch (error) {
      console.warn("[AttachmentStore] Failed to load supported attachment extensions:", error);
    }
    return undefined;
  };

  const discardUnreferencedHash = (hash?: string) => {
    if (!hash) return;
    const stillStaged = stagedAttachments.value.some((item) => item.hash === hash);
    if (stillStaged) return;
    void invoke("discard_staged_attachment", { hash }).catch(console.warn);
  };

  const cancelOperation = (operationId: string) => {
    if (!activeOperations.delete(operationId)) return;
    void invoke("cancel_attachment_import", { operationId }).catch(console.warn);
    void cancelFileOperation(operationId).catch(console.warn);
  };

  const beginImport = async (operationId: string) => {
    activeOperations.add(operationId);
    await invoke("begin_file_operation", { operationId });
    if (activeOperations.has(operationId)) return true;
    await invoke("cancel_attachment_import", { operationId });
    return false;
  };

  const finishImport = async (operationId: string) => {
    activeOperations.delete(operationId);
    await invoke("finish_file_operation", { operationId }).catch(console.warn);
  };

  const sessionStore = useChatSessionStore();
  watch(() => sessionStore.currentConversationKey?.epoch, () => {
    const invalidated = new Set(activeOperations);
    for (const operationId of invalidated) cancelOperation(operationId);
    const removedHashes = new Set<string>();
    stagedAttachments.value = stagedAttachments.value.filter(a => {
      const keep = !a.id || !invalidated.has(a.id);
      if (!keep && a.hash) removedHashes.add(a.hash);
      return keep;
    });
    for (const hash of removedHashes) discardUnreferencedHash(hash);
  }, { flush: "sync" });

  /** External files always enter through the native picker and an owned path. */
  const handleAttachment = async (mode: 'camera' | 'gallery' | 'file' = 'file') => {
    const notificationStore = useNotificationStore();
    if (!isAndroid && !isIOS) {
      notificationStore.addNotification({
        type: "info", message: "请在移动端应用中选取附件。", toastOnly: true,
      });
      return;
    }
    if (picking) return;
    picking = true;
    const operationId = `att_${crypto.randomUUID()}`;
    const pendingFiles = new Set<PickedFile>();
    const pendingIds = new Set<string>();
    const releasePickedFile = async (file: PickedFile) => {
      if (!pendingFiles.delete(file)) return;
      await invoke("plugin:vcp-mobile|delete_temp_file", { filePath: file.path }).catch(console.warn);
      if (file.thumbnailPath) {
        await invoke("plugin:vcp-mobile|delete_temp_file", { filePath: file.thumbnailPath }).catch(console.warn);
      }
    };
    const current = () => activeOperations.has(operationId);
    const card = () => stagedAttachments.value.find((a) => a.id === operationId);
    const updateCard = (name: string, mime: string, size: number, progress: number) => {
      if (!current()) return;
      const existing = card();
      if (existing) {
        existing.name = name || existing.name;
        existing.type = mime || existing.type;
        existing.size = size || existing.size;
        existing.progress = Math.max(existing.progress || 0, progress);
      } else {
        stagedAttachments.value.unshift({
          id: operationId, name: name || "正在选取附件", type: mime || "application/octet-stream",
          src: "", size, progress, status: "loading",
        });
      }
    };
    const handleStart = (event: Event) => {
      const detail = (event as CustomEvent<NativeFileStartDetail>).detail;
      if (detail.operationId === operationId) {
        const label = detail.selectionCount && detail.selectionCount > 1
          ? `（${(detail.selectionIndex ?? 0) + 1}/${detail.selectionCount}）${detail.name}`
          : detail.name;
        updateCard(label, detail.mime, detail.size, 0);
        const pending = card();
        if (pending) {
          pending.size = detail.size;
          pending.progress = detail.size ? 0 : undefined;
          pending.transferredBytes = undefined;
        }
      }
    };
    const handleProgress = (event: Event) => {
      const detail = (event as CustomEvent<NativeFileProgressDetail>).detail;
      if (detail.operationId === operationId) {
        const label = detail.selectionCount && detail.selectionCount > 1
          ? `（${(detail.selectionIndex ?? 0) + 1}/${detail.selectionCount}）${detail.name}`
          : detail.name;
        updateCard(label, detail.mime, detail.total, Math.min(90, Math.round(detail.progress * 0.9)));
        const pending = card();
        if (pending) {
          pending.transferredBytes = detail.loaded;
          if (!detail.total) pending.progress = undefined;
        }
      }
    };
    window.addEventListener("vcp-mobile-file-start", handleStart);
    window.addEventListener("vcp-mobile-file-progress", handleProgress);
    try {
      if (!await beginImport(operationId)) return;
      updateCard("正在选择文件", "application/octet-stream", 0, 0);
      const pending = card();
      if (pending) pending.progress = undefined;
      const allowedExtensions = mode === "camera" ? undefined : await getAllowedExtensions();
      const result = mode === "camera"
        ? { files: [await pickFile(mode, { operationId })], errors: [] }
        : await pickFiles(mode, { operationId, ...(allowedExtensions ? { allowedExtensions } : {}) });
      const pickedFiles = result.files;
      for (const file of pickedFiles) pendingFiles.add(file);
      window.removeEventListener("vcp-mobile-file-start", handleStart);
      window.removeEventListener("vcp-mobile-file-progress", handleProgress);
      if (!current()) return;
      stagedAttachments.value = stagedAttachments.value.filter(a => a.id !== operationId);
      const failures = result.errors.map(error => `${error.name}: ${error.message}`);
      let importedCount = 0;
      // Acquire as one cancellable selection, then give each CAS registration its
      // own identity. All queued cards exist before the first registration starts.
      const imports = pickedFiles.map(file => {
        const id = `att_${crypto.randomUUID()}`;
        activeOperations.add(id);
        pendingIds.add(id);
        return { id, file };
      });
      stagedAttachments.value.unshift(...imports.map(({ id, file }): Attachment => ({
        id, name: file.name, type: file.mime || "application/octet-stream",
        src: "", size: file.size, progress: 90, status: "loading",
      })));
      await nextTick();
      for (const { id, file } of imports) {
        try {
          if (!current() || !activeOperations.has(id)) continue;
          if (!await beginImport(id)) continue;
          await invoke("check_attachment_support", { originalName: file.name });
          if (!activeOperations.has(id)) continue;
          const finalData = await invoke<AttachmentData>("register_local_file", {
            localPath: file.path, originalName: file.name,
            mimeType: file.mime || "application/octet-stream",
            thumbnailPath: file.thumbnailPath || null,
            stableId: id, operationId: id, expectedHash: file.hash || null,
          });
          if (!activeOperations.has(id)) {
            discardUnreferencedHash(finalData.hash);
            continue;
          }
          const index = stagedAttachments.value.findIndex(a => a.id === id);
          if (index !== -1) {
            stagedAttachments.value[index] = {
              ...stagedAttachments.value[index], ...finalData, id,
              src: finalData.internalPath, internalPath: finalData.internalPath,
              thumbnailPath: finalData.thumbnailPath ?? undefined,
              extractedText: finalData.extractedText ?? undefined,
              status: "done", progress: undefined, transferredBytes: undefined,
            };
            importedCount++;
          } else {
            discardUnreferencedHash(finalData.hash);
          }
        } catch (error) {
          if (activeOperations.has(id) && !String(error).toLowerCase().includes("cancel")) {
            failures.push(`${file.name}: ${String(error)}`);
          }
          stagedAttachments.value = stagedAttachments.value.filter(a => a.id !== id);
        } finally {
          pendingIds.delete(id);
          await finishImport(id);
          await releasePickedFile(file);
        }
      }
      if (current() && failures.length) {
        notificationStore.addNotification({
          type: "warning", title: importedCount ? "部分附件未能导入" : "附件导入失败",
          message: `已导入 ${importedCount} 项；${failures.join("；")}`, toastOnly: false,
        });
      }
    } catch (error) {
      if (!current()) return;
      const index = stagedAttachments.value.findIndex((a) => a.id === operationId);
      if (index !== -1) stagedAttachments.value.splice(index, 1);
      if (!String(error).toLowerCase().includes("cancel")) {
        notificationStore.addNotification({
          type: "warning", title: "选取附件失败", message: String(error), toastOnly: true,
        });
      }
    } finally {
      window.removeEventListener("vcp-mobile-file-start", handleStart);
      window.removeEventListener("vcp-mobile-file-progress", handleProgress);
      stagedAttachments.value = stagedAttachments.value.filter(a => a.id !== operationId);
      stagedAttachments.value = stagedAttachments.value.filter(a => !a.id || !pendingIds.has(a.id));
      for (const id of pendingIds) {
        cancelOperation(id);
        await finishImport(id);
      }
      await finishImport(operationId);
      // A committed CAS file is owned by Rust; this command only removes native
      // staging paths, including unsupported files and stale picker completions.
      for (const file of pendingFiles) await releasePickedFile(file);
      picking = false;
    }
  };
  /**
   * 将后端已暂存在 uploads staging 目录的文件注册为当前对话的待发送附件。
   * 用于 CLI 工作区等内部来源将产物一键发回聊天。
   */
  const attachStagedFile = async (staged: {
    stagedPath: string;
    name: string;
    mimeType: string;
    sizeBytes: number;
  }): Promise<boolean> => {
    const notificationStore = useNotificationStore();
    const id = `att_${crypto.randomUUID()}`;
    activeOperations.add(id);
    stagedAttachments.value.unshift({
      id,
      name: staged.name,
      type: staged.mimeType || "application/octet-stream",
      src: "",
      size: staged.sizeBytes,
      progress: 90,
      status: "loading",
    });
    await nextTick();
    try {
      if (!(await beginImport(id))) return false;
      await invoke("check_attachment_support", { originalName: staged.name });
      if (!activeOperations.has(id)) return false;
      const finalData = await invoke<AttachmentData>("register_local_file", {
        localPath: staged.stagedPath,
        originalName: staged.name,
        mimeType: staged.mimeType || "application/octet-stream",
        thumbnailPath: null,
        stableId: id,
        operationId: id,
        expectedHash: null,
      });
      if (!activeOperations.has(id)) {
        discardUnreferencedHash(finalData.hash);
        return false;
      }
      const index = stagedAttachments.value.findIndex((a) => a.id === id);
      if (index !== -1) {
        stagedAttachments.value[index] = {
          ...stagedAttachments.value[index],
          ...finalData,
          id,
          src: finalData.internalPath,
          internalPath: finalData.internalPath,
          thumbnailPath: finalData.thumbnailPath ?? undefined,
          extractedText: finalData.extractedText ?? undefined,
          status: "done",
          progress: undefined,
          transferredBytes: undefined,
        };
        return true;
      }
      discardUnreferencedHash(finalData.hash);
      return false;
    } catch (error) {
      stagedAttachments.value = stagedAttachments.value.filter(
        (a) => a.id !== id,
      );
      notificationStore.addNotification({
        type: "warning",
        title: "无法添加到聊天附件",
        message: `${staged.name}: ${String(error)}`,
        toastOnly: true,
      });
      return false;
    } finally {
      await finishImport(id);
      await invoke("plugin:vcp-mobile|delete_temp_file", {
        filePath: staged.stagedPath,
      }).catch(() => undefined);
    }
  };

  /**
   * 移除特定位置的暂存附件
   */
  const removeStaged = (index: number) => {
    if (index >= 0 && index < stagedAttachments.value.length) {
      const removed = stagedAttachments.value[index];
      if (removed.id) cancelOperation(removed.id);
      stagedAttachments.value.splice(index, 1);
      if (removed.hash) {
        clearHubUploadState(removed.hash);
        discardUnreferencedHash(removed.hash);
      }
    }
  };

  /**
   * 切换指定暂存附件的上下文隐藏状态（小眼睛）
   */
  const toggleStagedHidden = (index: number) => {
    if (index >= 0 && index < stagedAttachments.value.length) {
      const target = stagedAttachments.value[index];
      target.hiddenInContext = !target.hiddenInContext;
    }
  };

  /**
   * 清空暂存附件
   */
  const clearStaged = () => {
    replaceStaged([]);
  };

  /**
   * 以新的暂存附件列表替换当前暂存区；仅回收不再被保留的旧附件哈希。
   */
  const replaceStaged = (nextAttachments: Attachment[]) => {
    const hashes = new Set<string>();
    for (const item of stagedAttachments.value) {
      if (item.hash) hashes.add(item.hash);
    }
    for (const operationId of activeOperations) cancelOperation(operationId);
    stagedAttachments.value = nextAttachments;
    for (const hash of hashes) discardUnreferencedHash(hash);
  };

  onScopeDispose(() => {
    disposed = true;
    stopStandaloneUploadWatch();
    clearStaged();
    hubDownloads.value = {};
    hubUploads.value = {};
    inflightHubDownloads.clear();
    void progressListener.then((unlisten) => unlisten()).catch(console.warn);
    void hubDownloadProgressListener.then((unlisten) => unlisten()).catch(console.warn);
    void hubAttachmentReadyListener.then((unlisten) => unlisten()).catch(console.warn);
    void hubUploadStatusListener.then((unlisten) => unlisten()).catch(console.warn);
  });

  return {
    stagedAttachments,
    hubDownloads,
    hubUploads,
    clearHubUploadState,
    handleAttachment,
    attachStagedFile,
    downloadHubAttachment,
    removeStaged,
    toggleStagedHidden,
    clearStaged,
    replaceStaged,
    discardUnreferencedHash,
    beginImport,
    finishImport,
  };
});
