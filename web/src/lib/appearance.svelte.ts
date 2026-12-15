import { writePref } from './prefs';

export type SurfacePreset = 'default' | 'oled' | 'midnight' | 'graphite' | 'paper';
export type AccentPreset = 'red' | 'blue' | 'violet' | 'emerald' | 'amber' | 'rose' | 'mono';
export type UiDensity = 'compact' | 'comfortable' | 'spacious';
export type UiFontPreset = 'geist' | 'inter' | 'system';
export type MonoFontPreset = 'geist-mono' | 'jetbrains' | 'cascadia' | 'system-mono';
export type ChatWidthPreset = 'compact' | 'standard' | 'wide' | 'full';
export type ChatAlignPreset = 'left' | 'center';
export type MotionPref = 'system' | 'reduce' | 'normal';
export type SendKeyPref = 'enter' | 'mod-enter';
export type VoiceEnginePref = 'local' | 'webspeech' | 'off';
export type VoiceModelId =
  | 'onnx-community/whisper-tiny.en'
  | 'onnx-community/whisper-tiny'
  | 'onnx-community/whisper-base.en'
  | 'onnx-community/whisper-base';

export interface UiPrefs {
  surface: SurfacePreset;
  accent: AccentPreset;
  density: UiDensity;
  fontScale: number; // 85..125, default 100
  uiFont: UiFontPreset;
  monoFont: MonoFontPreset;
  chatWidth: ChatWidthPreset;
  chatAlign: ChatAlignPreset;
  gridCenterSpan: boolean;
  motion: MotionPref;
  sendKey: SendKeyPref;
  showTimestamps: boolean;
  expandThinking: boolean;
  diffCollapseLines: number; // 0..500, default 40
  voiceEngine: VoiceEnginePref;
  voiceModel: VoiceModelId;
  voiceLanguage: string; // 'auto' | 'en' | 'es' | 'fr' | 'de' | 'ja' | 'zh' | 'ko' | 'pt'
}

export interface SurfaceOption {
  id: SurfacePreset;
  label: string;
  description: string;
  theme: 'any' | 'dark' | 'light';
  swatches: readonly [string, string, string];
}

export interface AccentOption {
  id: AccentPreset;
  label: string;
  swatchLight: string;
  swatchDark: string;
}

export interface SelectOption<T extends string> {
  id: T;
  label: string;
  description?: string;
}

export interface VoiceModelOption {
  id: VoiceModelId;
  label: string;
  description: string;
  sizeHint: string;
  multilingual: boolean;
}

export interface VoiceLanguageOption {
  id: string;
  label: string;
}

export const SURFACE_OPTIONS: readonly SurfaceOption[] = [
  {
    id: 'default',
    label: 'Default',
    description: 'Neutral light and deep charcoal dark surfaces',
    theme: 'any',
    swatches: ['#07080a', '#0d0d0d', '#18191c'],
  },
  {
    id: 'oled',
    label: 'OLED Black',
    description: 'Pure black canvas for dark mode',
    theme: 'dark',
    swatches: ['#000000', '#08080a', '#101014'],
  },
  {
    id: 'midnight',
    label: 'Midnight',
    description: 'Deep slate navy dark surfaces',
    theme: 'dark',
    swatches: ['#080c16', '#0e1424', '#141c30'],
  },
  {
    id: 'graphite',
    label: 'Graphite',
    description: 'Elevated warm charcoal dark surfaces',
    theme: 'dark',
    swatches: ['#141416', '#1b1b1e', '#232327'],
  },
  {
    id: 'paper',
    label: 'Warm Paper',
    description: 'Soft warm cream surfaces for light mode',
    theme: 'light',
    swatches: ['#f7f5f0', '#fdfcf9', '#efeae0'],
  },
] as const;

export const ACCENT_OPTIONS: readonly AccentOption[] = [
  { id: 'red', label: 'Crimson', swatchLight: '#e5484d', swatchDark: '#ff6161' },
  { id: 'blue', label: 'Blue', swatchLight: '#0070f3', swatchDark: '#57c1ff' },
  { id: 'violet', label: 'Violet', swatchLight: '#7c3aed', swatchDark: '#a78bfa' },
  { id: 'emerald', label: 'Emerald', swatchLight: '#059669', swatchDark: '#34d399' },
  { id: 'amber', label: 'Amber', swatchLight: '#d97706', swatchDark: '#fbbf24' },
  { id: 'rose', label: 'Rose', swatchLight: '#e11d48', swatchDark: '#fb7185' },
  { id: 'mono', label: 'Monochrome', swatchLight: '#171717', swatchDark: '#f4f4f6' },
] as const;

