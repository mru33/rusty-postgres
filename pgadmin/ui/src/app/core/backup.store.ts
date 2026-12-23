import { Injectable, computed, inject, signal } from '@angular/core';
import { Subscription } from 'rxjs';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { Cell, ConnectionProfile, QueryError } from './models';

export interface BackupColumn {
  name: string;
  type: string;
  notNull: boolean;
  defaultExpr: string | null;
}

export interface BackupTable {
  schema: string;
  name: string;
  columns: BackupColumn[];
  rows: Cell[][];
}

export interface BackupMeta {
  database: string;
  generatedAt: string;
}

export interface RestoreFailure extends QueryError {
  index: number;
  statement: string;
}

interface TableRef {
  schema: string;
  name: string;
}

const DATA_ROW_LIMIT = 1000;

/** Client-side pg_dump-style SQL generation and statement-by-statement restore. */
@Injectable({ providedIn: 'root' })
export class BackupStore {
  private readonly api = inject(ApiService);
  private collected: BackupTable[] = [];

  readonly generating = signal(false);
  readonly generatedSql = signal('');
  readonly progress = signal({ done: 0, total: 0 });
  readonly error = signal<QueryError | null>(null);
  readonly database = signal('');

  readonly restoreStatements = signal<string[]>([]);
  readonly restoreIndex = signal(0);
  readonly restoreRunning = signal(false);
  readonly restoreDone = signal(false);
  readonly restoreErrors = signal<RestoreFailure[]>([]);

  readonly restoreProgress = computed(() => {
    const total = this.restoreStatements().length;
    const done = this.restoreIndex();
    return { done, total, percent: total === 0 ? 0 : Math.round((done / total) * 100) };
  });

  readonly currentStatement = computed(
    () => this.restoreStatements()[this.restoreIndex()] ?? null,
  );

  private restoreAborted = false;
  private restoreSubscription: Subscription | null = null;
  private restoreRequestId: string | null = null;

  generate(profile: ConnectionProfile): void {
    this.generating.set(true);
    this.generatedSql.set('');
    this.error.set(null);
    this.database.set(profile.database);
    this.progress.set({ done: 0, total: 0 });
    this.collected = [];

    this.api.runQuery({ profile_id: profile.id, sql: tableListSql() }).subscribe({
      next: (result) => {
        const tables = result.rows
          .map((row) => ({ schema: row[0] ?? '', name: row[1] ?? '' }))
          .filter((table) => table.schema.length > 0 && table.name.length > 0);
        this.progress.set({ done: 0, total: tables.length });
        if (tables.length === 0) {
          this.finishBackup();
          return;
        }
        this.collectTable(profile.id, tables, 0);
      },
      error: (error: unknown) => this.failBackup(error),
    });
  }

  private collectTable(profileId: number, tables: TableRef[], index: number): void {
    if (index >= tables.length) {
      this.finishBackup();
      return;
    }
    const table = tables[index];

    this.api
      .runQuery({ profile_id: profileId, sql: columnsSql(table) })
      .subscribe({
        next: (columnsResult) => {
          const columns: BackupColumn[] = columnsResult.rows.map((row) => ({
            name: row[0] ?? '',
            type: row[1] ?? 'text',
            notNull: row[2] === 't' || row[2] === 'true',
            defaultExpr: row[3],
          }));

          this.api
            .runQuery({ profile_id: profileId, sql: dataSql(table) })
            .subscribe({
              next: (dataResult) => {
                this.collected.push({ ...table, columns, rows: dataResult.rows });
                this.progress.set({ done: index + 1, total: tables.length });
                this.collectTable(profileId, tables, index + 1);
              },
              error: (error: unknown) => this.failBackup(error),
            });
        },
        error: (error: unknown) => this.failBackup(error),
      });
  }

  private finishBackup(): void {
    this.generatedSql.set(
      buildBackupSql(this.collected, {
        database: this.database(),
        generatedAt: new Date().toISOString(),
      }),
    );
    this.generating.set(false);
  }

