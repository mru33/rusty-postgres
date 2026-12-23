import { Injectable, computed, inject, signal } from '@angular/core';
import { Observable, finalize, tap } from 'rxjs';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import {
  ConnectionProfile,
  ConnectionTestResult,
  NewProfile,
  QueryError,
} from './models';

/**
 * Signals-based connection profile store.
 *
 * `activeProfileId` is the connected profile used by the object browser and
 * query tool. Mutating methods return the HttpClient observable so callers can
 * report success/failure; state is only changed from the server response.
 */
@Injectable({ providedIn: 'root' })
export class ProfilesStore {
  private readonly api = inject(ApiService);

  readonly servers = signal<ConnectionProfile[]>([]);
  readonly loading = signal(false);
  readonly saving = signal(false);
  readonly error = signal<QueryError | null>(null);
  readonly activeProfileId = signal<number | null>(null);

  readonly testingId = signal<number | null>(null);
  readonly testResult = signal<ConnectionTestResult | null>(null);

  readonly activeProfile = computed(
    () => this.servers().find((server) => server.id === this.activeProfileId()) ?? null,
  );
  readonly connected = computed(() => this.activeProfile() !== null);

  load(): void {
    this.loading.set(true);
    this.error.set(null);
    this.api.listServers().subscribe({
      next: ({ servers }) => {
        this.servers.set(servers);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
      },
    });
  }

  create(profile: NewProfile): Observable<ConnectionProfile> {
    this.saving.set(true);
    this.error.set(null);
    return this.api.createServer(profile).pipe(
      tap({
        next: (created) => {
          this.servers.update((servers) => [...servers, created]);
          this.activeProfileId.set(created.id);
        },
        error: (error: unknown) => this.error.set(toQueryError(error)),
      }),
      finalize(() => this.saving.set(false)),
    );
  }

  update(id: number, profile: NewProfile): Observable<ConnectionProfile> {
    this.saving.set(true);
    this.error.set(null);
    return this.api.updateServer(id, profile).pipe(
      tap({
        next: (updated) => {
          this.servers.update((servers) =>
            servers.map((server) => (server.id === id ? updated : server)),
          );
        },
        error: (error: unknown) => this.error.set(toQueryError(error)),
      }),
      finalize(() => this.saving.set(false)),
    );
  }

  delete(id: number): Observable<void> {
    this.saving.set(true);
    this.error.set(null);
    return this.api.deleteServer(id).pipe(
      tap({
        next: () => {
          this.servers.update((servers) => servers.filter((server) => server.id !== id));
          if (this.activeProfileId() === id) {
            this.activeProfileId.set(null);
          }
        },
        error: (error: unknown) => this.error.set(toQueryError(error)),
      }),
      finalize(() => this.saving.set(false)),
    );
  }

  test(id: number): Observable<ConnectionTestResult> {
    this.testingId.set(id);
    this.testResult.set(null);
    return this.api.testServer(id).pipe(
      tap({
        next: (result) => this.testResult.set(result),
        error: (error: unknown) => {
          const failure = toQueryError(error);
          this.testResult.set({
            ok: false,
            error: failure.message,
            sqlstate: failure.sqlstate,
          });
        },
      }),
      finalize(() => this.testingId.set(null)),
    );
  }

  connect(id: number): void {
    if (this.servers().some((server) => server.id === id)) {
      this.activeProfileId.set(id);
    }
  }

  disconnect(): void {
    this.activeProfileId.set(null);
  }

  find(id: number | null): ConnectionProfile | null {
    return this.servers().find((server) => server.id === id) ?? null;
  }
}