export const DENSITY_OPTIONS: readonly SelectOption<UiDensity>[] = [
  { id: 'compact', label: 'Compact', description: 'Tighter spacing and denser toolbars' },
  { id: 'comfortable', label: 'Comfortable', description: 'Balanced default layout' },
  { id: 'spacious', label: 'Spacious', description: 'Extra breathing room between panels' },
] as const;

export const UI_FONT_OPTIONS: readonly SelectOption<UiFontPreset>[] = [
  { id: 'geist', label: 'Geist', description: 'Crisp geometric sans (default)' },
  { id: 'inter', label: 'Inter', description: 'Neutral UI sans' },
  { id: 'system', label: 'System', description: 'Native OS interface font' },
] as const;

export const MONO_FONT_OPTIONS: readonly SelectOption<MonoFontPreset>[] = [
  { id: 'geist-mono', label: 'Geist Mono', description: 'Default monospace' },
  { id: 'jetbrains', label: 'JetBrains Mono', description: 'Developer monospace' },
  { id: 'cascadia', label: 'Cascadia Mono', description: 'Windows terminal monospace' },
  { id: 'system-mono', label: 'System Mono', description: 'Native OS monospace' },
] as const;

export const CHAT_WIDTH_OPTIONS: readonly SelectOption<ChatWidthPreset>[] = [
  { id: 'compact', label: 'Compact', description: '860px reading column' },
  { id: 'standard', label: 'Standard', description: '1120px default column' },
  { id: 'wide', label: 'Wide', description: '1440px wide column' },
  { id: 'full', label: 'Full', description: 'Stretch across the pane' },
] as const;

export const CHAT_ALIGN_OPTIONS: readonly SelectOption<ChatAlignPreset>[] = [
  { id: 'left', label: 'Left', description: 'Anchor conversation column to the left' },
  { id: 'center', label: 'Center', description: 'Center conversation column horizontally' },
] as const;

export const MOTION_OPTIONS: readonly SelectOption<MotionPref>[] = [
  { id: 'system', label: 'System', description: 'Follow OS reduced motion setting' },
  { id: 'normal', label: 'Normal', description: 'Standard transitions and animations' },
  { id: 'reduce', label: 'Reduced', description: 'Disable transitions and smooth scrolling' },
] as const;

export const SEND_KEY_OPTIONS: readonly SelectOption<SendKeyPref>[] = [
  { id: 'enter', label: 'Enter', description: 'Enter sends, Shift+Enter inserts newline' },
  { id: 'mod-enter', label: 'Cmd/Ctrl+Enter', description: 'Cmd/Ctrl+Enter sends, Enter inserts newline' },
] as const;

export const VOICE_ENGINE_OPTIONS: readonly SelectOption<VoiceEnginePref>[] = [
  { id: 'local', label: 'Local Whisper', description: 'On-device transcription in browser' },
  { id: 'webspeech', label: 'Browser Speech', description: 'Built-in Web Speech API' },
  { id: 'off', label: 'Off', description: 'Disable voice input button' },
] as const;

export const VOICE_MODEL_OPTIONS: readonly VoiceModelOption[] = [
  {
    id: 'onnx-community/whisper-tiny.en',
    label: 'Whisper Tiny (English)',
    description: 'Fastest download and inference for English',
    sizeHint: '~40 MB',
    multilingual: false,
  },
  {
    id: 'onnx-community/whisper-tiny',
    label: 'Whisper Tiny (Multilingual)',
    description: 'Fast multilingual transcription',
    sizeHint: '~40 MB',
    multilingual: true,
  },
  {
    id: 'onnx-community/whisper-base.en',
    label: 'Whisper Base (English)',
    description: 'Higher accuracy for English speech',
    sizeHint: '~75 MB',
    multilingual: false,
  },
  {
    id: 'onnx-community/whisper-base',
    label: 'Whisper Base (Multilingual)',
    description: 'Higher accuracy across languages',
    sizeHint: '~75 MB',
    multilingual: true,
  },
] as const;

