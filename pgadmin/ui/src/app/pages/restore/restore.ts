import { Component, effect, inject, signal } from '@angular/core';
import { RouterLink } from '@angular/router';
import { ConnectionPicker } from '../../components/connection-picker/connection-picker';
import { isActiveJob } from '../../core/jobs.store';
import { ProfilesStore } from '../../core/profiles.store';
import { RestoreStore } from '../../core/restore.store';
import { ToastService } from '../../core/toast.service';

@Component({
  selector: 'app-restore',
  imports: [ConnectionPicker, RouterLink],
  templateUrl: './restore.html',
  styleUrl: './restore.css',
})
export class Restore {
  protected readonly profiles = inject(ProfilesStore);
  protected readonly store = inject(RestoreStore);
  private readonly toast = inject(ToastService);

  protected readonly singleTransaction = signal(false);

  constructor() {
    // Poll the job while it is queued/running; onCleanup clears the timer when
    // the job finishes or the page is destroyed.
    effect((onCleanup) => {
      const job = this.store.job();
      if (!job || !isActiveJob(job)) {
        return;
      }
      const timer = setInterval(() => this.store.refreshJob(), 2000);
      onCleanup(() => clearInterval(timer));
    });
  }

  protected onFile(event: Event): void {
    const input = event.target as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) {
      return;
    }
    this.store.setFile(file);
    if (file.size > this.store.maxUploadBytes) {
      this.toast.show('Archive exceeds the 512 MiB upload limit', 'error');
    }
  }

  protected preview(): void {
    const profile = this.profiles.activeProfile();
    if (!profile) {
      this.toast.show('Connect a profile first', 'error');
      return;
    }
    this.store.previewArchive(profile.id);
  }

  protected restore(): void {
    const profile = this.profiles.activeProfile();
    if (!profile) {
      this.toast.show('Connect a profile first', 'error');
      return;
    }
    this.store.startRestore(profile.id, this.singleTransaction());
  }

  protected cancel(): void {
    this.store.cancelJob();
  }

  protected time(seconds: number): string {
    return new Date(seconds * 1000).toLocaleTimeString();
  }

  protected formatBytes(bytes: number): string {
    if (bytes < 1024) {
      return `${bytes} B`;
    }
    if (bytes < 1024 * 1024) {
      return `${(bytes / 1024).toFixed(1)} KiB`;
    }
    return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  }
}
