<script setup lang="ts">
import { computed, onBeforeUnmount, reactive, ref, shallowRef, watch } from 'vue';
import SettingsSection from '../../../components/settings/SettingsSection.vue';
import SettingsRow from '../../../components/settings/SettingsRow.vue';
import SettingsSwitch from '../../../components/settings/SettingsSwitch.vue';
import { useNotificationStore } from '../../../core/stores/notification';
import { useOverlayStore } from '../../../core/stores/overlay';
import { useSettingsStore } from '../../../core/stores/settings';
import type { PdfProcessingMode } from '../../../core/config/generated/config';
import type { ContextMenuConfig, OverlayActionItem } from '../../../core/types/overlay';
import {
  CHAT_PRESENTATION_OPTIONS,
  TOOL_EXPANSION_OPTIONS,
  TOOL_PRESENTATION_OPTIONS,
  type ChatPresentationMode,
  type ToolExpansionMode,
  type ToolPresentationStyle,
} from '../preferences/model';
import { useChatPreferencesStore } from '../preferences/store';

const props = withDefaults(defineProps<{ active?: boolean }>(), { active: true });
const preferences = useChatPreferencesStore();
const notifications = useNotificationStore();
const overlay = useOverlayStore();
const settingsStore = useSettingsStore();
const menu = shallowRef<ContextMenuConfig | null>(null);
const pdfSaving = ref(false);
const errors = reactive({
  presentation: '',
  toolPresentation: '',
  toolExpansion: '',
  pdfProcessing: '',
  smoothStreaming: '',
  haptics: '',
});

const PDF_PROCESSING_OPTIONS: ReadonlyArray<{
  value: PdfProcessingMode;
  title: string;
  label: string;
  description: string;
}> = [
  {
    value: 'smart',
    title: '智能识别',
    label: 'SMART',
    description: '纯文本页提取 Markdown，扫描页与图表页自动渲染页面图像（推荐）。',
  },
  {
    value: 'text_only',
    title: '仅文本',
    label: 'TEXT',
    description: '仅提取 PDF 文本与表格，不渲染页面图像，最省流量与 Token。',
  },
  {
    value: 'all_images',
    title: '全图片',
    label: 'IMAGE',
    description: '将所有非空白页渲染为图像发送，保留完整版式与视觉细节。',
  },
];

const currentPdfMode = computed<PdfProcessingMode>(
  () => settingsStore.settings?.conversation.pdfProcessingMode ?? 'smart',
);

const currentToolPresentation = computed(
  () => TOOL_PRESENTATION_OPTIONS.find((option) => option.value === preferences.toolPresentation) ?? TOOL_PRESENTATION_OPTIONS[0],
);
const currentToolExpansion = computed(
  () => TOOL_EXPANSION_OPTIONS.find((option) => option.value === preferences.toolExpansion) ?? TOOL_EXPANSION_OPTIONS[0],
);
const toolSettingRows = computed(() => [
  {
    testId: 'tool-presentation-row',
    title: '显示样式',
    value: currentToolPresentation.value.title,
    description: currentToolPresentation.value.description,
    onClick: () => openOptionSheet('工具显示样式', TOOL_PRESENTATION_OPTIONS, preferences.toolPresentation, selectToolPresentation),
  },
  {
    testId: 'tool-expansion-row',
    title: '默认展开',
    value: currentToolExpansion.value.title,
    description: currentToolExpansion.value.description,
    onClick: () => openOptionSheet('工具默认展开', TOOL_EXPANSION_OPTIONS, preferences.toolExpansion, selectToolExpansion),
  },
]);

const closeMenu = () => {
  if (menu.value && overlay.contextMenuConfig === menu.value) {
    overlay.closeContextMenu();
  }
  menu.value = null;
};

watch(() => props.active, (active) => {
  if (!active) {
    closeMenu();
    return;
  }
  if (!settingsStore.snapshot && !settingsStore.loading) {
    void settingsStore.fetchSettings().catch(() => {});
  }
}, { flush: 'sync', immediate: true });
onBeforeUnmount(closeMenu);

