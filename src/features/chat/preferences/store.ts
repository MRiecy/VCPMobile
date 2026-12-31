import { acceptHMRUpdate, defineStore } from 'pinia';
import { readonly, ref, watch, type Ref } from 'vue';
import {
  CHAT_PREFERENCE_DEFAULTS,
  normalizeChatPresentationMode,
  normalizeToolExpansionMode,
  normalizeToolPresentationStyle,
  type BooleanPreferenceChangeResult,
  type PresentationChangeResult,
  type ToolExpansionChangeResult,
  type ToolPresentationChangeResult,
} from './model';
import { useSettingsStore } from '../../../core/stores/settings';

export const useChatPreferencesStore = defineStore('chatPreferences', () => {
  const settingsStore = useSettingsStore();

  const initial = settingsStore.settings?.preferences.chat;
  const presentationMode = ref(
    normalizeChatPresentationMode(initial?.presentationMode ?? CHAT_PREFERENCE_DEFAULTS.presentationMode),
  );
  const smoothStreamingEnabled = ref(
    initial?.smoothStreamingEnabled ?? CHAT_PREFERENCE_DEFAULTS.smoothStreamingEnabled,
  );
  const messageHapticsEnabled = ref(
    initial?.messageHapticsEnabled ?? CHAT_PREFERENCE_DEFAULTS.messageHapticsEnabled,
  );
  const toolPresentation = ref(
    normalizeToolPresentationStyle(initial?.toolPresentation ?? CHAT_PREFERENCE_DEFAULTS.toolPresentation),
  );
  const toolExpansion = ref(
    normalizeToolExpansionMode(initial?.toolExpansion ?? CHAT_PREFERENCE_DEFAULTS.toolExpansion),
  );

  watch(
    () => settingsStore.settings?.preferences.chat,
    (chat) => {
      if (!chat) return;
      presentationMode.value = normalizeChatPresentationMode(chat.presentationMode);
      smoothStreamingEnabled.value = Boolean(chat.smoothStreamingEnabled);
      messageHapticsEnabled.value = Boolean(chat.messageHapticsEnabled);
      toolPresentation.value = normalizeToolPresentationStyle(chat.toolPresentation);
      toolExpansion.value = normalizeToolExpansionMode(chat.toolExpansion);
    },
    { immediate: true },
  );

  const setPresentationMode = (candidate: unknown): PresentationChangeResult => {
    const mode = normalizeChatPresentationMode(candidate);
    if (presentationMode.value === mode) return { ok: true, changed: false, mode };
    presentationMode.value = mode;
    settingsStore.patchPreferences({ 'preferences.chat.presentationMode': mode });
    return { ok: true, changed: true, mode };
  };

  const setToolPresentation = (candidate: unknown): ToolPresentationChangeResult => {
    const style = normalizeToolPresentationStyle(candidate);
    if (toolPresentation.value === style) return { ok: true, changed: false, style };
    toolPresentation.value = style;
    settingsStore.patchPreferences({ 'preferences.chat.toolPresentation': style });
    return { ok: true, changed: true, style };
  };

  const setToolExpansion = (candidate: unknown): ToolExpansionChangeResult => {
    const mode = normalizeToolExpansionMode(candidate);
    if (toolExpansion.value === mode) return { ok: true, changed: false, mode };
    toolExpansion.value = mode;
    settingsStore.patchPreferences({ 'preferences.chat.toolExpansion': mode });
    return { ok: true, changed: true, mode };
  };

  const setBoolean = (
    key: 'smoothStreamingEnabled' | 'messageHapticsEnabled',
    state: Ref<boolean>,
    enabled: boolean,
  ): BooleanPreferenceChangeResult => {
    if (state.value === enabled) return { ok: true, changed: false, enabled };
    state.value = enabled;
    settingsStore.patchPreferences(
      key === 'smoothStreamingEnabled'
        ? { 'preferences.chat.smoothStreamingEnabled': enabled }
        : { 'preferences.chat.messageHapticsEnabled': enabled },
    );
    return { ok: true, changed: true, enabled };
  };

  const setSmoothStreamingEnabled = (enabled: boolean) =>
    setBoolean('smoothStreamingEnabled', smoothStreamingEnabled, enabled);
  const setMessageHapticsEnabled = (enabled: boolean) =>
    setBoolean('messageHapticsEnabled', messageHapticsEnabled, enabled);

  return {
    presentationMode: readonly(presentationMode),
    smoothStreamingEnabled: readonly(smoothStreamingEnabled),
    messageHapticsEnabled: readonly(messageHapticsEnabled),
    toolPresentation: readonly(toolPresentation),
    toolExpansion: readonly(toolExpansion),
    setPresentationMode,
    setToolPresentation,
    setToolExpansion,
    setSmoothStreamingEnabled,
    setMessageHapticsEnabled,
  };
});

if (import.meta.hot) {
  import.meta.hot.accept(acceptHMRUpdate(useChatPreferencesStore, import.meta.hot));
}
