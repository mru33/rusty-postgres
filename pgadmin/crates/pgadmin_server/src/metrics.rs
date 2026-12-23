//! Process-wide metrics with bounded labels.
//!
//! Counters and gauges use [`AtomicU64`]. HTTP request counts are keyed by a
//! fixed method list and status class, and query errors by a fixed SQLSTATE
//! class list, so label cardinality cannot grow with request input.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::http::Method;

/// Method label values, in index order. Unknown methods use `OTHER`.
pub const METHODS: [&str; 8] = [
    "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "OTHER",
];

/// Status-class label values, in index order.
pub const STATUS_CLASSES: [&str; 5] = ["2xx", "3xx", "4xx", "5xx", "other"];

/// Fixed log-scale duration bucket upper bounds, in seconds.
pub const DURATION_BOUNDS_SECONDS: [f64; 13] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// SQLSTATE-class label values. Unknown classes use `other`.
pub const SQLSTATE_CLASSES: [&str; 18] = [
    "08", "0A", "22", "23", "25", "26", "28", "3D", "3F", "40", "42", "53", "54", "55", "57", "58",
    "XX", "other",
];

const OTHER_METHOD: usize = METHODS.len() - 1;
const OTHER_STATUS: usize = STATUS_CLASSES.len() - 1;

/// Atomic metric registry.
pub struct Metrics {
    requests: Vec<AtomicU64>,
    duration_buckets: Vec<AtomicU64>,
    duration_sum_micros: AtomicU64,
    duration_count: AtomicU64,
    active_sessions: AtomicU64,
    queries_executed: AtomicU64,
    query_errors: Vec<AtomicU64>,
    connector_connect_failures: AtomicU64,
    login_failures: AtomicU64,
}

impl Metrics {
    /// Creates a zeroed registry.
    pub fn new() -> Self {
        Self {
            requests: (0..METHODS.len() * STATUS_CLASSES.len())
                .map(|_| AtomicU64::new(0))
                .collect(),
            duration_buckets: (0..DURATION_BOUNDS_SECONDS.len() + 1)
                .map(|_| AtomicU64::new(0))
                .collect(),
            duration_sum_micros: AtomicU64::new(0),
            duration_count: AtomicU64::new(0),
            active_sessions: AtomicU64::new(0),
            queries_executed: AtomicU64::new(0),
            query_errors: (0..SQLSTATE_CLASSES.len())
                .map(|_| AtomicU64::new(0))
                .collect(),
            connector_connect_failures: AtomicU64::new(0),
            login_failures: AtomicU64::new(0),
        }
    }

