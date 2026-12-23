import { provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { TestBed } from '@angular/core/testing';
import { vi } from 'vitest';
import { Dashboard } from './dashboard';

describe('Dashboard', () => {
  let http: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [provideHttpClient(), provideHttpClientTesting()],
    });
    http = TestBed.inject(HttpTestingController);
    vi.useFakeTimers();
  });

  afterEach(() => {
    http.verify();
    vi.useRealTimers();
  });

  it('auto-refreshes and clears its interval effect on destroy', () => {
    const fixture = TestBed.createComponent(Dashboard);
    fixture.detectChanges();
    flushStatusAndHealth();

    vi.advanceTimersByTime(15_000);
    flushStatusAndHealth();

    fixture.destroy();
    vi.advanceTimersByTime(60_000);
    http.expectNone('/api/status');
    http.expectNone('/api/health');
  });

  function flushStatusAndHealth(): void {
    http.expectOne('/api/status').flush({
      status: 'ok',
      version: '0.1.0',
      uptime_seconds: 10,
      servers: 2,
      database_connected: true,
    });
    http.expectOne('/api/health').flush({
      status: 'ok',
      version: '0.1.0',
      uptime_seconds: 10,
    });
    http
      .expectOne('/metrics')
      .flush(
        '# TYPE pgadmin_sessions_active gauge\npgadmin_sessions_active 1\n',
      );
  }
});
