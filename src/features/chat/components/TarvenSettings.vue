<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { ChevronLeft, Minus, Plus, RotateCcw, Trash2 } from '@lucide/vue';
import {
  isOfficialPresetRule,
  useTarvenStore,
  type TarvenRule,
  type TarvenRuleType,
} from '../../../core/stores/tarvenStore';
import { useOverlayStore } from '../../../core/stores/overlay';
import SlidePage from '../../../components/ui/SlidePage.vue';
import SettingsSwitch from '../../../components/settings/SettingsSwitch.vue';

const props = withDefaults(
  defineProps<{
    isOpen?: boolean;
    ruleId?: string;
    zIndex?: number;
  }>(),
  {
    isOpen: false,
    ruleId: '',
    zIndex: 50,
  },
);

const emit = defineEmits<{
  close: [];
}>();

const tarvenStore = useTarvenStore();
const overlayStore = useOverlayStore();

const saving = ref(false);
const resetting = ref(false);
const editingRule = ref<Partial<TarvenRule>>({});
const loadedSnapshotJson = ref('');

const RULE_TYPE_OPTIONS: ReadonlyArray<{ value: TarvenRuleType; label: string }> = [
  { value: 'system_suffix', label: '系统提示词' },
  { value: 'user_suffix', label: '用户消息' },
  { value: 'context_inject', label: '上下文' },
];

const SCOPE_OPTIONS: ReadonlyArray<{ value: 'global' | 'agent' | 'group'; label: string }> = [
  { value: 'global', label: '全局' },
  { value: 'agent', label: '仅单聊' },
  { value: 'group', label: '仅群聊' },
];

const POSITION_OPTIONS: ReadonlyArray<{ value: 'prepend' | 'append'; label: string }> = [
  { value: 'prepend', label: '前置' },
  { value: 'append', label: '后置' },
];

const ROLE_OPTIONS: ReadonlyArray<{ value: 'user' | 'assistant'; label: string }> = [
  { value: 'user', label: '用户' },
  { value: 'assistant', label: '助手' },
];

const isEditingExisting = computed(() => Boolean(editingRule.value.id));

const isEditingOfficialPreset = computed(
  () =>
    Boolean(editingRule.value.id)
    && isOfficialPresetRule({
      source: editingRule.value.source,
      isOfficial: editingRule.value.isOfficial,
    }),
);

const snapshotDefinition = (rule: Partial<TarvenRule>) =>
  JSON.stringify({
    name: rule.name?.trim() || '',
    ruleType: rule.ruleType || 'system_suffix',
    content: rule.content || '',
    scope: rule.scope || 'global',
    wrap: rule.wrap === true,
    role: rule.ruleType === 'context_inject' ? (rule.role || 'user') : null,
    depth: rule.ruleType === 'context_inject' ? (rule.depth ?? 0) : null,
    position: rule.ruleType === 'context_inject' ? null : (rule.position || 'append'),
  });

const canResetOfficialPreset = computed(
  () =>
    isEditingOfficialPreset.value
    && !saving.value
    && !resetting.value
    && (Boolean(editingRule.value.isCustomized)
      || snapshotDefinition(editingRule.value) !== loadedSnapshotJson.value),
);

const canSaveRule = computed(
  () =>
    !saving.value
    && Boolean(editingRule.value.name?.trim())
    && Boolean(editingRule.value.ruleType)
    && Boolean(editingRule.value.content?.trim()),
);

const editingWrapModel = computed({
  get: () => editingRule.value.wrap === true,
  set: (val: boolean) => {
    editingRule.value.wrap = val;
  },
});

const currentDepth = computed(() => {
  const raw = editingRule.value.depth ?? 0;
  return Number.isFinite(raw) ? Math.max(0, Math.min(20, Math.trunc(raw))) : 0;
});

const contentCharCount = computed(() => editingRule.value.content?.length ?? 0);

const stepDepth = (delta: number) => {
  editingRule.value.depth = Math.max(0, Math.min(20, currentDepth.value + delta));
};

