import { invoke } from "@tauri-apps/api/core";
import { defineStore } from "pinia";
import { computed, ref } from "vue";

export const VCP_CLI_STATUS_COMMAND = "get_vcp_mobile_cli_status";
export const VCP_CLI_ACTION_COMMAND = "execute_vcp_mobile_cli_action";
export const VCP_CLI_WORKSPACE_LIST_COMMAND = "list_vcp_cli_workspace";
export const VCP_CLI_WORKSPACE_READ_COMMAND = "read_vcp_cli_workspace_file";
export const VCP_CLI_WORKSPACE_MKDIR_COMMAND = "create_vcp_cli_workspace_dir";
export const VCP_CLI_WORKSPACE_IMPORT_COMMAND =
  "import_file_to_vcp_cli_workspace";
export const VCP_CLI_WORKSPACE_DELETE_COMMAND =
  "delete_vcp_cli_workspace_entry";
export const VCP_CLI_WORKSPACE_STAGE_CHAT_COMMAND =
  "stage_vcp_cli_workspace_file_for_chat";
export const VCP_CLI_NATIVE_PICK_FILE_COMMAND = "plugin:vcp-mobile|pick_file";
export const VCP_CLI_WORKSPACE = "/workspace";
export const VCP_CLI_SHELL = "/bin/bash";
export const VCP_CLI_DEFAULT_TIMEOUT_MS = 30 * 60 * 1_000;
export const VCP_CLI_POLL_WAIT_MS = 8_000;
export const VCP_CLI_POLL_RETRY_DELAYS_MS = [500, 1_500, 4_000] as const;
export const VCP_CLI_READ_BYTES = 65_536;
export const VCP_CLI_TAIL_BYTES = 262_144;
export const VCP_CLI_ACTIVE_TAB_STORAGE_KEY = "vcp_cli_active_tab";

export type VcpCliTab = "terminal" | "jobs" | "workspace";

function readPersistedTab(): VcpCliTab {
  try {
    const saved = globalThis.localStorage?.getItem(
      VCP_CLI_ACTIVE_TAB_STORAGE_KEY,
    );
    if (saved === "terminal" || saved === "jobs" || saved === "workspace") {
      return saved;
    }
  } catch {
    // Ignore storage read failures in restricted environments.
  }
  return "terminal";
}

export type VcpCliRuntimePhase =
  | "unavailable"
  | "unprovisioned"
  | "preparing"
  | "ready"
  | "error";

export type VcpCliJobState =
  | "queued"
  | "starting"
  | "running"
  | "stopping"
  | "completed"
  | "failed"
  | "timed_out"
  | "cancelled"
  | "interrupted"
  | "waiting_user";

