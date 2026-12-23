import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import {
  BackupStore,
  BackupTable,
  buildBackupSql,
  splitSqlStatements,
} from './backup.store';

const EMPTY_RESULT = { columns: [], rows: [], command: 'SELECT', elapsed_ms: 1 };

describe('backup utilities', () => {
  it('builds pg_dump-style DDL and INSERT statements', () => {
    const tables: BackupTable[] = [
      {
        schema: 'public',
        name: 'users',
        columns: [
          { name: 'id', type: 'integer', notNull: true, defaultExpr: null },
          { name: 'name', type: 'text', notNull: false, defaultExpr: "'anon'" },
          { name: 'active', type: 'boolean', notNull: false, defaultExpr: 'true' },
        ],
        rows: [
          ['1', "O'Brien", 't'],
          ['2', null, 'f'],
        ],
      },
    ];

    const sql = buildBackupSql(tables, {
      database: 'app',
      generatedAt: '2026-01-01T00:00:00.000Z',
    });

    expect(sql).toContain('BEGIN;');
    expect(sql).toContain('CREATE TABLE "public"."users" (');
    expect(sql).toContain('"id" integer NOT NULL');
    expect(sql).toContain('"name" text DEFAULT \'anon\'');
    expect(sql).toContain(
      `INSERT INTO "public"."users" ("id", "name", "active") VALUES (1, 'O''Brien', TRUE);`,
    );
    expect(sql).toContain(
      `INSERT INTO "public"."users" ("id", "name", "active") VALUES (2, NULL, FALSE);`,
    );
    expect(sql.trimEnd().endsWith('COMMIT;')).toBe(true);
  });

  it('splits statements on top-level semicolons only', () => {
    const source = `CREATE TABLE t (id int);
INSERT INTO t VALUES ('a;b');
-- a comment; stays attached
INSERT INTO t VALUES ('it''s');
DO $$
BEGIN
  RAISE NOTICE 'x;y';
END $$;
/* block; comment */
SELECT "a;b" FROM t;`;

    const statements = splitSqlStatements(source);
    expect(statements.length).toBe(5);
    expect(statements[1]).toContain("'a;b'");
    expect(statements[2]).toContain('-- a comment');
    expect(statements[3]).toContain('RAISE NOTICE');
    expect(statements[4]).toContain('SELECT "a;b"');
  });
});

describe('restore progress', () => {
  let store: BackupStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(BackupStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('executes statements one by one and advances progress', () => {
    store.loadRestore('select 1; select 2;');
    expect(store.restoreStatements().length).toBe(2);

    store.executeRestore(1);
    const first = http.expectOne('/api/query');
    expect(first.request.body.sql).toBe('select 1');
    first.flush(EMPTY_RESULT);

    const second = http.expectOne('/api/query');
    expect(second.request.body.sql).toBe('select 2');
    second.flush(EMPTY_RESULT);

    expect(store.restoreProgress()).toEqual({ done: 2, total: 2, percent: 100 });
    expect(store.restoreRunning()).toBe(false);
    expect(store.restoreDone()).toBe(true);
  });

  it('stops on the first failing statement and keeps its SQLSTATE', () => {
    store.loadRestore('select 1; select broken; select 3;');
    store.executeRestore(1);
    http.expectOne('/api/query').flush(EMPTY_RESULT);

    http.expectOne('/api/query').flush(
      { error: 'syntax error', status: 400, sqlstate: '42601' },
      { status: 400, statusText: 'Bad Request' },
    );

    expect(store.restoreIndex()).toBe(1);
    expect(store.restoreRunning()).toBe(false);
    expect(store.restoreErrors().length).toBe(1);
    expect(store.restoreErrors()[0].sqlstate).toBe('42601');
    expect(store.restoreErrors()[0].statement).toBe('select broken');
  });
});
