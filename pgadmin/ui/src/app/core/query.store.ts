import { Injectable, computed, effect, inject, signal } from '@angular/core';
import { Subscription } from 'rxjs';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import {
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
 * Each tab owns its SQL, context, result, error and running flag. History is a
 * signal mirrored to localStorage. In-flight requests are tracked by tab id so
 * a tab can be cancelled independently.
 */
@Injectable({ providedIn: 'root' })
export class QueryStore {
  private readonly api = inject(ApiService);
  private readonly subscriptions = new Map<string, Subscription>();
  private counter = 1;

  readonly tabs = signal<QueryTab[]>([this.makeTab(DEFAULT_SQL)]);
  readonly activeId = signal(this.tabs()[0].id);
  readonly historyOpen = signal(false);
  readonly history = signal<QueryHistoryEntry[]>(loadHistory());

  readonly activeTab = computed(
    () => this.tabs().find((tab) => tab.id === this.activeId()) ?? this.tabs()[0] ?? null,
  );

  readonly context = computed(() => this.activeTab()?.context ?? null);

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
    this.subscriptions.get(id)?.unsubscribe();
    this.subscriptions.delete(id);

    const remaining = this.tabs().filter((tab) => tab.id !== id);
    if (remaining.length === 0) {
      const tab = this.makeTab();
      this.tabs.set([tab]);
      this.activeId.set(tab.id);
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

    this.updateTab(id, { running: true, error: null });
    const subscription = this.api
      .runQuery({ profile_id: profileId, sql: tab.sql })
      .subscribe({
        next: (result) => {
          this.updateTab(id, { running: false, result, error: null });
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
          this.updateTab(id, { running: false, error: failure });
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

  cancel(id = this.activeId()): void {
    const subscription = this.subscriptions.get(id);
    if (!subscription) {
      return;
    }
    subscription.unsubscribe();
    this.subscriptions.delete(id);
    this.updateTab(id, {
      running: false,
      error: { message: 'Query cancelled.' },
    });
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
    const number = this.counter++;
    return {
      id: `tab-${number}`,
      title: `Query ${number}`,
      sql,
      context,
      result: null,
      error: null,
      running: false,
    };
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
