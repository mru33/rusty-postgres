import { Injectable, computed, inject, signal } from '@angular/core';
import { ApiService } from './api.service';
import { toQueryError } from './api-error';
import { QueryError } from './models';

export interface ActivitySession {
  pid: number;
  user: string;
  database: string;
  state: string;
  waitEvent: string;
  query: string;
  durationMs: number;
  backendType: string;
}

const ACTIVITY_SQL = `SELECT pid,
       COALESCE(usename, '') AS user_name,
       COALESCE(datname, '') AS database,
       COALESCE(state, '') AS state,
       COALESCE(wait_event_type, '') AS wait_type,
       COALESCE(wait_event, '') AS wait_event,
       COALESCE(query, '') AS query,
       COALESCE(EXTRACT(EPOCH FROM (now() - query_start)) * 1000, 0)::bigint AS duration_ms,
       COALESCE(backend_type, '') AS backend_type
FROM pg_stat_activity
WHERE pid <> pg_backend_pid()
ORDER BY state, pid
LIMIT 200`;

/** Signals-based server activity state backed by pg_stat_activity. */
@Injectable({ providedIn: 'root' })
export class ActivityStore {
  private readonly api = inject(ApiService);
  private requestInFlight = false;

  readonly sessions = signal<ActivitySession[]>([]);
  readonly loading = signal(false);
  readonly error = signal<QueryError | null>(null);
  readonly lastUpdated = signal<Date | null>(null);

  readonly terminatingPid = signal<number | null>(null);
  readonly terminateError = signal<QueryError | null>(null);
  readonly terminateMessage = signal<string | null>(null);

  readonly runningQueries = computed(() =>
    this.sessions().filter((session) => session.state === 'active'),
  );

  readonly states = computed(() => countBy(this.sessions().map((session) => session.state || 'unknown')));

  readonly waitEvents = computed(() =>
    countBy(
      this.sessions()
        .map((session) => session.waitEvent)
        .filter((event) => event.length > 0),
    ),
  );

  load(profileId: number): void {
    if (this.requestInFlight) {
      return;
    }
    this.requestInFlight = true;
    this.loading.set(true);
    this.error.set(null);

    this.api.runQuery({ profile_id: profileId, sql: ACTIVITY_SQL }).subscribe({
      next: (result) => {
        this.sessions.set(result.rows.map(toSession));
        this.lastUpdated.set(new Date());
        this.loading.set(false);
        this.requestInFlight = false;
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
        this.requestInFlight = false;
      },
    });
  }

  clear(): void {
    this.sessions.set([]);
    this.error.set(null);
    this.lastUpdated.set(null);
  }

  terminate(profileId: number, pid: number): void {
    this.terminatingPid.set(pid);
    this.terminateError.set(null);
    this.terminateMessage.set(null);

    this.api
      .runQuery({
        profile_id: profileId,
        sql: `SELECT pg_terminate_backend(${pid}) AS terminated`,
      })
      .subscribe({
        next: (result) => {
          const terminated = result.rows[0]?.[0] === 't';
          this.terminatingPid.set(null);
          if (terminated) {
            this.terminateMessage.set(`Session ${pid} terminated`);
            this.load(profileId);
          } else {
            this.terminateError.set({
              message: `pg_terminate_backend returned false for pid ${pid} (permission or session gone)`,
            });
          }
        },
        error: (error: unknown) => {
          this.terminatingPid.set(null);
          this.terminateError.set(toQueryError(error));
        },
      });
  }
}

function toSession(row: (string | null)[]): ActivitySession {
  return {
    pid: Number(row[0] ?? 0),
    user: row[1] ?? '',
    database: row[2] ?? '',
    state: row[3] ?? '',
    waitEvent: [row[4] ?? '', row[5] ?? ''].filter(Boolean).join(': '),
    query: row[6] ?? '',
    durationMs: Number(row[7] ?? 0),
    backendType: row[8] ?? '',
  };
}

function countBy(values: string[]): { label: string; count: number }[] {
  const counts = new Map<string, number>();
  for (const value of values) {
    counts.set(value, (counts.get(value) ?? 0) + 1);
  }
  return [...counts.entries()]
    .map(([label, count]) => ({ label, count }))
    .sort((left, right) => right.count - left.count || left.label.localeCompare(right.label));
}
