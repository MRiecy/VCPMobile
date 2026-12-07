<script setup lang="ts">
import { computed, onUnmounted, ref, useId, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import { useModalHistory } from '../../../core/composables/useModalHistory';
import { useNotificationStore } from '../../../core/stores/notification';
import { isIOS } from '../../../core/utils/platform';
import {
  PLUGIN_STARTER_TEMPLATES,
  type InstalledPluginSummary,
  type PluginSourceFiles,
  type PluginStarterTemplate,
  type UpsertUserPluginRequest,
} from '../types';

const props = defineProps<{
  modelValue: boolean;
  editingPluginName: string | null;
}>();

const emit = defineEmits<{
  'update:modelValue': [value: boolean];
  saved: [summary: InstalledPluginSummary];
}>();

const notificationStore = useNotificationStore();
const { registerModal, unregisterModal } = useModalHistory();
const modalId = `PluginEditorSheet:${useId()}`;
const surfaceRef = ref<HTMLElement | null>(null);

const activeEditorTab = ref<'manifest' | 'script' | 'config'>('manifest');
const selectedTemplateId = ref<PluginStarterTemplate['id']>('js_sync_tool');
const manifestJson = ref('');
const scriptFilename = ref('index.js');
const scriptContent = ref('');
const configValuesJson = ref('{}');
const loadingSources = ref(false);
const saving = ref(false);
const loadError = ref('');

const isEditMode = computed(() => Boolean(props.editingPluginName));

const manifestValidation = computed(() => {
  const trimmed = manifestJson.value.trim();
  if (!trimmed) {
    return { valid: false, message: 'Manifest 不能为空' };
  }
  try {
    const parsed = JSON.parse(trimmed) as Record<string, unknown>;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return { valid: false, message: 'Manifest 必须为 JSON 对象' };
    }
    if (typeof parsed.name !== 'string' || !parsed.name.trim()) {
      return { valid: false, message: '缺少必填字段 name' };
    }
    if (!parsed.entryPoint || typeof parsed.entryPoint !== 'object') {
      return { valid: false, message: '缺少必填字段 entryPoint' };
    }
    return { valid: true, message: `VALID · ${parsed.name.trim()}` };
  } catch (e: unknown) {
    return { valid: false, message: e instanceof Error ? e.message : 'JSON 语法错误' };
  }
});

const configValidation = computed(() => {
  const trimmed = configValuesJson.value.trim();
  if (!trimmed) return { valid: true, parsed: {} as Record<string, unknown> };
  try {
    const parsed = JSON.parse(trimmed);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return { valid: false, parsed: null, message: '配置值必须为 JSON 对象' };
    }
    return { valid: true, parsed: parsed as Record<string, unknown> };
  } catch (e: unknown) {
    return {
      valid: false,
      parsed: null,
      message: e instanceof Error ? e.message : 'JSON 语法错误',
    };
  }
});

const selectedTemplate = computed(
  () =>
    PLUGIN_STARTER_TEMPLATES.find((tpl) => tpl.id === selectedTemplateId.value) ||
    PLUGIN_STARTER_TEMPLATES[0],
);

const canSave = computed(
  () =>
    !loadingSources.value &&
    !saving.value &&
    manifestValidation.value.valid &&
    configValidation.value.valid &&
    Boolean(scriptFilename.value.trim()),
);

const applyTemplate = (tpl: PluginStarterTemplate) => {
  selectedTemplateId.value = tpl.id;
  manifestJson.value = tpl.manifestJson;
  scriptFilename.value = tpl.scriptFilename;
  scriptContent.value = tpl.scriptContent;
  configValuesJson.value = '{}';
  loadError.value = '';
};

const formatManifestJson = () => {
  try {
    const parsed = JSON.parse(manifestJson.value);
    manifestJson.value = JSON.stringify(parsed, null, 2);
  } catch {
    notificationStore.addNotification({
      type: 'warning',
      title: '无法格式化 JSON',
      message: '请先修正 plugin-manifest.json 中的语法错误。',
      toastOnly: true,
    });
  }
};

