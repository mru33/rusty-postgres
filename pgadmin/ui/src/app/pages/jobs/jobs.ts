import { Component, effect, inject, signal } from '@angular/core';
import { isActiveJob, JobsStore } from '../../core/jobs.store';
import { Job } from '../../core/models';
import { SettingsStore } from '../../core/settings.store';

@Component({
  selector: 'app-jobs',
  templateUrl: './jobs.html',
  styleUrl: './jobs.css',
})
export class Jobs {
  protected readonly store = inject(JobsStore);
  private readonly settings = inject(SettingsStore);

  protected readonly autoRefresh = signal(true);
  protected readonly intervalSeconds = signal(this.settings.autoRefreshSeconds());

  constructor() {
    this.store.load();

    // Auto-refresh effect: the interval is a signal and the timer is cleared
    // through onCleanup when toggled off or when the page is destroyed.
    effect((onCleanup) => {
      if (!this.autoRefresh()) {
        return;
      }
      const seconds = this.intervalSeconds();
      const timer = setInterval(() => this.store.load(), seconds * 1000);
      onCleanup(() => clearInterval(timer));
    });
  }

  protected setIntervalSeconds(value: string): void {
    const seconds = Number.parseInt(value, 10);
    if (!Number.isNaN(seconds) && seconds > 0) {
      this.intervalSeconds.set(seconds);
    }
  }

  protected time(seconds: number): string {
    return new Date(seconds * 1000).toLocaleString();
  }

  protected percent(job: Job): number {
    if (job.percent !== null) {
      return job.percent;
    }
    return job.status === 'done' ? 100 : 0;
  }

  protected isActive(job: Job): boolean {
    return isActiveJob(job);
  }

  protected cancel(id: string): void {
    this.store.cancel(id);
  }
}