export const VOICE_LANGUAGE_OPTIONS: readonly VoiceLanguageOption[] = [
  { id: 'auto', label: 'Auto-detect' },
  { id: 'en', label: 'English' },
  { id: 'es', label: 'Spanish' },
  { id: 'fr', label: 'French' },
  { id: 'de', label: 'German' },
  { id: 'ja', label: 'Japanese' },
  { id: 'zh', label: 'Chinese' },
  { id: 'ko', label: 'Korean' },
  { id: 'pt', label: 'Portuguese' },
] as const;

export const UI_PREFS_DEFAULTS: Readonly<UiPrefs> = Object.freeze({
  surface: 'default',
  accent: 'red',
  density: 'comfortable',
  fontScale: 100,
  uiFont: 'geist',
  monoFont: 'geist-mono',
  chatWidth: 'standard',
  chatAlign: 'left',
  gridCenterSpan: true,
  motion: 'system',
  sendKey: 'enter',
  showTimestamps: true,
  expandThinking: false,
  diffCollapseLines: 40,
  voiceEngine: 'local',
  voiceModel: 'onnx-community/whisper-tiny.en',
  voiceLanguage: 'auto',
});

export const UI_PREFS_KEY = 'blirp.uiPrefs.v1';

const SURFACES: readonly SurfacePreset[] = SURFACE_OPTIONS.map((o) => o.id);
const ACCENTS: readonly AccentPreset[] = ACCENT_OPTIONS.map((o) => o.id);
const DENSITIES: readonly UiDensity[] = DENSITY_OPTIONS.map((o) => o.id);
const UI_FONTS: readonly UiFontPreset[] = UI_FONT_OPTIONS.map((o) => o.id);
const MONO_FONTS: readonly MonoFontPreset[] = MONO_FONT_OPTIONS.map((o) => o.id);
const CHAT_WIDTHS: readonly ChatWidthPreset[] = CHAT_WIDTH_OPTIONS.map((o) => o.id);
const CHAT_ALIGNS: readonly ChatAlignPreset[] = CHAT_ALIGN_OPTIONS.map((o) => o.id);
const MOTIONS: readonly MotionPref[] = MOTION_OPTIONS.map((o) => o.id);
const SEND_KEYS: readonly SendKeyPref[] = SEND_KEY_OPTIONS.map((o) => o.id);
const VOICE_ENGINES: readonly VoiceEnginePref[] = VOICE_ENGINE_OPTIONS.map((o) => o.id);
const VOICE_MODELS: readonly VoiceModelId[] = VOICE_MODEL_OPTIONS.map((o) => o.id);
const VOICE_LANGUAGES: readonly string[] = VOICE_LANGUAGE_OPTIONS.map((o) => o.id);

const UI_FONT_STACKS: Record<UiFontPreset, string> = {
  geist: "'Geist', 'Inter', system-ui, -apple-system, 'Segoe UI', Roboto, sans-serif",
  inter: "'Inter', 'Geist', system-ui, -apple-system, 'Segoe UI', Roboto, sans-serif",
  system: "system-ui, -apple-system, 'Segoe UI', Roboto, Helvetica, Arial, sans-serif",
};

const MONO_FONT_STACKS: Record<MonoFontPreset, string> = {
  'geist-mono': "'Geist Mono', ui-monospace, 'Cascadia Mono', 'SF Mono', Menlo, Consolas, monospace",
  jetbrains: "'JetBrains Mono', 'Geist Mono', ui-monospace, 'Cascadia Mono', 'SF Mono', Menlo, Consolas, monospace",
  cascadia: "'Cascadia Mono', 'Cascadia Code', ui-monospace, 'SF Mono', Menlo, Consolas, monospace",
  'system-mono': "ui-monospace, 'SF Mono', Menlo, Consolas, 'Liberation Mono', monospace",
};

const CHAT_WIDTH_VALUES: Record<ChatWidthPreset, string> = {
  compact: '860px',
  standard: '1120px',
  wide: '1440px',
  full: '100%',
};

function clampInt(v: unknown, min: number, max: number, fallback: number): number {
  return typeof v === 'number' && Number.isFinite(v) ? Math.round(Math.min(max, Math.max(min, v))) : fallback;
}

function pickEnum<T extends string>(v: unknown, allowed: readonly T[], fallback: T): T {
  return typeof v === 'string' && (allowed as readonly string[]).includes(v) ? (v as T) : fallback;
}

