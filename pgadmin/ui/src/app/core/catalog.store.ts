import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import {
  CatalogNode,
  CatalogNodeKind,
  ConnectionProfile,
  QueryError,
} from './models';

interface ChildSeed {
  kind: CatalogNodeKind;
  label: string;
  detail?: string;
}

/**
 * Signals-based store for the object browser.
 *
 * Nodes are kept in a flat list keyed by parentId. Expansion lazily runs
 * catalog SQL through POST /api/query, because the admin API exposes no
 * dedicated catalog endpoints. Only the database of the active connection
 * profile can be browsed (PostgreSQL catalogs are per-database).
 */
@Injectable({ providedIn: 'root' })
export class CatalogStore {
  private readonly api = inject(ApiService);

  private readonly profile = signal<ConnectionProfile | null>(null);

  readonly nodes = signal<CatalogNode[]>([]);
  readonly selectedId = signal<string | null>(null);
  readonly loading = signal(false);
  readonly error = signal<QueryError | null>(null);
  readonly hasProfile = computed(() => this.profile() !== null);

  readonly selectedNode = computed(
    () => this.nodes().find((node) => node.id === this.selectedId()) ?? null,
  );

  /** Depth-first list containing only nodes whose ancestors are expanded. */
  readonly visibleNodes = computed(() => {
    const byParent = new Map<string | null, CatalogNode[]>();
    for (const node of this.nodes()) {
      const siblings = byParent.get(node.parentId) ?? [];
      siblings.push(node);
      byParent.set(node.parentId, siblings);
    }

    const ordered: CatalogNode[] = [];
    const walk = (parentId: string | null): void => {
      for (const node of byParent.get(parentId) ?? []) {
        ordered.push(node);
        if (node.expanded) {
          walk(node.id);
        }
      }
    };
    walk(null);
    return ordered;
  });

  setProfile(profile: ConnectionProfile | null): void {
    if (this.profile()?.id === profile?.id) {
      return;
    }
    this.profile.set(profile);
    this.nodes.set([]);
    this.selectedId.set(null);
    this.error.set(null);
    if (profile) {
      this.loadRoot(profile);
    }
  }

  refresh(): void {
    const profile = this.profile();
    if (!profile) {
      return;
    }
    this.nodes.set([]);
    this.selectedId.set(null);
    this.loadRoot(profile);
  }

  select(id: string): void {
    this.selectedId.set(id);
  }

  toggle(id: string): void {
    const node = this.nodes().find((candidate) => candidate.id === id);
    if (!node || !node.hasChildren) {
      return;
    }
    if (node.expanded) {
      this.patch(id, { expanded: false });
      return;
    }
    this.patch(id, { expanded: true });
    if (!node.loaded) {
      this.loadChildren(node);
    }
  }

  private loadRoot(profile: ConnectionProfile): void {
    this.loading.set(true);
    this.error.set(null);
    this.api
      .runQuery({ profile_id: profile.id, sql: 'SELECT current_database() AS database' })
      .subscribe({
        next: (result) => {
          const database = result.rows[0]?.[0] ?? profile.database;
          this.nodes.set([
            {
              id: `db:${database}`,
              kind: 'database',
              label: database,
              database,
              parentId: null,
              depth: 0,
              hasChildren: true,
              expanded: false,
              loading: false,
              loaded: false,
            },
          ]);
          this.loading.set(false);
        },
        error: (error: unknown) => {
          this.error.set(toQueryError(error));
          this.loading.set(false);
        },
      });
  }

  private loadChildren(node: CatalogNode): void {
    const profile = this.profile();
    if (!profile) {
      return;
    }
    this.patch(node.id, { loading: true });
    this.error.set(null);

    const sql =
      node.kind === 'database' ? schemaSql() : node.kind === 'schema' ? objectSql(node.label) : '';

    if (!sql) {
      this.patch(node.id, { loading: false, loaded: true });
      return;
    }

    this.api.runQuery({ profile_id: profile.id, sql }).subscribe({
      next: (result) => {
        const seeds = result.rows.map((row) => this.seedFromRow(node, row));
        const children: CatalogNode[] = seeds.map((seed) => ({
          id: `${node.id}/${seed.kind}:${seed.label}${seed.detail ? `:${seed.detail}` : ''}`,
          kind: seed.kind,
          label: seed.label,
          detail: seed.detail,
          database: node.database,
          schema: node.kind === 'schema' ? node.label : node.schema,
          parentId: node.id,
          depth: node.depth + 1,
          hasChildren: seed.kind === 'schema',
          expanded: false,
          loading: false,
          loaded: seed.kind !== 'schema',
        }));

        this.nodes.update((nodes) => [
          ...nodes.filter((candidate) => candidate.parentId !== node.id),
          ...children,
        ]);
        this.patch(node.id, {
          loading: false,
          loaded: true,
          expanded: true,
          hasChildren: children.length > 0,
        });
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.patch(node.id, { loading: false, expanded: false });
      },
    });
  }

  private seedFromRow(node: CatalogNode, row: (string | null)[]): ChildSeed {
    if (node.kind === 'database') {
      return { kind: 'schema', label: row[0] ?? '' };
    }
    const rawKind = row[0] ?? 'table';
    const kind: CatalogNodeKind =
      rawKind === 'view' || rawKind === 'function' ? rawKind : 'table';
    const detail = row[2] ?? '';
    return {
      kind,
      label: row[1] ?? '',
      detail: detail.length > 0 ? detail : undefined,
    };
  }

  private patch(id: string, changes: Partial<CatalogNode>): void {
    this.nodes.update((nodes) =>
      nodes.map((node) => (node.id === id ? { ...node, ...changes } : node)),
    );
  }
}

function schemaSql(): string {
  return `SELECT nspname FROM pg_namespace
          WHERE nspname NOT LIKE 'pg_%' AND nspname <> 'information_schema'
          ORDER BY nspname`;
}

function objectSql(schema: string): string {
  const name = literal(schema);
  return `SELECT CASE WHEN c.relkind IN ('v', 'm') THEN 'view' ELSE 'table' END AS kind,
                 c.relname AS name,
                 '' AS detail
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = ${name} AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
          UNION ALL
          SELECT 'function', p.proname, pg_get_function_identity_arguments(p.oid)
          FROM pg_proc p
          JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE n.nspname = ${name}
          ORDER BY 1, 2
          LIMIT 500`;
}

function literal(value: string): string {
  return `'${value.replace(/'/g, "''")}'`;
}
