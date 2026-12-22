import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { ConnectionProfile, NewProfile, QueryError } from './models';

/**
 * Signals-based connection profile store.
 *
 * The Rust API currently exposes GET/POST /api/servers only, so edits and
 * deletions are applied to this in-memory list. `activeProfileId` represents
 * the connected profile used by the object browser and query tool.
 */
@Injectable({ providedIn: 'root' })
export class ProfilesStore {
  private readonly api = inject(ApiService);

  readonly servers = signal<ConnectionProfile[]>([]);
  readonly loading = signal(false);
  readonly saving = signal(false);
  readonly error = signal<QueryError | null>(null);
  readonly activeProfileId = signal<number | null>(null);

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

  create(profile: NewProfile): void {
    this.saving.set(true);
    this.error.set(null);
    this.api.createServer(profile).subscribe({
      next: (created) => {
        this.servers.update((servers) => [...servers, created]);
        this.activeProfileId.set(created.id);
        this.saving.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.saving.set(false);
      },
    });
  }

  /** Applies an edit locally; the backend has no update endpoint. */
  updateLocal(id: number, changes: Partial<ConnectionProfile>): void {
    this.servers.update((servers) =>
      servers.map((server) => (server.id === id ? { ...server, ...changes } : server)),
    );
  }

  /** Removes a profile locally; the backend has no delete endpoint. */
  deleteLocal(id: number): void {
    this.servers.update((servers) => servers.filter((server) => server.id !== id));
    if (this.activeProfileId() === id) {
      this.activeProfileId.set(null);
    }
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