  private failBackup(error: unknown): void {
    this.error.set(toQueryError(error));
    this.generating.set(false);
  }

  loadRestore(source: string): void {
    this.restoreStatements.set(splitSqlStatements(source));
    this.restoreIndex.set(0);
    this.restoreErrors.set([]);
    this.restoreDone.set(false);
    this.restoreAborted = false;
  }

  executeRestore(profileId: number): void {
    if (this.restoreRunning() || this.restoreStatements().length === 0) {
      return;
    }
    this.restoreRunning.set(true);
    this.restoreDone.set(false);
    this.restoreErrors.set([]);
    this.restoreAborted = false;
    this.runNext(profileId);
  }

  private runNext(profileId: number): void {
    if (this.restoreAborted) {
      this.restoreRunning.set(false);
      return;
    }
    const index = this.restoreIndex();
    const statement = this.restoreStatements()[index];
    if (statement === undefined) {
      this.restoreRunning.set(false);
      this.restoreDone.set(true);
      return;
    }

    const requestId = `restore-${Date.now().toString(36)}-${index}`;
    this.restoreRequestId = requestId;
    this.restoreSubscription = this.api
      .runQuery({ profile_id: profileId, sql: statement }, requestId)
      .subscribe({
        next: () => {
          this.restoreIndex.update((value) => value + 1);
          this.runNext(profileId);
        },
        error: (error: unknown) => {
          const failure = toQueryError(error);
          this.restoreErrors.update((errors) => [
            ...errors,
            { ...failure, index, statement },
          ]);
          this.restoreRunning.set(false);
          this.restoreDone.set(true);
        },
      });
  }

  stopRestore(): void {
    this.restoreAborted = true;
    if (this.restoreRequestId) {
      this.api
        .cancelQuery(this.restoreRequestId)
        .subscribe({ error: () => undefined });
    }
    this.restoreSubscription?.unsubscribe();
    this.restoreRunning.set(false);
  }
}

export function buildBackupSql(tables: BackupTable[], meta: BackupMeta): string {
  const lines: string[] = [
    '-- Rusty PostgreSQL admin backup',
    `-- Database: ${meta.database}`,
    `-- Generated: ${meta.generatedAt}`,
    '-- Data rows are capped at 1000 per table.',
    '',
    'BEGIN;',
    '',
  ];

  for (const table of tables) {
    if (table.columns.length === 0) {
      continue;
    }
    const qualified = `${quoteIdent(table.schema)}.${quoteIdent(table.name)}`;
    const columns = table.columns
      .map((column) => {
        const parts = [`  ${quoteIdent(column.name)} ${column.type}`];
        if (column.notNull) {
          parts.push('NOT NULL');
        }
        if (column.defaultExpr) {
          parts.push(`DEFAULT ${column.defaultExpr}`);
        }
        return parts.join(' ');
      })
      .join(',\n');

    lines.push(`-- Table ${qualified}`);
    lines.push(`CREATE TABLE ${qualified} (`);
    lines.push(columns);
    lines.push(');');
    lines.push('');

    if (table.rows.length > 0) {
      const columnList = table.columns.map((column) => quoteIdent(column.name)).join(', ');
      for (const row of table.rows) {
        const values = table.columns
          .map((column, index) => sqlLiteral(row[index] ?? null, column.type))
          .join(', ');
        lines.push(`INSERT INTO ${qualified} (${columnList}) VALUES (${values});`);
      }
      lines.push('');
    }
  }

  lines.push('COMMIT;', '');
  return lines.join('\n');
}

export function sqlLiteral(value: Cell, type: string): string {
  if (value === null) {
    return 'NULL';
  }
  const lowerType = type.toLowerCase();
  const trimmed = value.trim();

  if (
    /^(smallint|integer|bigint|numeric|decimal|real|double precision|oid)/.test(lowerType) &&
    /^[-+]?\d+(\.\d+)?([eE][-+]?\d+)?$/.test(trimmed)
  ) {
    return trimmed;
  }

  if (lowerType === 'boolean' && /^(t|f|true|false)$/i.test(trimmed)) {
    return /^(t|true)$/i.test(trimmed) ? 'TRUE' : 'FALSE';
  }

  return `'${value.replace(/'/g, "''")}'`;
}