function reportResult(key: keyof typeof errors, title: string, result: { ok: boolean; error?: string }) {
  errors[key] = result.ok ? '' : result.error || '设置保存失败，请重试';
  if (!result.ok) {
    notifications.addNotification({
      id: `chat-preference-${key}-save-failed`, type: 'error', title,
      message: errors[key], toastOnly: true,
    });
  }
}

function selectPresentationMode(mode: ChatPresentationMode) {
  if (!props.active) return;
  reportResult('presentation', '消息呈现切换失败', preferences.setPresentationMode(mode));
}
function selectToolPresentation(style: ToolPresentationStyle) {
  if (!props.active) return;
  reportResult('toolPresentation', '工具显示样式切换失败', preferences.setToolPresentation(style));
}
function selectToolExpansion(mode: ToolExpansionMode) {
  if (!props.active) return;
  reportResult('toolExpansion', '工具默认展开切换失败', preferences.setToolExpansion(mode));
}
function openOptionSheet<T extends string>(
  title: string,
  options: readonly { value: T; title: string }[],
  current: T,
  apply: (value: T) => void,
) {
  if (!props.active) return;
  const actions: OverlayActionItem[] = options.map((option) => ({
    id: option.value,
    label: option.title,
    selected: option.value === current,
    handler: () => {
      if (props.active && overlay.contextMenuConfig?.actions === actions) {
        apply(option.value);
      }
    },
  }));
  overlay.openContextMenu(actions, title);
  menu.value = overlay.contextMenuConfig;
}
function updateSmoothStreaming(enabled: boolean) {
  if (!props.active) return;
  reportResult('smoothStreaming', '流式平滑动效设置失败', preferences.setSmoothStreamingEnabled(enabled));
}
function updateHaptics(enabled: boolean) {
  if (!props.active) return;
  reportResult('haptics', '消息震动设置失败', preferences.setMessageHapticsEnabled(enabled));
}
async function selectPdfProcessingMode(mode: PdfProcessingMode) {
  if (!props.active || pdfSaving.value || (settingsStore.snapshot !== null && currentPdfMode.value === mode)) return;
  pdfSaving.value = true;
  try {
    if (!settingsStore.snapshot) {
      await settingsStore.fetchSettings();
    }
    await settingsStore.updateFields({ 'conversation.pdfProcessingMode': mode });
    errors.pdfProcessing = '';
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    reportResult('pdfProcessing', 'PDF 解析模式切换失败', { ok: false, error: message });
  } finally {
    pdfSaving.value = false;
  }
}
</script>

