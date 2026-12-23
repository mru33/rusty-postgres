import { TestBed } from '@angular/core/testing';
import { SavedQueriesStore } from './saved-queries.store';

describe('SavedQueriesStore', () => {
  let store: SavedQueriesStore;

  beforeEach(() => {
    localStorage.clear();
    TestBed.configureTestingModule({});
    store = TestBed.inject(SavedQueriesStore);
  });

  it('creates, renames, reads and deletes snippets and persists them', () => {
    const first = store.save('First', 'select 1;');
    const second = store.save('Second', 'select 2;');
    expect(store.queries().length).toBe(2);

    store.rename(first!.id, 'Renamed');
    expect(store.find(first!.id)?.name).toBe('Renamed');

    store.remove(second!.id);
    expect(store.queries().length).toBe(1);

    TestBed.tick();
    const persisted = JSON.parse(localStorage.getItem('rusty.savedQueries') ?? '[]') as {
      name: string;
    }[];
    expect(persisted.length).toBe(1);
    expect(persisted[0].name).toBe('Renamed');
  });

  it('ignores empty SQL', () => {
    expect(store.save('Empty', '   ')).toBeNull();
    expect(store.queries().length).toBe(0);
  });
});
