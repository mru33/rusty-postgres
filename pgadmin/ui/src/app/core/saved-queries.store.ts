import { Injectable, effect, signal } from '@angular/core';

export interface SavedQuery {
  id: string;
  name: string;
  sql: string;
  createdAt: number;
  updatedAt: number;
}

const STORAGE_KEY = 'rusty.savedQueries';

/** Named SQL snippets kept in localStorage, exposed as signals. */
@Injectable({ providedIn: 'root' })
export class SavedQueriesStore {
  private counter = 1;

  readonly queries = signal<SavedQuery[]>(loadQueries());

  constructor() {
    effect(() => {
      const queries = this.queries();
      try {
        localStorage.setItem(STORAGE_KEY, JSON.stringify(queries));
      } catch {
        // Snippets are a convenience; ignore unavailable storage.
      }
    });
  }

  save(name: string, sql: string): SavedQuery | null {
    if (sql.trim().length === 0) {
      return null;
    }
    const now = Date.now();
    const entry: SavedQuery = {
      id: `sq-${now.toString(36)}-${this.counter++}`,
      name: name.trim() || `Query ${this.queries().length + 1}`,
      sql,
      createdAt: now,
      updatedAt: now,
    };
    this.queries.update((queries) => [entry, ...queries]);
    return entry;
  }

  rename(id: string, name: string): void {
    const trimmed = name.trim();
    if (trimmed.length === 0) {
      return;
    }
    this.queries.update((queries) =>
      queries.map((query) =>
        query.id === id ? { ...query, name: trimmed, updatedAt: Date.now() } : query,
      ),
    );
  }

  remove(id: string): void {
    this.queries.update((queries) => queries.filter((query) => query.id !== id));
  }

  find(id: string): SavedQuery | null {
    return this.queries().find((query) => query.id === id) ?? null;
  }
}

function loadQueries(): SavedQuery[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) {
      return [];
    }
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as SavedQuery[]) : [];
  } catch {
    return [];
  }
}
