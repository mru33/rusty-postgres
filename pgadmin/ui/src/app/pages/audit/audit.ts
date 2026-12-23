import { Component, effect, inject, signal } from '@angular/core';
import { AuditStore } from '../../core/audit.store';
import { SettingsStore } from '../../core/settings.store';
import { ToastService } from '../../core/toast.service';

@Component({
  selector: 'app-audit',
  templateUrl: './audit.html',
  styleUrl: './audit.css',
})
export class Audit {
  protected readonly store = inject(AuditStore);
  protected readonly settings = inject(SettingsStore);
  private readonly toast = inject(ToastService);

  protected readonly autoRefresh = signal(false);

  constructor() {
    this.store.load();

    // Polling effect: reruns when the toggle/interval changes and clears the
    // previous timer through onCleanup.
    effect((onCleanup) => {
      if (!this.autoRefresh()) {
        return;
      }
      const seconds = this.settings.autoRefreshSeconds();
      const timer = setInterval(() => this.store.load(), seconds * 1000);
      onCleanup(() => clearInterval(timer));
    });
  }

  protected time(seconds: number): string {
    return new Date(seconds * 1000).toLocaleString();
  }

  protected eventClass(action: string): string {
    return action.split('.')[0];
  }

  protected exportCsv(): void {
    const csv = this.store.exportCsv();
    const blob = new Blob([csv], { type: 'text/csv' });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = `audit-${new Date().toISOString().slice(0, 10)}.csv`;
    anchor.click();
    URL.revokeObjectURL(url);
    this.toast.show('Audit CSV exported', 'success');
  }
}