export interface VcpCliJobSummary {
  id: string;
  attempt_id: string;
  state: VcpCliJobState;
  command_preview: string;
  description: string | null;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface VcpCliNotificationTarget {
  jobId: string;
  attemptId: string;
  runtimeGeneration: number;
}

export type VcpCliNotificationOpenResult =
  | "opened"
  | "stale"
  | "unavailable";

export interface VcpCliRuntimeStatus {
  available: boolean;
  availability_reason: string | null;
  background_reliability: "foreground_only";
  runtime_generation: number;
  phase: VcpCliRuntimePhase;
  profile_id: string;
  max_concurrent_jobs: number;
  running_jobs: number;
  jobs: VcpCliJobSummary[];
}

export interface VcpCliArtifactRef {
  id: string;
  sha256: string;
  size_bytes: number;
  mime_type?: string | null;
}

export interface VcpCliJobResult {
  id: string;
  state: VcpCliJobState;
  stdout: string;
  stderr: string;
  exit_code: number | null;
  cursor: string | null;
  truncated: boolean;
  artifact: VcpCliArtifactRef | null;
  reason?: string | null;
}

export interface VcpCliWorkspaceEntry {
  name: string;
  relative_path: string;
  is_dir: boolean;
  size_bytes: number;
  modified_ms: number;
  host_path?: string | null;
}

export interface VcpCliWorkspaceListing {
  current_path: string;
  entries: VcpCliWorkspaceEntry[];
  total_bytes: number;
  budget_bytes: number;
}

export interface VcpCliWorkspaceFilePreview {
  relative_path: string;
  name: string;
  size_bytes: number;
  is_binary: boolean;
  truncated: boolean;
  content: string;
  host_path: string;
}

export interface VcpCliWorkspaceChatStageResult {
  staged_path: string;
  name: string;
  mime_type: string;
  size_bytes: number;
}

interface NativePickedFile {
  path: string;
  name: string;
  mime: string;
  size: number;
  hash: string;
}

export interface VcpCliContentPart {
  type: "text";
  text: string;
}

export interface VcpCliRuntimeInfo {
  platform: string;
  shell?: string;
  distribution?: string;
  libc?: string;
  source: "vcp_plugin";
}

export interface VcpCliResultBody {
  content: VcpCliContentPart[];
  job?: VcpCliJobResult | null;
  jobs?: VcpCliJobSummary[] | null;
  runtime?: VcpCliRuntimeInfo;
}

export type VcpCliResultEnvelope =
  | { status: "success"; result: VcpCliResultBody }
  | {
      status: "error";
      error: string;
      code: string;
      result: VcpCliResultBody;
    };

export type VcpCliAction =
  | {
      action: "run";
      command: string;
      cwd: typeof VCP_CLI_WORKSPACE;
      timeout_ms: number;
      run_in_background: false;
    }
  | { action: "list" }
  | {
      action: "poll";
      job_id: string;
      cursor?: string;
      max_output_bytes: number;
      wait_ms: number;
    }
  | { action: "cancel"; job_id: string };

export interface VcpCliActionRequest {
  operation_id: string;
  action: VcpCliAction;
}

export interface VcpCliActionResponse {
  operation_id: string;
  runtime_generation: number;
  envelope: VcpCliResultEnvelope;
}

export interface VcpCliUiError {
  code: string;
  message: string;
}

const TERMINAL_STATES = new Set<VcpCliJobState>([
  "completed",
  "failed",
  "timed_out",
  "cancelled",
  "interrupted",
]);

function describeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function newOperationId(kind: string): string {
  const suffix =
    globalThis.crypto?.randomUUID?.() ??
    `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  return `vcp-cli-${kind}-${suffix}`;
}

function isTerminal(state: VcpCliJobState): boolean {
  return TERMINAL_STATES.has(state);
}

function errorFromEnvelope(
  envelope: Extract<VcpCliResultEnvelope, { status: "error" }>,
): VcpCliUiError {
  const diagnostic = envelope.result.content
    .filter((part) => part.type === "text")
    .map((part) => part.text.trim())
    .filter(Boolean)
    .join("\n");
  return {
    code: envelope.code,
    message: diagnostic ? `${envelope.error}\n${diagnostic}` : envelope.error,
  };
}

function trimUtf8Start(value: string, maxBytes: number): string {
  const encoded = new TextEncoder().encode(value);
  if (encoded.byteLength <= maxBytes) return value;
  let start = encoded.byteLength - maxBytes;
  while (start < encoded.byteLength && (encoded[start] & 0xc0) === 0x80) {
    start += 1;
  }
  return new TextDecoder("utf-8", { fatal: false }).decode(
    encoded.slice(start),
  );
}

export function appendBoundedCliTail(
  currentStdout: string,
  currentStderr: string,
  stdoutChunk: string,
  stderrChunk: string,
): { stdout: string; stderr: string; locallyTruncated: boolean } {
  let stdout = currentStdout + stdoutChunk;
  let stderr = currentStderr + stderrChunk;
  const encoder = new TextEncoder();
  const stdoutBytes = encoder.encode(stdout).byteLength;
  const stderrBytes = encoder.encode(stderr).byteLength;
  const totalBytes = stdoutBytes + stderrBytes;
  if (totalBytes <= VCP_CLI_TAIL_BYTES) {
    return { stdout, stderr, locallyTruncated: false };
  }

  const half = Math.floor(VCP_CLI_TAIL_BYTES / 2);
  let stdoutBudget = Math.min(stdoutBytes, half);
  let stderrBudget = Math.min(stderrBytes, half);
  const unclaimed = VCP_CLI_TAIL_BYTES - stdoutBudget - stderrBudget;
  if (stdoutBytes > stdoutBudget && stderrBytes <= stderrBudget) {
    stdoutBudget += unclaimed;
  } else if (stderrBytes > stderrBudget && stdoutBytes <= stdoutBudget) {
    stderrBudget += unclaimed;
  } else {
    const stdoutNeed = Math.max(0, stdoutBytes - stdoutBudget);
    const stdoutExtra = Math.min(stdoutNeed, unclaimed);
    stdoutBudget += stdoutExtra;
    stderrBudget += unclaimed - stdoutExtra;
  }

  stdout = trimUtf8Start(stdout, stdoutBudget);
  stderr = trimUtf8Start(stderr, stderrBudget);
  return { stdout, stderr, locallyTruncated: true };
}

export const useVcpCliStore = defineStore("vcpCli", () => {
  const viewVisible = ref(false);
  const activeTab = ref<VcpCliTab>(readPersistedTab());
  const viewGeneration = ref(0);
  const runtimeGeneration = ref<number | null>(null);
  const pollGeneration = ref(0);

  const runtimeStatus = ref<VcpCliRuntimeStatus | null>(null);
  const runtimeLoading = ref(false);
  const runtimeGenerationRefreshing = ref(false);
  const runtimeError = ref<VcpCliUiError | null>(null);
  const jobs = ref<VcpCliJobSummary[]>([]);
  const jobsLoading = ref(false);
  const jobsError = ref<VcpCliUiError | null>(null);

  const commandDraft = ref("");
  const runBusy = ref(false);
  const runError = ref<VcpCliUiError | null>(null);
  const pendingRunOperationId = ref<string | null>(null);
  let runGeneration = 0;

  const selectedJobId = ref<string | null>(null);
  const selectedJob = ref<VcpCliJobResult | null>(null);
  const jobDetailError = ref<VcpCliUiError | null>(null);
  const cancelBusy = ref(false);
  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let lastPollFingerprint = "";
  let pollRetryAttempt = 0;
  let generationRefreshPromise: Promise<void> | null = null;
  let generationRefreshOwner = 0;
  let statusRefreshTimer: ReturnType<typeof setTimeout> | null = null;

  const workspacePath = ref("");
  const workspaceEntries = ref<VcpCliWorkspaceEntry[]>([]);
  const workspaceTotalBytes = ref(0);
  const workspaceBudgetBytes = ref(0);
  const workspaceLoading = ref(false);
  const workspaceLoaded = ref(false);
  const workspaceBusy = ref(false);
  const workspaceError = ref<VcpCliUiError | null>(null);
  const selectedWorkspaceFile = ref<VcpCliWorkspaceFilePreview | null>(null);
  const workspaceFileLoading = ref(false);
  const workspaceFileError = ref<VcpCliUiError | null>(null);
  const pendingWorkspaceImportOperationId = ref<string | null>(null);
  let workspaceGeneration = 0;
  let workspaceFileGeneration = 0;

  const canRun = computed(() => {
    const status = runtimeStatus.value;
    const phaseAllowsRun =
      status?.phase === "ready" ||
      status?.phase === "unprovisioned" ||
      status?.phase === "error";
    return Boolean(
      commandDraft.value.trim() &&
      status &&
      phaseAllowsRun &&
      status.running_jobs < status.max_concurrent_jobs &&
      !runtimeLoading.value &&
      !runBusy.value,
    );
  });

  const hasInternalDetail = computed(
    () =>
      selectedJobId.value !== null ||
      selectedWorkspaceFile.value !== null ||
      workspaceFileLoading.value ||
      workspaceFileError.value !== null,
  );

  function isCurrentView(generation: number): boolean {
    return viewVisible.value && viewGeneration.value === generation;
  }

  function invalidatePolling(): void {
    pollGeneration.value += 1;
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  function clearStatusRefreshTimer(): void {
    if (statusRefreshTimer === null) return;
    clearTimeout(statusRefreshTimer);
    statusRefreshTimer = null;
  }

  function schedulePreparingStatusRefresh(generation: number): void {
    if (!isCurrentView(generation) || statusRefreshTimer !== null) return;
    statusRefreshTimer = setTimeout(() => {
      statusRefreshTimer = null;
      void (async () => {
        const ready = await refreshStatus(generation);
        if (!isCurrentView(generation)) return;
        if (ready) {
          await refreshJobs(generation);
          return;
        }
        if (
          (runBusy.value || workspaceLoading.value) &&
          runtimeStatus.value?.phase === "unprovisioned"
        ) {
          schedulePreparingStatusRefresh(generation);
        }
      })();
    }, 750);
  }

  function resetJobDetail(): void {
    invalidatePolling();
    selectedJobId.value = null;
    selectedJob.value = null;
    jobDetailError.value = null;
    cancelBusy.value = false;
    lastPollFingerprint = "";
    pollRetryAttempt = 0;
  }

  function resetWorkspaceFileDetail(): void {
    workspaceFileGeneration += 1;
    selectedWorkspaceFile.value = null;
    workspaceFileLoading.value = false;
    workspaceFileError.value = null;
  }

  function adoptRuntimeGeneration(next: number): boolean {
    const current = runtimeGeneration.value;
    if (current !== null && next < current) return false;
    if (current === next) return true;

    runtimeGeneration.value = next;
    runtimeStatus.value = null;
    jobs.value = [];
    resetJobDetail();
    resetWorkspaceFileDetail();
    workspaceEntries.value = [];
    workspaceLoaded.value = false;
    workspaceError.value = null;
    return true;
  }

  function mergeJobSummaries(incoming: VcpCliJobSummary[]): void {
    const existing = new Map(jobs.value.map((job) => [job.id, job]));
    jobs.value = incoming.map((job) => {
      const previous = existing.get(job.id);
      if (
        previous &&
        isTerminal(previous.state) &&
        previous.state !== job.state
      ) {
        return { ...job, state: previous.state };
      }
      return job;
    });
  }

  async function invokeAction(
    operationId: string,
    action: VcpCliAction,
  ): Promise<VcpCliActionResponse> {
    const response = await invoke<VcpCliActionResponse>(
      VCP_CLI_ACTION_COMMAND,
      {
        request: {
          operation_id: operationId,
          action,
        } satisfies VcpCliActionRequest,
      },
    );
    if (response.operation_id !== operationId) {
      throw new Error("CLI operation_id 回执不匹配");
    }
    return response;
  }

  function reconcileRuntimeGeneration(next: number): boolean {
    const current = runtimeGeneration.value;
    if (!adoptRuntimeGeneration(next)) return false;
    if (current === null || current === next) return true;
    runtimeLoading.value = true;
    runtimeGenerationRefreshing.value = true;
    if (!generationRefreshPromise && viewVisible.value) {
      const generation = viewGeneration.value;
      const owner = ++generationRefreshOwner;
      const refresh = (async () => {
        const ready = await refreshStatus(generation);
        if (ready && isCurrentView(generation)) await refreshJobs(generation);
      })().finally(() => {
        if (owner === generationRefreshOwner) {
          generationRefreshPromise = null;
          runtimeGenerationRefreshing.value = false;
        }
      });
      generationRefreshPromise = refresh;
    }
    return false;
  }

  function acceptActionResponse(response: VcpCliActionResponse): boolean {
    return reconcileRuntimeGeneration(response.runtime_generation);
  }

  async function refreshStatus(
    generation = viewGeneration.value,
  ): Promise<boolean> {
    runtimeLoading.value = true;
    runtimeError.value = null;
    try {
      const status = await invoke<VcpCliRuntimeStatus>(VCP_CLI_STATUS_COMMAND);
      if (!isCurrentView(generation)) return false;
      if (!adoptRuntimeGeneration(status.runtime_generation)) return false;
      runtimeStatus.value = status;
      mergeJobSummaries(status.jobs);
      if (status.phase === "preparing") {
        schedulePreparingStatusRefresh(generation);
      } else {
        clearStatusRefreshTimer();
      }
      return status.available && status.phase === "ready";
    } catch (error) {
      if (!isCurrentView(generation)) return false;
      runtimeError.value = { code: "ipc_error", message: describeError(error) };
      return false;
    } finally {
      if (isCurrentView(generation)) runtimeLoading.value = false;
    }
  }

  async function refreshJobs(generation = viewGeneration.value): Promise<void> {
    if (!isCurrentView(generation)) return;
    jobsLoading.value = true;
    jobsError.value = null;
    const operationId = newOperationId("list");
    try {
      const response = await invokeAction(operationId, { action: "list" });
      if (!isCurrentView(generation) || !acceptActionResponse(response)) return;
      if (response.envelope.status === "error") {
        jobsError.value = errorFromEnvelope(response.envelope);
        return;
      }
      mergeJobSummaries(response.envelope.result.jobs ?? []);
    } catch (error) {
      if (!isCurrentView(generation)) return;
      jobsError.value = { code: "ipc_error", message: describeError(error) };
    } finally {
      if (isCurrentView(generation)) jobsLoading.value = false;
    }
  }

  async function openJobFromNotification(
    target: VcpCliNotificationTarget,
  ): Promise<VcpCliNotificationOpenResult> {
    const generation = viewGeneration.value;
    const ready = await refreshStatus(generation);
    if (!isCurrentView(generation) || !ready) return "unavailable";
    if (runtimeStatus.value?.runtime_generation !== target.runtimeGeneration) {
      return "stale";
    }
    await refreshJobs(generation);
    if (!isCurrentView(generation)) return "unavailable";
    const job = jobs.value.find(
      (candidate) =>
        candidate.id === target.jobId &&
        candidate.attempt_id === target.attemptId,
    );
    if (!job || isTerminal(job.state)) return "stale";
    openJob(job);
    return "opened";
  }

  async function openView(): Promise<void> {
    clearStatusRefreshTimer();
    const generation = ++viewGeneration.value;
    viewVisible.value = true;
    runtimeError.value = null;
    jobsError.value = null;
    await refreshView(generation);
  }

  async function refreshView(generation = viewGeneration.value): Promise<void> {
    if (!isCurrentView(generation)) return;
    const ready = await refreshStatus(generation);
    if (ready && isCurrentView(generation)) await refreshJobs(generation);
  }

  function closeView(): void {
    if (pendingWorkspaceImportOperationId.value) {
      void invoke("plugin:vcp-mobile|cancel_file_operation", {
        operationId: pendingWorkspaceImportOperationId.value,
      }).catch(console.warn);
      pendingWorkspaceImportOperationId.value = null;
    }
    viewVisible.value = false;
    viewGeneration.value += 1;
    runGeneration += 1;
    workspaceGeneration += 1;
    generationRefreshOwner += 1;
    generationRefreshPromise = null;
    clearStatusRefreshTimer();
    resetJobDetail();
    resetWorkspaceFileDetail();
    runtimeLoading.value = false;
    runtimeGenerationRefreshing.value = false;
    jobsLoading.value = false;
    workspaceLoading.value = false;
    workspaceBusy.value = false;
    runBusy.value = false;
  }

  function setCommandDraft(value: string): void {
    if (value === commandDraft.value) return;
    commandDraft.value = value;
    pendingRunOperationId.value = null;
    runError.value = null;
  }

  function jobResultFingerprint(job: VcpCliJobResult): string {
    return [
      job.id,
      job.cursor ?? "",
      job.state,
      job.stdout,
      job.stderr,
      job.exit_code ?? "",
    ].join("\u0000");
  }

  function applySelectedJobResult(job: VcpCliJobResult): boolean {
    if (job.id !== selectedJobId.value) return false;
    const current = selectedJob.value;
    if (current && isTerminal(current.state) && current.state !== job.state) {
      return false;
    }

    const fingerprint = jobResultFingerprint(job);
    const duplicate = Boolean(
      (current?.cursor && job.cursor === current.cursor) ||
      fingerprint === lastPollFingerprint,
    );
    const tails = appendBoundedCliTail(
      current?.stdout ?? "",
      current?.stderr ?? "",
      duplicate ? "" : job.stdout,
      duplicate ? "" : job.stderr,
    );
    lastPollFingerprint = fingerprint;
    selectedJob.value = {
      ...job,
      state: current && isTerminal(current.state) ? current.state : job.state,
      stdout: tails.stdout,
      stderr: tails.stderr,
      truncated:
        Boolean(current?.truncated) || job.truncated || tails.locallyTruncated,
      artifact: job.artifact ?? current?.artifact ?? null,
      exit_code: job.exit_code ?? current?.exit_code ?? null,
      reason: job.reason ?? current?.reason ?? null,
    };
    return true;
  }

  function scheduleNextPoll(generation: number): void {
    if (
      generation !== pollGeneration.value ||
      !viewVisible.value ||
      !selectedJob.value ||
      isTerminal(selectedJob.value.state)
    ) {
      return;
    }
    pollTimer = setTimeout(() => {
      pollTimer = null;
      void pollSelectedJob(generation);
    }, 100);
  }

  function schedulePollRetry(generation: number): void {
    if (
      generation !== pollGeneration.value ||
      !viewVisible.value ||
      !selectedJob.value ||
      isTerminal(selectedJob.value.state) ||
      pollTimer !== null
    ) {
      return;
    }
    const retryIndex = Math.min(
      pollRetryAttempt,
      VCP_CLI_POLL_RETRY_DELAYS_MS.length - 1,
    );
    const delay = VCP_CLI_POLL_RETRY_DELAYS_MS[retryIndex];
    pollRetryAttempt += 1;
    pollTimer = setTimeout(() => {
      pollTimer = null;
      void pollSelectedJob(generation);
    }, delay);
  }

  async function pollSelectedJob(
    generation = pollGeneration.value,
  ): Promise<void> {
    const jobId = selectedJobId.value;
    if (!jobId || !viewVisible.value || generation !== pollGeneration.value) {
      return;
    }
    const operationId = newOperationId("poll");
    const cursor = selectedJob.value?.cursor ?? undefined;
    try {
      const response = await invokeAction(operationId, {
        action: "poll",
        job_id: jobId,
        ...(cursor ? { cursor } : {}),
        max_output_bytes: VCP_CLI_READ_BYTES,
        wait_ms: VCP_CLI_POLL_WAIT_MS,
      });
      if (
        generation !== pollGeneration.value ||
        selectedJobId.value !== jobId ||
        !viewVisible.value ||
        !acceptActionResponse(response)
      ) {
        return;
      }
      if (response.envelope.status === "error") {
        jobDetailError.value = errorFromEnvelope(response.envelope);
        return;
      }
      const job = response.envelope.result.job;
      if (!job || !applySelectedJobResult(job)) return;
      jobDetailError.value = null;
      pollRetryAttempt = 0;
      scheduleNextPoll(generation);
    } catch (error) {
      if (
        generation !== pollGeneration.value ||
        selectedJobId.value !== jobId ||
        !viewVisible.value
      ) {
        return;
      }
      jobDetailError.value = {
        code: "ipc_error",
        message: `${describeError(error)}\n将在前台自动重试输出读取。`,
      };
      schedulePollRetry(generation);
    }
  }

  function openJob(
    job: VcpCliJobSummary,
    initialResult?: VcpCliJobResult,
  ): void {
    resetWorkspaceFileDetail();
    invalidatePolling();
    selectedJobId.value = job.id;
    selectedJob.value = {
      id: job.id,
      state: job.state,
      stdout: "",
      stderr: "",
      exit_code: null,
      cursor: null,
      truncated: false,
      artifact: null,
      reason: null,
    };
    jobDetailError.value = null;
    lastPollFingerprint = "";
    pollRetryAttempt = 0;
    if (initialResult) applySelectedJobResult(initialResult);
    if (initialResult && isTerminal(initialResult.state)) return;
    const generation = pollGeneration.value;
    void pollSelectedJob(generation);
  }

  function closeJob(): void {
    resetJobDetail();
  }

  async function runDraft(): Promise<void> {
    if (!canRun.value) return;
    const command = commandDraft.value;
    const view = viewGeneration.value;
    const run = ++runGeneration;
    const operationId = pendingRunOperationId.value ?? newOperationId("run");
    pendingRunOperationId.value = operationId;
    runBusy.value = true;
    runError.value = null;
    if (runtimeStatus.value?.phase !== "ready") {
      schedulePreparingStatusRefresh(view);
    }
    try {
      const response = await invokeAction(operationId, {
        action: "run",
        command,
        cwd: VCP_CLI_WORKSPACE,
        timeout_ms: VCP_CLI_DEFAULT_TIMEOUT_MS,
        run_in_background: false,
      });
      if (
        !isCurrentView(view) ||
        run !== runGeneration ||
        commandDraft.value !== command ||
        pendingRunOperationId.value !== operationId ||
        !acceptActionResponse(response)
      ) {
        return;
      }
      if (response.envelope.status === "error") {
        pendingRunOperationId.value = null;
        runError.value = errorFromEnvelope(response.envelope);
        void refreshStatus(view);
        return;
      }
      const job = response.envelope.result.job;
      if (!job) {
        runError.value = {
          code: "invalid_response",
          message: "CLI run 未返回 Job 快照",
        };
        return;
      }
      pendingRunOperationId.value = null;
      commandDraft.value = "";
      const existing = jobs.value.find((item) => item.id === job.id);
      openJob(
        existing ?? {
          id: job.id,
          attempt_id: "",
          state: job.state,
          command_preview: "",
          description: null,
          created_at_ms: Date.now(),
          updated_at_ms: Date.now(),
        },
        job,
      );
      void refreshStatus(view);
      void refreshJobs(view);
    } catch (error) {
      if (
        !isCurrentView(view) ||
        run !== runGeneration ||
        commandDraft.value !== command ||
        pendingRunOperationId.value !== operationId
      ) {
        return;
      }
      // Keep the same operation id for retry after an ambiguous IPC failure.
      runError.value = { code: "ipc_error", message: describeError(error) };
      void refreshStatus(view);
    } finally {
      if (isCurrentView(view) && run === runGeneration) runBusy.value = false;
    }
  }

  async function cancelSelectedJob(): Promise<void> {
    const jobId = selectedJobId.value;
    const current = selectedJob.value;
    if (!jobId || !current || isTerminal(current.state) || cancelBusy.value)
      return;
    const view = viewGeneration.value;
    const poll = pollGeneration.value;
    const operationId = newOperationId("cancel");
    cancelBusy.value = true;
    jobDetailError.value = null;
    try {
      const response = await invokeAction(operationId, {
        action: "cancel",
        job_id: jobId,
      });
      if (
        !isCurrentView(view) ||
        poll !== pollGeneration.value ||
        selectedJobId.value !== jobId ||
        !acceptActionResponse(response)
      ) {
        return;
      }
      if (response.envelope.status === "error") {
        jobDetailError.value = errorFromEnvelope(response.envelope);
        return;
      }
      const job = response.envelope.result.job;
      if (job) applySelectedJobResult(job);
      void refreshJobs(view);
    } catch (error) {
      if (
        isCurrentView(view) &&
        poll === pollGeneration.value &&
        selectedJobId.value === jobId
      ) {
        jobDetailError.value = {
          code: "ipc_error",
          message: describeError(error),
        };
      }
    } finally {
      if (
        isCurrentView(view) &&
        poll === pollGeneration.value &&
        selectedJobId.value === jobId
      ) {
        cancelBusy.value = false;
      }
    }
  }

  async function loadWorkspace(
    path = workspacePath.value,
    force = false,
  ): Promise<void> {
    if (
      !force &&
      workspaceLoaded.value &&
      path === workspacePath.value &&
      !workspaceLoading.value
    ) {
      return;
    }
    const view = viewGeneration.value;
    const generation = ++workspaceGeneration;
    workspaceLoading.value = true;
    workspaceError.value = null;
    if (runtimeStatus.value?.phase !== "ready") {
      schedulePreparingStatusRefresh(view);
    }
    try {
      const listing = await invoke<VcpCliWorkspaceListing>(
        VCP_CLI_WORKSPACE_LIST_COMMAND,
        { path: path || null },
      );
      if (!isCurrentView(view) || generation !== workspaceGeneration) return;
      workspacePath.value = listing.current_path;
      workspaceEntries.value = listing.entries;
      workspaceTotalBytes.value = listing.total_bytes;
      workspaceBudgetBytes.value = listing.budget_bytes;
      workspaceLoaded.value = true;
    } catch (error) {
      if (!isCurrentView(view) || generation !== workspaceGeneration) return;
      workspaceError.value = {
        code: "workspace_error",
        message: describeError(error),
      };
    } finally {
      if (isCurrentView(view) && generation === workspaceGeneration) {
        workspaceLoading.value = false;
      }
    }
  }

  async function openWorkspaceDir(relativePath: string): Promise<void> {
    resetWorkspaceFileDetail();
    await loadWorkspace(relativePath, true);
  }

  async function navigateWorkspaceUp(): Promise<void> {
    const current = workspacePath.value;
    if (!current) return;
    const segments = current.split("/").filter(Boolean);
    segments.pop();
    await openWorkspaceDir(segments.join("/"));
  }

  async function openWorkspaceFile(
    entry: VcpCliWorkspaceEntry,
  ): Promise<void> {
    if (entry.is_dir) {
      await openWorkspaceDir(entry.relative_path);
      return;
    }
    resetJobDetail();
    const view = viewGeneration.value;
    const generation = ++workspaceFileGeneration;
    selectedWorkspaceFile.value = null;
    workspaceFileLoading.value = true;
    workspaceFileError.value = null;
    try {
      const preview = await invoke<VcpCliWorkspaceFilePreview>(
        VCP_CLI_WORKSPACE_READ_COMMAND,
        { relativePath: entry.relative_path },
      );
      if (!isCurrentView(view) || generation !== workspaceFileGeneration) {
        return;
      }
      selectedWorkspaceFile.value = preview;
    } catch (error) {
      if (!isCurrentView(view) || generation !== workspaceFileGeneration) {
        return;
      }
      workspaceFileError.value = {
        code: "workspace_read_error",
        message: describeError(error),
      };
    } finally {
      if (isCurrentView(view) && generation === workspaceFileGeneration) {
        workspaceFileLoading.value = false;
      }
    }
  }

  function closeWorkspaceFile(): void {
    resetWorkspaceFileDetail();
  }

  async function createWorkspaceDir(name: string): Promise<boolean> {
    const trimmed = name.trim();
    if (!trimmed || workspaceBusy.value) return false;
    const view = viewGeneration.value;
    workspaceBusy.value = true;
    workspaceError.value = null;
    const relativePath = workspacePath.value
      ? `${workspacePath.value}/${trimmed}`
      : trimmed;
    try {
      await invoke<VcpCliWorkspaceEntry>(VCP_CLI_WORKSPACE_MKDIR_COMMAND, {
        relativePath,
      });
      if (!isCurrentView(view)) return false;
      await loadWorkspace(workspacePath.value, true);
      return true;
    } catch (error) {
      if (isCurrentView(view)) {
        workspaceError.value = {
          code: "workspace_mkdir_error",
          message: describeError(error),
        };
      }
      return false;
    } finally {
      if (isCurrentView(view)) workspaceBusy.value = false;
    }
  }

  async function importFileToWorkspace(): Promise<VcpCliWorkspaceEntry | null> {
    if (workspaceBusy.value) return null;
    const view = viewGeneration.value;
    const operationId = newOperationId("workspace-import");
    pendingWorkspaceImportOperationId.value = operationId;
    workspaceBusy.value = true;
    workspaceError.value = null;
    let pickedPath: string | undefined;
    try {
      const picked = await invoke<NativePickedFile | null>(
        VCP_CLI_NATIVE_PICK_FILE_COMMAND,
        { mode: "file", operationId },
      );
      pickedPath = picked?.path;
      if (!isCurrentView(view) || !picked?.path) {
        return null;
      }
      const created = await invoke<VcpCliWorkspaceEntry>(
        VCP_CLI_WORKSPACE_IMPORT_COMMAND,
        {
          sourcePath: picked.path,
          targetDir: workspacePath.value || null,
          fileName: picked.name || "imported-file",
        },
      );
      if (!isCurrentView(view)) return null;
      await loadWorkspace(workspacePath.value, true);
      return created;
    } catch (error) {
      if (!isCurrentView(view)) return null;
      if (String(error).toLowerCase().includes("cancel")) {
        return null;
      }
      workspaceError.value = {
        code: "workspace_import_error",
        message: describeError(error),
      };
      return null;
    } finally {
      if (pickedPath) {
        await invoke("plugin:vcp-mobile|delete_temp_file", {
          filePath: pickedPath,
        }).catch(console.warn);
      }
      if (pendingWorkspaceImportOperationId.value === operationId) {
        pendingWorkspaceImportOperationId.value = null;
      }
      if (isCurrentView(view)) workspaceBusy.value = false;
    }
  }

  async function deleteWorkspaceEntry(relativePath: string): Promise<boolean> {
    if (!relativePath || workspaceBusy.value) return false;
    const view = viewGeneration.value;
    workspaceBusy.value = true;
    workspaceError.value = null;
    try {
      await invoke(VCP_CLI_WORKSPACE_DELETE_COMMAND, { relativePath });
      if (!isCurrentView(view)) return false;
      if (selectedWorkspaceFile.value?.relative_path === relativePath) {
        resetWorkspaceFileDetail();
      }
      await loadWorkspace(workspacePath.value, true);
      return true;
    } catch (error) {
      if (isCurrentView(view)) {
        workspaceError.value = {
          code: "workspace_delete_error",
          message: describeError(error),
        };
      }
      return false;
    } finally {
      if (isCurrentView(view)) workspaceBusy.value = false;
    }
  }

  async function stageWorkspaceFileForChat(
    relativePath: string,
  ): Promise<VcpCliWorkspaceChatStageResult> {
    return invoke<VcpCliWorkspaceChatStageResult>(
      VCP_CLI_WORKSPACE_STAGE_CHAT_COMMAND,
      { relativePath },
    );
  }

  function setActiveTab(tab: VcpCliTab): void {
    activeTab.value = tab;
    try {
      globalThis.localStorage?.setItem(VCP_CLI_ACTIVE_TAB_STORAGE_KEY, tab);
    } catch {
      // Ignore storage write failures in restricted environments.
    }
  }

  function closeInternalDetail(): void {
    if (selectedJobId.value) closeJob();
    else if (
      selectedWorkspaceFile.value ||
      workspaceFileLoading.value ||
      workspaceFileError.value
    ) {
      closeWorkspaceFile();
    }
  }

  return {
    activeTab,
    viewVisible,
    viewGeneration,
    runtimeGeneration,
    pollGeneration,
    runtimeStatus,
    runtimeLoading,
    runtimeGenerationRefreshing,
    runtimeError,
    jobs,
    jobsLoading,
    jobsError,
    commandDraft,
    runBusy,
    runError,
    pendingRunOperationId,
    selectedJobId,
    selectedJob,
    jobDetailError,
    cancelBusy,
    workspacePath,
    workspaceEntries,
    workspaceTotalBytes,
    workspaceBudgetBytes,
    workspaceLoading,
    workspaceLoaded,
    workspaceBusy,
    workspaceError,
    selectedWorkspaceFile,
    workspaceFileLoading,
    workspaceFileError,
    canRun,
    hasInternalDetail,
    openView,
    refreshView,
    closeView,
    refreshStatus,
    refreshJobs,
    setCommandDraft,
    runDraft,
    openJob,
    openJobFromNotification,
    closeJob,
    pollSelectedJob,
    cancelSelectedJob,
    loadWorkspace,
    openWorkspaceDir,
    navigateWorkspaceUp,
    openWorkspaceFile,
    closeWorkspaceFile,
    createWorkspaceDir,
    importFileToWorkspace,
    deleteWorkspaceEntry,
    stageWorkspaceFileForChat,
    setActiveTab,
    closeInternalDetail,
  };
});