const createBlankDraft = (): Partial<TarvenRule> => ({
  name: '',
  ruleType: 'system_suffix',
  content: '',
  isEnabled: false,
  scope: 'global',
  wrap: false,
  role: 'user',
  depth: 0,
  position: 'append',
  sortOrder: tarvenStore.rules.filter((r) => !isOfficialPresetRule(r)).length,
  source: 'user',
  isOfficial: false,
  isCustomized: false,
});

const applyTargetToDraft = (target: TarvenRule) => {
  const draft: Partial<TarvenRule> = {
    ...target,
    role: target.role || 'user',
    depth: target.depth ?? 0,
    position: target.position || 'append',
  };
  editingRule.value = draft;
  loadedSnapshotJson.value = snapshotDefinition(draft);
};

const loadDraft = async () => {
  if (!props.ruleId) {
    const blank = createBlankDraft();
    editingRule.value = blank;
    loadedSnapshotJson.value = snapshotDefinition(blank);
    return;
  }

  let target = tarvenStore.rules.find((r) => r.id === props.ruleId);
  if (!target) {
    await tarvenStore.fetchRules();
    target = tarvenStore.rules.find((r) => r.id === props.ruleId);
  }
  if (target) {
    applyTargetToDraft(target);
  } else {
    const blank = createBlankDraft();
    editingRule.value = blank;
    loadedSnapshotJson.value = snapshotDefinition(blank);
  }
};

watch(
  [() => props.isOpen, () => props.ruleId],
  ([open]) => {
    if (open) {
      void loadDraft();
    }
  },
  { immediate: true },
);

const resetEditingOfficialPreset = async () => {
  const id = editingRule.value.id;
  if (!id || !canResetOfficialPreset.value) return;
  resetting.value = true;
  try {
    const fresh = await tarvenStore.resetOfficialPreset(id);
    if (fresh) {
      applyTargetToDraft(fresh);
    }
  } finally {
    resetting.value = false;
  }
};

const handleSave = async () => {
  const {
    id,
    name,
    ruleType,
    content,
    isEnabled,
    scope,
    wrap,
    role,
    position,
    sortOrder,
  } = editingRule.value;
  if (!name?.trim() || !ruleType || !content?.trim() || saving.value) {
    return;
  }

  saving.value = true;
  try {
    const ruleData: TarvenRule = {
      id: id || `rule_${Date.now()}_${Math.random().toString(36).substring(2, 7)}`,
      name: name.trim(),
      ruleType,
      content,
      isEnabled: Boolean(isEnabled),
      scope: scope || 'global',
      wrap: wrap === true,
      role: ruleType === 'context_inject' ? (role || 'user') : null,
      depth: ruleType === 'context_inject' ? currentDepth.value : null,
      position: ruleType === 'context_inject' ? null : (position || 'append'),
      sortOrder: sortOrder ?? tarvenStore.rules.filter((r) => !isOfficialPresetRule(r)).length,
      source: editingRule.value.source || (editingRule.value.isOfficial ? 'official' : 'user'),
      isOfficial: Boolean(editingRule.value.isOfficial),
    };

    await tarvenStore.saveRule(ruleData);
    emit('close');
  } finally {
    saving.value = false;
  }
};

const handleDelete = async () => {
  const id = editingRule.value.id;
  if (!id || isEditingOfficialPreset.value) return;
  const confirmed = await overlayStore.showConfirm({
    title: '删除规则',
    message: `确定要永久删除「${editingRule.value.name || '此规则'}」吗？此操作不可撤销。`,
    isDanger: true,
  });
  if (!confirmed) return;
  await tarvenStore.deleteRule(id);
  emit('close');
};
</script>