const loadExistingPlugin = async (name: string) => {
  loadingSources.value = true;
  loadError.value = '';
  try {
    const sources = await invoke<PluginSourceFiles>('read_user_plugin_sources', { name });
    try {
      manifestJson.value = JSON.stringify(JSON.parse(sources.manifestJson), null, 2);
    } catch {
      manifestJson.value = sources.manifestJson;
    }
    scriptFilename.value = sources.scriptFilename || 'index.js';
    scriptContent.value = sources.scriptContent || '';
    configValuesJson.value = JSON.stringify(sources.configValues || {}, null, 2);
  } catch (e: unknown) {
    console.error('[PluginEditorSheet] Failed to read plugin sources:', e);
    loadError.value = `读取插件源码失败：${String(e)}`;
  } finally {
    loadingSources.value = false;
  }
};

const close = () => {
  if (saving.value) return;
  emit('update:modelValue', false);
};

const handleSave = async () => {
  if (!canSave.value || !configValidation.value.parsed) return;
  saving.value = true;
  try {
    const request: UpsertUserPluginRequest = {
      manifestJson: manifestJson.value.trim(),
      scriptFilename: scriptFilename.value.trim(),
      scriptContent: scriptContent.value,
      configValues: configValidation.value.parsed,
    };
    const summary = await invoke<InstalledPluginSummary>('upsert_user_plugin', { request });
    notificationStore.addNotification({
      type: 'success',
      title: isEditMode.value ? '插件已更新' : '插件已安装',
      message: `${summary.displayName || summary.name} (${summary.name}) 已写入本地插件仓。`,
      toastOnly: true,
    });
    emit('saved', summary);
    emit('update:modelValue', false);
  } catch (e: unknown) {
    console.error('[PluginEditorSheet] Failed to save user plugin:', e);
    notificationStore.addNotification({
      type: 'error',
      title: '保存插件失败',
      message: String(e),
      toastOnly: true,
    });
  } finally {
    saving.value = false;
  }
};

watch(
  () => props.modelValue,
  (open) => {
    if (open) {
      activeEditorTab.value = 'manifest';
      registerModal(
        modalId,
        () => {
          if (!saving.value) emit('update:modelValue', false);
        },
        () => surfaceRef.value,
      );
      if (props.editingPluginName) {
        void loadExistingPlugin(props.editingPluginName);
      } else {
        applyTemplate(PLUGIN_STARTER_TEMPLATES[0]);
      }
    } else {
      unregisterModal(modalId);
    }
  },
  { immediate: true },
);

onUnmounted(() => unregisterModal(modalId));
</script>

