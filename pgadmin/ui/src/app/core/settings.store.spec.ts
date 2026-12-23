import { TestBed } from '@angular/core/testing';
import { SettingsStore } from './settings.store';

describe('SettingsStore', () => {
  beforeEach(() => localStorage.clear());

  it('loads stored values and fills defaults for missing keys', () => {
    localStorage.setItem(
      'rusty.settings',
      JSON.stringify({ theme: 'dark', resultPageSize: 25 }),
    );
    TestBed.configureTestingModule({});
    const store = TestBed.inject(SettingsStore);

    expect(store.theme()).toBe('dark');
    expect(store.resultPageSize()).toBe(25);
    expect(store.editorFontSize()).toBe(13);
    expect(store.autoRefreshSeconds()).toBe(15);
  });

  it('persists updates, clamps them and applies the theme', () => {
    TestBed.configureTestingModule({});
    const store = TestBed.inject(SettingsStore);

    store.update({
      theme: 'dark',
      resultPageSize: 100,
      editorFontSize: 99,
      autoRefreshSeconds: 30,
    });
    TestBed.tick();

    const persisted = JSON.parse(localStorage.getItem('rusty.settings') ?? '{}') as {
      theme?: string;
      resultPageSize?: number;
      editorFontSize?: number;
      autoRefreshSeconds?: number;
    };
    expect(persisted.theme).toBe('dark');
    expect(persisted.resultPageSize).toBe(100);
    expect(persisted.editorFontSize).toBe(24);
    expect(persisted.autoRefreshSeconds).toBe(30);
    expect(document.documentElement.dataset['theme']).toBe('dark');
  });
});