<template>
  <div class="flex flex-col gap-6" data-testid="chat-preferences-page">
    <SettingsSection title="消息呈现与内容宽度" title-id="presentation-title"
      description="点选后立即生效；聊天页长按深浅按钮也可快速切换。"
      aria-labelledby="presentation-title" data-testid="presentation-settings">
      <div role="radiogroup" aria-labelledby="presentation-title">
        <button v-for="option in CHAT_PRESENTATION_OPTIONS" :key="option.value" type="button"
          class="presentation-option" :class="{ 'is-selected': preferences.presentationMode === option.value }"
          role="radio" :aria-checked="preferences.presentationMode === option.value" :disabled="!active"
          :data-presentation-value="option.value" @click="selectPresentationMode(option.value)">
          <span class="presentation-accent" aria-hidden="true"></span>
          <span class="presentation-copy"><strong>{{ option.title }}</strong><small>{{ option.description }}</small></span>
          <span class="shrink-0 font-mono text-xs opacity-60">{{ option.label }}</span>
          <svg v-if="preferences.presentationMode === option.value" class="shrink-0 text-[var(--highlight-text)]" width="16" height="16"
            viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"
            stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="20 6 9 17 4 12" /></svg>
        </button>
      </div>
      <template v-if="errors.presentation" #footer>
        <p class="preference-error" role="alert">{{ errors.presentation }}</p>
      </template>
    </SettingsSection>

    <SettingsSection title="工具调用" title-id="tool-settings-title"
      description="配置工具请求与结果的展示形式及默认展开规则。"
      aria-labelledby="tool-settings-title" data-testid="tool-settings">
      <div class="divide-y divide-[var(--vcp-border-subtle)]">
        <SettingsRow
          v-for="row in toolSettingRows"
          :key="row.testId"
          :data-testid="row.testId"
          :title="row.title"
          :description="row.description"
          :value="row.value"
          clickable
          :disabled="!active"
          @click="row.onClick"
        />
      </div>
      <template v-if="errors.toolPresentation || errors.toolExpansion" #footer>
        <p v-if="errors.toolPresentation" class="preference-error" role="alert">{{ errors.toolPresentation }}</p>
        <p v-if="errors.toolExpansion" class="preference-error" role="alert">{{ errors.toolExpansion }}</p>
      </template>
    </SettingsSection>

    <SettingsSection title="PDF 文档解析" title-id="pdf-processing-title"
      description="控制发送 PDF 附件时文本提取与页面视觉渲染策略。"
      aria-labelledby="pdf-processing-title" data-testid="pdf-processing-settings">
      <div role="radiogroup" aria-labelledby="pdf-processing-title">
        <button v-for="option in PDF_PROCESSING_OPTIONS" :key="option.value" type="button"
          class="presentation-option" :class="{ 'is-selected': currentPdfMode === option.value }"
          role="radio" :aria-checked="currentPdfMode === option.value" :disabled="!active || pdfSaving"
          :data-pdf-mode-value="option.value" @click="selectPdfProcessingMode(option.value)">
          <span class="presentation-accent" aria-hidden="true"></span>
          <span class="presentation-copy"><strong>{{ option.title }}</strong><small>{{ option.description }}</small></span>
          <span class="shrink-0 font-mono text-xs opacity-60">{{ option.label }}</span>
          <svg v-if="currentPdfMode === option.value" class="shrink-0 text-[var(--highlight-text)]" width="16" height="16"
            viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5"
            stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="20 6 9 17 4 12" /></svg>
        </button>
      </div>
      <template v-if="errors.pdfProcessing" #footer>
        <p class="preference-error" role="alert">{{ errors.pdfProcessing }}</p>
      </template>
    </SettingsSection>

    <SettingsSection title="生成与流式" title-id="streaming-title" aria-labelledby="streaming-title">
      <SettingsRow title="流式平滑动效" description="让实时生成的文字柔和淡入，减少跳字感；系统减弱动态效果时自动停用。">
        <template #action>
          <SettingsSwitch data-testid="smooth-streaming-switch" aria-label="流式平滑动效" :disabled="!active"
            :model-value="preferences.smoothStreamingEnabled" @update:model-value="updateSmoothStreaming" />
        </template>
      </SettingsRow>
      <template v-if="errors.smoothStreaming" #footer>
        <p class="preference-error" role="alert">{{ errors.smoothStreaming }}</p>
      </template>
    </SettingsSection>

    <SettingsSection title="触感与反馈" title-id="feedback-title" aria-labelledby="feedback-title">
      <SettingsRow title="消息震动" description="发送消息与回复结束时，使用设备支持的轻微震动反馈。">
        <template #action>
          <SettingsSwitch data-testid="message-haptics-switch" aria-label="消息震动" :disabled="!active"
            :model-value="preferences.messageHapticsEnabled" @update:model-value="updateHaptics" />
        </template>
      </SettingsRow>
      <template v-if="errors.haptics" #footer>
        <p class="preference-error" role="alert">{{ errors.haptics }}</p>
      </template>
    </SettingsSection>
  </div>
</template>

<style scoped>
.presentation-option { position: relative; display: flex; align-items: center; gap: 0.75rem; width: 100%; min-height: 4rem; padding: 0.7rem 0.75rem; color: var(--primary-text); background: transparent; border: 0; text-align: left; }
.presentation-option + .presentation-option { border-top: 1px solid var(--vcp-border-subtle); }
.presentation-option.is-selected { background-color: var(--vcp-highlight-bg-10); }
.presentation-accent { position: absolute; top: 0.5rem; bottom: 0.5rem; left: 0; width: 2px; }
.is-selected .presentation-accent { background-color: var(--highlight-text); }
.presentation-copy { display: flex; flex: 1 1 auto; flex-direction: column; min-width: 0; }
.presentation-copy strong { font-size: 0.8125rem; }
.presentation-copy small { margin-top: 0.18rem; color: var(--secondary-text); font-size: 0.6875rem; line-height: 1.4; }
.preference-error { margin: 0; color: var(--vcp-error-text, #ef4444); font-size: 0.75rem; }
</style>
