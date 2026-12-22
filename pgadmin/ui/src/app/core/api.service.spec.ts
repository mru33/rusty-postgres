import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { ApiService } from './api.service';

describe('ApiService', () => {
  let service: ApiService;
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    service = TestBed.inject(ApiService);
    http = TestBed.inject(HttpTestingController);
  });

  afterEach(() => http.verify());

  it('loads health with credentials', () => {
    let status: string | undefined;
    service.health().subscribe((health) => (status = health.status));

    const request = http.expectOne('/api/health');
    expect(request.request.method).toBe('GET');
    expect(request.request.withCredentials).toBe(true);
    request.flush({ status: 'ok', version: '0.1.0', uptime_seconds: 12 });

    expect(status).toBe('ok');
  });

  it('lists connection profiles', () => {
    let count = -1;
    service
      .listServers()
      .subscribe((response) => (count = response.servers.length));

    const request = http.expectOne('/api/servers');
    expect(request.request.method).toBe('GET');
    expect(request.request.withCredentials).toBe(true);
    request.flush({
      servers: [
        {
          id: 1,
          name: 'Local',
          host: '127.0.0.1',
          port: 5432,
          user: 'postgres',
          database: 'postgres',
          has_password: false,
          read_only: true,
        },
      ],
    });

    expect(count).toBe(1);
  });

  it('stores the CSRF token from login and sends it with query mutations', () => {
    service.login({ username: 'admin', password: 'secret' }).subscribe();
    const login = http.expectOne('/api/session');
    expect(login.request.method).toBe('POST');
    expect(login.request.withCredentials).toBe(true);
    expect(login.request.body).toEqual({ username: 'admin', password: 'secret' });
    login.flush({ authenticated: true, csrf_token: 'csrf-123', expires_in: 3600 });

    expect(service.csrfToken()).toBe('csrf-123');

    service.runQuery({ profile_id: 7, sql: 'select 1' }).subscribe();
    const query = http.expectOne('/api/query');
    expect(query.request.method).toBe('POST');
    expect(query.request.withCredentials).toBe(true);
    expect(query.request.headers.get('X-CSRF-Token')).toBe('csrf-123');
    expect(query.request.body).toEqual({ profile_id: 7, sql: 'select 1' });
    query.flush({ columns: [], rows: [], command: 'SELECT', elapsed_ms: 2 });
  });

  it('clears the CSRF token after logout', () => {
    service.login({ username: 'admin', password: 'secret' }).subscribe();
    http
      .expectOne('/api/session')
      .flush({ authenticated: true, csrf_token: 'csrf-123', expires_in: 3600 });

    service.logout().subscribe();
    const logout = http.expectOne('/api/session');
    expect(logout.request.method).toBe('DELETE');
    expect(logout.request.headers.get('X-CSRF-Token')).toBe('csrf-123');
    logout.flush(null, { status: 204, statusText: 'No Content' });

    expect(service.csrfToken()).toBeNull();
  });
});