    /// Records one completed HTTP request.
    pub fn record_request(&self, method: Method, status: u16, duration: Duration) {
        let method_index = METHODS
            .iter()
            .position(|name| *name == method.as_str())
            .unwrap_or(OTHER_METHOD);
        let status_index = status_class_index(status);
        self.requests[method_index * STATUS_CLASSES.len() + status_index]
            .fetch_add(1, Ordering::Relaxed);

        let seconds = duration.as_secs_f64();
        let bucket = DURATION_BOUNDS_SECONDS
            .iter()
            .position(|bound| seconds <= *bound)
            .unwrap_or(DURATION_BOUNDS_SECONDS.len());
        self.duration_buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.duration_sum_micros.fetch_add(
            u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.duration_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Sets the active-session gauge.
    pub fn set_active_sessions(&self, value: u64) {
        self.active_sessions.store(value, Ordering::Relaxed);
    }

    /// Records a successful query.
    pub fn record_query_success(&self) {
        self.queries_executed.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a query error, bucketed by SQLSTATE class.
    pub fn record_query_error(&self, sqlstate: Option<&str>) {
        let index = sqlstate_class_index(sqlstate);
        self.query_errors[index].fetch_add(1, Ordering::Relaxed);
    }

    /// Records a failed connector connection attempt.
    pub fn record_connect_failure(&self) {
        self.connector_connect_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records a failed login.
    pub fn record_login_failure(&self) {
        self.login_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Renders the registry in Prometheus text exposition format.
    pub fn render_prometheus(&self) -> String {
        let mut out = String::new();
        out.push_str(
            "# HELP pgadmin_http_requests_total Total HTTP requests by method and status class.\n",
        );
        out.push_str("# TYPE pgadmin_http_requests_total counter\n");
        for (method_index, method) in METHODS.iter().enumerate() {
            for (status_index, class) in STATUS_CLASSES.iter().enumerate() {
                let value = self.requests[method_index * STATUS_CLASSES.len() + status_index]
                    .load(Ordering::Relaxed);
                out.push_str(&format!(
                    "pgadmin_http_requests_total{{method=\"{method}\",status=\"{class}\"}} {value}\n"
                ));
            }
        }

        out.push_str(
            "# HELP pgadmin_http_request_duration_seconds HTTP request duration in seconds.\n",
        );
        out.push_str("# TYPE pgadmin_http_request_duration_seconds histogram\n");
        let mut cumulative = 0u64;
        for (index, bound) in DURATION_BOUNDS_SECONDS.iter().enumerate() {
            cumulative += self.duration_buckets[index].load(Ordering::Relaxed);
            out.push_str(&format!(
                "pgadmin_http_request_duration_seconds_bucket{{le=\"{bound}\"}} {cumulative}\n"
            ));
        }
        cumulative += self.duration_buckets[DURATION_BOUNDS_SECONDS.len()].load(Ordering::Relaxed);
        out.push_str(&format!(
            "pgadmin_http_request_duration_seconds_bucket{{le=\"+Inf\"}} {cumulative}\n"
        ));
        let sum = self.duration_sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        out.push_str(&format!(
            "pgadmin_http_request_duration_seconds_sum {sum:.6}\n"
        ));
        out.push_str(&format!(
            "pgadmin_http_request_duration_seconds_count {}\n",
            self.duration_count.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP pgadmin_sessions_active Currently active sessions.\n");
        out.push_str("# TYPE pgadmin_sessions_active gauge\n");
        out.push_str(&format!(
            "pgadmin_sessions_active {}\n",
            self.active_sessions.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP pgadmin_queries_executed_total Queries completed successfully.\n");
        out.push_str("# TYPE pgadmin_queries_executed_total counter\n");
        out.push_str(&format!(
            "pgadmin_queries_executed_total {}\n",
            self.queries_executed.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP pgadmin_query_errors_total Query errors by SQLSTATE class.\n");
        out.push_str("# TYPE pgadmin_query_errors_total counter\n");
        for (index, class) in SQLSTATE_CLASSES.iter().enumerate() {
            out.push_str(&format!(
                "pgadmin_query_errors_total{{sqlstate_class=\"{class}\"}} {}\n",
                self.query_errors[index].load(Ordering::Relaxed)
            ));
        }

        out.push_str("# HELP pgadmin_connector_connect_failures_total Failed connector connection attempts.\n");
        out.push_str("# TYPE pgadmin_connector_connect_failures_total counter\n");
        out.push_str(&format!(
            "pgadmin_connector_connect_failures_total {}\n",
            self.connector_connect_failures.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP pgadmin_login_failures_total Failed login attempts.\n");
        out.push_str("# TYPE pgadmin_login_failures_total counter\n");
        out.push_str(&format!(
            "pgadmin_login_failures_total {}\n",
            self.login_failures.load(Ordering::Relaxed)
        ));
        out
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

fn status_class_index(status: u16) -> usize {
    match status / 100 {
        2 => 0,
        3 => 1,
        4 => 2,
        5 => 3,
        _ => OTHER_STATUS,
    }
}

fn sqlstate_class_index(sqlstate: Option<&str>) -> usize {
    let Some(code) = sqlstate else {
        return SQLSTATE_CLASSES.len() - 1;
    };
    let class = code.get(..2).unwrap_or("").to_ascii_uppercase();
    SQLSTATE_CLASSES
        .iter()
        .position(|known| *known == class)
        .unwrap_or(SQLSTATE_CLASSES.len() - 1)
}

static GLOBAL: OnceLock<Arc<Metrics>> = OnceLock::new();

/// The process-wide registry used by the server.
pub fn global() -> &'static Metrics {
    GLOBAL.get_or_init(|| Arc::new(Metrics::new())).as_ref()
}

/// A shared handle to the process-wide registry.
pub fn global_arc() -> Arc<Metrics> {
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(Metrics::new())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(text: &str, le: &str) -> u64 {
        let needle = format!("_bucket{{le=\"{le}\"}}");
        text.lines()
            .find(|line| line.contains(&needle))
            .and_then(|line| line.split_whitespace().last())
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("missing bucket {le} in {text}"))
    }

    #[test]
    fn prometheus_output_has_expected_families_and_bounded_labels() {
        let metrics = Metrics::new();
        metrics.record_request(Method::Get, 200, Duration::from_millis(3));
        metrics.record_request(Method::Post, 400, Duration::from_millis(30));
        metrics.record_request(Method::Post, 503, Duration::from_secs(2));
        metrics.set_active_sessions(2);
        metrics.record_query_success();
        metrics.record_query_error(Some("42P01"));
        metrics.record_query_error(Some("attacker-controlled"));
        metrics.record_connect_failure();
        metrics.record_login_failure();

        let text = metrics.render_prometheus();
        for family in [
            "pgadmin_http_requests_total",
            "pgadmin_http_request_duration_seconds_bucket",
            "pgadmin_http_request_duration_seconds_sum",
            "pgadmin_http_request_duration_seconds_count",
            "pgadmin_sessions_active",
            "pgadmin_queries_executed_total",
            "pgadmin_query_errors_total",
            "pgadmin_connector_connect_failures_total",
            "pgadmin_login_failures_total",
        ] {
            assert!(text.contains(family), "missing {family} in {text}");
        }
        assert!(text.contains("pgadmin_http_requests_total{method=\"GET\",status=\"2xx\"} 1"));
        assert!(text.contains("pgadmin_http_requests_total{method=\"POST\",status=\"4xx\"} 1"));
        assert!(text.contains("pgadmin_http_requests_total{method=\"POST\",status=\"5xx\"} 1"));
        assert!(text.contains("pgadmin_query_errors_total{sqlstate_class=\"42\"} 1"));
        assert!(text.contains("pgadmin_query_errors_total{sqlstate_class=\"other\"} 1"));
        assert!(
            !text.contains("attacker-controlled"),
            "labels must be bounded"
        );
        assert!(text.contains("pgadmin_sessions_active 2"));
        assert!(text.contains("pgadmin_login_failures_total 1"));
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let metrics = Metrics::new();
        metrics.record_request(Method::Get, 200, Duration::from_millis(1));
        metrics.record_request(Method::Get, 200, Duration::from_millis(3));
        metrics.record_request(Method::Get, 200, Duration::from_millis(20));
        let text = metrics.render_prometheus();
        assert_eq!(bucket(&text, "0.001"), 1);
        assert_eq!(bucket(&text, "0.0025"), 1);
        assert_eq!(bucket(&text, "0.005"), 2);
        assert_eq!(bucket(&text, "0.025"), 3);
        assert_eq!(bucket(&text, "+Inf"), 3);
        assert!(text.contains("pgadmin_http_request_duration_seconds_count 3"));
    }

    #[test]
    fn sqlstate_classes_are_mapped_to_fixed_labels() {
        assert_eq!(sqlstate_class_index(Some("57014")), 14);
        assert_eq!(sqlstate_class_index(Some("42P01")), 10);
        assert_eq!(
            sqlstate_class_index(Some("zz999")),
            SQLSTATE_CLASSES.len() - 1
        );
        assert_eq!(sqlstate_class_index(None), SQLSTATE_CLASSES.len() - 1);
        assert_eq!(status_class_index(204), 0);
        assert_eq!(status_class_index(301), 1);
        assert_eq!(status_class_index(404), 2);
        assert_eq!(status_class_index(500), 3);
        assert_eq!(status_class_index(101), 4);
    }

    #[test]
    fn global_registry_is_shared() {
        assert!(std::ptr::eq(global(), global()));
        assert!(Arc::ptr_eq(&global_arc(), &global_arc()));
    }
}
