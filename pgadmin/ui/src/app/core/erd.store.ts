import { Injectable, computed, inject, signal } from '@angular/core';
import { forkJoin } from 'rxjs';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { Cell, QueryError } from './models';

export interface ErdColumn {
  name: string;
  type: string;
}

export interface TableSeed {
  id: string;
  schema: string;
  name: string;
  columns: ErdColumn[];
}

export interface ErdTable extends TableSeed {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface ErdRelation {
  id: string;
  name: string;
  sourceId: string;
  targetId: string;
  sourceColumn: string;
  targetColumn: string;
}

export interface ErdGraph {
  tables: ErdTable[];
  relations: ErdRelation[];
}

const NODE_WIDTH = 220;
const HEADER_HEIGHT = 30;
const COLUMN_HEIGHT = 18;
const NODE_PADDING = 10;
const GRID_X = 300;
const GRID_Y = 280;

/** Signals-based ER diagram state; no charting library. */
@Injectable({ providedIn: 'root' })
export class ErdStore {
  private readonly api = inject(ApiService);

  readonly tables = signal<ErdTable[]>([]);
  readonly relations = signal<ErdRelation[]>([]);
  readonly loading = signal(false);
  readonly error = signal<QueryError | null>(null);
  readonly selectedId = signal<string | null>(null);
  readonly zoom = signal(1);
  readonly panX = signal(0);
  readonly panY = signal(0);

  readonly graph = computed<ErdGraph>(() => ({
    tables: this.tables(),
    relations: this.relations(),
  }));

  readonly selectedTable = computed(
    () => this.tables().find((table) => table.id === this.selectedId()) ?? null,
  );

  load(profileId: number): void {
    this.loading.set(true);
    this.error.set(null);
    forkJoin({
      columns: this.api.runQuery({ profile_id: profileId, sql: tableColumnsSql() }),
      foreignKeys: this.api.runQuery({ profile_id: profileId, sql: foreignKeysSql() }),
    }).subscribe({
      next: ({ columns, foreignKeys }) => {
        const tables = deriveTables(columns.rows);
        const relations = deriveRelations(foreignKeys.rows, tables);
        this.tables.set(layoutTables(tables, relations));
        this.relations.set(relations);
        this.selectedId.set(null);
        this.zoom.set(1);
        this.panX.set(0);
        this.panY.set(0);
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
      },
    });
  }

  clear(): void {
    this.tables.set([]);
    this.relations.set([]);
    this.selectedId.set(null);
    this.error.set(null);
    this.loading.set(false);
  }

  select(id: string | null): void {
    this.selectedId.set(id);
  }

  moveTable(id: string, x: number, y: number): void {
    this.tables.update((tables) =>
      tables.map((table) => (table.id === id ? { ...table, x, y } : table)),
    );
  }

  setPan(x: number, y: number): void {
    this.panX.set(x);
    this.panY.set(y);
  }

  zoomBy(factor: number): void {
    this.zoom.set(clampZoom(this.zoom() * factor));
  }

  setZoom(value: number): void {
    this.zoom.set(clampZoom(value));
  }

