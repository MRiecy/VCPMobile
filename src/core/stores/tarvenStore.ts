import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import { invoke } from '@tauri-apps/api/core';

// 注入规则的完整数据结构，与后端 Rust TarvenRule 严格契合
export type TarvenRuleType = 'system_suffix' | 'user_suffix' | 'context_inject';

export interface TarvenRule {
  id: string;
  name: string;
  ruleType: TarvenRuleType;
  isEnabled: boolean;
  content: string;
  scope: 'global' | 'agent' | 'group';
  wrap: boolean;

  // context_inject 专用
  role: 'user' | 'assistant' | null;
  depth: number | null;

  // system_suffix / user_suffix 专用
  position: 'prepend' | 'append' | null;

  sortOrder: number;

  // 官方预设元数据（由后端派生，前端亦可按已知官方 ID 识别）
  isOfficial?: boolean;
}

export const OFFICIAL_SYSTEM_META_ID = 'system_meta_injection';

export const OFFICIAL_SYSTEM_META_DEFAULT: Omit<TarvenRule, 'sortOrder'> = {
  id: OFFICIAL_SYSTEM_META_ID,
  name: '系统环境元数据注入',
  ruleType: 'system_suffix',
  isEnabled: true,
  content:
    '<system_metadata>\n- 运行环境: VCPMobile v{{AppVersion}} ({{PlatformName}})\n- 当前话题创建于: {{TopicCreatedAt}}\n</system_metadata>',
  scope: 'global',
  wrap: false,
  role: null,
  depth: null,
  position: 'append',
  isOfficial: true,
};

const OFFICIAL_PRESET_DEFAULTS: Record<string, Omit<TarvenRule, 'sortOrder'>> = {
  [OFFICIAL_SYSTEM_META_ID]: OFFICIAL_SYSTEM_META_DEFAULT,
};

export function isOfficialPresetRule(
  rule: Pick<TarvenRule, 'id' | 'isOfficial'>,
): boolean {
  return Boolean(rule.isOfficial) || Object.prototype.hasOwnProperty.call(OFFICIAL_PRESET_DEFAULTS, rule.id);
}

export function getOfficialPresetDefault(id: string): Omit<TarvenRule, 'sortOrder'> | null {
  const preset = OFFICIAL_PRESET_DEFAULTS[id];
  return preset ? { ...preset } : null;
}

export interface TarvenPreviewMessage {
  role: string;
  content: string;
  __tavernInjected?: boolean;
  [key: string]: unknown;
}

export const useTarvenStore = defineStore('tarven', () => {
  const rules = ref<TarvenRule[]>([]);
  const isSelectorOpen = ref(false);
  const customRules = computed(() => rules.value.filter((rule) => !isOfficialPresetRule(rule)));
  const hasActiveCustomRules = computed(() => customRules.value.some((rule) => rule.isEnabled));

  // 1. 从 SQLite 获取所有规则
  const fetchRules = async () => {
    try {
      const res = await invoke<TarvenRule[]>('get_tarven_rules');
      rules.value = Array.isArray(res) ? res : [];
    } catch (e) {
      console.error('Failed to get tarven rules:', e);
    }
  };

  // 2. 保存单个规则 (新建或更新)
  const saveRule = async (rule: TarvenRule) => {
    try {
      await invoke('save_tarven_rule', { rule });
      await fetchRules(); // 刷新列表
    } catch (e) {
      console.error('Failed to save tarven rule:', e);
      throw e;
    }
  };

  // 3. 删除单个规则
  const deleteRule = async (id: string) => {
    try {
      await invoke('delete_tarven_rule', { id });
      await fetchRules();
    } catch (e) {
      console.error('Failed to delete tarven rule:', e);
    }
  };

  // 4. 快速切换单条规则的启用状态
  const toggleRule = async (id: string) => {
    const target = rules.value.find(r => r.id === id);
    if (target) {
      try {
        const nextState = !target.isEnabled;
        target.isEnabled = nextState;
        await invoke('toggle_rule_enabled', { id, enabled: nextState });
      } catch (e) {
        console.error('Failed to toggle rule state:', e);
        // 回滚前端状态
        target.isEnabled = !target.isEnabled;
      }
    }
  };

  // 5. 保存拖拽重排后的顺序
  const saveOrder = async (orderedIds: string[]) => {
    try {
      await invoke('reorder_rules', { ruleIds: orderedIds });
      await fetchRules();
    } catch (e) {
      console.error('Failed to save rules reorder:', e);
    }
  };

  // 6. 重置官方预设为默认内容（保留当前排序位置）
  const resetOfficialPreset = async (id: string) => {
    const preset = getOfficialPresetDefault(id);
    if (!preset) return;
    const current = rules.value.find((rule) => rule.id === id);
    await saveRule({
      ...preset,
      sortOrder: current?.sortOrder ?? 0,
    });
  };

  // 7. 调用后端进行 WYSIWYG 规则注入效果预览
  const previewInjection = async (
    previewRules: TarvenRule[],
    mockMessages?: TarvenPreviewMessage[],
  ) => {
    try {
      return await invoke<TarvenPreviewMessage[]>('preview_tarven_injection', {
        rules: previewRules,
        mockMessages
      });
    } catch (e) {
      console.error('Failed to preview tarven injection:', e);
      throw e;
    }
  };

  return {
    rules,
    customRules,
    hasActiveCustomRules,
    isSelectorOpen,
    fetchRules,
    saveRule,
    deleteRule,
    toggleRule,
    saveOrder,
    resetOfficialPreset,
    previewInjection,
  };
});