export function quoteIdent(value: string): string {
  return `"${value.replace(/"/g, '""')}"`;
}

/** Splits SQL on top-level semicolons, respecting strings, dollar quotes and comments. */
export function splitSqlStatements(source: string): string[] {
  const statements: string[] = [];
  let current = '';
  let index = 0;
  let single = false;
  let double = false;
  let lineComment = false;
  let blockComment = false;
  let dollarTag: string | null = null;

  const push = (): void => {
    const trimmed = current.trim();
    if (trimmed.length > 0 && hasCode(trimmed)) {
      statements.push(trimmed);
    }
    current = '';
  };

  while (index < source.length) {
    const char = source[index];
    const next = source[index + 1];

    if (lineComment) {
      current += char;
      if (char === '\n') {
        lineComment = false;
      }
      index += 1;
      continue;
    }

    if (blockComment) {
      current += char;
      if (char === '*' && next === '/') {
        current += '/';
        index += 2;
        blockComment = false;
      } else {
        index += 1;
      }
      continue;
    }

    if (dollarTag) {
      if (source.startsWith(dollarTag, index)) {
        current += dollarTag;
        index += dollarTag.length;
        dollarTag = null;
      } else {
        current += char;
        index += 1;
      }
      continue;
    }

    if (single) {
      current += char;
      if (char === "'") {
        if (next === "'") {
          current += next;
          index += 2;
        } else {
          single = false;
          index += 1;
        }
      } else {
        index += 1;
      }
      continue;
    }

    if (double) {
      current += char;
      if (char === '"') {
        if (next === '"') {
          current += next;
          index += 2;
        } else {
          double = false;
          index += 1;
        }
      } else {
        index += 1;
      }
      continue;
    }

    if (char === '-' && next === '-') {
      current += '--';
      index += 2;
      lineComment = true;
      continue;
    }

    if (char === '/' && next === '*') {
      current += '/*';
      index += 2;
      blockComment = true;
      continue;
    }

    if (char === "'") {
      single = true;
      current += char;
      index += 1;
      continue;
    }

    if (char === '"') {
      double = true;
      current += char;
      index += 1;
      continue;
    }

    if (char === '$') {
      const match = /^(\$[A-Za-z_][A-Za-z0-9_]*\$|\$\$)/.exec(source.slice(index));
      if (match) {
        dollarTag = match[1];
        current += dollarTag;
        index += dollarTag.length;
        continue;
      }
    }

    if (char === ';') {
      push();
      index += 1;
      continue;
    }

    current += char;
    index += 1;
  }

  push();
  return statements;
}

function hasCode(statement: string): boolean {
  return statement
    .replace(/--[^\n]*/g, '')
    .replace(/\/\*[\s\S]*?\*\//g, '')
    .trim().length > 0;
}

function tableListSql(): string {
  return `SELECT n.nspname AS schema, c.relname AS name
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p')
            AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            AND n.nspname NOT LIKE 'pg_toast%'
          ORDER BY 1, 2
          LIMIT 100`;
}

function columnsSql(table: TableRef): string {
  return `SELECT a.attname,
                 format_type(a.atttypid, a.atttypmod) AS type,
                 a.attnotnull,
                 pg_get_expr(d.adbin, d.adrelid) AS default_expr
          FROM pg_attribute a
          JOIN pg_class c ON c.oid = a.attrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace
          LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
          WHERE n.nspname = ${literal(table.schema)}
            AND c.relname = ${literal(table.name)}
            AND a.attnum > 0
            AND NOT a.attisdropped
          ORDER BY a.attnum`;
}

function dataSql(table: TableRef): string {
  return `SELECT * FROM ${quoteIdent(table.schema)}.${quoteIdent(table.name)} LIMIT ${DATA_ROW_LIMIT}`;
}

function literal(value: string): string {
  return `'${value.replace(/'/g, "''")}'`;
}
