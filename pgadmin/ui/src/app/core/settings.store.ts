import { Injectable, computed, effect, signal } from '@angular/core';

export type Theme = 'light' | 'dark';

export interface AppSettings {
  theme: Theme;
  resultPageSize: number;
  editorFontSize: number;
  autoRefreshSeconds: number;
}

const STORAGE_KEY = 'rusty.settings';

export const DEFAULT_SETTINGS: AppSettings = {
  theme: 'light',
  resultPageSize: 50,
  editorFontSize: 13,
  autoRefreshSeconds: 15,
};

/** Signals-based application settings, mirrored to localStorage. */
@Injectable({ providedIn: 'root' })
export class SettingsStore {
  readonly settings = signal<AppSettings>(loadSettings());

  readonly theme = computed(() => this.settings().theme);
  readonly resultPageSize = computed(() => this.settings().resultPageSize);
  readonly editorFontSize = computed(() => this.settings().editorFontSize);
  readonly autoRefreshSeconds = computed(() => this.settings().autoRefreshSeconds);

  constructor() {
    effect(() => {
      const settings = this.settings();
      try {
        localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
      } catch {
        // Settings are optional when storage is unavailable.
      }
      if (typeof document !== 'undefined') {
        document.documentElement.dataset['theme'] = settings.theme;
      }
    });
  }

  update(changes: Partial<AppSettings>): void {
    this.settings.update((settings) => normalize({ ...settings, ...changes }));
  }

  setTheme(theme: Theme): void {
    this.update({ theme });
  }

  reset(): void {
    this.settings.set({ ...DEFAULT_SETTINGS });
  }
}

function loadSettings(): AppSettings {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) {
      return { ...DEFAULT_SETTINGS };
    }
    const parsed: unknown = JSON.parse(raw);
    return typeof parsed === 'object' && parsed !== null
      ? normalize({ ...DEFAULT_SETTINGS, ...(parsed as Partial<AppSettings>) })
      : { ...DEFAULT_SETTINGS };
  } catch {
    return { ...DEFAULT_SETTINGS };
  }
}

function normalize(settings: AppSettings): AppSettings {
  return {
    theme: settings.theme === 'dark' ? 'dark' : 'light',
    resultPageSize: clamp(settings.resultPageSize, 10, 500, DEFAULT_SETTINGS.resultPageSize),
    editorFontSize: clamp(settings.editorFontSize, 10, 24, DEFAULT_SETTINGS.editorFontSize),
    autoRefreshSeconds: clamp(
      settings.autoRefreshSeconds,
      2,
      600,
      DEFAULT_SETTINGS.autoRefreshSeconds,
    ),
  };
}

function clamp(value: number, min: number, max: number, fallback: number): number {
  const number = Number(value);
  if (!Number.isFinite(number)) {
    return fallback;
  }
  return Math.min(max, Math.max(min, Math.round(number)));
}
