import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { AuditStore } from './audit.store';
import { AuditEntry } from './models';

const ENTRIES: AuditEntry[] = [
  {
    id: 1,
    at: 1000,
    actor_id: 1,
    actor_name: 'alice',
    action: 'login',
    target: 'alice',
    outcome: 'success',
    detail: null,
  },
  {
    id: 2,
    at: 2000,
    actor_id: 1,
    actor_name: 'alice',
    action: 'user.create',
    target: 'bob',
    outcome: 'success',
    detail: 'operator',
  },
  {
    id: 3,
    at: 3000,
    actor_id: 2,
    actor_name: 'bob',
    action: 'user.role',
    target: 'carol',
    outcome: 'failure',
    detail: 'cannot demote the last administrator',
  },
  {
    id: 4,
    at: 4000,
    actor_id: 2,
    actor_name: 'bob',
    action: 'profile.create',
    target: '7',
    outcome: 'success',
    detail: 'Local',
  },
];

describe('AuditStore', () => {
  let store: AuditStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(AuditStore);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('loads a page and paginates with offset/limit', () => {
    store.load();
    const first = http.expectOne('/api/audit?offset=0&limit=50');
    first.flush({ entries: ENTRIES, total: 120, offset: 0, limit: 50 });

    expect(store.page()).toBe(1);
    expect(store.pageCount()).toBe(3);
    expect(store.entries().length).toBe(4);

    store.nextPage();
    const second = http.expectOne('/api/audit?offset=50&limit=50');
    second.flush({ entries: [], total: 120, offset: 50, limit: 50 });
    expect(store.page()).toBe(2);

    store.previousPage();
    http
      .expectOne('/api/audit?offset=0&limit=50')
      .flush({ entries: ENTRIES, total: 120, offset: 0, limit: 50 });
    expect(store.page()).toBe(1);
  });

  it('filters by event class, user and time range', () => {
    store.entries.set(ENTRIES);

    store.eventClass.set('user');
    expect(store.filteredEntries().map((entry) => entry.id)).toEqual([2, 3]);

    store.eventClass.set('all');
    store.userFilter.set('bob');
    // Matches entries where bob is the actor (3, 4) or the target (2).
    expect(store.filteredEntries().map((entry) => entry.id)).toEqual([2, 3, 4]);

    store.userFilter.set('');
    store.from.set(localInput(1500));
    store.to.set(localInput(3500));
    expect(store.filteredEntries().map((entry) => entry.id)).toEqual([2, 3]);

    store.clearFilters();
    expect(store.filteredEntries().length).toBe(4);
  });

  it('exports the filtered page as CSV', () => {
    store.entries.set(ENTRIES);
    store.userFilter.set('bob');
    const csv = store.exportCsv();
    expect(csv.split('\n')[0]).toBe('id,at,actor,action,target,outcome,detail');
    expect(csv).toContain('user.role');
    expect(csv).toContain('cannot demote the last administrator');
    expect(csv).not.toContain('login');
  });
});

function localInput(seconds: number): string {
  const date = new Date(seconds * 1000);
  const pad = (value: number): string => String(value).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(
    date.getHours(),
  )}:${pad(date.getMinutes())}`;
}
