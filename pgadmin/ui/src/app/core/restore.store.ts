import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { Job, QueryError, RestorePreview } from './models';

/** Matches the server's default BackupLimits.max_upload_bytes. */
export const MAX_UPLOAD_BYTES = 512 * 1024 * 1024;

/** Signals-based state for archive preview and restore jobs. */
@Injectable({ providedIn: 'root' })
export class RestoreStore {
  private readonly api = inject(ApiService);

  readonly file = signal<File | null>(null);
  readonly archiveName = signal('');
  readonly archiveBytes = signal(0);
  readonly maxUploadBytes = MAX_UPLOAD_BYTES;
  readonly overLimit = computed(() => this.archiveBytes() > this.maxUploadBytes);

  readonly previewing = signal(false);
  readonly preview = signal<RestorePreview | null>(null);
  readonly selectedObjects = signal<ReadonlySet<string>>(new Set());
  readonly selectedCount = computed(() => this.selectedObjects().size);

  readonly error = signal<QueryError | null>(null);
  readonly submitting = signal(false);
  readonly job = signal<Job | null>(null);
  readonly jobId = signal<string | null>(null);
  readonly jobError = signal<QueryError | null>(null);

  readonly jobFinished = computed(() => {
    const status = this.job()?.status;
    return status === 'done' || status === 'failed' || status === 'cancelled';
  });

  readonly jobPercent = computed(() => {
    const job = this.job();
    if (!job) {
      return 0;
    }
    if (job.percent !== null) {
      return job.percent;
    }
    return job.status === 'done' ? 100 : 0;
  });

  setFile(file: File): void {
    this.file.set(file);
    this.archiveName.set(file.name);
    this.archiveBytes.set(file.size);
    this.preview.set(null);
    this.selectedObjects.set(new Set());
    this.error.set(null);
    this.job.set(null);
    this.jobId.set(null);
    this.jobError.set(null);
  }

  toggleObject(name: string): void {
    this.selectedObjects.update((selected) => {
      const next = new Set(selected);
      if (next.has(name)) {
        next.delete(name);
      } else {
        next.add(name);
      }
      return next;
    });
  }

  selectAll(): void {
    this.selectedObjects.set(new Set(this.preview()?.objects ?? []));
  }

  clearSelection(): void {
    this.selectedObjects.set(new Set());
  }

  previewArchive(profileId: number): void {
    const file = this.file();
    if (!file) {
      this.error.set({ message: 'Choose an archive first' });
      return;
    }
    if (this.overLimit()) {
      this.error.set({ message: 'Archive is larger than the 512 MiB upload limit' });
      return;
    }

    this.previewing.set(true);
    this.error.set(null);
    this.api.previewRestore(profileId, file).subscribe({
      next: (preview) => {
        this.preview.set(preview);
        this.selectedObjects.set(new Set(preview.objects));
        this.previewing.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.previewing.set(false);
      },
    });
  }

  startRestore(profileId: number, singleTransaction: boolean): void {
    const file = this.file();
    if (!file) {
      this.jobError.set({ message: 'Choose an archive first' });
      return;
    }
    if (this.overLimit()) {
      this.jobError.set({ message: 'Archive is larger than the 512 MiB upload limit' });
      return;
    }

    this.submitting.set(true);
    this.jobError.set(null);
    this.job.set(null);
    this.api.restoreServer(profileId, file, singleTransaction).subscribe({
      next: ({ job }) => {
        this.job.set(job);
        this.jobId.set(job.id);
        this.submitting.set(false);
      },
      error: (error: unknown) => {
        this.jobError.set(toQueryError(error));
        this.submitting.set(false);
      },
    });
  }

  refreshJob(): void {
    const id = this.jobId();
    if (!id) {
      return;
    }
    this.api.getJob(id).subscribe({
      next: (job) => this.job.set(job),
      error: (error: unknown) => this.jobError.set(toQueryError(error)),
    });
  }

  cancelJob(): void {
    const id = this.jobId();
    if (!id) {
      return;
    }
    this.api.cancelJob(id).subscribe({
      next: (job) => this.job.set(job),
      error: (error: unknown) => this.jobError.set(toQueryError(error)),
    });
  }

  reset(): void {
    this.file.set(null);
    this.archiveName.set('');
    this.archiveBytes.set(0);
    this.preview.set(null);
    this.selectedObjects.set(new Set());
    this.error.set(null);
    this.job.set(null);
    this.jobId.set(null);
    this.jobError.set(null);
    this.previewing.set(false);
    this.submitting.set(false);
  }
}
