<script setup lang="ts">
import { onUnmounted, ref, watch } from 'vue';
import { invoke } from '@tauri-apps/api/core';
import type { ConnectionFields } from '../editing/fieldSets';
import type { SettingsSaveResult } from '../editing/useSettingsEditSession';
import SettingsTextField from '../../../components/settings/SettingsTextField.vue';
import SettingsActionWithStatus from '../../../components/settings/SettingsActionWithStatus.vue';

const props = defineProps<{
  settings: Readonly<ConnectionFields>;
  active: boolean;
  disabled?: boolean;
  commit: () => Promise<SettingsSaveResult>;
}>();

const emit = defineEmits<{
  (e: 'edit', patch: Partial<ConnectionFields>): void;
  (e: 'blur'): void;
}>();

const emoticonStatus = ref<{
  type: 'success' | 'error' | 'loading' | null;
  message: string;
}>({ type: null, message: '' });

let disposed = false;
let generation = 0;
let clearTimer: ReturnType<typeof setTimeout> | null = null;

const deactivate = () => {
  generation += 1;
  if (clearTimer) clearTimeout(clearTimer);
  clearTimer = null;
};

watch(() => props.active, (active) => { if (!active) deactivate(); }, { flush: 'sync' });
onUnmounted(() => { disposed = true; deactivate(); });

const rebuildEmoticonLibrary = async () => {
  if (disposed || !props.active || props.disabled || emoticonStatus.value.type === 'loading') return;
  const request = ++generation;
  if (clearTimer) clearTimeout(clearTimer);
  emoticonStatus.value = { type: 'loading', message: '正在从远程服务器获取...' };
  try {
    const saved = await props.commit();
    if (disposed || !props.active || request !== generation) return;
    if (!saved.ok) throw new Error(saved.error);
    const count = await invoke<number>('regenerate_emoticon_library');
    if (disposed || !props.active || request !== generation) return;
    emoticonStatus.value = {
      type: 'success',
      message: `同步成功：共计 ${count} 个表情`,
    };
    clearTimer = setTimeout(() => {
      if (!disposed && props.active && request === generation) {
        emoticonStatus.value = { type: null, message: '' };
      }
      clearTimer = null;
    }, 3000);
  } catch (error) {
    if (disposed || !props.active || request !== generation) return;
    emoticonStatus.value = { type: 'error', message: `同步失败: ${String(error)}` };
  }
};
</script>

<template>
  <div class="space-y-4 px-1">
    <SettingsTextField
      :model-value="settings['server.fileKey']"
      :disabled="disabled"
      is-secure
      label="表情包图床密钥 (fileKey)"
      placeholder="用于构造表情包 URL 的密码"
      mono
      @update:model-value="emit('edit', { 'server.fileKey': $event })"
      @blur="emit('blur')"
    />

    <SettingsActionWithStatus
      title="表情包修复库"
      description="从 VCP 服务器同步表情包元数据"
      button-variant="secondary"
      button-size="sm"
      button-label="REFRESH"
      :button-loading="emoticonStatus.type === 'loading'"
      :button-disabled="disabled"
      :status-type="emoticonStatus.type"
      :status-message="emoticonStatus.message"
      @action-click="rebuildEmoticonLibrary"
    />
  </div>
</template>
