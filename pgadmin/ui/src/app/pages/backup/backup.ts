import { Component, effect, inject, signal } from '@angular/core';
import { ConnectionPicker } from '../../components/connection-picker/connection-picker';
import { BackupStore } from '../../core/backup.store';
import { ProfilesStore } from '../../core/profiles.store';
import { ToastService } from '../../core/toast.service';

@Component({
  selector: 'app-backup',
  imports: [ConnectionPicker],
  templateUrl: './backup.html',
  styleUrl: './backup.css',
})
export class Backup {
  protected readonly profiles = inject(ProfilesStore);
  protected readonly store = inject(BackupStore);
  private readonly toast = inject(ToastService);

  protected readonly restoreFileName = signal<string | null>(null);

  constructor() {
    effect(() => {
      const done = this.store.restoreDone();
      const errors = this.store.restoreErrors();
      const total = this.store.restoreStatements().length;
      if (!done || total === 0) {
        return;
      }
      if (errors.length > 0) {
        this.toast.show(`Restore stopped: ${errors[errors.length - 1].message}`, 'error');
      } else {
        this.toast.show(`Restore finished (${total} statements)`, 'success');
      }
    });
  }

  protected generate(): void {
    const profile = this.profiles.activeProfile();
    if (!profile) {
      this.toast.show('Connect a profile first', 'error');
      return;
    }
    this.store.generate(profile);
  }

  protected download(): void {
    const sql = this.store.generatedSql();
    if (!sql) {
      return;
    }
    const blob = new Blob([sql], { type: 'application/sql' });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = `backup-${this.store.database()}-${new Date().toISOString().slice(0, 10)}.sql`;
    anchor.click();
    URL.revokeObjectURL(url);
    this.toast.show('Backup SQL downloaded', 'success');
  }

  protected async onFile(event: Event): Promise<void> {
    const input = event.target as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) {
      return;
    }
    this.restoreFileName.set(file.name);
    this.store.loadRestore(await file.text());
  }

  protected execute(): void {
    const profile = this.profiles.activeProfile();
    if (!profile) {
      this.toast.show('Connect a profile first', 'error');
      return;
    }
    this.store.executeRestore(profile.id);
  }

  protected stop(): void {
    this.store.stopRestore();
  }
}
