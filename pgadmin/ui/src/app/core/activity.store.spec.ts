import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { ActivityStore } from './activity.store';

const SESSION_RESULT = {
  columns: [],
  rows: [
    ['10', 'alice', 'app', 'active', 'Lock', 'relation', 'select * from t', '120', 'client backend'],
    ['11', 'bob', 'app', 'idle', '', '', '', '0', 'client backend'],
    ['12', 'carol', 'app', 'active', 'IO', 'DataFileRead', 'select 1', '50', 'client backend'],
  ],
  command: 'SELECT 3',
  elapsed_ms: 2,
};

describe('ActivityStore', () => {
  let store: ActivityStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(ActivityStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('refreshes sessions, states and wait events from pg_stat_activity', () => {
    store.load(1);
    const first = http.expectOne('/api/query');
    expect(first.request.body.sql).toContain('pg_stat_activity');
    first.flush(SESSION_RESULT);

    expect(store.sessions().length).toBe(3);
    expect(store.runningQueries().length).toBe(2);
    expect(store.states()).toContainEqual({ label: 'active', count: 2 });
    expect(store.waitEvents().map((event) => event.label)).toContain('Lock: relation');
    expect(store.lastUpdated()).not.toBeNull();

    store.load(1);
    http.expectOne('/api/query').flush({
      ...SESSION_RESULT,
      rows: [['20', 'dave', 'app', 'idle', '', '', '', '0', 'client backend']],
    });

    expect(store.sessions().length).toBe(1);
    expect(store.runningQueries().length).toBe(0);
  });

  it('surfaces terminate errors with their SQLSTATE', () => {
    store.terminate(1, 42);
    const request = http.expectOne('/api/query');
    expect(request.request.body.sql).toContain('pg_terminate_backend(42)');
    request.flush(
      { error: 'permission denied', status: 403, sqlstate: '42501' },
      { status: 403, statusText: 'Forbidden' },
    );

    expect(store.terminatingPid()).toBeNull();
    expect(store.terminateError()?.sqlstate).toBe('42501');
    expect(store.terminateMessage()).toBeNull();
  });
});
