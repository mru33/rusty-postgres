import { Injectable, computed, effect, inject, signal } from '@angular/core';
import { Observable, Subscription, tap } from 'rxjs';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import {
  CancelResponse,
  QueryContext,
  QueryHistoryEntry,
  QueryTab,
} from './models';

const HISTORY_KEY = 'rusty.queryHistory';
const HISTORY_LIMIT = 50;
const DEFAULT_SQL = 'SELECT current_database() AS database, now() AS server_time;';

/**
 * Signals-based store for multi-tab query editing.
 *
 * Each tab owns its SQL, context, result, error, running/cancelling flags and
 * request id. History is a signal mirrored to localStorage. Cancellation is
 * sent to POST /api/query/cancel; the tab stays running until the server ends
 * the query (normally with SQLSTATE 57014).
 */
@Injectable({ providedIn: 'root' })
export class QueryStore {
  private readonly api = inject(ApiService);
  private readonly subscriptions = new Map<string, Subscription>();
  private tabCounter = 1;
  private requestCounter = 0;

  readonly tabs = signal<QueryTab[]>([this.makeTab(DEFAULT_SQL)]);
  readonly activeId = signal(this.tabs()[0].id);
  readonly historyOpen = signal(false);
  readonly history = signal<QueryHistoryEntry[]>(loadHistory());
  readonly ddlVersion = signal(0);

  readonly activeTab = computed(
    () => this.tabs().find((tab) => tab.id === this.activeId()) ?? this.tabs()[0] ?? null,
  );

  readonly context = computed(() => this.activeTab()?.context ?? null);

  readonly runningCount = computed(
    () => this.tabs().filter((tab) => tab.running).length,
  );

  constructor() {
    effect(() => {
      const entries = this.history();
      try {
        localStorage.setItem(HISTORY_KEY, JSON.stringify(entries));
      } catch {
        // History is a convenience; ignore unavailable storage.
      }
    });
  }

  addTab(sql = '', context: QueryContext | null = null): string {
    const tab = this.makeTab(sql, context);
    this.tabs.update((tabs) => [...tabs, tab]);
    this.activeId.set(tab.id);
    return tab.id;
  }

  closeTab(id: string): void {
    const tab = this.tabs().find((candidate) => candidate.id === id);
    if (tab?.running && tab.requestId) {
      this.api.cancelQuery(tab.requestId).subscribe({ error: () => undefined });
    }
    this.subscriptions.get(id)?.unsubscribe();
    this.subscriptions.delete(id);

    const remaining = this.tabs().filter((candidate) => candidate.id !== id);
    if (remaining.length === 0) {
      const replacement = this.makeTab();
      this.tabs.set([replacement]);
      this.activeId.set(replacement.id);
      return;
    }
    this.tabs.set(remaining);
    if (this.activeId() === id) {
      this.activeId.set(remaining[remaining.length - 1].id);
    }
  }

  activate(id: string): void {
    if (this.tabs().some((tab) => tab.id === id)) {
      this.activeId.set(id);
    }
  }

  updateSql(id: string, sql: string): void {
    this.updateTab(id, { sql });
  }

  appendSql(id: string, snippet: string): void {
    const tab = this.tabs().find((candidate) => candidate.id === id);
    if (!tab || snippet.trim().length === 0) {
      return;
    }
    const existing = tab.sql.trimEnd();
    this.updateTab(id, {
      sql: existing.length > 0 ? `${existing}\n\n${snippet}` : snippet,
    });
  }

  setContext(id: string, context: QueryContext | null): void {
    const tab = this.tabs().find((candidate) => candidate.id === id);
    if (!tab) {
      return;
    }
    const current = tab.context;
    if (
      current?.database === context?.database &&
      current?.schema === context?.schema &&
      current?.object === context?.object
    ) {
      return;
    }
    this.updateTab(id, { context });
  }

  run(profileId: number | null, id = this.activeId()): void {
    const tab = this.tabs().find((candidate) => candidate.id === id);
    if (!tab || tab.running || profileId === null || tab.sql.trim().length === 0) {
      return;
    }

    const requestId = this.nextRequestId();
    this.updateTab(id, {
      running: true,
      cancelling: false,
      error: null,
      requestId,
    });

    const subscription = this.api
      .runQuery({ profile_id: profileId, sql: tab.sql }, requestId)
      .subscribe({
        next: (result) => {
          this.updateTab(id, {
            running: false,
            cancelling: false,
            requestId: null,
            result,
            error: null,
          });
          if (isDdlCommand(result.command)) {
            this.ddlVersion.update((version) => version + 1);
          }
          this.recordHistory({
            id: `${Date.now()}-${id}`,
            sql: tab.sql,
            at: Date.now(),
            ok: true,
            command: result.command,
            elapsedMs: result.elapsed_ms,
          });
          this.subscriptions.delete(id);
        },
        error: (error: unknown) => {
          const failure = toQueryError(error);
          this.updateTab(id, {
            running: false,
            cancelling: false,
            requestId: null,
            error: failure,
          });
          this.recordHistory({
            id: `${Date.now()}-${id}`,
            sql: tab.sql,
            at: Date.now(),
            ok: false,
            error: failure.message,
            sqlstate: failure.sqlstate,
          });
          this.subscriptions.delete(id);
        },
      });
    this.subscriptions.set(id, subscription);
  }

  /**
   * Asks the server to cancel the running query. Returns the cancel request so
   * the caller can report its outcome; null when there is nothing to cancel.
   */
  cancel(id = this.activeId()): Observable<CancelResponse> | null {
    const tab = this.tabs().find((candidate) => candidate.id === id);
    if (!tab?.running || !tab.requestId || tab.cancelling) {
      return null;
    }

    const requestId = tab.requestId;
    this.updateTab(id, { cancelling: true });
    return this.api.cancelQuery(requestId).pipe(
      tap({
        // The query itself still owns the tab; on cancel failure let the user retry.
        error: () => this.updateTab(id, { cancelling: false }),
      }),
    );
  }

  toggleHistory(): void {
    this.historyOpen.update((open) => !open);
  }

  reuseHistory(entry: QueryHistoryEntry): void {
    this.addTab(entry.sql);
  }

  clearHistory(): void {
    this.history.set([]);
  }

  private makeTab(sql = '', context: QueryContext | null = null): QueryTab {
    const number = this.tabCounter++;
    return {
      id: `tab-${number}`,
      title: `Query ${number}`,
      sql,
      context,
      result: null,
      error: null,
      running: false,
      requestId: null,
      cancelling: false,
    };
  }

  private nextRequestId(): string {
    this.requestCounter += 1;
    return `q-${Date.now().toString(36)}-${this.requestCounter}`;
  }

  private updateTab(id: string, changes: Partial<QueryTab>): void {
    this.tabs.update((tabs) =>
      tabs.map((tab) => (tab.id === id ? { ...tab, ...changes } : tab)),
    );
  }

  private recordHistory(entry: QueryHistoryEntry): void {
    this.history.update((entries) => [entry, ...entries].slice(0, HISTORY_LIMIT));
  }
}

function isDdlCommand(command: string): boolean {
  return /^(CREATE|ALTER|DROP|TRUNCATE|COMMENT|GRANT|REVOKE)\b/i.test(command.trim());
}

function loadHistory(): QueryHistoryEntry[] {
  try {
    const raw = localStorage.getItem(HISTORY_KEY);
    if (!raw) {
      return [];
    }
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as QueryHistoryEntry[]) : [];
  } catch {
    return [];
  }
}
