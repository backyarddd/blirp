import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  ACCENT_OPTIONS,
  SURFACE_OPTIONS,
  UI_PREFS_DEFAULTS,
  UI_PREFS_KEY,
  VOICE_LANGUAGE_OPTIONS,
  VOICE_MODEL_OPTIONS,
  isUiPrefsAtDefaults,
  parseUiPrefs,
  resetUiPrefs,
  setUiPrefs,
  uiPrefs,
} from './appearance.svelte';

function createMemoryStorage(): Storage {
  const store = new Map<string, string>();
  return {
    get length(): number {
      return store.size;
    },
    clear(): void {
      store.clear();
    },
    getItem(key: string): string | null {
      return store.get(key) ?? null;
    },
    key(index: number): string | null {
      return Array.from(store.keys())[index] ?? null;
    },
    removeItem(key: string): void {
      store.delete(key);
    },
    setItem(key: string, value: string): void {
      store.set(key, String(value));
    },
  };
}

describe('parseUiPrefs', () => {
  it('falls back to defaults for missing, malformed, or non-object storage', () => {
    expect(parseUiPrefs(null)).toEqual(UI_PREFS_DEFAULTS);
    expect(parseUiPrefs('')).toEqual(UI_PREFS_DEFAULTS);
    expect(parseUiPrefs('not json')).toEqual(UI_PREFS_DEFAULTS);
    expect(parseUiPrefs('[1, 2, 3]')).toEqual(UI_PREFS_DEFAULTS);
    expect(parseUiPrefs('"hello"')).toEqual(UI_PREFS_DEFAULTS);
    expect(parseUiPrefs('null')).toEqual(UI_PREFS_DEFAULTS);
  });

  it('clamps and rounds numeric fields and drops non-finite or non-numeric values', () => {
    expect(parseUiPrefs(JSON.stringify({ fontScale: 50, diffCollapseLines: -10 }))).toEqual({
      ...UI_PREFS_DEFAULTS,
      fontScale: 85,
      diffCollapseLines: 0,
    });
    expect(parseUiPrefs(JSON.stringify({ fontScale: 200, diffCollapseLines: 9999 }))).toEqual({
      ...UI_PREFS_DEFAULTS,
      fontScale: 125,
      diffCollapseLines: 500,
    });
    expect(parseUiPrefs(JSON.stringify({ fontScale: 109.6, diffCollapseLines: 42.4 }))).toEqual({
      ...UI_PREFS_DEFAULTS,
      fontScale: 110,
      diffCollapseLines: 42,
    });
    expect(parseUiPrefs(JSON.stringify({ fontScale: '110', diffCollapseLines: null }))).toEqual(UI_PREFS_DEFAULTS);
  });

  it('keeps valid fields and falls back on invalid enums or booleans one by one', () => {
    const parsed = parseUiPrefs(
      JSON.stringify({
        surface: 'midnight',
        accent: 'invalid-color',
        density: 'compact',
        uiFont: 'inter',
        monoFont: 'jetbrains',
        chatWidth: 'wide',
        chatAlign: 'center',
        gridCenterSpan: false,
        motion: 'reduce',
        sendKey: 'mod-enter',
        showTimestamps: 'yes',
        expandThinking: true,
        voiceEngine: 'webspeech',
        voiceModel: 'onnx-community/whisper-base',
        voiceLanguage: 'ja',
      }),
    );
    expect(parsed).toEqual({
      ...UI_PREFS_DEFAULTS,
      surface: 'midnight',
      accent: UI_PREFS_DEFAULTS.accent,
      density: 'compact',
      uiFont: 'inter',
      monoFont: 'jetbrains',
      chatWidth: 'wide',
      chatAlign: 'center',
      gridCenterSpan: false,
      motion: 'reduce',
      sendKey: 'mod-enter',
      showTimestamps: UI_PREFS_DEFAULTS.showTimestamps,
      expandThinking: true,
      voiceEngine: 'webspeech',
      voiceModel: 'onnx-community/whisper-base',
      voiceLanguage: 'ja',
    });
  });

  it('rejects unknown voice language and model ids', () => {
    const parsed = parseUiPrefs(
      JSON.stringify({
        voiceModel: 'unknown/model',
        voiceLanguage: 'xx',
      }),
    );
    expect(parsed.voiceModel).toBe(UI_PREFS_DEFAULTS.voiceModel);
    expect(parsed.voiceLanguage).toBe(UI_PREFS_DEFAULTS.voiceLanguage);
  });
});

describe('uiPrefs store persistence and reset', () => {
  let storage: Storage;

  beforeEach(() => {
    storage = createMemoryStorage();
    vi.stubGlobal('localStorage', storage);
    resetUiPrefs();
  });

  afterEach(() => {
    resetUiPrefs();
    vi.unstubAllGlobals();
  });

  it('starts at defaults and reports option lists containing defaults', () => {
    expect({ ...uiPrefs }).toEqual(UI_PREFS_DEFAULTS);
    expect(isUiPrefsAtDefaults()).toBe(true);
    expect(SURFACE_OPTIONS.some((o) => o.id === UI_PREFS_DEFAULTS.surface)).toBe(true);
    expect(ACCENT_OPTIONS.some((o) => o.id === UI_PREFS_DEFAULTS.accent)).toBe(true);
    expect(VOICE_MODEL_OPTIONS.some((o) => o.id === UI_PREFS_DEFAULTS.voiceModel)).toBe(true);
    expect(VOICE_LANGUAGE_OPTIONS.some((o) => o.id === UI_PREFS_DEFAULTS.voiceLanguage)).toBe(true);
  });

  it('applies partial updates, clamps values, and persists to localStorage', () => {
    setUiPrefs({
      surface: 'oled',
      accent: 'violet',
      fontScale: 140,
      showTimestamps: false,
      diffCollapseLines: 0,
    });

    expect(uiPrefs.surface).toBe('oled');
    expect(uiPrefs.accent).toBe('violet');
    expect(uiPrefs.fontScale).toBe(125);
    expect(uiPrefs.showTimestamps).toBe(false);
    expect(uiPrefs.diffCollapseLines).toBe(0);
    expect(uiPrefs.density).toBe(UI_PREFS_DEFAULTS.density);
    expect(isUiPrefsAtDefaults()).toBe(false);

    const raw = storage.getItem(UI_PREFS_KEY);
    expect(raw).not.toBeNull();
    expect(parseUiPrefs(raw)).toEqual({ ...uiPrefs });
  });

  it('resets all preferences back to defaults and persists them', () => {
    setUiPrefs({
      surface: 'paper',
      accent: 'emerald',
      density: 'spacious',
      chatAlign: 'center',
      expandThinking: true,
      gridCenterSpan: false,
    });
    expect(isUiPrefsAtDefaults()).toBe(false);

    resetUiPrefs();
    expect({ ...uiPrefs }).toEqual(UI_PREFS_DEFAULTS);
    expect(isUiPrefsAtDefaults()).toBe(true);
    expect(parseUiPrefs(storage.getItem(UI_PREFS_KEY))).toEqual(UI_PREFS_DEFAULTS);
  });
});
