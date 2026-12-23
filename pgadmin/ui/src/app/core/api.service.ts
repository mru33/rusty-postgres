import { HttpClient, HttpHeaders } from '@angular/common/http';
import { Injectable, inject, signal } from '@angular/core';
import { Observable, tap } from 'rxjs';
import { environment } from '../../environments/environment';
import {
  AdminUser,
  AuditPage,
  CancelResponse,
  ConnectionProfile,
  ConnectionTestResult,
  CreateUserRequest,
  Credentials,
  Health,
  NewProfile,
  QueryRequest,
  QueryResult,
  ServersResponse,
  SessionResponse,
  Status,
  UserRole,
  UsersResponse,
} from './models';

/**
 * Typed client for the Rusty PostgreSQL admin API.
 *
 * The backend authenticates with an HttpOnly session cookie and protects every
 * mutation (except login) with an `X-CSRF-Token` header. The token is returned
 * by `POST /api/session`, kept in a signal here and attached to mutations.
 */
@Injectable({ providedIn: 'root' })
export class ApiService {
  private readonly http = inject(HttpClient);
  private readonly baseUrl = environment.apiBaseUrl;

  /** CSRF token for the current session, or null before login. */
  readonly csrfToken = signal<string | null>(null);

  health(): Observable<Health> {
    return this.http.get<Health>(this.url('/api/health'), this.credentials());
  }

  status(): Observable<Status> {
    return this.http.get<Status>(this.url('/api/status'), this.credentials());
  }

  login(credentials: Credentials): Observable<SessionResponse> {
    return this.http
      .post<SessionResponse>(this.url('/api/session'), credentials, this.credentials())
      .pipe(tap((session) => this.csrfToken.set(session.csrf_token)));
  }

  logout(): Observable<void> {
    return this.http
      .delete<void>(this.url('/api/session'), this.mutation())
      .pipe(tap(() => this.csrfToken.set(null)));
  }

  listServers(): Observable<ServersResponse> {
    return this.http.get<ServersResponse>(this.url('/api/servers'), this.credentials());
  }

  createServer(profile: NewProfile): Observable<ConnectionProfile> {
    return this.http.post<ConnectionProfile>(
      this.url('/api/servers'),
      profile,
      this.mutation(),
    );
  }

  updateServer(id: number, profile: NewProfile): Observable<ConnectionProfile> {
    return this.http.put<ConnectionProfile>(
      this.url(`/api/servers/${id}`),
      profile,
      this.mutation(),
    );
  }

  deleteServer(id: number): Observable<void> {
    return this.http.delete<void>(this.url(`/api/servers/${id}`), this.mutation());
  }

  testServer(id: number): Observable<ConnectionTestResult> {
    return this.http.post<ConnectionTestResult>(
      this.url(`/api/servers/${id}/test`),
      {},
      this.mutation(),
    );
  }

  runQuery(request: QueryRequest, requestId?: string): Observable<QueryResult> {
    return this.http.post<QueryResult>(
      this.url('/api/query'),
      request,
      this.mutation(requestId),
    );
  }

  cancelQuery(requestId: string): Observable<CancelResponse> {
    return this.http.post<CancelResponse>(
      this.url('/api/query/cancel'),
      { request_id: requestId },
      this.mutation(),
    );
  }

  listUsers(): Observable<UsersResponse> {
    return this.http.get<UsersResponse>(this.url('/api/users'), this.credentials());
  }

  createUser(request: CreateUserRequest): Observable<AdminUser> {
    return this.http.post<AdminUser>(this.url('/api/users'), request, this.mutation());
  }

  updateUser(id: number, name: string): Observable<AdminUser> {
    return this.http.put<AdminUser>(this.url(`/api/users/${id}`), { name }, this.mutation());
  }

  deleteUser(id: number): Observable<void> {
    return this.http.delete<void>(this.url(`/api/users/${id}`), this.mutation());
  }

  changeUserPassword(id: number, password: string): Observable<void> {
    return this.http.post<void>(
      this.url(`/api/users/${id}/password`),
      { password },
      this.mutation(),
    );
  }

  changeUserRole(id: number, role: UserRole): Observable<AdminUser> {
    return this.http.post<AdminUser>(
      this.url(`/api/users/${id}/role`),
      { role },
      this.mutation(),
    );
  }

  setUserEnabled(id: number, enabled: boolean): Observable<AdminUser> {
    return this.http.post<AdminUser>(
      this.url(`/api/users/${id}/enabled`),
      { enabled },
      this.mutation(),
    );
  }

  audit(offset: number, limit: number): Observable<AuditPage> {
    return this.http.get<AuditPage>(
      this.url(`/api/audit?offset=${offset}&limit=${limit}`),
      this.credentials(),
    );
  }

  metrics(): Observable<string> {
    return this.http.get(this.url('/metrics'), {
      withCredentials: true,
      responseType: 'text',
    });
  }

  private url(path: string): string {
    return `${this.baseUrl}${path}`;
  }

  private credentials(): { withCredentials: true } {
    return { withCredentials: true };
  }

  private mutation(requestId?: string): { withCredentials: true; headers: HttpHeaders } {
    const token = this.csrfToken();
    let headers = new HttpHeaders();
    if (token) {
      headers = headers.set('X-CSRF-Token', token);
    }
    if (requestId) {
      headers = headers.set('X-Request-Id', requestId);
    }
    return { withCredentials: true, headers };
  }
}
