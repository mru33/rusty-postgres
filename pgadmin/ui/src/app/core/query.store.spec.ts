import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { QueryStore } from './query.store';

describe('QueryStore', () => {
  let store: QueryStore;
  let http: HttpTestingController;

  beforeEach(() => {
    localStorage.clear();
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(QueryStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('runs the active tab, keeps its result and records history', () => {
    const id = store.activeId();
    store.updateSql(id, 'select 1');
    store.run(1);

    const request = http.expectOne('/api/query');
    expect(request.request.method).toBe('POST');
    expect(request.request.body).toEqual({ profile_id: 1, sql: 'select 1' });
    expect(request.request.headers.get('X-Request-Id')).toBeTruthy();
    request.flush({
      columns: [{ name: '?column?', type_oid: 23 }],
      rows: [['1']],
      command: 'SELECT 1',
      elapsed_ms: 3,
    });

    expect(store.activeTab()?.running).toBe(false);
    expect(store.activeTab()?.requestId).toBeNull();
    expect(store.activeTab()?.result?.command).toBe('SELECT 1');
    expect(store.history()[0].ok).toBe(true);

    TestBed.tick();
    const persisted = JSON.parse(localStorage.getItem('rusty.queryHistory') ?? '[]') as unknown[];
    expect(persisted.length).toBe(1);
  });

  it('keeps results per tab', () => {
    const first = store.activeId();
    store.updateSql(first, 'select 1');
    store.run(1);
    http
      .expectOne('/api/query')
      .flush({ columns: [], rows: [], command: 'SELECT A', elapsed_ms: 1 });

    const second = store.addTab('select 2');
    expect(store.activeId()).toBe(second);
    store.run(1);
    http
      .expectOne('/api/query')
      .flush({ columns: [], rows: [], command: 'SELECT B', elapsed_ms: 2 });

    expect(store.tabs()[0].result?.command).toBe('SELECT A');
    expect(store.tabs()[1].result?.command).toBe('SELECT B');
  });

  it('tracks the request id and cancels through the server', () => {
    const id = store.activeId();
    store.updateSql(id, 'select pg_sleep(10)');
    store.run(1);

    const query = http.expectOne('/api/query');
    const requestId = store.activeTab()?.requestId;
    expect(requestId).toBeTruthy();
    expect(query.request.headers.get('X-Request-Id')).toBe(requestId);

    let cancelled = false;
    store.cancel()?.subscribe((response) => (cancelled = response.cancelled));

    const cancel = http.expectOne('/api/query/cancel');
    expect(cancel.request.method).toBe('POST');
    expect(cancel.request.body).toEqual({ request_id: requestId });
    cancel.flush({ cancelled: true });

    query.flush(
      { error: 'canceling statement due to user request', status: 400, sqlstate: '57014' },
      { status: 400, statusText: 'Bad Request' },
    );

    expect(cancelled).toBe(true);
    expect(store.activeTab()?.running).toBe(false);
    expect(store.activeTab()?.cancelling).toBe(false);
    expect(store.activeTab()?.error?.sqlstate).toBe('57014');
  });

  it('bumps the DDL version only for schema-changing commands', () => {
    const id = store.activeId();
    store.updateSql(id, 'create table t (id int)');
    store.run(1);
    http
      .expectOne('/api/query')
      .flush({ columns: [], rows: [], command: 'CREATE TABLE', elapsed_ms: 1 });
    expect(store.ddlVersion()).toBe(1);

    store.updateSql(id, 'select 1');
    store.run(1);
    http
      .expectOne('/api/query')
      .flush({ columns: [], rows: [], command: 'SELECT 1', elapsed_ms: 1 });
    expect(store.ddlVersion()).toBe(1);
  });

  it('appends a table template to the active tab', () => {
    const id = store.activeId();
    store.updateSql(id, 'select 1;');
    store.appendSql(id, 'SELECT * FROM "public"."users" LIMIT 100;');

    expect(store.activeTab()?.sql).toBe(
      'select 1;\n\nSELECT * FROM "public"."users" LIMIT 100;',
    );
  });
});
