<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { Check, Download, FileCode2, FileText, Globe, Loader2, Share2 } from '@lucide/vue';
import VcpSheet from '../../components/ui/VcpSheet.vue';
import SettingsSwitch from '../../components/settings/SettingsSwitch.vue';
import { useNotificationStore } from '../../core/stores/notification';
import { isIOS } from '../../core/utils/platform';
import type { Topic } from '../../core/stores/topicListManager';

export type TopicExportFormat = 'clean_markdown' | 'raw_markdown' | 'html';
export type TopicExportTarget = 'save' | 'share';

export interface ExportTopicResult {
  target: TopicExportTarget;
  outcome: string;
  fileName: string;
  uri?: string;
  messageCount: number;
}

interface FormatOption {
  id: TopicExportFormat;
  label: string;
  ext: string;
  description: string;
  icon: typeof FileText;
}

const FORMAT_OPTIONS: FormatOption[] = [
  {
    id: 'clean_markdown',
    label: '清洗后 Markdown',
    ext: '.md',
    description: '清洗富媒体 HTML 与样式噪音，保留 VCP 协议标记',
    icon: FileText,
  },
  {
    id: 'raw_markdown',
    label: 'Markdown 原文',
    ext: '.md',
    description: '完整保留原始输出与标记，不做任何清洗',
    icon: FileCode2,
  },
  {
    id: 'html',
    label: '独立网页',
    ext: '.html',
    description: '保留富媒体交互气泡、代码高亮与按需公式图表',
    icon: Globe,
  },
];

const props = defineProps<{
  modelValue: boolean;
  topic: Topic | null;
}>();

const emit = defineEmits<{
  (e: 'update:modelValue', value: boolean): void;
}>();

const notificationStore = useNotificationStore();

const format = ref<TopicExportFormat>('clean_markdown');
const includeThoughts = ref(true);
const includeTools = ref(true);
const includeDiaryAndMeta = ref(true);
const busyTarget = ref<TopicExportTarget | null>(null);

watch(
  () => props.modelValue,
  (open) => {
    if (open) {
      busyTarget.value = null;
    }
  },
);

const isRawMode = computed(() => format.value === 'raw_markdown');
const isBusy = computed(() => busyTarget.value !== null);
const saveButtonLabel = computed(() => (isIOS ? '存储到文件' : '保存到下载'));

const subtitle = computed(() => {
  if (!props.topic) return '';
  const parts = [props.topic.name];
  if (props.topic.msgCount !== undefined) {
    parts.push(`${props.topic.msgCount} 条`);
  }
  parts.push(props.topic.id);
  return parts.join(' · ');
});

