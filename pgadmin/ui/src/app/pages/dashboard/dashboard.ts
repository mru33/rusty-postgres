import { Component, computed, effect, inject, signal } from '@angular/core';
import { forkJoin } from 'rxjs';
import { ApiService } from '../../core/api.service';
import { toQueryError } from '../../core/api-error';
import { Health, QueryError, Status } from '../../core/models';
import { QueryStore } from '../../core/query.store';
import { SettingsStore } from '../../core/settings.store';
import {
  MetricFamily,
  counterTotal,
  gaugeValue,
  histogramBuckets,
  parsePrometheus,
  sparklinePath,
} from '../../core/metrics';

interface Card {
  label: string;
  value: string;
  hint?: string;
  tone?: 'ok' | 'warn' | 'muted';
}

interface MetricPoint {
  requests: number;
  queries: number;
  errors: number;
  sessions: number;
}

interface MetricCard {
  label: string;
  value: number;
  path: string;
}

interface HistogramBar {
  le: string;
  count: number;
  x: number;
  y: number;
  width: number;
  height: number;
}

const METRIC_HISTORY_LIMIT = 24;

@Component({
  selector: 'app-dashboard',
  templateUrl: './dashboard.html',
  styleUrl: './dashboard.css',
})
export class Dashboard {
  private readonly api = inject(ApiService);
  private readonly queries = inject(QueryStore);
  private readonly settings = inject(SettingsStore);

  protected readonly status = signal<Status | null>(null);
  protected readonly health = signal<Health | null>(null);
  protected readonly error = signal<QueryError | null>(null);
  protected readonly loading = signal(false);
  protected readonly lastUpdated = signal<Date | null>(null);
  protected readonly intervalSeconds = this.settings.autoRefreshSeconds;

  protected readonly metrics = signal<MetricFamily[]>([]);
  protected readonly metricHistory = signal<MetricPoint[]>([]);
  protected readonly metricsError = signal<QueryError | null>(null);

  protected readonly metricCards = computed<MetricCard[]>(() => {
    const history = this.metricHistory();
    const latest = history[history.length - 1];
    return [
      {
        label: 'HTTP requests',
        value: latest?.requests ?? 0,
        path: sparklinePath(history.map((point) => point.requests)),
      },
      {
        label: 'Queries executed',
        value: latest?.queries ?? 0,
        path: sparklinePath(history.map((point) => point.queries)),
      },
      {
        label: 'Query errors',
        value: latest?.errors ?? 0,
        path: sparklinePath(history.map((point) => point.errors)),
      },
      {
        label: 'Active sessions',
        value: latest?.sessions ?? 0,
        path: sparklinePath(history.map((point) => point.sessions)),
      },
    ];
  });

  protected readonly histogramBars = computed<HistogramBar[]>(() => {
    const buckets = histogramBuckets(
      this.metrics(),
      'pgadmin_http_request_duration_seconds',
    );
    const max = Math.max(1, ...buckets.map((bucket) => bucket.count));
    const chartWidth = 260;
    const chartHeight = 54;
    const gap = 4;
    const barWidth = Math.max(
      4,
      (chartWidth - gap * Math.max(0, buckets.length - 1)) / Math.max(1, buckets.length),
    );
    return buckets.map((bucket, index) => {
      const height = Math.round((bucket.count / max) * (chartHeight - 14));
      return {
        ...bucket,
        x: index * (barWidth + gap),
        y: chartHeight - height,
        width: barWidth,
        height,
      };
    });
  });

  protected readonly healthy = computed(
    () =>
      this.health()?.status === 'ok' &&
      this.status()?.database_connected === true &&
      this.error() === null,
  );

  protected readonly lastError = computed(() => {
    const fromStatus = this.status()?.last_error;
    const fromRefresh = this.error()?.message;
    const fromHistory = this.queries.history().find((entry) => !entry.ok)?.error;
    return fromStatus ?? fromRefresh ?? fromHistory ?? null;
  });