  resetView(): void {
    this.zoom.set(1);
    this.panX.set(0);
    this.panY.set(0);
  }
}

export function deriveTables(rows: Cell[][]): TableSeed[] {
  const tables = new Map<string, TableSeed>();

  for (const row of rows) {
    const schema = row[0] ?? '';
    const name = row[1] ?? '';
    const column = row[2] ?? '';
    const type = row[3] ?? '';
    if (!schema || !name || !column) {
      continue;
    }
    const id = tableId(schema, name);
    const table = tables.get(id) ?? { id, schema, name, columns: [] };
    if (!table.columns.some((existing) => existing.name === column)) {
      table.columns.push({ name: column, type });
    }
    tables.set(id, table);
  }

  return [...tables.values()].sort((left, right) => left.id.localeCompare(right.id));
}

export function deriveRelations(rows: Cell[][], tables: TableSeed[]): ErdRelation[] {
  const ids = new Set(tables.map((table) => table.id));
  const seen = new Set<string>();
  const relations: ErdRelation[] = [];

  for (const row of rows) {
    const name = row[0] ?? 'fk';
    const sourceId = tableId(row[1] ?? '', row[2] ?? '');
    const targetId = tableId(row[3] ?? '', row[4] ?? '');
    const sourceColumn = row[5] ?? '';
    const targetColumn = row[6] ?? '';
    if (!ids.has(sourceId) || !ids.has(targetId)) {
      continue;
    }
    const id = `${name}:${sourceId}.${sourceColumn}->${targetId}.${targetColumn}`;
    if (seen.has(id)) {
      continue;
    }
    seen.add(id);
    relations.push({ id, name, sourceId, targetId, sourceColumn, targetColumn });
  }

  return relations.sort((left, right) => left.id.localeCompare(right.id));
}

/**
 * Deterministic grid initialization followed by a few force-relaxation passes:
 * nodes repel each other and foreign keys pull related tables together.
 */
export function layoutTables(tables: TableSeed[], relations: ErdRelation[] = []): ErdTable[] {
  const sorted = [...tables].sort((left, right) => left.id.localeCompare(right.id));
  const columns = Math.max(1, Math.ceil(Math.sqrt(sorted.length)));
  const nodes: ErdTable[] = sorted.map((table, index) => ({
    ...table,
    x: (index % columns) * GRID_X,
    y: Math.floor(index / columns) * GRID_Y,
    width: NODE_WIDTH,
    height: tableHeight(table),
  }));

  const indexById = new Map(nodes.map((node, index) => [node.id, index]));

  for (let iteration = 0; iteration < 40; iteration++) {
    const forceX = new Array<number>(nodes.length).fill(0);
    const forceY = new Array<number>(nodes.length).fill(0);

    for (let i = 0; i < nodes.length; i++) {
      for (let j = i + 1; j < nodes.length; j++) {
        let dx = nodes[j].x - nodes[i].x;
        let dy = nodes[j].y - nodes[i].y;
        if (dx === 0 && dy === 0) {
          dx = (j - i) * 0.01;
          dy = 0.01;
        }
        const distance = Math.hypot(dx, dy) || 1;
        const minimum = 290;
        if (distance < minimum) {
          const push = ((minimum - distance) / distance) * 0.08;
          forceX[i] -= dx * push;
          forceY[i] -= dy * push;
          forceX[j] += dx * push;
          forceY[j] += dy * push;
        }
      }
    }

    for (const relation of relations) {
      const source = indexById.get(relation.sourceId);
      const target = indexById.get(relation.targetId);
      if (source === undefined || target === undefined) {
        continue;
      }
      const dx = nodes[target].x - nodes[source].x;
      const dy = nodes[target].y - nodes[source].y;
      const distance = Math.hypot(dx, dy) || 1;
      const pull = ((distance - 340) / distance) * 0.004;
      forceX[source] += dx * pull;
      forceY[source] += dy * pull;
      forceX[target] -= dx * pull;
      forceY[target] -= dy * pull;
    }

    nodes.forEach((node, index) => {
      node.x += Math.max(-18, Math.min(18, forceX[index]));
      node.y += Math.max(-18, Math.min(18, forceY[index]));
    });
  }

  const minX = Math.min(...nodes.map((node) => node.x));
  const minY = Math.min(...nodes.map((node) => node.y));

  return nodes.map((node) => ({
    ...node,
    x: round(node.x - minX + 40),
    y: round(node.y - minY + 40),
  }));
}

function tableHeight(table: TableSeed): number {
  return HEADER_HEIGHT + Math.max(1, table.columns.length) * COLUMN_HEIGHT + NODE_PADDING;
}

function tableId(schema: string, name: string): string {
  return `${schema}.${name}`;
}

function round(value: number): number {
  return Math.round(value * 100) / 100;
}

function clampZoom(value: number): number {
  return Math.min(2.5, Math.max(0.4, Math.round(value * 100) / 100));
}

function tableColumnsSql(): string {
  return `SELECT n.nspname AS schema,
                 c.relname AS table_name,
                 a.attname AS column_name,
                 format_type(a.atttypid, a.atttypmod) AS type
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
          WHERE c.relkind IN ('r', 'p')
            AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            AND n.nspname NOT LIKE 'pg_toast%'
          ORDER BY 1, 2, a.attnum
          LIMIT 1000`;
}

function foreignKeysSql(): string {
  return `SELECT con.conname,
                 ns.nspname AS source_schema,
                 src.relname AS source_table,
                 tns.nspname AS target_schema,
                 tgt.relname AS target_table,
                 src_att.attname AS source_column,
                 tgt_att.attname AS target_column
          FROM pg_constraint con
          JOIN pg_class src ON src.oid = con.conrelid
          JOIN pg_namespace ns ON ns.oid = src.relnamespace
          JOIN pg_class tgt ON tgt.oid = con.confrelid
          JOIN pg_namespace tns ON tns.oid = tgt.relnamespace
          JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS key(src_attnum, tgt_attnum, ord) ON true
          JOIN pg_attribute src_att ON src_att.attrelid = src.oid AND src_att.attnum = key.src_attnum
          JOIN pg_attribute tgt_att ON tgt_att.attrelid = tgt.oid AND tgt_att.attnum = key.tgt_attnum
          WHERE con.contype = 'f'
          ORDER BY 1, 2, 3
          LIMIT 500`;
}