<template>
  <Teleport to="body">
    <Transition name="sheet-fade">
      <div
        v-if="props.modelValue"
        class="vcp-viewport-surface fixed inset-0 bg-black/55 z-sheet"
        @click="close"
      />
    </Transition>

    <Transition name="sheet-up">
      <div
        v-if="props.modelValue"
        ref="surfaceRef"
        role="dialog"
        aria-modal="true"
        :aria-label="isEditMode ? `编辑插件 ${props.editingPluginName}` : '新建自定义插件'"
        class="vcp-viewport-bottom fixed bottom-0 left-0 right-0 z-sheet max-h-[90vh] flex flex-col bg-[var(--primary-bg)] text-primary-text rounded-t-2xl border-t border-black/10 dark:border-white/10"
        style="
          padding-right: var(--vcp-safe-right, 0px);
          padding-bottom: calc(var(--vcp-safe-bottom, 24px) + 8px);
          padding-left: var(--vcp-safe-left, 0px);
        "
      >
        <!-- Top Header -->
        <div class="px-4 pt-3 pb-2.5 border-b border-black/6 dark:border-white/6 flex items-center justify-between gap-3 shrink-0">
          <div class="flex flex-col min-w-0">
            <div class="flex items-center gap-2 min-w-0">
              <span class="text-sm font-bold tracking-tight truncate">
                {{ isEditMode ? '编辑本地插件' : '新建 VCP 插件' }}
              </span>
              <span
                v-if="isEditMode && props.editingPluginName"
                class="font-mono text-[10px] px-1.5 py-0.5 rounded bg-black/6 dark:bg-white/6 opacity-75 truncate"
              >
                {{ props.editingPluginName }}
              </span>
            </div>
            <span class="text-[10px] font-mono opacity-45 truncate">
              VCPToolBox plugin-manifest.json 同构规范
            </span>
          </div>

          <button
            type="button"
            aria-label="关闭插件编辑器"
            :disabled="saving"
            class="p-1.5 rounded-lg opacity-65 hover:opacity-100 hover:bg-black/5 dark:hover:bg-white/5 transition-colors"
            @click="close"
          >
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5">
              <line x1="18" y1="6" x2="6" y2="18" />
              <line x1="6" y1="6" x2="18" y2="18" />
            </svg>
          </button>
        </div>

        <!-- Starter Templates Bar (Create Mode) -->
        <div
          v-if="!isEditMode"
          class="px-4 py-2.5 border-b border-black/6 dark:border-white/6 space-y-2 shrink-0"
        >
          <div class="flex items-center justify-between">
            <span class="text-[10px] font-bold uppercase tracking-wider opacity-50">脚手架模板 / Starter</span>
            <span class="text-[9px] font-mono opacity-45">{{ selectedTemplate.badge }}</span>
          </div>
          <div class="grid grid-cols-3 gap-1.5">
            <button
              v-for="tpl in PLUGIN_STARTER_TEMPLATES"
              :key="tpl.id"
              type="button"
              :data-plugin-template="tpl.id"
              class="px-2 py-2 rounded-lg border text-left transition-colors flex flex-col gap-0.5 min-w-0"
              :class="
                selectedTemplateId === tpl.id
                  ? 'border-l-2 border-l-blue-500 border-y-blue-500/25 border-r-blue-500/25 bg-blue-500/6'
                  : 'border-black/8 dark:border-white/8 bg-black/2 dark:bg-white/2 opacity-70 hover:opacity-100'
              "
              @click="applyTemplate(tpl)"
            >
              <span class="text-[11px] font-bold truncate">{{ tpl.label }}</span>
              <span class="text-[8.5px] font-mono opacity-55 truncate">{{ tpl.badge }}</span>
            </button>
          </div>
          <p class="text-[10px] opacity-60 leading-relaxed">
            {{ selectedTemplate.summary }}
          </p>
          <p
            v-if="isIOS && selectedTemplate.androidOnly"
            class="border-l-2 border-amber-500 pl-2 text-[10px] text-amber-600 dark:text-amber-400 leading-relaxed"
          >
            此模板依赖 Android PRoot 容器执行 stdio 子进程；在 iOS 客户端可保存配置，但不会在本地运行或向远端发布。
          </p>
        </div>

        <!-- Editor Sub-Tabs -->
        <div class="px-4 py-2 border-b border-black/6 dark:border-white/6 flex items-center justify-between gap-2 shrink-0">
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="px-2.5 py-1 rounded-md text-[11px] font-mono font-bold border transition-colors"
              :class="
                activeEditorTab === 'manifest'
                  ? 'bg-black/6 dark:bg-white/8 border-[var(--highlight-text)]/30 text-[var(--highlight-text)]'
                  : 'border-transparent opacity-60 hover:opacity-90'
              "
              @click="activeEditorTab = 'manifest'"
            >
              manifest.json
            </button>
            <button
              type="button"
              class="px-2.5 py-1 rounded-md text-[11px] font-mono font-bold border transition-colors"
              :class="
                activeEditorTab === 'script'
                  ? 'bg-black/6 dark:bg-white/8 border-[var(--highlight-text)]/30 text-[var(--highlight-text)]'
                  : 'border-transparent opacity-60 hover:opacity-90'
              "
              @click="activeEditorTab = 'script'"
            >
              {{ scriptFilename || 'script' }}
            </button>
            <button
              type="button"
              class="px-2.5 py-1 rounded-md text-[11px] font-mono font-bold border transition-colors"
              :class="
                activeEditorTab === 'config'
                  ? 'bg-black/6 dark:bg-white/8 border-[var(--highlight-text)]/30 text-[var(--highlight-text)]'
                  : 'border-transparent opacity-60 hover:opacity-90'
              "
              @click="activeEditorTab = 'config'"
            >
              configValues
            </button>
          </div>

          <button
            v-if="activeEditorTab === 'manifest'"
            type="button"
            class="px-2 py-1 rounded text-[10px] font-mono opacity-65 hover:opacity-100 border border-black/10 dark:border-white/10"
            @click="formatManifestJson"
          >
            格式化
          </button>
        </div>

        <!-- Body -->
        <div class="flex-1 min-h-0 overflow-y-auto no-rubber-band px-4 py-3 flex flex-col gap-2.5">
          <p v-if="loadingSources" class="py-10 text-center text-xs font-mono opacity-50">
            LOADING PLUGIN SOURCES...
          </p>
          <p
            v-else-if="loadError"
            role="alert"
            class="border-l-2 border-red-500 pl-2.5 py-1 text-xs text-red-500 font-mono"
          >
            {{ loadError }}
          </p>

          <!-- Tab 1: Manifest JSON -->
          <template v-else-if="activeEditorTab === 'manifest'">
            <div class="flex items-center justify-between text-[10px] font-mono">
              <span class="opacity-50">plugin-manifest.json</span>
              <span
                :class="manifestValidation.valid ? 'text-emerald-600 dark:text-emerald-400' : 'text-rose-500'"
              >
                {{ manifestValidation.message }}
              </span>
            </div>
            <textarea
              v-model="manifestJson"
              data-plugin-manifest-input
              rows="14"
              spellcheck="false"
              autocapitalize="off"
              autocomplete="off"
              class="w-full flex-1 min-h-[240px] rounded-lg bg-black/4 dark:bg-black/35 border border-black/10 dark:border-white/10 p-3 font-mono text-[11.5px] leading-relaxed text-primary-text focus:outline-none focus:border-[var(--highlight-text)]/50 resize-y"
            />
          </template>

          <!-- Tab 2: Script Source -->
          <template v-else-if="activeEditorTab === 'script'">
            <div class="flex items-center gap-2">
              <label class="text-[10px] font-mono opacity-55 shrink-0">入口文件名</label>
              <input
                v-model="scriptFilename"
                data-plugin-script-filename
                type="text"
                spellcheck="false"
                autocapitalize="off"
                placeholder="index.js / main.py / run.sh"
                class="flex-1 min-w-0 h-8 px-2.5 rounded-md bg-black/4 dark:bg-black/35 border border-black/10 dark:border-white/10 font-mono text-xs text-primary-text focus:outline-none focus:border-[var(--highlight-text)]/50"
              />
            </div>
            <textarea
              v-model="scriptContent"
              data-plugin-script-input
              rows="14"
              spellcheck="false"
              autocapitalize="off"
              autocomplete="off"
              class="w-full flex-1 min-h-[240px] rounded-lg bg-black/4 dark:bg-black/35 border border-black/10 dark:border-white/10 p-3 font-mono text-[11.5px] leading-relaxed text-primary-text focus:outline-none focus:border-[var(--highlight-text)]/50 resize-y"
            />
          </template>

          <!-- Tab 3: Initial Config Values -->
          <template v-else>
            <div class="flex items-center justify-between text-[10px] font-mono">
              <span class="opacity-50">插件键值配置 JSON (vcp.config / ENV)</span>
              <span :class="configValidation.valid ? 'text-emerald-600 dark:text-emerald-400' : 'text-rose-500'">
                {{ configValidation.valid ? 'VALID OBJECT' : configValidation.message }}
              </span>
            </div>
            <textarea
              v-model="configValuesJson"
              rows="10"
              spellcheck="false"
              autocapitalize="off"
              autocomplete="off"
              class="w-full min-h-[180px] rounded-lg bg-black/4 dark:bg-black/35 border border-black/10 dark:border-white/10 p-3 font-mono text-[11.5px] leading-relaxed text-primary-text focus:outline-none focus:border-[var(--highlight-text)]/50 resize-y"
            />
          </template>
        </div>

        <!-- Footer -->
        <div class="px-4 pt-2.5 border-t border-black/6 dark:border-white/6 flex items-center justify-end gap-2 shrink-0">
          <button
            type="button"
            :disabled="saving"
            class="px-4 py-2 rounded-lg border border-black/10 dark:border-white/10 text-xs font-bold opacity-75 hover:opacity-100 transition-opacity"
            @click="close"
          >
            取消
          </button>
          <button
            type="button"
            data-plugin-editor-save
            :disabled="!canSave"
            class="px-4 py-2 rounded-lg text-white text-xs font-bold transition-opacity disabled:opacity-35"
            style="background-color: var(--highlight-text)"
            @click="handleSave"
          >
            {{ saving ? '保存中...' : isEditMode ? '保存修改' : '安装插件' }}
          </button>
        </div>
      </div>
    </Transition>
  </Teleport>
</template>

<style scoped>
.sheet-fade-enter-active,
.sheet-fade-leave-active {
  transition: opacity 0.2s cubic-bezier(0.16, 1, 0.3, 1);
}
.sheet-fade-enter-from,
.sheet-fade-leave-to {
  opacity: 0;
}
.sheet-up-enter-active,
.sheet-up-leave-active {
  transition: transform 0.28s cubic-bezier(0.16, 1, 0.3, 1);
}
.sheet-up-enter-from,
.sheet-up-leave-to {
  transform: translateY(100%);
}
</style>
