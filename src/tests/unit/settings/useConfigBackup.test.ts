import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from 'pinia';
import {
  CONFIG_BACKUP_KIND,
  buildBackupPayload,
  applyConfigBackup,
  captureBackupPreferences,
  configBackupScopes,
  normalizeParsedConfigBackup,
  type BackupDomains,
} from "../../../features/settings/useConfigBackup";
import { THEME_PREFERENCE_DEFAULTS, useThemeStore } from '../../../core/stores/theme';
import { useChatPreferencesStore } from '../../../features/chat/preferences/store';
import { CHAT_PREFERENCE_DEFAULTS } from '../../../features/chat/preferences/model';
import { useTopicStore, type Topic } from '../../../core/stores/topicListManager';
import { useDiaryStore } from '../../../features/diary/diaryStore';


beforeEach(() => {
  const storage = window.localStorage;
  vi.stubGlobal('localStorage', {
    getItem: storage.getItem.bind(storage), setItem: storage.setItem.bind(storage),
    removeItem: storage.removeItem.bind(storage), clear: storage.clear.bind(storage),
  });
  localStorage.clear();
  document.documentElement.style.cssText = '';
  document.documentElement.className = '';
  setActivePinia(createPinia());
});

afterEach(() => {
  useThemeStore().$dispose();
  useChatPreferencesStore().$dispose();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function makeDomains(): BackupDomains {
  return {
    identity: { userName: "测试用户" },
    server: {
      url: "https://vcp.example.com",
      endpointMode: "vcpTools",
      apiKey: "api-key-1",
      humanToolToken: "human-tool-token-1",
      humanToolUrl: "https://vcp.example.com/v1/human/tool",
      humanToolLegacyCompat: false,
      adminUsername: "admin",
      adminPassword: "secret",
      fileKey: "file-key-1",
    },
    log: { url: "ws://192.168.1.10:6005", key: "log-key-1" },
    sync: { serverUrl: "ws://192.168.1.10:5975", httpUrl: "http://192.168.1.10:5974", token: "sync-token-1" },
    distributed: { enabled: true, wsUrl: "ws://192.168.1.10:6005", vcpKey: "dist-key", deviceName: "Pixel" },
    conversation: { topicSummaryModel: "gemini-3.1-flash-lite", pdfProcessingMode: "smart" },
  };
}



describe('配置恢复的真实领域状态与失败边界', () => {
  it('多个SQLite领域与嵌套群设置合为一次提交，缺失叶字段不补默认值', async () => {
    const groupPreferences = {
      'group-a': { chatMode: 'sequential' as const, modeSettings: { jev: { speakerThreshold: 0.25, memberStyles: {} } } },
    };
    const backup = {
      domains: {
        identity: { userName: '新用户名' },
        server: { apiKey: 'new-key' },
        conversation: { pdfProcessingMode: 'all_images' as const },
        voice: { guidance: { rules: '' } },
      },
      groupPreferences,
      exportedAt: '',
    };
    const applySettings = vi.fn(async () => ({ missingGroups: false, missingAgents: false }));
    expect(configBackupScopes(backup)).toEqual(['用户身份', '主服务器连接', '对话辅助', '语音服务', '群聊设置']);
    const result = await applyConfigBackup(backup, applySettings);
    expect(applySettings).toHaveBeenCalledExactlyOnceWith(
      { 'identity.userName': '新用户名', 'server.apiKey': 'new-key', 'conversation.pdfProcessingMode': 'all_images', 'voice.guidance.rules': '' },
      groupPreferences, {}, undefined,
    );
    expect(result.applied).toEqual(['用户身份', '主服务器连接', '对话辅助', '语音服务', '群聊设置']);
  });

  it('备份缺失偏好时保留当前状态，不可用主题回退默认且合法偏好独立恢复', async () => {
    const theme = useThemeStore();
    await theme.restorePreferences({ themeKey: 'themes-simple-bw.ts', mode: 'dark' });
    const chat = useChatPreferencesStore();
    chat.setPresentationMode('panel');
    const applySettings = vi.fn(async () => ({ missingGroups: false, missingAgents: false }));

    const partial = await applyConfigBackup({ domains: { server: { apiKey: 'new-key' } }, exportedAt: '' }, applySettings);
    expect(theme.currentTheme).toBe('themes-simple-bw.ts');
    expect(chat.presentationMode).toBe('panel');
    expect(partial).toEqual({ applied: ['主服务器连接'], skipped: [], failed: [] });

    const fallback = await applyConfigBackup({
      domains: { conversation: { topicSummaryModel: '' } }, exportedAt: '',
      preferences: { theme: { themeKey: 'future-theme.ts', mode: 'light' as const }, chat: { messageHapticsEnabled: false } },
    }, applySettings);
    expect(theme.mode).toBe('light');
    expect(theme.currentTheme).toBe(THEME_PREFERENCE_DEFAULTS.themeKey);
    expect(chat.messageHapticsEnabled).toBe(false);
    expect(fallback.failed).toEqual([]);
  });

  it('导入确认前规范化坏值、坏偏好组与已移除旧字段，缺项不补而合法兄弟保留', async () => {
    const normalized = normalizeParsedConfigBackup({
      domains: {}, exportedAt: '', preferences: {
        theme: { mode: null, ignored: true },
        chat: {
          presentationMode: 'future-mode',
          smoothStreamingEnabled: 'true',
          messageHapticsEnabled: false,
          toolPresentation: 'unknown-style',
          toolExpansion: 'invalid-mode',
          collapseToolsWhileStreaming: true,
        },
        unknown: { enabled: true },
      },
    });
    expect(normalized.preferences).toEqual({
      theme: { mode: THEME_PREFERENCE_DEFAULTS.mode },
      chat: {
        presentationMode: CHAT_PREFERENCE_DEFAULTS.presentationMode,
        smoothStreamingEnabled: false,
        messageHapticsEnabled: false,
        toolPresentation: CHAT_PREFERENCE_DEFAULTS.toolPresentation,
        toolExpansion: CHAT_PREFERENCE_DEFAULTS.toolExpansion,
      },
    });
    expect(normalizeParsedConfigBackup({ domains: {}, exportedAt: '', preferences: null }).preferences)
      .toEqual({ theme: THEME_PREFERENCE_DEFAULTS, chat: CHAT_PREFERENCE_DEFAULTS });
    expect(configBackupScopes(normalizeParsedConfigBackup({
      domains: {}, exportedAt: '', preferences: { theme: { unknown: true }, chat: { collapseToolsWhileStreaming: true } },
    }))).toEqual([]);
  });

  it('局部存储失败如实返回已恢复/未恢复范围，并能从实际存储重新读取成功项', async () => {
    const chat = useChatPreferencesStore();
    const originalWrite = localStorage.setItem.bind(localStorage);
    vi.spyOn(localStorage, 'setItem').mockImplementation((key, value) => {
      if (key === 'vcp-message-haptics-enabled') throw new Error('storage full');
      originalWrite(key, value);
    });
    const applySettings = vi.fn(async () => ({ missingGroups: false, missingAgents: false }));
    const result = await applyConfigBackup({
      domains: { conversation: { topicSummaryModel: 'new-model' } }, exportedAt: '',
      preferences: { chat: { presentationMode: 'immersive', messageHapticsEnabled: false, toolPresentation: 'grouped', toolExpansion: 'all' } },
    }, applySettings);
    expect(result.applied).toContain('对话辅助');
    expect(result.applied).toContain('聊天偏好 · 消息呈现');
    expect(result.applied).toContain('聊天偏好 · 工具显示样式');
    expect(result.applied).toContain('聊天偏好 · 工具默认展开');
    expect(result.failed).toEqual([{ scope: '聊天偏好 · 消息震动', message: expect.stringContaining('storage full') }]);
    expect(chat.messageHapticsEnabled).toBe(true);
    chat.$dispose();
    setActivePinia(createPinia());
    const reopened = useChatPreferencesStore();
    expect(reopened.presentationMode).toBe('immersive');
    expect(reopened.messageHapticsEnabled).toBe(true);
    expect(reopened.toolPresentation).toBe('grouped');
    expect(reopened.toolExpansion).toBe('all');
    expect(reopened.smoothStreamingEnabled).toBe(false);
  });

  it('数据库写入失败不会伪报连接已恢复，也不阻止独立聊天偏好生效', async () => {
    const result = await applyConfigBackup({
      domains: { server: { apiKey: 'new-key' }, voice: { asr: { stream: false } } }, exportedAt: '', preferences: { chat: { messageHapticsEnabled: false } },
    }, async () => { throw new Error('database unavailable'); });
    expect(result.applied).toEqual(['聊天偏好 · 消息震动']);
    expect(result.failed).toEqual([{ scope: '主服务器连接、语音服务', message: 'Error: database unavailable' }]);
    expect(localStorage.getItem('vcp-message-haptics-enabled')).toBe('false');
  });

  it('导出版本化信封、导航排序与群聊偏好，并排除易失状态和诊断键', () => {
    localStorage.setItem('vcp-developer-mode', 'true');
    localStorage.setItem('vcp_last_update_check', '1761800000000');
    localStorage.setItem('vcp_notification_intro_v1', 'seen');
    localStorage.setItem('guide', JSON.stringify({ completed: ['welcome-guide'] }));
    localStorage.setItem('chatSession', JSON.stringify({ currentSelectedItem: 'agent-001', currentTopicId: 't-1' }));

    const topicStore = useTopicStore();
    topicStore.sortMode = 'updated';
    topicStore.pinnedTopicKeys = [JSON.stringify(['agent', 'agent-001', 'topic-101'])];
    const diaryStore = useDiaryStore();
    diaryStore.hiddenFolders = ['archive'];
    diaryStore.folderOrder = ['work', 'personal'];
    diaryStore.collapsedCategories = ['cluster'];

    const domains: BackupDomains = {
      ...makeDomains(),
      navigation: { agentOrder: ['agent-001', 'agent-002'], groupOrder: ['group-dev'] },
    };
    const groupPreferences = {
      'group-dev': {
        chatMode: 'jev' as const,
        modeSettings: {
          sequential: { speakerOrder: [] },
          jev: {
            navigatorPrompt: '',
            speakerThreshold: 0.4,
            continueThreshold: 0.6,
            stopThreshold: 0.8,
            maxSpeakersPerRound: 2,
            maxAutonomousRounds: 3,
            historyWindow: 12,
            continueDebounceMs: 1200,
            fallbackPolicy: 'stop' as const,
            memberStyles: {},
          },
        },
        enableContextMessageWindow: false,
        contextMessageWindowSize: 60,
      },
    };
    const payload = buildBackupPayload(domains, captureBackupPreferences(), new Date('2026-10-31T08:30:00.000Z'), groupPreferences);

    expect(payload.app).toBe('vcp-mobile');
    expect(payload.kind).toBe(CONFIG_BACKUP_KIND);
    expect(payload.version).toBe(2);
    expect(payload.exportedAt).toBe('2026-10-31T08:30:00.000Z');
    expect(payload.domains.navigation).toEqual({ agentOrder: ['agent-001', 'agent-002'], groupOrder: ['group-dev'] });
    expect(payload.groupPreferences).toEqual(groupPreferences);
    expect(payload.preferences.topic).toEqual({ sortMode: 'updated', pinnedTopicKeys: topicStore.pinnedTopicKeys });
    expect(payload.preferences.diary).toEqual({ hiddenFolders: ['archive'], folderOrder: ['work', 'personal'], collapsedCategories: ['cluster'] });

    const serialized = JSON.stringify(payload);
    for (const excluded of ['vcp-developer-mode', '1761800000000', 'welcome-guide', 'currentSelectedItem', 'vcp_notification_intro_v1']) {
      expect(serialized).not.toContain(excluded);
    }
  });

  it('恢复话题排序偏好并如实汇报复刻音频与缺失群聊跳过提示', async () => {
    const store = useTopicStore();
    const older: Topic = {
      id: 'older', name: 'Older', ownerId: 'agent-alpha', ownerType: 'agent',
      createdAt: 1, updatedAt: 3, locked: false, unread: false, unreadCount: 0, msgCount: 0,
    };
    const newer: Topic = { ...older, id: 'newer', name: 'Newer', createdAt: 2, updatedAt: 2 };
    store.topics = [newer, older];

    const applySettings = vi.fn(async (_changes, groupPrefs) => ({
      missingGroups: Object.keys(groupPrefs).includes('group-dev'),
      missingAgents: false,
    }));
    const result = await applyConfigBackup({
      domains: {
        server: { url: 'https://chat.vcp.internal' },
        voice: { tts: { mode: 'clone' as const, cloneSampleId: 'sample-id' } },
      },
      groupPreferences: { 'group-dev': { chatMode: 'jev', modeSettings: {} } },
      preferences: { topic: { sortMode: 'updated' } },
      exportedAt: '',
    }, applySettings);
    expect(result.failed).toEqual([]);
    expect(store.topicSections.regular.map(topic => topic.id)).toEqual(['older', 'newer']);
    expect(result.skipped).toEqual(expect.arrayContaining([
      expect.stringContaining('参考音频不包含在配置备份中'),
      '部分群聊尚未同步到本机，请先同步，再次导入',
    ]));
  });
});
