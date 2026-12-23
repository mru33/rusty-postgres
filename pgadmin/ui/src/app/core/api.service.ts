import { HttpClient, HttpEvent, HttpHeaders } from '@angular/common/http';
import { Injectable, inject, signal } from '@angular/core';
import { Observable, tap } from 'rxjs';
import { environment } from '../../environments/environment';
import {
  AdminUser,
  AuditPage,
  BackupRequest,
  CancelResponse,
  ConnectionProfile,
  ConnectionTestResult,
  CreateUserRequest,
  Credentials,
  Health,
  Job,
  JobsResponse,
  NewProfile,
  QueryRequest,
  QueryResult,
  RestorePreview,
  RestoreResponse,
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

  /** Streams a backup archive, reporting download progress when available. */
  backupServer(id: number, request: BackupRequest): Observable<HttpEvent<Blob>> {
    return this.http.post(this.url(`/api/servers/${id}/backup`), request, {
      ...this.mutation(),
      responseType: 'blob',
      observe: 'events',
      reportProgress: true,
    });
  }

  previewRestore(id: number, archive: Blob): Observable<RestorePreview> {
    return this.http.post<RestorePreview>(
      this.url(`/api/servers/${id}/restore/preview`),
      archive,
      this.uploadOptions(),
    );
  }

  restoreServer(
    id: number,
    archive: Blob,
    singleTransaction: boolean,
  ): Observable<RestoreResponse> {
    const query = singleTransaction ? '?single_transaction=1' : '';
    return this.http.post<RestoreResponse>(
      this.url(`/api/servers/${id}/restore${query}`),
      archive,
      this.uploadOptions(),
    );
  }

  listJobs(): Observable<JobsResponse> {
    return this.http.get<JobsResponse>(this.url('/api/jobs'), this.credentials());
  }

  getJob(id: string): Observable<Job> {
    return this.http.get<Job>(
      this.url(`/api/jobs/${encodeURIComponent(id)}`),
      this.credentials(),
    );
  }

  cancelJob(id: string): Observable<Job> {
    return this.http.post<Job>(
      this.url(`/api/jobs/${encodeURIComponent(id)}/cancel`),
      null,
      this.mutation(),
    );
  }

  private url(path: string): string {
    return `${this.baseUrl}${path}`;
  }

  private credentials(): { withCredentials: true } {
    return { withCredentials: true };
  }

  private uploadOptions(): { withCredentials: true; headers: HttpHeaders } {
    const options = this.mutation();
    return {
      withCredentials: true,
      headers: options.headers.set('Content-Type', 'application/octet-stream'),
    };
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
