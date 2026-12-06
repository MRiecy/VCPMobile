import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, disposePinia, getActivePinia, setActivePinia } from "pinia";
import {
  STAGED_BACKUP_STORAGE_KEY,
  STAGED_BACKUP_TTL_MS,
  isStagedPayloadValid,
  writeStagedEntityBackup,
  readStagedEntityBackup,
  applyImport,
  type ParsedConfigBackup,
} from "../../../features/settings/useConfigBackup";
import { checkAndPromptPendingConfigRestore } from "../../../core/stores/syncSession";
import { useOverlayStore } from "../../../core/stores/overlay";
import { useAssistantStore } from "../../../core/stores/assistant";
import { useSettingsStore } from "../../../core/stores/settings";
import { useNotificationStore } from "../../../core/stores/notification";
import { makeConfigSnapshot } from "../../helpers/config";
import { mockInvoke } from "../../mocks/tauri";

beforeEach(() => {
  const storage = window.localStorage;
  vi.stubGlobal("localStorage", {
    getItem: storage.getItem.bind(storage),
    setItem: storage.setItem.bind(storage),
    removeItem: storage.removeItem.bind(storage),
    clear: storage.clear.bind(storage),
  });
  localStorage.clear();
  setActivePinia(createPinia());
});

afterEach(() => {
  const pinia = getActivePinia();
  if (pinia) disposePinia(pinia);
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("Staged Entity Backup & Two-Stage Restore Hook", () => {
  describe("production staged storage validation", () => {
    const now = 1761800000000;

    it("purges malformed JSON, invalid version, and non-finite timestamp from staged storage", () => {
      for (const raw of [
        "{broken",
        "null",
        "[]",
        JSON.stringify({ version: 2 }),
        JSON.stringify({ version: 2, timestamp: String(now) }),
        JSON.stringify({ version: 2, timestamp: Infinity }),
        JSON.stringify({ version: 1, timestamp: now }),
      ]) {
        localStorage.setItem(STAGED_BACKUP_STORAGE_KEY, raw);
        expect(readStagedEntityBackup(now)).toBeNull();
        expect(localStorage.getItem(STAGED_BACKUP_STORAGE_KEY)).toBeNull();
      }
    });

    it("validates staged age at the clock and TTL boundaries", () => {
      for (const [age, valid] of [
        [0, true],
        [STAGED_BACKUP_TTL_MS, true],
        [STAGED_BACKUP_TTL_MS + 1, false],
        [-1, false],
      ] as const) {
        writeStagedEntityBackup({ agentPreferences: { "agent-1": { mobileSystemPrompt: "pending" } } }, now - age);
        const raw = localStorage.getItem(STAGED_BACKUP_STORAGE_KEY)!;
        expect(isStagedPayloadValid(JSON.parse(raw), now)).toBe(valid);
        expect(readStagedEntityBackup(now)).toEqual(valid ? JSON.parse(raw) : null);
        expect(localStorage.getItem(STAGED_BACKUP_STORAGE_KEY)).toBe(valid ? raw : null);
      }
    });
  });

  describe("checkAndPromptPendingConfigRestore", () => {
    it("skips prompt when staged data is missing, expired, or no entities exist", async () => {
      expect(await checkAndPromptPendingConfigRestore()).toBe(false);

      const now = 1761800000000;
      vi.spyOn(Date, "now").mockReturnValue(now);
      localStorage.setItem(STAGED_BACKUP_STORAGE_KEY, JSON.stringify({ timestamp: now - STAGED_BACKUP_TTL_MS - 1, version: 2, agentPreferences: {} }));
      expect(await checkAndPromptPendingConfigRestore()).toBe(false);
      expect(localStorage.getItem(STAGED_BACKUP_STORAGE_KEY)).toBeNull();

      writeStagedEntityBackup({ agentPreferences: { "agent-1": { mobileSystemPrompt: "prompt" } } }, now);
      const confirmSpy = vi.spyOn(useOverlayStore(), "showConfirm");
      expect(await checkAndPromptPendingConfigRestore()).toBe(false);
      expect(confirmSpy).not.toHaveBeenCalled();
      expect(readStagedEntityBackup(now)).not.toBeNull();
    });

    it("applies staged config at TTL boundary, cleans up key, and does not prompt twice", async () => {
      const now = 1761800000000;
      vi.spyOn(Date, "now").mockReturnValue(now);
      const agentPrefs = {
        "agent-alpha": { mobileSystemPrompt: "已同步移动端提示词", useTemperature: true },
      };
      const groupPrefs = {
        "group-dev": { chatMode: "jev" as const },
      };
      writeStagedEntityBackup({
        agentPreferences: agentPrefs,
        groupPreferences: groupPrefs,
      }, now - STAGED_BACKUP_TTL_MS);

      const assistantStore = useAssistantStore();
      assistantStore.agents = [{ id: "agent-alpha", name: "Alpha", model: "gemini", avatarCalculatedColor: null }];
      const overlayStore = useOverlayStore();
      vi.spyOn(overlayStore, "showConfirm").mockResolvedValue(true);

      const settingsStore = useSettingsStore();
      settingsStore.snapshot = makeConfigSnapshot();
      const importSpy = vi.spyOn(settingsStore, "importBackup").mockResolvedValue({
        result: { status: "saved", snapshot: settingsStore.snapshot },
        missingGroups: false,
        missingAgents: false,
      });
      const fetchSpy = vi.spyOn(assistantStore, "fetchAgentsAndGroups").mockResolvedValue(undefined);
      const notifySpy = vi.spyOn(useNotificationStore(), "addNotification");

      expect(await checkAndPromptPendingConfigRestore()).toBe(true);
      expect(importSpy).toHaveBeenCalledWith(expect.anything(), groupPrefs, agentPrefs);
      expect(readStagedEntityBackup()).toBeNull();
      expect(fetchSpy).toHaveBeenCalled();
      expect(notifySpy).toHaveBeenCalledWith(expect.objectContaining({ type: "success", title: "配置已恢复" }));
      expect(await checkAndPromptPendingConfigRestore()).toBe(false);
      expect(overlayStore.showConfirm).toHaveBeenCalledTimes(1);
    });

    it("keeps pending categories with the original TTL after partial restore", async () => {
      const timestamp = Date.now() - 60_000;
      const agentPreferences = { "agent-missing": { mobileSystemPrompt: "pending" } };
      const groupPreferences = { "group-missing": { contextMessageWindowSize: 60 } };
      writeStagedEntityBackup({ agentPreferences, groupPreferences }, timestamp);
      const assistants = useAssistantStore();
      assistants.agents = [{ id: "agent-present", name: "Present", model: "fixture", avatarCalculatedColor: null }];
      const settings = useSettingsStore();
      settings.snapshot = makeConfigSnapshot();
      vi.spyOn(useOverlayStore(), "showConfirm").mockResolvedValue(true);
      mockInvoke("get_assistants_snapshot", () => ({ agents: assistants.agents, groups: [], unreadCounts: {} }));
      mockInvoke("import_settings_backup", () => ({
        result: { status: "saved", snapshot: settings.snapshot }, missingGroups: true, missingAgents: false,
      }));
      const notifySpy = vi.spyOn(useNotificationStore(), "addNotification");

      expect(await checkAndPromptPendingConfigRestore()).toBe(true);
      expect(readStagedEntityBackup()).toEqual({ version: 2, timestamp, groupPreferences });
      expect(notifySpy).toHaveBeenCalledWith(expect.objectContaining({ type: "info", title: "仍有配置待恢复" }));

      mockInvoke("import_settings_backup", args => {
        expect(args?.agentPreferences).toEqual({});
        expect(args?.groupPreferences).toEqual(groupPreferences);
        return { result: { status: "saved", snapshot: settings.snapshot }, missingGroups: false, missingAgents: false };
      });
      expect(await checkAndPromptPendingConfigRestore()).toBe(true);
      expect(readStagedEntityBackup()).toBeNull();
    });

    it("retains staged data when user cancels or import fails", async () => {
      writeStagedEntityBackup({ agentPreferences: { "agent-1": { mobileSystemPrompt: "pending" } } });
      const original = localStorage.getItem(STAGED_BACKUP_STORAGE_KEY);
      const assistants = useAssistantStore();
      assistants.agents = [{ id: "agent-1", name: "One", model: "fixture", avatarCalculatedColor: null }];
      const settings = useSettingsStore();
      settings.snapshot = makeConfigSnapshot();
      const confirmSpy = vi.spyOn(useOverlayStore(), "showConfirm").mockResolvedValue(false);
      const fetchSpy = vi.spyOn(assistants, "fetchAgentsAndGroups");
      const notifySpy = vi.spyOn(useNotificationStore(), "addNotification");

      expect(await checkAndPromptPendingConfigRestore()).toBe(false);
      expect(localStorage.getItem(STAGED_BACKUP_STORAGE_KEY)).toBe(original);

      confirmSpy.mockResolvedValue(true);
      mockInvoke("import_settings_backup", () => ({
        result: { status: "rejected", issues: [{ domain: "voice", field: "tts.voice", code: "rejected", message: "not saved" }] },
        missingGroups: false, missingAgents: false,
      }));
      await expect(checkAndPromptPendingConfigRestore()).rejects.toThrow();
      expect(localStorage.getItem(STAGED_BACKUP_STORAGE_KEY)).toBe(original);
      expect(fetchSpy).not.toHaveBeenCalled();
      expect(notifySpy).not.toHaveBeenCalled();
    });
  });

  describe("applyImport Stage 1 empty-device staging", () => {
    it("stages entity preferences from the current Rust import result", async () => {
      const backup: ParsedConfigBackup = {
        domains: { server: { url: "https://chat.vcp.internal" } },
        agentPreferences: {
          "agent-missing": { mobileSystemPrompt: "待同步提示词" },
        },
        groupPreferences: {
          "group-missing": { chatMode: "jev" },
        },
        exportedAt: new Date().toISOString(),
      };

      const snapshot = makeConfigSnapshot();
      mockInvoke("read_settings", () => snapshot);
      mockInvoke("get_assistants_snapshot", () => ({ agents: [], groups: [], unreadCounts: {} }));
      mockInvoke("import_settings_backup", () => ({
        result: { status: "saved", snapshot },
        missingGroups: true,
        missingAgents: true,
      }));

      const notificationStore = useNotificationStore();
      const notifySpy = vi.spyOn(notificationStore, "addNotification");

      const result = await applyImport(backup);
      expect(result.applied).toContain("主服务器连接");
      expect(result.applied).toContain("群聊设置");
      expect(result.applied).toContain("智能体专属设置");

      // Verify Stage 1 written to localStorage
      const staged = readStagedEntityBackup();
      expect(staged).not.toBeNull();
      expect(staged?.version).toBe(2);
      expect(staged?.agentPreferences?.["agent-missing"].mobileSystemPrompt).toBe("待同步提示词");
      expect(staged?.groupPreferences?.["group-missing"].chatMode).toBe("jev");

      expect(notifySpy).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "info",
          title: "实体配置已暂存",
        }),
      );
    });
  });
});
