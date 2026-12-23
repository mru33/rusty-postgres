import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { CatalogStore } from './catalog.store';
import { ConnectionProfile } from './models';

const PROFILE: ConnectionProfile = {
  id: 1,
  name: 'Local',
  host: '127.0.0.1',
  port: 5432,
  user: 'postgres',
  database: 'appdb',
  has_password: false,
  read_only: true,
};

describe('CatalogStore', () => {
  let store: CatalogStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(CatalogStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('lazily loads database, schemas and objects', () => {
    store.setProfile(PROFILE);
    expect(store.loading()).toBe(true);

    const root = http.expectOne('/api/query');
    expect(root.request.method).toBe('POST');
    expect(root.request.body.profile_id).toBe(1);
    expect(root.request.body.sql).toContain('current_database');
    root.flush({
      columns: [{ name: 'database', type_oid: 19 }],
      rows: [['appdb']],
      command: 'SELECT 1',
      elapsed_ms: 1,
    });

    expect(store.loading()).toBe(false);
    expect(store.nodes().length).toBe(1);

    const database = store.nodes()[0];
    expect(database.kind).toBe('database');
    store.toggle(database.id);

    const schemas = http.expectOne('/api/query');
    expect(schemas.request.body.sql).toContain('pg_namespace');
    schemas.flush({
      columns: [{ name: 'nspname', type_oid: 19 }],
      rows: [['public'], ['app']],
      command: 'SELECT 2',
      elapsed_ms: 1,
    });

    expect(store.nodes().filter((node) => node.kind === 'schema').length).toBe(2);
    const publicSchema = store.nodes().find((node) => node.label === 'public');
    expect(publicSchema).toBeDefined();
    store.toggle(publicSchema!.id);

    const objects = http.expectOne('/api/query');
    expect(objects.request.body.sql).toContain("n.nspname = 'public'");
    objects.flush({
      columns: [],
      rows: [
        ['table', 'users', ''],
        ['view', 'active_users', ''],
        ['function', 'count_users', 'integer'],
      ],
      command: 'SELECT 3',
      elapsed_ms: 1,
    });

    const children = store.nodes().filter((node) => node.parentId === publicSchema!.id);
    expect(children.map((node) => node.kind)).toEqual(['table', 'view', 'function']);
    expect(store.visibleNodes().length).toBeGreaterThan(3);
  });

  it('refreshes the tree from the root after DDL', () => {
    store.setProfile(PROFILE);
    http.expectOne('/api/query').flush({
      columns: [],
      rows: [['appdb']],
      command: 'SELECT 1',
      elapsed_ms: 1,
    });
    store.toggle(store.nodes()[0].id);
    http
      .expectOne('/api/query')
      .flush({ columns: [], rows: [['public']], command: 'SELECT 2', elapsed_ms: 1 });
    expect(store.nodes().length).toBe(2);

    store.refresh();

    const refreshed = http.expectOne('/api/query');
    expect(refreshed.request.body.sql).toContain('current_database');
    refreshed.flush({
      columns: [],
      rows: [['appdb']],
      command: 'SELECT 1',
      elapsed_ms: 1,
    });

    expect(store.nodes().length).toBe(1);
    expect(store.nodes()[0].kind).toBe('database');
    expect(store.selectedId()).toBeNull();
  });

  it('keeps SQLSTATE details from catalog failures', () => {
    store.setProfile(PROFILE);
    http.expectOne('/api/query').flush(
      { error: 'relation "missing" does not exist', status: 400, sqlstate: '42P01' },
      { status: 400, statusText: 'Bad Request' },
    );

    expect(store.error()?.sqlstate).toBe('42P01');
    expect(store.error()?.message).toContain('missing');
    expect(store.loading()).toBe(false);
  });
});
