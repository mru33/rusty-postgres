import { HttpClient, HttpHeaders } from '@angular/common/http';
import { Injectable, inject, signal } from '@angular/core';
import { Observable, tap } from 'rxjs';
import { environment } from '../../environments/environment';
import {
  ConnectionProfile,
  Credentials,
  Health,
  NewProfile,
  QueryRequest,
  QueryResult,
  ServersResponse,
  SessionResponse,
  Status,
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

  runQuery(request: QueryRequest): Observable<QueryResult> {
    return this.http.post<QueryResult>(this.url('/api/query'), request, this.mutation());
  }

  private url(path: string): string {
    return `${this.baseUrl}${path}`;
  }

  private credentials(): { withCredentials: true } {
    return { withCredentials: true };
  }

  private mutation(): { withCredentials: true; headers: HttpHeaders } {
    const token = this.csrfToken();
    return {
      withCredentials: true,
      headers: token ? new HttpHeaders({ 'X-CSRF-Token': token }) : new HttpHeaders(),
    };
  }
}
