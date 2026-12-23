import {
  counterTotal,
  gaugeValue,
  histogramBuckets,
  parsePrometheus,
  sparklinePath,
} from './metrics';

const SAMPLE = `# HELP pgadmin_http_requests_total Total HTTP requests by method and status class.
# TYPE pgadmin_http_requests_total counter
pgadmin_http_requests_total{method="GET",status="2xx"} 5
pgadmin_http_requests_total{method="POST",status="2xx"} 2
# HELP pgadmin_http_request_duration_seconds HTTP request duration in seconds.
# TYPE pgadmin_http_request_duration_seconds histogram
pgadmin_http_request_duration_seconds_bucket{le="0.001"} 1
pgadmin_http_request_duration_seconds_bucket{le="0.005"} 3
pgadmin_http_request_duration_seconds_bucket{le="+Inf"} 4
pgadmin_http_request_duration_seconds_sum 0.012
pgadmin_http_request_duration_seconds_count 4
# HELP pgadmin_sessions_active Currently active sessions.
# TYPE pgadmin_sessions_active gauge
pgadmin_sessions_active 2
# TYPE pgadmin_query_errors_total counter
pgadmin_query_errors_total{sqlstate_class="42"} 1
pgadmin_query_errors_total{sqlstate_class="57"} 2
`;

describe('metrics parsing', () => {
  it('parses counters, gauges, labels and histograms', () => {
    const families = parsePrometheus(SAMPLE);

    const requests = families.find((family) => family.name === 'pgadmin_http_requests_total');
    expect(requests?.type).toBe('counter');
    expect(requests?.samples[0].labels).toEqual({ method: 'GET', status: '2xx' });

    expect(counterTotal(families, 'pgadmin_http_requests_total')).toBe(7);
    expect(counterTotal(families, 'pgadmin_query_errors_total')).toBe(3);
    expect(gaugeValue(families, 'pgadmin_sessions_active')).toBe(2);

    expect(histogramBuckets(families, 'pgadmin_http_request_duration_seconds')).toEqual([
      { le: '0.001', count: 1 },
      { le: '0.005', count: 3 },
      { le: '+Inf', count: 4 },
    ]);
  });

  it('builds deterministic SVG sparkline paths', () => {
    expect(sparklinePath([])).toBe('');
    expect(sparklinePath([1, 2, 3])).toBe(sparklinePath([1, 2, 3]));
    expect(sparklinePath([1, 2, 3]).startsWith('M ')).toBe(true);
    expect(sparklinePath([5])).toContain('L 118');
  });
});
