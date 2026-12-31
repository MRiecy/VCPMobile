import { defineStore } from 'pinia';
import { readonly, ref, watch } from 'vue';
import { useSettingsStore } from '../../../core/stores/settings';

export const useDeveloperSettingsStore = defineStore('developerSettings', () => {
  const settingsStore = useSettingsStore();
  const enabled = ref(Boolean(settingsStore.settings?.preferences.client.developerMode));

  watch(
    () => settingsStore.settings?.preferences.client.developerMode,
    (value) => {
      if (typeof value === 'boolean') {
        enabled.value = value;
      }
    },
    { immediate: true },
  );

  function setEnabled(value: boolean) {
    enabled.value = value;
    settingsStore.patchPreferences({ 'preferences.client.developerMode': value });
    return { ok: true as const };
  }

  return { enabled: readonly(enabled), setEnabled };
});
