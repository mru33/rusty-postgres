import { Component, computed, effect, inject, untracked } from '@angular/core';
import { CatalogStore } from '../../core/catalog.store';
import { ProfilesStore } from '../../core/profiles.store';
import { QueryStore } from '../../core/query.store';
import { CatalogNode } from '../../core/models';
import { ToastService } from '../../core/toast.service';
import { apiErrorMessage } from '../../core/api-error';
import { ObjectBrowser } from '../../components/object-browser/object-browser';
import { SqlEditor } from '../../components/sql-editor/sql-editor';
import { ResultGrid } from '../../components/result-grid/result-grid';
import { QueryErrorPanel } from '../../components/query-error/query-error';
import { QueryHistory } from '../../components/query-history/query-history';
import { SavedQueries } from '../../components/saved-queries/saved-queries';
import { StatusBar } from '../../components/status-bar/status-bar';

@Component({
  selector: 'app-workbench',
  imports: [
    ObjectBrowser,
    SqlEditor,
    ResultGrid,
    QueryErrorPanel,
    QueryHistory,
    SavedQueries,
    StatusBar,
  ],
  templateUrl: './workbench.html',
  styleUrl: './workbench.css',
})
export class Workbench {
  protected readonly profiles = inject(ProfilesStore);
  protected readonly catalog = inject(CatalogStore);
  protected readonly queries = inject(QueryStore);
  private readonly toast = inject(ToastService);

  protected readonly activeTab = this.queries.activeTab;

  protected readonly canRun = computed(() => {
    const tab = this.activeTab();
    return (
      this.profiles.connected() &&
      tab !== null &&
      tab.sql.trim().length > 0 &&
      !tab.running
    );
  });

  constructor() {
    this.profiles.load();

    // Keep the catalog pointed at the connected profile.
    effect(() => {
      this.catalog.setProfile(this.profiles.activeProfile());
    });

    // Object browser selection becomes the active tab's editor context.
    effect(() => {
      const node = this.catalog.selectedNode();
      const tab = this.activeTab();
      if (!node || !tab) {
        return;
      }
      this.queries.setContext(tab.id, {
        database: node.database,
        schema: node.schema,
        object: node.label,
      });
    });

    // Refresh the object tree after successful DDL. untracked keeps the
    // catalog's own signals out of this effect's dependencies.
    effect(() => {
      if (this.queries.ddlVersion() > 0) {
        untracked(() => this.catalog.refresh());
      }
    });
  }

  protected queryTable(node: CatalogNode): void {
    const qualified = [node.schema, node.label]
      .filter((part): part is string => Boolean(part))
      .map(quoteIdentifier)
      .join('.');
    this.queries.appendSql(
      this.queries.activeId(),
      `SELECT *\nFROM ${qualified}\nLIMIT 100;`,
    );
    this.toast.show(`Inserted a query template for ${node.label}`, 'info');
  }

  protected connect(value: string): void {
    if (value === '') {
      this.profiles.disconnect();
      return;
    }
    const id = Number.parseInt(value, 10);
    if (!Number.isNaN(id)) {
      this.profiles.connect(id);
    }
  }

  protected updateSql(sql: string): void {
    this.queries.updateSql(this.queries.activeId(), sql);
  }

  protected run(): void {
    this.queries.run(this.profiles.activeProfileId());
  }

  protected cancel(): void {
    const request = this.queries.cancel();
    if (!request) {
      return;
    }
    request.subscribe({
      next: () => this.toast.show('Cancel requested; waiting for the server', 'info'),
      error: (error: unknown) => this.toast.show(apiErrorMessage(error), 'error'),
    });
  }

  protected closeTab(event: Event, id: string): void {
    event.stopPropagation();
    this.queries.closeTab(id);
  }
}

function quoteIdentifier(value: string): string {
  return `"${value.replace(/"/g, '""')}"`;
}
