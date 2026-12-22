import { Component, computed, effect, inject } from '@angular/core';
import { CatalogStore } from '../../core/catalog.store';
import { ProfilesStore } from '../../core/profiles.store';
import { QueryStore } from '../../core/query.store';
import { ObjectBrowser } from '../../components/object-browser/object-browser';
import { SqlEditor } from '../../components/sql-editor/sql-editor';
import { ResultGrid } from '../../components/result-grid/result-grid';
import { QueryErrorPanel } from '../../components/query-error/query-error';
import { QueryHistory } from '../../components/query-history/query-history';
import { StatusBar } from '../../components/status-bar/status-bar';

@Component({
  selector: 'app-workbench',
  imports: [ObjectBrowser, SqlEditor, ResultGrid, QueryErrorPanel, QueryHistory, StatusBar],
  templateUrl: './workbench.html',
  styleUrl: './workbench.css',
})
export class Workbench {
  protected readonly profiles = inject(ProfilesStore);
  protected readonly catalog = inject(CatalogStore);
  protected readonly queries = inject(QueryStore);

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
    this.queries.cancel();
  }

  protected closeTab(event: Event, id: string): void {
    event.stopPropagation();
    this.queries.closeTab(id);
  }
}
