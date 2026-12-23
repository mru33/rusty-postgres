import { Component, inject } from '@angular/core';
import { SettingsStore, Theme } from '../../core/settings.store';

@Component({
  selector: 'app-settings',
  templateUrl: './settings.html',
  styleUrl: './settings.css',
})
export class Settings {
  protected readonly store = inject(SettingsStore);

  protected setTheme(theme: string): void {
    this.store.setTheme(theme === 'dark' ? 'dark' : 'light');
  }

  protected setPageSize(value: string): void {
    this.store.update({ resultPageSize: Number(value) });
  }

  protected setEditorFontSize(value: string): void {
    this.store.update({ editorFontSize: Number(value) });
  }

  protected setAutoRefresh(value: string): void {
    this.store.update({ autoRefreshSeconds: Number(value) });
  }

  protected themeValue(theme: Theme): string {
    return theme;
  }

  protected reset(): void {
    this.store.reset();
  }
}
