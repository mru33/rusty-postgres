import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { AdminUser } from './models';
import { UsersStore } from './users.store';

const USER: AdminUser = {
  id: 1,
  name: 'admin',
  role: 'admin',
  enabled: true,
  created_at: 1_700_000_000,
};

describe('UsersStore', () => {
  let store: UsersStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(UsersStore);
    http = TestBed.inject(HttpTestingController);
    store.users.set([USER]);
  });

  afterEach(() => http.verify());

  it('loads the user list', () => {
    store.load();
    http.expectOne('/api/users').flush({ users: [USER, { ...USER, id: 2, name: 'bob' }] });
    expect(store.users().length).toBe(2);
    expect(store.loading()).toBe(false);
  });

  it('creates a user from the server response', () => {
    store
      .create({ name: 'alice', password: 'secret', role: 'operator', enabled: true })
      .subscribe();

    const request = http.expectOne('/api/users');
    expect(request.request.method).toBe('POST');
    expect(request.request.body).toEqual({
      name: 'alice',
      password: 'secret',
      role: 'operator',
      enabled: true,
    });
    request.flush({ ...USER, id: 3, name: 'alice', role: 'operator' });

    expect(store.users().length).toBe(2);
    expect(store.users()[1].name).toBe('alice');
  });

  it('renames a user', () => {
    store.rename(1, 'root').subscribe();
    const request = http.expectOne('/api/users/1');
    expect(request.request.method).toBe('PUT');
    expect(request.request.body).toEqual({ name: 'root' });
    request.flush({ ...USER, name: 'root' });

    expect(store.users()[0].name).toBe('root');
  });

  it('changes role and enabled state', () => {
    store.changeRole(1, 'operator').subscribe();
    const role = http.expectOne('/api/users/1/role');
    expect(role.request.body).toEqual({ role: 'operator' });
    role.flush({ ...USER, role: 'operator' });
    expect(store.users()[0].role).toBe('operator');

    store.setEnabled(1, false).subscribe();
    const enabled = http.expectOne('/api/users/1/enabled');
    expect(enabled.request.body).toEqual({ enabled: false });
    enabled.flush({ ...USER, role: 'operator', enabled: false });
    expect(store.users()[0].enabled).toBe(false);
  });

  it('resets a password without changing the user list', () => {
    store.changePassword(1, 'new-secret').subscribe();
    const request = http.expectOne('/api/users/1/password');
    expect(request.request.method).toBe('POST');
    expect(request.request.body).toEqual({ password: 'new-secret' });
    request.flush(null, { status: 204, statusText: 'No Content' });

    expect(store.error()).toBeNull();
    expect(store.users().length).toBe(1);
  });

  it('deletes a user', () => {
    store.remove(1).subscribe();
    const request = http.expectOne('/api/users/1');
    expect(request.request.method).toBe('DELETE');
    request.flush(null, { status: 204, statusText: 'No Content' });

    expect(store.users()).toEqual([]);
  });

  it('keeps last-admin refusals in the error signal', () => {
    store.remove(1).subscribe({ error: () => undefined });
    http
      .expectOne('/api/users/1')
      .flush(
        { error: 'cannot remove the last administrator', status: 409 },
        { status: 409, statusText: 'Conflict' },
      );

    expect(store.error()?.message).toBe('cannot remove the last administrator');
    expect(store.error()?.status).toBe(409);
    expect(store.users().length).toBe(1);
  });
});
