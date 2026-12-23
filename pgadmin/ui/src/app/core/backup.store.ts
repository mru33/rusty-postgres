import { HttpErrorResponse, HttpEvent, HttpEventType } from '@angular/common/http';
import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import {
  ArchiveFormat,
  BackupRequest,
  ConnectionProfile,
  QueryError,
} from './models';

export interface BackupOptions {
  format: ArchiveFormat;
  schemaOnly: boolean;
  dataOnly: boolean;
  tables: string[];
}

const EXTENSIONS: Readonly<Record<ArchiveFormat, string>> = {
  plain: 'sql',
  custom: 'dump',
  tar: 'tar',
  directory: 'tar',
};

/** Signals-based state for a streamed backup download. */
@Injectable({ providedIn: 'root' })
export class BackupStore {
  private readonly api = inject(ApiService);

  readonly running = signal(false);
  readonly done = signal(false);
  readonly bytes = signal(0);
  readonly totalBytes = signal<number | null>(null);
  readonly error = signal<QueryError | null>(null);
  readonly blob = signal<Blob | null>(null);
  readonly filename = signal<string | null>(null);

  readonly percent = computed<number | null>(() => {
    const total = this.totalBytes();
    const bytes = this.bytes();
    if (total !== null && total > 0) {
      return Math.min(100, Math.floor((bytes * 100) / total));
    }
    return this.done() ? 100 : null;
  });

  backup(profile: ConnectionProfile, options: BackupOptions): void {
    this.running.set(true);
    this.done.set(false);
    this.bytes.set(0);
    this.totalBytes.set(null);
    this.error.set(null);
    this.blob.set(null);
    this.filename.set(null);

    this.api
      .backupServer(profile.id, buildBackupRequest(options))
      .subscribe({
        next: (event: HttpEvent<Blob>) => {
          if (event.type === HttpEventType.DownloadProgress) {
            this.bytes.set(event.loaded);
            if (event.total !== undefined) {
              this.totalBytes.set(event.total);
            }
          } else if (event.type === HttpEventType.Response) {
            const body = event.body;
            if (body) {
              this.blob.set(body);
              this.bytes.set(body.size);
              this.totalBytes.set(body.size);
            }
            this.filename.set(
              parseBackupFilename(event.headers.get('Content-Disposition')) ??
                fallbackFilename(profile, options.format),
            );
            this.running.set(false);
            this.done.set(true);
          }
        },
        error: (error: unknown) => {
          void blobError(error).then((failure) => this.error.set(failure));
          this.running.set(false);
        },
      });
  }

  reset(): void {
    this.running.set(false);
    this.done.set(false);
    this.bytes.set(0);
    this.totalBytes.set(null);
    this.error.set(null);
    this.blob.set(null);
    this.filename.set(null);
  }
}

export function buildBackupRequest(options: BackupOptions): BackupRequest {
  return {
    format: options.format,
    schema_only: options.schemaOnly,
    data_only: options.schemaOnly ? false : options.dataOnly,
    tables: options.tables.map((table) => table.trim()).filter((table) => table.length > 0),
  };
}

export function parseBackupFilename(header: string | null): string | null {
  if (!header) {
    return null;
  }
  const match = /filename="?([^";]+)"?/i.exec(header);
  return match?.[1] ?? null;
}

/** Blob responses hide the JSON error body, so read it before normalizing. */
export async function blobError(error: unknown): Promise<QueryError> {
  if (error instanceof HttpErrorResponse && error.error instanceof Blob) {
    try {
      const text = await error.error.text();
      const parsed: unknown = JSON.parse(text);
      if (typeof parsed === 'object' && parsed !== null && 'error' in parsed) {
        const body = parsed as { error?: unknown; status?: unknown; sqlstate?: unknown };
        return {
          message: typeof body.error === 'string' ? body.error : error.message,
          status: typeof body.status === 'number' ? body.status : error.status,
          sqlstate: typeof body.sqlstate === 'string' ? body.sqlstate : undefined,
        };
      }
    } catch {
      // Fall through to the generic HTTP error.
    }
  }
  return toQueryError(error);
}

function fallbackFilename(profile: ConnectionProfile, format: ArchiveFormat): string {
  const name = profile.name.replace(/[^a-zA-Z0-9]+/g, '_').replace(/^_|_$/g, '') || 'backup';
  const stamp = new Date().toISOString().replace(/[-:]/g, '').slice(0, 15);
  return `backup-${name}-${stamp}.${EXTENSIONS[format]}`;
}
