import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { ConnectionProfile, ConnectionTestResult } from './models';
import { ProfilesStore } from './profiles.store';

const PROFILE: ConnectionProfile = {
  id: 1,
  name: 'Local',
  host: '127.0.0.1',
  port: 5432,
  user: 'postgres',
  database: 'postgres',
  has_password: true,
  read_only: true,
};

describe('ProfilesStore', () => {
  let store: ProfilesStore;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    store = TestBed.inject(ProfilesStore);
    http = TestBed.inject(HttpTestingController);
    store.servers.set([PROFILE]);
  });

  afterEach(() => http.verify());

  it('updates a profile from the server response', () => {
    let returned: ConnectionProfile | undefined;
    store
      .update(1, {
        name: 'Renamed',
        host: 'db.internal',
        port: 5433,
        user: 'admin',
        database: 'app',
        read_only: false,
      })
      .subscribe((profile) => (returned = profile));

    const request = http.expectOne('/api/servers/1');
    expect(request.request.method).toBe('PUT');
    expect(request.request.withCredentials).toBe(true);
    expect(request.request.body.name).toBe('Renamed');
    request.flush({
      ...PROFILE,
      name: 'Renamed',
      host: 'db.internal',
      port: 5433,
      user: 'admin',
      database: 'app',
      read_only: false,
    });

    expect(returned?.name).toBe('Renamed');
    expect(store.servers()[0].name).toBe('Renamed');
    expect(store.servers()[0].read_only).toBe(false);
  });

  it('deletes a profile and disconnects it when active', () => {
    store.connect(1);
    let completed = false;
    store.delete(1).subscribe(() => (completed = true));

    const request = http.expectOne('/api/servers/1');
    expect(request.request.method).toBe('DELETE');
    request.flush(null, { status: 204, statusText: 'No Content' });

    expect(completed).toBe(true);
    expect(store.servers()).toEqual([]);
    expect(store.activeProfileId()).toBeNull();
  });

  it('tests a connection and stores the server version', () => {
    let returned: ConnectionTestResult | undefined;
    store.test(1).subscribe((result) => (returned = result));

    const request = http.expectOne('/api/servers/1/test');
    expect(request.request.method).toBe('POST');
    expect(request.request.withCredentials).toBe(true);
    request.flush({ ok: true, server_version: 'PostgreSQL 16.2' });

    expect(returned?.ok).toBe(true);
    expect(store.testResult()?.server_version).toBe('PostgreSQL 16.2');
    expect(store.testingId()).toBeNull();
  });

  it('normalizes a failed connection test with its SQLSTATE', () => {
    store.test(1).subscribe({ error: () => undefined });
    http
      .expectOne('/api/servers/1/test')
      .flush(
        { ok: false, error: 'password authentication failed', sqlstate: '28P01' },
        { status: 401, statusText: 'Unauthorized' },
      );

    expect(store.testResult()).toEqual({
      ok: false,
      error: 'password authentication failed',
      sqlstate: '28P01',
    });
  });
});
