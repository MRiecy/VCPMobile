import { acceptHMRUpdate, defineStore } from 'pinia';
import { readonly, ref, type Ref } from 'vue';
import {
  normalizeChatPresentationMode,
  normalizeToolExpansionMode,
  normalizeToolPresentationStyle,
  type BooleanPreferenceChangeResult,
  type PresentationChangeResult,
  type ToolExpansionChangeResult,
  type ToolPresentationChangeResult,
} from './model';
import { readChatPreferences, writeChatPreference } from './storage';

export const useChatPreferencesStore = defineStore('chatPreferences', () => {
  const restored = readChatPreferences();
  const presentationMode = ref(restored.presentationMode);
  const smoothStreamingEnabled = ref(restored.smoothStreamingEnabled);
  const messageHapticsEnabled = ref(restored.messageHapticsEnabled);
  const toolPresentation = ref(restored.toolPresentation);
  const toolExpansion = ref(restored.toolExpansion);

  const setPresentationMode = (candidate: unknown): PresentationChangeResult => {
    const mode = normalizeChatPresentationMode(candidate);
    if (presentationMode.value === mode) return { ok: true, changed: false, mode };
    const saved = writeChatPreference('presentationMode', mode);
    if (!saved.ok) {
      return { ok: false, changed: false, mode: presentationMode.value, error: `消息呈现设置保存失败：${saved.error}` };
    }
    presentationMode.value = mode;
    return { ok: true, changed: true, mode };
  };

  const setToolPresentation = (candidate: unknown): ToolPresentationChangeResult => {
    const style = normalizeToolPresentationStyle(candidate);
    if (toolPresentation.value === style) return { ok: true, changed: false, style };
    const saved = writeChatPreference('toolPresentation', style);
    if (!saved.ok) {
      return { ok: false, changed: false, style: toolPresentation.value, error: `工具显示样式设置保存失败：${saved.error}` };
    }
    toolPresentation.value = style;
    return { ok: true, changed: true, style };
  };

  const setToolExpansion = (candidate: unknown): ToolExpansionChangeResult => {
    const mode = normalizeToolExpansionMode(candidate);
    if (toolExpansion.value === mode) return { ok: true, changed: false, mode };
    const saved = writeChatPreference('toolExpansion', mode);
    if (!saved.ok) {
      return { ok: false, changed: false, mode: toolExpansion.value, error: `工具默认展开设置保存失败：${saved.error}` };
    }
    toolExpansion.value = mode;
    return { ok: true, changed: true, mode };
  };

  const setBoolean = (
    key: 'smoothStreamingEnabled' | 'messageHapticsEnabled',
    state: Ref<boolean>,
    enabled: boolean,
    label: string,
  ): BooleanPreferenceChangeResult => {
    if (state.value === enabled) return { ok: true, changed: false, enabled };
    const saved = writeChatPreference(key, enabled);
    if (!saved.ok) {
      return { ok: false, changed: false, enabled: state.value, error: `${label}设置保存失败：${saved.error}` };
    }
    state.value = enabled;
    return { ok: true, changed: true, enabled };
  };

  const setSmoothStreamingEnabled = (enabled: boolean) =>
    setBoolean('smoothStreamingEnabled', smoothStreamingEnabled, enabled, '流式平滑动效');
  const setMessageHapticsEnabled = (enabled: boolean) =>
    setBoolean('messageHapticsEnabled', messageHapticsEnabled, enabled, '消息震动');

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
