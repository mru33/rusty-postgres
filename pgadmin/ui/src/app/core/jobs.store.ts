import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { Job, QueryError } from './models';

/** Signals-based job list/detail/cancel state; no optimistic updates. */
@Injectable({ providedIn: 'root' })
export class JobsStore {
  private readonly api = inject(ApiService);

  readonly jobs = signal<Job[]>([]);
  readonly loading = signal(false);
  readonly error = signal<QueryError | null>(null);
  readonly lastUpdated = signal<Date | null>(null);

  readonly selectedId = signal<string | null>(null);
  readonly detail = signal<Job | null>(null);
  readonly detailLoading = signal(false);
  readonly detailError = signal<QueryError | null>(null);

  readonly activeCount = computed(() => this.jobs().filter(isActiveJob).length);

  load(): void {
    this.loading.set(true);
    this.error.set(null);
    this.api.listJobs().subscribe({
      next: ({ jobs }) => {
        this.jobs.set(jobs);
        this.lastUpdated.set(new Date());
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
      },
    });
  }

  openDetail(id: string): void {
    this.selectedId.set(id);
    this.detail.set(null);
    this.detailLoading.set(true);
    this.detailError.set(null);
    this.api.getJob(id).subscribe({
      next: (job) => {
        this.detail.set(job);
        this.detailLoading.set(false);
      },
      error: (error: unknown) => {
        this.detailError.set(toQueryError(error));
        this.detailLoading.set(false);
      },
    });
  }

  refreshDetail(): void {
    const id = this.selectedId();
    if (id) {
      this.openDetail(id);
    }
  }

  closeDetail(): void {
    this.selectedId.set(null);
    this.detail.set(null);
    this.detailError.set(null);
  }

  cancel(id: string): void {
    this.error.set(null);
    this.api.cancelJob(id).subscribe({
      next: (job) => {
        this.replace(job);
        if (this.selectedId() === job.id) {
          this.detail.set(job);
        }
      },
      error: (error: unknown) => this.error.set(toQueryError(error)),
    });
  }

  private replace(job: Job): void {
    this.jobs.update((jobs) => jobs.map((candidate) => (candidate.id === job.id ? job : candidate)));
  }
}

export function isActiveJob(job: Job): boolean {
  return job.status === 'queued' || job.status === 'running';
}
