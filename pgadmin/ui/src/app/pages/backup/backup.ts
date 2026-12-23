import { Component, effect, inject, signal } from '@angular/core';
import { ConnectionPicker } from '../../components/connection-picker/connection-picker';
import { BackupStore } from '../../core/backup.store';
import { ArchiveFormat } from '../../core/models';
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

  protected readonly format = signal<ArchiveFormat>('plain');
  protected readonly schemaOnly = signal(false);
  protected readonly dataOnly = signal(false);
  protected readonly tableText = signal('');

  private lastDownloaded: string | null = null;

  constructor() {
    // Download the streamed archive as soon as the response completes.
    effect(() => {
      const blob = this.store.blob();
      const filename = this.store.filename();
      if (blob && filename && this.lastDownloaded !== filename) {
        this.lastDownloaded = filename;
        this.saveBlob(blob, filename);
        this.toast.show(`Backup downloaded (${formatBytes(blob.size)})`, 'success');
      }
    });
  }

  protected setFormat(value: string): void {
    const format = value === 'custom' || value === 'tar' || value === 'directory' ? value : 'plain';
    this.format.set(format);
  }

  protected toggleSchema(checked: boolean): void {
    this.schemaOnly.set(checked);
    if (checked) {
      this.dataOnly.set(false);
    }
  }

  protected toggleData(checked: boolean): void {
    this.dataOnly.set(checked);
    if (checked) {
      this.schemaOnly.set(false);
    }
  }

  protected start(): void {
    const profile = this.profiles.activeProfile();
    if (!profile) {
      this.toast.show('Connect a profile first', 'error');
      return;
    }
    this.store.backup(profile, {
      format: this.format(),
      schemaOnly: this.schemaOnly(),
      dataOnly: this.dataOnly(),
      tables: parseTables(this.tableText()),
    });
  }

  protected downloadAgain(): void {
    const blob = this.store.blob();
    const filename = this.store.filename();
    if (blob && filename) {
      this.saveBlob(blob, filename);
    }
  }

  protected formatBytes(bytes: number): string {
    return formatBytes(bytes);
  }

  private saveBlob(blob: Blob, filename: string): void {
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = filename;
    anchor.click();
    URL.revokeObjectURL(url);
  }
}

function parseTables(text: string): string[] {
  return text
    .split(/[\s,]+/)
    .map((table) => table.trim())
    .filter((table) => table.length > 0);
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  if (bytes < 1024 * 1024) {
    return `${(bytes / 1024).toFixed(1)} KiB`;
  }
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}