<template>
  <SlidePage :is-open="props.isOpen" :z-index="props.zIndex">
    <div class="tarven-editor flex flex-col h-full w-full bg-[var(--primary-bg)] text-[var(--primary-text)] pointer-events-auto select-none">
      <!-- 顶部固定栏：返回 + 标题 + 常驻保存主操作 -->
      <header class="shrink-0 flex items-center justify-between gap-3 px-4 pb-3 pt-[calc(var(--vcp-safe-top,24px)+10px)] border-b border-black/8 dark:border-white/8 bg-[var(--secondary-bg)]">
        <div class="flex items-center gap-1.5 min-w-0">
          <button
            type="button"
            aria-label="返回"
            class="w-9 h-9 -ml-1.5 flex items-center justify-center rounded-lg text-[var(--primary-text)] opacity-80 active:opacity-45 transition-opacity bg-transparent border-0 cursor-pointer shrink-0"
            @click="emit('close')"
          >
            <ChevronLeft :size="20" />
          </button>
          <h1 class="text-[15px] font-bold tracking-tight truncate">
            {{ isEditingExisting ? '编辑规则' : '新建规则' }}
          </h1>
          <span
            v-if="isEditingOfficialPreset"
            class="px-2 py-0.5 rounded-md text-[9.5px] font-bold tracking-wider bg-amber-500/12 text-amber-600 dark:text-amber-400 border border-amber-500/30 shrink-0"
          >
            {{ editingRule.isCustomized ? '官方·已改' : '官方' }}
          </span>
        </div>

        <button
          type="button"
          data-tarven-save-rule
          :disabled="!canSaveRule"
          class="min-h-9 px-4 rounded-full border text-[12.5px] font-bold transition-opacity active:opacity-70 disabled:opacity-35 disabled:cursor-not-allowed cursor-pointer shrink-0"
          :class="canSaveRule
            ? 'border-[var(--highlight-text)] bg-[var(--vcp-highlight-bg-10)] text-[var(--highlight-text)]'
            : 'border-black/10 dark:border-white/15 bg-transparent text-[var(--secondary-text)]'"
          @click="handleSave"
        >
          {{ saving ? '保存中...' : '保存' }}
        </button>
      </header>

      <!-- 主编辑内容区（清爽分组，对齐入口 Sheet 的圆润克制质感） -->
      <div class="flex-1 min-h-0 overflow-y-auto no-rubber-band px-4 py-4 pb-[calc(var(--vcp-safe-bottom,28px)+28px)] space-y-4">
        <!-- 1. 规则名称 -->
        <section class="rounded-2xl bg-[var(--secondary-bg)] border border-black/8 dark:border-white/8 px-4 py-3 space-y-1">
          <label
            for="tarven-rule-name"
            class="block text-[11px] font-bold tracking-wide text-[var(--secondary-text)]"
          >
            规则名称
          </label>
          <input
            id="tarven-rule-name"
            v-model="editingRule.name"
            type="text"
            placeholder="例如：对话语气与输出规范"
            class="w-full bg-transparent border-0 p-0 text-[15px] font-bold text-[var(--primary-text)] placeholder:text-[var(--placeholder-text)] placeholder:font-normal focus:outline-none select-text"
          />
        </section>

        <!-- 2. 注入策略配置（统一单行分段控件 + 深度步进器 + iOS 开关） -->
        <section class="rounded-2xl bg-[var(--secondary-bg)] border border-black/8 dark:border-white/8 divide-y divide-black/6 dark:divide-white/8">
          <!-- 注入类型 -->
          <div class="px-4 py-3.5 space-y-2">
            <span class="block text-[11px] font-bold tracking-wide text-[var(--secondary-text)]">注入位置</span>
            <div class="grid grid-cols-3 gap-1 p-1 rounded-xl bg-black/[0.04] dark:bg-white/[0.06]" role="radiogroup" aria-label="注入位置">
              <button
                v-for="opt in RULE_TYPE_OPTIONS"
                :key="opt.value"
                type="button"
                role="radio"
                :aria-checked="editingRule.ruleType === opt.value"
                class="min-h-9 px-2 rounded-lg text-[12px] transition-all cursor-pointer border-0"
                :class="editingRule.ruleType === opt.value
                  ? 'bg-[var(--secondary-bg)] text-[var(--highlight-text)] font-bold shadow-sm'
                  : 'bg-transparent text-[var(--secondary-text)] font-medium active:opacity-70'"
                @click="editingRule.ruleType = opt.value"
              >
                {{ opt.label }}
              </button>
            </div>
          </div>

          <!-- 作用范围 -->
          <div class="px-4 py-3.5 space-y-2">
            <span class="block text-[11px] font-bold tracking-wide text-[var(--secondary-text)]">生效范围</span>
            <div class="grid grid-cols-3 gap-1 p-1 rounded-xl bg-black/[0.04] dark:bg-white/[0.06]" role="radiogroup" aria-label="生效范围">
              <button
                v-for="opt in SCOPE_OPTIONS"
                :key="opt.value"
                type="button"
                role="radio"
                :aria-checked="editingRule.scope === opt.value"
                class="min-h-9 px-2 rounded-lg text-[12px] transition-all cursor-pointer border-0"
                :class="editingRule.scope === opt.value
                  ? 'bg-[var(--secondary-bg)] text-[var(--highlight-text)] font-bold shadow-sm'
                  : 'bg-transparent text-[var(--secondary-text)] font-medium active:opacity-70'"
                @click="editingRule.scope = opt.value"
              >
                {{ opt.label }}
              </button>
            </div>
          </div>

          <!-- 系统/用户消息：拼接方向 -->
          <div
            v-if="editingRule.ruleType === 'system_suffix' || editingRule.ruleType === 'user_suffix'"
            class="px-4 py-3.5 flex items-center justify-between gap-4"
          >
            <span class="text-[13px] font-semibold text-[var(--primary-text)] shrink-0">拼接方向</span>
            <div class="grid grid-cols-2 gap-1 p-1 rounded-xl bg-black/[0.04] dark:bg-white/[0.06] w-36 shrink-0" role="radiogroup" aria-label="拼接方向">
              <button
                v-for="opt in POSITION_OPTIONS"
                :key="opt.value"
                type="button"
                role="radio"
                :aria-checked="editingRule.position === opt.value"
                class="min-h-8 px-2 rounded-lg text-[12px] transition-all cursor-pointer border-0"
                :class="editingRule.position === opt.value
                  ? 'bg-[var(--secondary-bg)] text-[var(--highlight-text)] font-bold shadow-sm'
                  : 'bg-transparent text-[var(--secondary-text)] font-medium active:opacity-70'"
                @click="editingRule.position = opt.value"
              >
                {{ opt.label }}
              </button>
            </div>
          </div>

          <!-- 上下文注入：角色 + 深度步进器 -->
          <template v-if="editingRule.ruleType === 'context_inject'">
            <div class="px-4 py-3.5 flex items-center justify-between gap-4">
              <span class="text-[13px] font-semibold text-[var(--primary-text)] shrink-0">消息角色</span>
              <div class="grid grid-cols-2 gap-1 p-1 rounded-xl bg-black/[0.04] dark:bg-white/[0.06] w-36 shrink-0" role="radiogroup" aria-label="消息角色">
                <button
                  v-for="opt in ROLE_OPTIONS"
                  :key="opt.value"
                  type="button"
                  role="radio"
                  :aria-checked="editingRule.role === opt.value"
                  class="min-h-8 px-2 rounded-lg text-[12px] transition-all cursor-pointer border-0"
                  :class="editingRule.role === opt.value
                    ? 'bg-[var(--secondary-bg)] text-[var(--highlight-text)] font-bold shadow-sm'
                    : 'bg-transparent text-[var(--secondary-text)] font-medium active:opacity-70'"
                  @click="editingRule.role = opt.value"
                >
                  {{ opt.label }}
                </button>
              </div>
            </div>

            <div class="px-4 py-3.5 flex items-center justify-between gap-3">
              <div class="min-w-0">
                <div class="text-[13px] font-semibold text-[var(--primary-text)]">插入深度</div>
                <p class="text-[11px] text-[var(--secondary-text)] opacity-75 mt-0.5">
                  0 为末尾，N 为倒数第 N+1 条前
                </p>
              </div>
              <div class="flex items-center gap-1 p-1 rounded-xl bg-black/[0.04] dark:bg-white/[0.06] shrink-0">
                <button
                  type="button"
                  aria-label="减小插入深度"
                  :disabled="currentDepth <= 0"
                  class="w-8 h-8 rounded-lg flex items-center justify-center bg-[var(--secondary-bg)] text-[var(--primary-text)] disabled:opacity-30 active:opacity-60 border-0 cursor-pointer"
                  @click="stepDepth(-1)"
                >
                  <Minus :size="14" aria-hidden="true" />
                </button>
                <span class="w-8 text-center font-mono text-[13px] font-bold tabular-nums text-[var(--primary-text)]">
                  {{ currentDepth }}
                </span>
                <button
                  type="button"
                  aria-label="增大插入深度"
                  :disabled="currentDepth >= 20"
                  class="w-8 h-8 rounded-lg flex items-center justify-center bg-[var(--secondary-bg)] text-[var(--primary-text)] disabled:opacity-30 active:opacity-60 border-0 cursor-pointer"
                  @click="stepDepth(1)"
                >
                  <Plus :size="14" aria-hidden="true" />
                </button>
              </div>
            </div>
          </template>

          <!-- 边界隔离标签开关 -->
          <div class="px-4 py-3 flex items-center justify-between gap-3">
            <div class="min-w-0">
              <div class="text-[13px] font-semibold text-[var(--primary-text)]">
                包裹 <code class="font-mono text-[11.5px]">&lt;vcp_injection&gt;</code> 标签
              </div>
              <p class="text-[11px] text-[var(--secondary-text)] opacity-75 mt-0.5">
                默认纯文本拼接；开启后用标签隔离附加指令
              </p>
            </div>
            <SettingsSwitch
              v-model="editingWrapModel"
              active-color="bg-emerald-500"
              class="shrink-0 -mr-1"
            />
          </div>
        </section>

        <!-- 3. 提示词内容 -->
        <section class="rounded-2xl bg-[var(--secondary-bg)] border border-black/8 dark:border-white/8 p-4 space-y-2.5">
          <div class="flex items-center justify-between gap-2">
            <label
              for="tarven-rule-content"
              class="text-[11px] font-bold tracking-wide text-[var(--secondary-text)]"
            >
              提示词内容
            </label>
            <div class="flex items-center gap-2.5 shrink-0">
              <span class="font-mono text-[10.5px] text-[var(--secondary-text)] opacity-55 tabular-nums">
                {{ contentCharCount }} 字符
              </span>
              <button
                v-if="isEditingOfficialPreset"
                type="button"
                :disabled="!canResetOfficialPreset"
                class="px-2 py-1 rounded-lg border border-black/10 dark:border-white/15 bg-transparent text-[11px] font-semibold text-[var(--secondary-text)] inline-flex items-center gap-1 active:opacity-65 disabled:opacity-35 disabled:cursor-not-allowed cursor-pointer"
                @click="resetEditingOfficialPreset"
              >
                <RotateCcw :size="11" aria-hidden="true" />
                <span>{{ resetting ? '恢复中...' : '恢复默认' }}</span>
              </button>
            </div>
          </div>

          <textarea
            id="tarven-rule-content"
            v-model="editingRule.content"
            rows="9"
            placeholder="输入需要注入的提示词内容..."
            class="w-full rounded-xl bg-black/[0.03] dark:bg-white/[0.04] border border-black/8 dark:border-white/8 focus:border-[var(--highlight-text)] focus:outline-none px-3.5 py-3 text-[13px] font-mono leading-relaxed text-[var(--primary-text)] placeholder:text-[var(--placeholder-text)] placeholder:font-sans resize-y select-text"
          />
        </section>

        <!-- 4. 删除规则（仅编辑已有自定义规则时显示） -->
        <section v-if="isEditingExisting && !isEditingOfficialPreset" class="pt-1">
          <button
            type="button"
            class="w-full min-h-12 rounded-2xl border border-red-500/20 bg-red-500/[0.05] text-red-500 dark:text-red-400 text-[13.5px] font-bold flex items-center justify-center gap-1.5 active:opacity-70 transition-opacity cursor-pointer"
            @click="handleDelete"
          >
            <Trash2 :size="15" aria-hidden="true" />
            <span>删除此规则</span>
          </button>
        </section>
      </div>
    </div>
  </SlidePage>
</template>