const runExport = async (target: TopicExportTarget) => {
  const topic = props.topic;
  if (!topic || isBusy.value) return;

  busyTarget.value = target;
  try {
    const result = await invoke<ExportTopicResult>('export_topic', {
      request: {
        ownerId: topic.ownerId,
        ownerType: topic.ownerType,
        topicId: topic.id,
        format: format.value,
        target,
        options: {
          includeThoughts: includeThoughts.value,
          includeTools: includeTools.value,
          includeDiaryAndMeta: includeDiaryAndMeta.value,
        },
      },
    });

    if (result.outcome === 'cancelled') {
      return;
    }

    emit('update:modelValue', false);
    notificationStore.addNotification({
      type: 'success',
      title: target === 'save' ? '导出成功' : '已打开分享',
      message: `${result.fileName}（${result.messageCount} 条消息）`,
      toastOnly: target !== 'save',
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    if (message.toLowerCase().includes('cancel')) {
      return;
    }
    notificationStore.addNotification({
      type: 'error',
      title: '导出失败',
      message,
      toastOnly: true,
    });
  } finally {
    busyTarget.value = null;
  }
};
</script>

<template>
  <VcpSheet
    :model-value="modelValue"
    title="导出话题"
    eyebrow="TOPIC EXPORT"
    :subtitle="subtitle"
    :close-disabled="isBusy"
    modal-id-prefix="TopicExportSheet"
    @update:model-value="emit('update:modelValue', $event)"
  >
    <div class="space-y-4 py-1">
      <section aria-labelledby="topic-export-format-heading">
        <div class="flex items-center justify-between px-2 pb-1.5">
          <h3
            id="topic-export-format-heading"
            class="font-mono text-[10px] font-bold uppercase tracking-[0.14em] text-[var(--secondary-text)]"
          >
            Format
          </h3>
        </div>

        <div
          role="radiogroup"
          aria-labelledby="topic-export-format-heading"
          class="divide-y divide-black/6 dark:divide-white/8 border-y border-black/8 dark:border-white/8"
        >
          <button
            v-for="item in FORMAT_OPTIONS"
            :key="item.id"
            type="button"
            role="radio"
            :aria-checked="format === item.id"
            :data-format-id="item.id"
            :disabled="isBusy"
            class="relative w-full text-left px-3 py-2.5 flex items-center gap-3 transition-colors"
            :class="[
              format === item.id
                ? 'bg-[var(--vcp-highlight-bg-10)]'
                : 'hover:bg-black/4 dark:hover:bg-white/4',
              isBusy ? 'opacity-60 cursor-not-allowed' : '',
            ]"
            @click="format = item.id"
          >
            <span
              v-if="format === item.id"
              class="absolute left-0 top-1.5 bottom-1.5 w-[2px] rounded-r bg-[var(--highlight-text)]"
              aria-hidden="true"
            />
            <component
              :is="item.icon"
              :size="17"
              class="shrink-0"
              :class="format === item.id ? 'text-[var(--highlight-text)]' : 'opacity-65'"
            />
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <span class="text-[13px] font-semibold text-[var(--primary-text)]">{{ item.label }}</span>
                <span
                  class="font-mono text-[10px] px-1.5 py-0.5 rounded bg-black/5 dark:bg-white/10 text-[var(--secondary-text)]"
                >
                  {{ item.ext }}
                </span>
              </div>
              <p class="text-[11px] text-[var(--secondary-text)] mt-0.5 leading-snug">
                {{ item.description }}
              </p>
            </div>
            <Check
              v-if="format === item.id"
              :size="16"
              class="shrink-0 text-[var(--highlight-text)]"
              aria-hidden="true"
            />
          </button>
        </div>
      </section>

      <section
        aria-labelledby="topic-export-content-heading"
        :data-raw-disabled="String(isRawMode)"
        class="transition-opacity"
        :class="isRawMode ? 'opacity-45' : ''"
      >
        <div class="flex items-center justify-between px-2 pb-1.5 gap-2">
          <h3
            id="topic-export-content-heading"
            class="font-mono text-[10px] font-bold uppercase tracking-[0.14em] text-[var(--secondary-text)]"
          >
            Content
          </h3>
          <span
            v-if="isRawMode"
            class="font-mono text-[10px] text-[var(--secondary-text)]"
          >
            原文模式全保留
          </span>
        </div>

        <div class="divide-y divide-black/6 dark:divide-white/8 border-y border-black/8 dark:border-white/8">
          <div class="min-h-11 px-3 py-1.5 flex items-center justify-between gap-3">
            <div class="min-w-0">
              <div class="text-[13px] font-semibold">包含思考链</div>
              <div class="font-mono text-[10px] text-[var(--secondary-text)] truncate">
                [--- VCP元思考链 ---] / &lt;think&gt;
              </div>
            </div>
            <SettingsSwitch
              v-model="includeThoughts"
              :disabled="isRawMode || isBusy"
              aria-label="包含思考链"
            />
          </div>

          <div class="min-h-11 px-3 py-1.5 flex items-center justify-between gap-3">
            <div class="min-w-0">
              <div class="text-[13px] font-semibold">包含工具调用与结果</div>
              <div class="font-mono text-[10px] text-[var(--secondary-text)] truncate">
                TOOL_REQUEST / 调用结果 / 摘要
              </div>
            </div>
            <SettingsSwitch
              v-model="includeTools"
              :disabled="isRawMode || isBusy"
              aria-label="包含工具调用与结果"
            />
          </div>

          <div class="min-h-11 px-3 py-1.5 flex items-center justify-between gap-3">
            <div class="min-w-0">
              <div class="text-[13px] font-semibold">包含日记与语音指导</div>
              <div class="font-mono text-[10px] text-[var(--secondary-text)] truncate">
                DailyNote / &lt;voice_guidance&gt;
              </div>
            </div>
            <SettingsSwitch
              v-model="includeDiaryAndMeta"
              :disabled="isRawMode || isBusy"
              aria-label="包含日记与语音指导"
            />
          </div>
        </div>
      </section>
    </div>

    <template #footer>
      <div class="grid grid-cols-2 gap-2.5">
        <button
          type="button"
          data-export-target="save"
          :disabled="!topic || isBusy"
          class="min-h-11 px-3 rounded-xl border border-black/10 dark:border-white/15 bg-black/5 dark:bg-white/8 text-[13px] font-bold flex items-center justify-center gap-2 transition-opacity active:opacity-70 disabled:opacity-40 disabled:cursor-not-allowed"
          @click="runExport('save')"
        >
          <Loader2 v-if="busyTarget === 'save'" :size="16" class="animate-spin shrink-0" />
          <Download v-else :size="16" class="shrink-0" />
          <span>{{ busyTarget === 'save' ? '导出中...' : saveButtonLabel }}</span>
        </button>

        <button
          type="button"
          data-export-target="share"
          :disabled="!topic || isBusy"
          class="min-h-11 px-3 rounded-xl border border-[var(--highlight-text)] bg-[var(--vcp-highlight-bg-10)] text-[var(--highlight-text)] text-[13px] font-bold flex items-center justify-center gap-2 transition-opacity active:opacity-70 disabled:opacity-40 disabled:cursor-not-allowed"
          @click="runExport('share')"
        >
          <Loader2 v-if="busyTarget === 'share'" :size="16" class="animate-spin shrink-0" />
          <Share2 v-else :size="16" class="shrink-0" />
          <span>{{ busyTarget === 'share' ? '导出中...' : '分享文件' }}</span>
        </button>
      </div>
    </template>
  </VcpSheet>
</template>
