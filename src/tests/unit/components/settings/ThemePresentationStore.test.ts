import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, setActivePinia } from 'pinia';
import {
  resolveThemeWallpaperUrl,
  normalizeThemePreferencePatch,
  THEME_PREFERENCE_DEFAULTS,
  useThemeStore,
} from '@/core/stores/theme';
import { useChatPreferencesStore } from '@/features/chat/preferences/store';
import { CHAT_PREFERENCE_DEFAULTS, normalizeChatPreferencePatch } from '@/features/chat/preferences/model';

describe('theme and chat presentation store contracts', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  beforeEach(() => {
    // Happy DOM binds Storage methods through a Proxy. A plain facade keeps
    // failure spies reversible while retaining its actual backing storage.
    const storage = window.localStorage;
    vi.stubGlobal('localStorage', {
      getItem: storage.getItem.bind(storage), setItem: storage.setItem.bind(storage),
      removeItem: storage.removeItem.bind(storage), clear: storage.clear.bind(storage),
    });
    localStorage.clear();
    document.documentElement.style.cssText = '';
    document.documentElement.className = '';
    document.body.className = '';
    setActivePinia(createPinia());
  });


  it('keeps previous chat preferences unchanged when localStorage rejects writes', () => {
    const store = useChatPreferencesStore();
    expect(store.setPresentationMode('panel').ok).toBe(true);
    expect(store.setToolPresentation('grouped').ok).toBe(true);
    expect(store.setToolExpansion('all').ok).toBe(true);

    vi.spyOn(localStorage, 'setItem').mockImplementation(() => {
      throw new Error('quota exceeded');
    });

    expect(store.setSmoothStreamingEnabled(true)).toMatchObject({ ok: false, changed: false, enabled: false });
    expect(store.setPresentationMode('immersive')).toMatchObject({ ok: false, changed: false });
    expect(store.setToolPresentation('legacy')).toMatchObject({ ok: false, changed: false, style: 'grouped' });
    expect(store.setToolExpansion('none')).toMatchObject({ ok: false, changed: false, mode: 'all' });
    expect(store.setMessageHapticsEnabled(false)).toMatchObject({ ok: false, changed: false, enabled: true });

    expect(store.smoothStreamingEnabled).toBe(false);
    expect(store.presentationMode).toBe('panel');
    expect(store.toolPresentation).toBe('grouped');
    expect(store.toolExpansion).toBe('all');
    expect(store.messageHapticsEnabled).toBe(true);
    expect(localStorage.getItem('vcp-chat-presentation-mode')).toBe('panel');
    expect(localStorage.getItem('vcp-message-haptics-enabled')).toBeNull();
    store.$dispose();
  });


  it('accepts only bundled wallpaper basenames and maps them to WebP', () => {
    expect(resolveThemeWallpaperUrl("'forest_night.webp'")).toBe('/wallpaper/forest_night.webp');
    expect(resolveThemeWallpaperUrl("url('wallpaper-mountain-daybreak.png')")).toBe(
      '/wallpaper/wallpaper-mountain-daybreak.webp',
    );
    expect(resolveThemeWallpaperUrl('none')).toBeNull();
    expect(resolveThemeWallpaperUrl('../secret.webp')).toBeNull();
    expect(resolveThemeWallpaperUrl('https://example.com/remote.webp')).toBeNull();
    expect(resolveThemeWallpaperUrl('javascript:alert.webp')).toBeNull();
    expect(resolveThemeWallpaperUrl('theme").webp')).toBeNull();
  });

  it('validates before applying and persists only a canonical TS theme key', async () => {
    const store = useThemeStore();
    const initialTheme = store.currentTheme;
    const initialCss = document.documentElement.style.cssText;

    const invalidResult = await store.applyThemeFile('../missing.css');
    expect(invalidResult.ok).toBe(false);
    expect(store.currentTheme).toBe(initialTheme);
    expect(document.documentElement.style.cssText).toBe(initialCss);

    const result = await store.applyThemeFile('themes-simple-bw.ts');
    expect(result).toEqual({ ok: true, themeKey: 'themes-simple-bw.ts' });
    expect(store.currentTheme).toBe('themes-simple-bw.ts');
    expect(store.currentThemeInfo?.fileName).toBe('themes-simple-bw.ts');
    expect(localStorage.getItem('vcp-theme-name')).toBe('themes-simple-bw.ts');
    // 默认模式为 light（星渊雪境亮色默认主题）：注入的是 simple-bw 的亮色变量
    expect(document.documentElement.style.getPropertyValue('--primary-bg')).toBe('#f4f6f8');
    store.$dispose();
  });

  it('uses owner defaults for invalid imported leaves while preserving present siblings and absent fields', async () => {
    expect(normalizeThemePreferencePatch({ themeKey: 'themes黑白简约.css', mode: 'dark', ignored: true }))
      .toEqual({ themeKey: THEME_PREFERENCE_DEFAULTS.themeKey, mode: 'dark' });
    expect(normalizeThemePreferencePatch({ mode: 'sepia' }))
      .toEqual({ mode: THEME_PREFERENCE_DEFAULTS.mode });
    expect(normalizeChatPreferencePatch({ presentationMode: 'magazine', messageHapticsEnabled: false, smoothStreamingEnabled: 'true' }))
      .toEqual({ presentationMode: 'bubble', messageHapticsEnabled: false, smoothStreamingEnabled: false });
    expect(normalizeChatPreferencePatch({ ignored: true })).toEqual({});
    expect(normalizeChatPreferencePatch(null)).toEqual(CHAT_PREFERENCE_DEFAULTS);

    const store = useThemeStore();
    await store.restorePreferences({ themeKey: 'themes-simple-bw.ts', mode: 'dark' });
    await store.restorePreferences({ mode: 'invalid' });
    expect(store.currentTheme).toBe('themes-simple-bw.ts');
    expect(store.mode).toBe(THEME_PREFERENCE_DEFAULTS.mode);
    await store.restorePreferences({ themeKey: 'themes-simple-bw.css' });
    expect(store.currentTheme).toBe(THEME_PREFERENCE_DEFAULTS.themeKey);
    store.$dispose();
  });

  it('restores the previous theme, mode, DOM and storage when the second preference write fails', async () => {
    const store = useThemeStore();
    await store.restorePreferences({ themeKey: 'themes-simple-bw.ts', mode: 'dark' });
    const style = document.documentElement.style;
    const before = Object.fromEntries(Array.from(style).map(key => [key, style.getPropertyValue(key)]));
    const originalWrite = localStorage.setItem.bind(localStorage);
    vi.spyOn(localStorage, 'setItem').mockImplementation((key, value) => {
      if (key === 'vcp-theme-mode' && value === 'system') throw new Error('mode storage full');
      originalWrite(key, value);
    });
    const result = await store.restorePreferences({ themeKey: 'themes-bear-holiday.ts', mode: 'system' });
    expect(result).toMatchObject({ ok: false, error: expect.stringContaining('mode storage full') });
    expect(store.currentTheme).toBe('themes-simple-bw.ts');
    expect(store.mode).toBe('dark');
    expect(store.isDarkResolved).toBe(true);
    expect(document.documentElement.classList.contains('dark')).toBe(true);
    expect(Object.fromEntries(Array.from(style).map(key => [key, style.getPropertyValue(key)]))).toEqual(before);
    expect(localStorage.getItem('vcp-theme-name')).toBe('themes-simple-bw.ts');
    expect(localStorage.getItem('vcp-theme-mode')).toBe('dark');
    store.$dispose();
  });
});
