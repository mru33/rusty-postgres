import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { AuditEntry, QueryError } from './models';

const PAGE_SIZE = 50;

const KNOWN_EVENT_CLASSES = ['login', 'logout', 'user', 'profile', 'query', 'server'];

/** Signals-based audit page with client-side filters over the loaded page. */
@Injectable({ providedIn: 'root' })
export class AuditStore {
  private readonly api = inject(ApiService);

  readonly entries = signal<AuditEntry[]>([]);
  readonly total = signal(0);
  readonly offset = signal(0);
  readonly limit = signal(PAGE_SIZE);
  readonly loading = signal(false);
  readonly error = signal<QueryError | null>(null);

  readonly eventClass = signal('all');
  readonly userFilter = signal('');
  readonly from = signal('');
  readonly to = signal('');

  readonly page = computed(() => Math.floor(this.offset() / this.limit()) + 1);
  readonly pageCount = computed(() =>
    Math.max(1, Math.ceil(this.total() / this.limit())),
  );

  readonly eventClasses = computed(() => {
    const classes = new Set(KNOWN_EVENT_CLASSES);
    for (const entry of this.entries()) {
      classes.add(entry.action.split('.')[0]);
    }
    return ['all', ...[...classes].sort()];
  });

  readonly filteredEntries = computed(() => {
    const eventClass = this.eventClass();
    const user = this.userFilter().trim().toLowerCase();
    const from = parseTime(this.from());
    const to = parseTime(this.to());

    return this.entries().filter((entry) => {
      if (eventClass !== 'all' && entry.action.split('.')[0] !== eventClass) {
        return false;
      }
      if (
        user.length > 0 &&
        !(entry.actor_name ?? '').toLowerCase().includes(user) &&
        !(entry.target ?? '').toLowerCase().includes(user)
      ) {
        return false;
      }
      const at = entry.at * 1000;
      if (from !== null && at < from) {
        return false;
      }
      if (to !== null && at > to) {
        return false;
      }
      return true;
    });
  });

  load(offset = this.offset()): void {
    this.loading.set(true);
    this.error.set(null);
    this.api.audit(offset, this.limit()).subscribe({
      next: (page) => {
        this.entries.set(page.entries);
        this.total.set(page.total);
        this.offset.set(page.offset);
        this.limit.set(page.limit);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
      },
    });
  }

  previousPage(): void {
    this.load(Math.max(0, this.offset() - this.limit()));
  }

  nextPage(): void {
    if (this.offset() + this.limit() < this.total()) {
      this.load(this.offset() + this.limit());
    }
  }

  clearFilters(): void {
    this.eventClass.set('all');
    this.userFilter.set('');
    this.from.set('');
    this.to.set('');
  }

  exportCsv(): string {
    const header = 'id,at,actor,action,target,outcome,detail';
    const rows = this.filteredEntries().map((entry) =>
      [
        String(entry.id),
        new Date(entry.at * 1000).toISOString(),
        entry.actor_name ?? '',
        entry.action,
        entry.target ?? '',
        entry.outcome,
        entry.detail ?? '',
      ]
        .map(csvField)
        .join(','),
    );
    return [header, ...rows].join('\n');
  }
}

function parseTime(value: string): number | null {
  if (!value) {
    return null;
  }
  const parsed = new Date(value).getTime();
  return Number.isNaN(parsed) ? null : parsed;
}

function csvField(value: string): string {
  return /[",\n\r]/.test(value) ? `"${value.replace(/"/g, '""')}"` : value;
}