  protected readonly cards = computed<Card[]>(() => {
    const status = this.status();
    const health = this.health();
    const lastError = this.lastError();
    return [
      {
        label: 'Connections',
        value: String(status?.connections ?? status?.servers ?? 0),
        hint: 'saved connection profiles',
        tone: 'muted',
      },
      {
        label: 'Running queries',
        value: String(status?.running_queries ?? this.queries.runningCount()),
        hint: 'in this browser session',
        tone: (status?.running_queries ?? this.queries.runningCount()) > 0 ? 'warn' : 'muted',
      },
      {
        label: 'Sessions',
        value: String(status?.sessions ?? 1),
        hint: 'admin sessions (1 = this session)',
        tone: 'muted',
      },
      {
        label: 'Last error',
        value: lastError ?? 'none',
        hint: 'most recent failure',
        tone: lastError ? 'warn' : 'ok',
      },
      {
        label: 'Service',
        value: health?.status ?? 'unknown',
        hint: health ? `v${health.version}` : 'no health response',
        tone: health?.status === 'ok' ? 'ok' : 'warn',
      },
      {
        label: 'Database',
        value: status?.database_connected ? 'connected' : 'offline',
        hint: status ? `${status.servers} profiles on the server` : 'no status response',
        tone: status?.database_connected ? 'ok' : 'warn',
      },
      {
        label: 'Uptime',
        value: formatUptime(status?.uptime_seconds ?? 0),
        hint: 'since server start',
        tone: 'muted',
      },
      {
        label: 'API version',
        value: status?.version ?? health?.version ?? '—',
        hint: `checked ${this.lastUpdated()?.toLocaleTimeString() ?? 'never'}`,
        tone: 'muted',
      },
    ];
  });

  constructor() {
    this.refresh();
    // The effect owns the polling timer and clears it when the interval changes
    // or the dashboard is destroyed.
    effect((onCleanup) => {
      const seconds = this.intervalSeconds();
      const timer = setInterval(() => this.refresh(), seconds * 1000);
      onCleanup(() => clearInterval(timer));
    });
  }

  protected refresh(): void {
    this.loading.set(true);
    this.error.set(null);
    this.metricsError.set(null);
    forkJoin({ status: this.api.status(), health: this.api.health() }).subscribe({
      next: ({ status, health }) => {
        this.status.set(status);
        this.health.set(health);
        this.lastUpdated.set(new Date());
        this.loading.set(false);
      },
      error: (error: unknown) => {
        this.error.set(toQueryError(error));
        this.loading.set(false);
      },
    });

    this.api.metrics().subscribe({
      next: (text) => this.applyMetrics(text),
      error: (error: unknown) => this.metricsError.set(toQueryError(error)),
    });
  }

  private applyMetrics(text: string): void {
    const families = parsePrometheus(text);
    this.metrics.set(families);
    const point: MetricPoint = {
      requests: counterTotal(families, 'pgadmin_http_requests_total'),
      queries: counterTotal(families, 'pgadmin_queries_executed_total'),
      errors: counterTotal(families, 'pgadmin_query_errors_total'),
      sessions: gaugeValue(families, 'pgadmin_sessions_active'),
    };
    this.metricHistory.update((history) =>
      [...history, point].slice(-METRIC_HISTORY_LIMIT),
    );
  }

  protected setIntervalSeconds(value: string): void {
    const seconds = Number.parseInt(value, 10);
    if (!Number.isNaN(seconds) && seconds > 0) {
      this.settings.update({ autoRefreshSeconds: seconds });
    }
  }
}

function formatUptime(seconds: number): string {
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const rest = seconds % 60;
  if (hours > 0) {
    return `${hours}h ${minutes}m`;
  }
  if (minutes > 0) {
    return `${minutes}m ${rest}s`;
  }
  return `${rest}s`;
}