function pickBool(v: unknown, fallback: boolean): boolean {
  return typeof v === 'boolean' ? v : fallback;
}

/** Parse and validate stored UI preferences; invalid fields fall back individually. */
export function parseUiPrefs(raw: string | null): UiPrefs {
  let v: Record<string, unknown> = {};
  try {
    const parsed: unknown = raw === null ? {} : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
      v = parsed as Record<string, unknown>;
    }
  } catch {
    // Malformed JSON: fall back to defaults.
  }
  const d = UI_PREFS_DEFAULTS;
  return {
    surface: pickEnum(v.surface, SURFACES, d.surface),
    accent: pickEnum(v.accent, ACCENTS, d.accent),
    density: pickEnum(v.density, DENSITIES, d.density),
    fontScale: clampInt(v.fontScale, 85, 125, d.fontScale),
    uiFont: pickEnum(v.uiFont, UI_FONTS, d.uiFont),
    monoFont: pickEnum(v.monoFont, MONO_FONTS, d.monoFont),
    chatWidth: pickEnum(v.chatWidth, CHAT_WIDTHS, d.chatWidth),
    chatAlign: pickEnum(v.chatAlign, CHAT_ALIGNS, d.chatAlign),
    gridCenterSpan: pickBool(v.gridCenterSpan, d.gridCenterSpan),
    motion: pickEnum(v.motion, MOTIONS, d.motion),
    sendKey: pickEnum(v.sendKey, SEND_KEYS, d.sendKey),
    showTimestamps: pickBool(v.showTimestamps, d.showTimestamps),
    expandThinking: pickBool(v.expandThinking, d.expandThinking),
    diffCollapseLines: clampInt(v.diffCollapseLines, 0, 500, d.diffCollapseLines),
    voiceEngine: pickEnum(v.voiceEngine, VOICE_ENGINES, d.voiceEngine),
    voiceModel: pickEnum(v.voiceModel, VOICE_MODELS, d.voiceModel),
    voiceLanguage: pickEnum(v.voiceLanguage, VOICE_LANGUAGES, d.voiceLanguage),
  };
}

function load(): UiPrefs {
  try {
    if (typeof localStorage === 'undefined') return { ...UI_PREFS_DEFAULTS };
    return parseUiPrefs(localStorage.getItem(UI_PREFS_KEY));
  } catch {
    return { ...UI_PREFS_DEFAULTS };
  }
}

export const uiPrefs: UiPrefs = $state(load());

export function setUiPrefs(patch: Partial<UiPrefs>): void {
  const next = parseUiPrefs(JSON.stringify({ ...uiPrefs, ...patch }));
  Object.assign(uiPrefs, next);
  if (typeof localStorage !== 'undefined') {
    writePref(UI_PREFS_KEY, JSON.stringify(next));
  }
}

export function resetUiPrefs(): void {
  setUiPrefs({ ...UI_PREFS_DEFAULTS });
}

export function isUiPrefsAtDefaults(): boolean {
  return (Object.keys(UI_PREFS_DEFAULTS) as (keyof UiPrefs)[]).every(
    (k) => uiPrefs[k] === UI_PREFS_DEFAULTS[k],
  );
}

/** Keeps `<html data-*>` and appearance CSS custom properties in sync; call once in App.svelte. */
export function applyAppearance(): void {
  $effect(() => {
    const root = document.documentElement;
    root.dataset.surface = uiPrefs.surface;
    root.dataset.accent = uiPrefs.accent;
    root.dataset.density = uiPrefs.density;
    root.dataset.motion = uiPrefs.motion;

    const scale = uiPrefs.fontScale / 100;
    root.style.setProperty('--ui-font-scale', String(scale));
    root.style.setProperty('--ui-body-font-size', `calc(14px * ${scale})`);
    root.style.setProperty('--ui-chat-max-w', CHAT_WIDTH_VALUES[uiPrefs.chatWidth]);
    root.style.setProperty('--ui-chat-margin', uiPrefs.chatAlign === 'center' ? '0 auto' : '0 auto 0 0');
    root.style.setProperty('--ui-grid-chat-margin', uiPrefs.gridCenterSpan ? '0 auto' : '0 auto 0 0');
    root.style.setProperty('--font', UI_FONT_STACKS[uiPrefs.uiFont]);
    root.style.setProperty('--mono', MONO_FONT_STACKS[uiPrefs.monoFont]);
  });
}
