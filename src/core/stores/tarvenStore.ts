import { defineStore } from 'pinia';
import { computed, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { useChatSessionStore, type ConversationOwnerType } from './chatSessionStore';

// 注入规则的完整数据结构，与后端 Rust TarvenRule 严格契合
export type TarvenRuleType = 'system_suffix' | 'user_suffix' | 'context_inject';
export type TarvenRuleSource = 'official' | 'user';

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

  // 来源与对象适用态（由后端单一真源派生）
  source?: TarvenRuleSource;
  isOfficial?: boolean;
  isCustomized?: boolean;
  isApplicable?: boolean;
}

export interface ActiveTarvenOwner {
  type: ConversationOwnerType;
  id: string;
  name: string;
}

export function isOfficialPresetRule(
  rule: Pick<TarvenRule, 'source' | 'isOfficial'>,
): boolean {
  return rule.source === 'official' || Boolean(rule.isOfficial);
}

export const useTarvenStore = defineStore('tarven', () => {
  const sessionStore = useChatSessionStore();
  const rules = ref<TarvenRule[]>([]);
  const isSelectorOpen = ref(false);
  let fetchSeq = 0;

  const activeOwner = computed<ActiveTarvenOwner | null>(() => {
    const item = sessionStore.currentSelectedItem;
    if (!item?.id) return null;
    return {
      type: item.type,
      id: item.id,
      name: item.name || item.id,
    };
  });

  const isRuleApplicableToActiveOwner = (rule: Pick<TarvenRule, 'scope' | 'isApplicable'>): boolean => {
    if (!activeOwner.value) return false;
    if (typeof rule.isApplicable === 'boolean') return rule.isApplicable;
    return rule.scope === 'global' || rule.scope === activeOwner.value.type;
  };

  const hasActiveRules = computed(
    () =>
      Boolean(activeOwner.value)
      && rules.value.some((rule) => rule.isEnabled && isRuleApplicableToActiveOwner(rule)),
  );

  // 1. 按当前对话对象获取合并后的全部规则（official + user）
  const fetchRules = async () => {
    const seq = ++fetchSeq;
    const owner = activeOwner.value;
    try {
      const res = await invoke<TarvenRule[]>(
        'get_tarven_rules',
        owner ? { ownerType: owner.type, ownerId: owner.id } : {},
      );
      if (seq !== fetchSeq) return;
      rules.value = Array.isArray(res) ? res : [];
    } catch (e) {
      if (seq !== fetchSeq) return;
      console.error('Failed to get tarven rules:', e);
    }
  };

  watch(
    () => (activeOwner.value ? `${activeOwner.value.type}:${activeOwner.value.id}` : ''),
    () => {
      void fetchRules();
    },
    { immediate: true },
  );

  // 2. 保存单个规则（新建自定义规则或覆写官方预设）
  const saveRule = async (rule: TarvenRule) => {
    try {
      await invoke('save_tarven_rule', { rule });
      await fetchRules();
    } catch (e) {
      console.error('Failed to save tarven rule:', e);
      throw e;
    }
  };

  // 3. 删除单个用户自定义规则
  const deleteRule = async (id: string) => {
    try {
      await invoke('delete_tarven_rule', { id });
      await fetchRules();
    } catch (e) {
      console.error('Failed to delete tarven rule:', e);
    }
  };

  // 4. 切换单条规则对当前对话对象的启用状态
  const toggleRule = async (id: string) => {
    const owner = activeOwner.value;
    const target = rules.value.find((r) => r.id === id);
    if (!owner || !target || !isRuleApplicableToActiveOwner(target)) {
      return;
    }
    const prevState = target.isEnabled;
    const nextState = !prevState;
    target.isEnabled = nextState;
    try {
      await invoke('set_tarven_rule_enabled', {
        ownerType: owner.type,
        ownerId: owner.id,
        ruleId: id,
        enabled: nextState,
      });
    } catch (e) {
      console.error('Failed to toggle owner rule state:', e);
      target.isEnabled = prevState;
    }
  };

  // 5. 保存用户规则排序
  const saveOrder = async (orderedIds: string[]) => {
    try {
      await invoke('reorder_rules', { ruleIds: orderedIds });
      await fetchRules();
    } catch (e) {
      console.error('Failed to save rules reorder:', e);
    }
  };

  // 6. 恢复官方预设为内嵌默认值
  const resetOfficialPreset = async (id: string): Promise<TarvenRule | null> => {
    await invoke('reset_official_tarven_rule', { id });
    await fetchRules();
    return rules.value.find((rule) => rule.id === id) ?? null;
  };

  return {
    rules,
    activeOwner,
    hasActiveRules,
    isSelectorOpen,
    isRuleApplicableToActiveOwner,
    fetchRules,
    saveRule,
    deleteRule,
    toggleRule,
    saveOrder,
    resetOfficialPreset,
  };
});
