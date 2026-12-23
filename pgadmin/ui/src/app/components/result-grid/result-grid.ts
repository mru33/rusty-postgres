import { Component, computed, inject, input, signal } from '@angular/core';
import { QueryResult } from '../../core/models';
import { toCsv, toJson, typeLabel } from '../../core/query-utils';
import { ToastService } from '../../core/toast.service';
import { SettingsStore } from '../../core/settings.store';

@Component({
  selector: 'app-result-grid',
  templateUrl: './result-grid.html',
  styleUrl: './result-grid.css',
})
export class ResultGrid {
  private readonly toast = inject(ToastService);
  private readonly settings = inject(SettingsStore);

  readonly result = input<QueryResult | null>(null);

  protected readonly pageSize = computed(() => this.settings.resultPageSize());

  protected readonly filter = signal('');
  protected readonly sortColumn = signal<number | null>(null);
  protected readonly sortDirection = signal<'asc' | 'desc'>('asc');
  protected readonly page = signal(0);

  protected readonly columns = computed(() => this.result()?.columns ?? []);
  protected readonly rows = computed(() => this.result()?.rows ?? []);

  protected readonly filteredRows = computed(() => {
    const term = this.filter().trim().toLowerCase();
    let rows = this.rows();

    if (term) {
      rows = rows.filter((row) =>
        row.some((cell) => (cell ?? '').toLowerCase().includes(term)),
      );
    }

    const column = this.sortColumn();
    if (column !== null) {
      const direction = this.sortDirection() === 'asc' ? 1 : -1;
      rows = [...rows].sort((left, right) => {
        const a = left[column];
        const b = right[column];
        if (a === b) {
          return 0;
        }
        if (a === null) {
          return 1;
        }
        if (b === null) {
          return -1;
        }
        return a.localeCompare(b, undefined, { numeric: true, sensitivity: 'base' }) * direction;
      });
    }
    return rows;
  });

  protected readonly pageCount = computed(() =>
    Math.max(1, Math.ceil(this.filteredRows().length / this.pageSize())),
  );

  protected readonly currentPage = computed(() => Math.min(this.page(), this.pageCount() - 1));

  protected readonly pageRows = computed(() => {
    const start = this.currentPage() * this.pageSize();
    return this.filteredRows().slice(start, start + this.pageSize());
  });

  protected readonly rangeStart = computed(() =>
    this.filteredRows().length === 0 ? 0 : this.currentPage() * this.pageSize() + 1,
  );

  protected readonly rangeEnd = computed(() =>
    Math.min((this.currentPage() + 1) * this.pageSize(), this.filteredRows().length),
  );

  protected typeLabel(oid: number): string {
    return typeLabel(oid);
  }

  protected setFilter(value: string): void {
    this.filter.set(value);
    this.page.set(0);
  }

  protected sortBy(index: number): void {
    if (this.sortColumn() === index) {
      this.sortDirection.update((direction) => (direction === 'asc' ? 'desc' : 'asc'));
    } else {
      this.sortColumn.set(index);
      this.sortDirection.set('asc');
    }
    this.page.set(0);
  }

  protected sortMarker(index: number): string {
    if (this.sortColumn() !== index) {
      return '';
    }
    return this.sortDirection() === 'asc' ? '▲' : '▼';
  }

  protected previousPage(): void {
    this.page.set(Math.max(0, this.currentPage() - 1));
  }

  protected nextPage(): void {
    this.page.set(Math.min(this.pageCount() - 1, this.currentPage() + 1));
  }

  protected async copy(kind: 'csv' | 'json'): Promise<void> {
    const result = this.result();
    if (!result) {
      return;
    }
    const text = kind === 'csv' ? toCsv(result) : toJson(result);
    try {
      await navigator.clipboard.writeText(text);
      this.toast.show(`${kind.toUpperCase()} copied to clipboard`, 'success');
    } catch {
      this.toast.show('Clipboard is not available in this browser', 'error');
    }
  }
}
