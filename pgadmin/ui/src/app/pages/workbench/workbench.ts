import { Component, computed, effect, inject, signal } from '@angular/core';
import { ApiService } from '../../core/api.service';
import { apiErrorMessage } from '../../core/api-error';
import { SessionService } from '../../core/session.service';
import {
  ConnectionProfile,
  NewProfile,
  QueryResult,
} from '../../core/models';
import { ProfileList } from '../../components/profile-list/profile-list';
import { ProfileForm } from '../../components/profile-form/profile-form';
import { SqlEditor } from '../../components/sql-editor/sql-editor';
import { ResultTable } from '../../components/result-table/result-table';
import { StatusBar } from '../../components/status-bar/status-bar';

const DEFAULT_SQL = 'SELECT current_database() AS database, now() AS server_time;';

@Component({
  selector: 'app-workbench',
  imports: [ProfileList, ProfileForm, SqlEditor, ResultTable, StatusBar],
  templateUrl: './workbench.html',
  styleUrl: './workbench.css',
})
export class Workbench {
  private readonly api = inject(ApiService);
  protected readonly session = inject(SessionService);

  protected readonly servers = signal<ConnectionProfile[]>([]);
  protected readonly selectedId = signal<number | null>(null);
  protected readonly sql = signal(this.savedDraft());
  protected readonly result = signal<QueryResult | null>(null);

  protected readonly loadingServers = signal(false);
  protected readonly savingProfile = signal(false);
  protected readonly running = signal(false);

  protected readonly profileError = signal<string | null>(null);
  protected readonly queryError = signal<string | null>(null);

  protected readonly selectedServer = computed(
    () => this.servers().find((server) => server.id === this.selectedId()) ?? null,
  );

  constructor() {
    this.loadServers();

    // Pick the first saved connection once the list arrives.
    effect(() => {
      const servers = this.servers();
      if (this.selectedId() === null && servers.length > 0) {
        this.selectedId.set(servers[0].id);
      }
    });

    // Keep the SQL draft across reloads.
    effect(() => {
      const draft = this.sql();
      try {
        localStorage.setItem('rusty.sqlDraft', draft);
      } catch {
        // Storage can be unavailable (private mode); the draft is optional.
      }
    });
  }

  protected createProfile(profile: NewProfile): void {
    this.savingProfile.set(true);
    this.profileError.set(null);
    this.api.createServer(profile).subscribe({
      next: (created) => {
        this.servers.update((servers) => [...servers, created]);
        this.selectedId.set(created.id);
        this.savingProfile.set(false);
      },
      error: (error: unknown) => {
        this.profileError.set(apiErrorMessage(error));
        this.savingProfile.set(false);
      },
    });
  }

  protected runQuery(): void {
    const server = this.selectedServer();
    const sql = this.sql().trim();
    if (!server || sql.length === 0 || this.running()) {
      return;
    }

    this.running.set(true);
    this.queryError.set(null);
    this.api.runQuery({ profile_id: server.id, sql }).subscribe({
      next: (result) => {
        this.result.set(result);
        this.running.set(false);
      },
      error: (error: unknown) => {
        this.queryError.set(apiErrorMessage(error));
        this.running.set(false);
      },
    });
  }

  private loadServers(): void {
    this.loadingServers.set(true);
    this.api.listServers().subscribe({
      next: ({ servers }) => {
        this.servers.set(servers);
        this.loadingServers.set(false);
      },
      error: (error: unknown) => {
        this.profileError.set(apiErrorMessage(error));
        this.loadingServers.set(false);
      },
    });
  }

  private savedDraft(): string {
    try {
      return localStorage.getItem('rusty.sqlDraft') ?? DEFAULT_SQL;
    } catch {
      return DEFAULT_SQL;
    }
  }
}
