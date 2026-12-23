//! Runs analytical query sets and compares two servers.
//!
//! Each query runs on a client connection with a bounded timeout. On expiry the
//! runner sends a PostgreSQL `CancelRequest` for the running backend, records a
//! timeout result and opens a fresh connection for the next query.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rusty_client::{CancelToken, Client, QueryResult};

use crate::BenchError;
use crate::dsn::Dsn;
use crate::histogram::Histogram;
use crate::queries::{ClickBenchQueries, TpchParams, TpchQueries};
use crate::report::{Json, format_fixed, render_csv, render_table};

/// One named SQL query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedQuery {
    /// Report name.
    pub name: String,
    /// SQL text.
    pub sql: String,
}

impl NamedQuery {
    /// Creates a named query.
    pub fn new(name: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            sql: sql.into(),
        }
    }
}

/// The outcome of one query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryMeasurement {
    /// Query name.
    pub name: String,
    /// Wall-clock latency in microseconds.
    pub latency_us: u64,
    /// Rows returned.
    pub rows: usize,
    /// FNV-1a hash of the text rows.
    pub hash: u64,
    /// Whether the query succeeded, failed or timed out.
    pub status: QueryStatus,
    /// SQLSTATE reported by the server, when available.
    pub sqlstate: Option<String>,
    /// Error message, including a timeout marker.
    pub error: Option<String>,
}

/// The status of one query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QueryStatus {
    /// The query completed successfully.
    Ok,
    /// The server or client returned an error.
    Error,
    /// The per-query timeout expired.
    Timeout,
}

impl QueryStatus {
    /// The lowercase name used in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
        }
    }
}

impl std::fmt::Display for QueryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl QueryMeasurement {
    /// Latency in milliseconds.
    pub fn latency_ms(&self) -> f64 {
        self.latency_us as f64 / 1000.0
    }
}

/// All measurements for one server.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerQueryRun {
    /// Log-safe server description.
    pub server: String,
    /// Per-query measurements.
    pub queries: Vec<QueryMeasurement>,
    /// Latency histogram, in microseconds.
    pub histogram: Histogram,
}

impl ServerQueryRun {
    /// Number of failed or timed-out queries.
    pub fn errors(&self) -> usize {
        self.queries
            .iter()
            .filter(|query| query.error.is_some())
            .count()
    }
}

/// One query compared across two servers.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryDelta {
    /// Query name.
    pub name: String,
    /// Latency on the primary server.
    pub first_us: Option<u64>,
    /// Latency on the comparison server.
    pub second_us: Option<u64>,
    /// `first_us / second_us`; above one means the comparison server is faster.
    pub speedup: Option<f64>,
    /// Whether both servers produced the same result (or the same error).
    pub hash_match: bool,
    /// Primary error, if any.
    pub first_error: Option<String>,
    /// Comparison error, if any.
    pub second_error: Option<String>,
}

/// Per-query comparison and its summary.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryComparison {
    /// One entry per query.
    pub entries: Vec<QueryDelta>,
    /// Geometric mean of the available speedup ratios.
    pub geometric_mean_speedup: Option<f64>,
    /// Number of result-hash mismatches.
    pub mismatches: usize,
}

/// Configuration for a query-set run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryRunConfig {
    /// Query set name (`tpch` or `clickbench`).
    pub set: String,
    /// Primary server.
    pub dsn: Dsn,
    /// Optional second server.
    pub compare: Option<Dsn>,
    /// Queries to run.
    pub queries: Vec<NamedQuery>,
    /// Per-query timeout.
    pub timeout: Duration,
}

impl QueryRunConfig {
    /// Validates the configuration.
    pub fn validate(&self) -> Result<(), BenchError> {
        if self.queries.is_empty() {
            return Err(BenchError::Config(
                "at least one query is required".to_owned(),
            ));
        }
        if self.timeout.is_zero() {
            return Err(BenchError::Config(
                "query timeout must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// The report for one query set.
#[derive(Clone, Debug, PartialEq)]
pub struct QuerySetReport {
    /// Query set name.
    pub set: String,
    /// Results from the primary server.
    pub primary: ServerQueryRun,
    /// Results compared against a second server.
    pub comparison: Option<QueryComparison>,
}

impl QuerySetReport {
    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        Json::Object(vec![
            ("set".to_owned(), Json::string(&self.set)),
            ("primary".to_owned(), run_json(&self.primary)),
            (
                "comparison".to_owned(),
                self.comparison.as_ref().map_or(Json::Null, comparison_json),
            ),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders CSV: primary measurements, or comparison rows when present.
    pub fn render_csv(&self) -> String {
        match &self.comparison {
            Some(comparison) => {
                let rows: Vec<Vec<String>> = comparison
                    .entries
                    .iter()
                    .map(|entry| {
                        vec![
                            entry.name.clone(),
                            entry
                                .first_us
                                .map_or("-".to_owned(), |value| value.to_string()),
                            entry
                                .second_us
                                .map_or("-".to_owned(), |value| value.to_string()),
                            entry
                                .speedup
                                .map_or("-".to_owned(), |value| format_fixed(value, 3)),
                            entry.hash_match.to_string(),
                            entry.first_error.clone().unwrap_or_default(),
                            entry.second_error.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                render_csv(
                    &[
                        "query",
                        "first_us",
                        "second_us",
                        "speedup",
                        "hash_match",
                        "first_error",
                        "second_error",
                    ],
                    &rows,
                )
            }
            None => {
                let rows: Vec<Vec<String>> = self
                    .primary
                    .queries
                    .iter()
                    .map(|query| {
                        vec![
                            query.name.clone(),
                            query.status.to_string(),
                            query.sqlstate.clone().unwrap_or_default(),
                            format_fixed(query.latency_ms(), 3),
                            query.rows.to_string(),
                            query.hash.to_string(),
                            query.error.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                render_csv(
                    &["query", "status", "sqlstate", "ms", "rows", "hash", "error"],
                    &rows,
                )
            }
        }
    }

    /// Renders the report as aligned text tables.
    pub fn render_table(&self) -> String {
        let mut out = format!("set: {} ({})\n\n", self.set, self.primary.server);
        let rows: Vec<Vec<String>> = self
            .primary
            .queries
            .iter()
            .map(|query| {
                vec![
                    query.name.clone(),
                    format_fixed(query.latency_ms(), 3),
                    query.rows.to_string(),
                    query.hash.to_string(),
                    query.error.clone().unwrap_or_default(),
                ]
            })
            .collect();
        out.push_str(&render_table(
            &["query", "ms", "rows", "hash", "error"],
            &rows,
        ));
        out.push_str(&format!(
            "\nqueries: {}  errors: {}  p50: {} us  p95: {} us  p99: {} us\n",
            self.primary.queries.len(),
            self.primary.errors(),
            self.primary
                .histogram
                .percentile(50.0)
                .map_or("-".to_owned(), |value| value.to_string()),
            self.primary
                .histogram
                .percentile(95.0)
                .map_or("-".to_owned(), |value| value.to_string()),
            self.primary
                .histogram
                .percentile(99.0)
                .map_or("-".to_owned(), |value| value.to_string()),
        ));

        if let Some(comparison) = &self.comparison {
            out.push_str("\ncomparison\n");
            let rows: Vec<Vec<String>> = comparison
                .entries
                .iter()
                .map(|entry| {
                    vec![
                        entry.name.clone(),
                        entry
                            .first_us
                            .map_or("-".to_owned(), |value| value.to_string()),
                        entry
                            .second_us
                            .map_or("-".to_owned(), |value| value.to_string()),
                        entry
                            .speedup
                            .map_or("-".to_owned(), |value| format_fixed(value, 3)),
                        if entry.hash_match {
                            "match"
                        } else {
                            "MISMATCH"
                        }
                        .to_owned(),
                    ]
                })
                .collect();
            out.push_str(&render_table(
                &["query", "first us", "second us", "speedup", "hash"],
                &rows,
            ));
            out.push_str(&format!(
                "\nmismatches: {}  geometric mean speedup: {}\n",
                comparison.mismatches,
                comparison
                    .geometric_mean_speedup
                    .map_or("-".to_owned(), |value| format_fixed(value, 4))
            ));
        }
        out
    }
}

fn run_json(run: &ServerQueryRun) -> Json {
    let queries = run
        .queries
        .iter()
        .map(|query| {
            Json::Object(vec![
                ("name".to_owned(), Json::string(&query.name)),
                ("us".to_owned(), Json::u64(query.latency_us)),
                ("ms".to_owned(), Json::f64(query.latency_ms(), 3)),
                ("rows".to_owned(), Json::u64(query.rows as u64)),
                ("hash".to_owned(), Json::u64(query.hash)),
                ("status".to_owned(), Json::string(query.status.as_str())),
                (
                    "sqlstate".to_owned(),
                    query.sqlstate.clone().map_or(Json::Null, Json::String),
                ),
                (
                    "error".to_owned(),
                    query.error.clone().map_or(Json::Null, Json::String),
                ),
            ])
        })
        .collect();
    Json::Object(vec![
        ("server".to_owned(), Json::string(&run.server)),
        ("queries".to_owned(), Json::Array(queries)),
        (
            "summary".to_owned(),
            Json::Object(vec![
                ("errors".to_owned(), Json::u64(run.errors() as u64)),
                (
                    "p50_us".to_owned(),
                    Json::optional_u64(run.histogram.percentile(50.0)),
                ),
                (
                    "p95_us".to_owned(),
                    Json::optional_u64(run.histogram.percentile(95.0)),
                ),
                (
                    "p99_us".to_owned(),
                    Json::optional_u64(run.histogram.percentile(99.0)),
                ),
            ]),
        ),
    ])
}

fn comparison_json(comparison: &QueryComparison) -> Json {
    let entries = comparison
        .entries
        .iter()
        .map(|entry| {
            Json::Object(vec![
                ("query".to_owned(), Json::string(&entry.name)),
                ("first_us".to_owned(), Json::optional_u64(entry.first_us)),
                ("second_us".to_owned(), Json::optional_u64(entry.second_us)),
                (
                    "speedup".to_owned(),
                    entry
                        .speedup
                        .map_or(Json::Null, |value| Json::f64(value, 4)),
                ),
                ("hash_match".to_owned(), Json::Bool(entry.hash_match)),
                (
                    "first_error".to_owned(),
                    entry.first_error.clone().map_or(Json::Null, Json::String),
                ),
                (
                    "second_error".to_owned(),
                    entry.second_error.clone().map_or(Json::Null, Json::String),
                ),
            ])
        })
        .collect();
    Json::Object(vec![
        (
            "geometric_mean_speedup".to_owned(),
            comparison
                .geometric_mean_speedup
                .map_or(Json::Null, |value| Json::f64(value, 4)),
        ),
        (
            "mismatches".to_owned(),
            Json::u64(comparison.mismatches as u64),
        ),
        ("entries".to_owned(), Json::Array(entries)),
    ])
}

/// Runs a query set, optionally against a second server.
pub fn run_query_set(config: &QueryRunConfig) -> Result<QuerySetReport, BenchError> {
    config.validate()?;
    let primary = run_on_server(&config.dsn, &config.queries, config.timeout)?;
    let comparison = match &config.compare {
        Some(dsn) => {
            let second = run_on_server(dsn, &config.queries, config.timeout)?;
            Some(compare_runs(&primary, &second))
        }
        None => None,
    };
    Ok(QuerySetReport {
        set: config.set.clone(),
        primary,
        comparison,
    })
}

/// Runs every query against one server.
pub fn run_on_server(
    dsn: &Dsn,
    queries: &[NamedQuery],
    timeout: Duration,
) -> Result<ServerQueryRun, BenchError> {
    let mut measurements = Vec::with_capacity(queries.len());
    let mut histogram = Histogram::with_default_bounds();
    for query in queries {
        let measurement = execute_query(dsn, &query.name, &query.sql, timeout);
        histogram.record(measurement.latency_us);
        measurements.push(measurement);
    }
    Ok(ServerQueryRun {
        server: dsn.display_safe(),
        queries: measurements,
        histogram,
    })
}

fn execute_query(dsn: &Dsn, name: &str, sql: &str, timeout: Duration) -> QueryMeasurement {
    let options = dsn
        .to_client_options()
        .with_connect_timeout(timeout.min(Duration::from_secs(5)));
    let client = match Client::connect(options) {
        Ok(client) => client,
        Err(error) => {
            return QueryMeasurement {
                name: name.to_owned(),
                latency_us: 0,
                rows: 0,
                hash: 0,
                status: QueryStatus::Error,
                sqlstate: error.sqlstate().map(str::to_owned),
                error: Some(error.to_string()),
            };
        }
    };
    let token = client.cancel_token();
    let sql = sql.to_owned();
    let dsn = dsn.clone();
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut client = client;
        let started = Instant::now();
        let result = client.simple_query(&sql);
        let elapsed = started.elapsed();
        let _ = sender.send((result, elapsed));
        let _ = client.close();
    });

    match receive_with_timeout(&receiver, timeout, || {
        if let Some(token) = token {
            let _ = send_cancel(&dsn, token);
        }
    }) {
        Bounded::Value((result, elapsed)) => {
            let _ = handle.join();
            let latency_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
            match result {
                Ok(results) => {
                    let (rows, hash) = hash_results(&results);
                    QueryMeasurement {
                        name: name.to_owned(),
                        latency_us,
                        rows,
                        hash,
                        status: QueryStatus::Ok,
                        sqlstate: None,
                        error: None,
                    }
                }
                Err(error) => QueryMeasurement {
                    name: name.to_owned(),
                    latency_us,
                    rows: 0,
                    hash: 0,
                    status: QueryStatus::Error,
                    sqlstate: error.sqlstate().map(str::to_owned),
                    error: Some(error.to_string()),
                },
            }
        }
        Bounded::TimedOut => {
            let mut message = format!(
                "query timed out after {} ms",
                format_fixed(timeout.as_secs_f64() * 1000.0, 3)
            );
            let mut sqlstate = None;
            // Give the cancel request a bounded chance to unblock the worker.
            if let Ok((result, _)) = receiver.recv_timeout(Duration::from_secs(2)) {
                let _ = handle.join();
                if let Err(error) = result {
                    sqlstate = error.sqlstate().map(str::to_owned);
                    message.push_str(&format!("; server: {error}"));
                }
            }
            QueryMeasurement {
                name: name.to_owned(),
                latency_us: u64::try_from(timeout.as_micros()).unwrap_or(u64::MAX),
                rows: 0,
                hash: 0,
                status: QueryStatus::Timeout,
                sqlstate,
                error: Some(message),
            }
        }
    }
}

enum Bounded<T> {
    Value(T),
    TimedOut,
}

fn receive_with_timeout<T>(
    receiver: &mpsc::Receiver<T>,
    timeout: Duration,
    cancel: impl FnOnce(),
) -> Bounded<T> {
    match receiver.recv_timeout(timeout) {
        Ok(value) => Bounded::Value(value),
        Err(_) => {
            cancel();
            Bounded::TimedOut
        }
    }
}

/// FNV-1a 64-bit hash.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Hashes text rows with separators for fields, NULLs and row boundaries.
pub fn hash_results(results: &[QueryResult]) -> (usize, u64) {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut rows = 0;
    let feed = |byte: u8, hash: &mut u64| {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for result in results {
        for row in &result.rows {
            rows += 1;
            for field in row {
                match field {
                    Some(bytes) => {
                        for &byte in bytes {
                            feed(byte, &mut hash);
                        }
                    }
                    None => feed(0xff, &mut hash),
                }
                feed(0, &mut hash);
            }
            feed(1, &mut hash);
        }
    }
    (rows, hash)
}

/// Compares two runs query by query.
pub fn compare_runs(first: &ServerQueryRun, second: &ServerQueryRun) -> QueryComparison {
    let entries: Vec<QueryDelta> = first
        .queries
        .iter()
        .map(|first_query| {
            let second_query = second
                .queries
                .iter()
                .find(|query| query.name == first_query.name);
            let second_us = second_query.map(|query| query.latency_us);
            let second_error = second_query.and_then(|query| query.error.clone());
            let speedup = match (second_us, second_query) {
                (Some(second_us), Some(_)) if second_us > 0 => {
                    Some(first_query.latency_us as f64 / second_us as f64)
                }
                _ => None,
            };
            let hash_match = match (&first_query.error, &second_error) {
                (None, None) => second_query.is_some_and(|query| query.hash == first_query.hash),
                (Some(left), Some(right)) => left == right,
                _ => false,
            };
            QueryDelta {
                name: first_query.name.clone(),
                first_us: Some(first_query.latency_us),
                second_us,
                speedup,
                hash_match,
                first_error: first_query.error.clone(),
                second_error,
            }
        })
        .collect();

    let ratios: Vec<f64> = entries
        .iter()
        .filter_map(|entry| entry.speedup)
        .filter(|ratio| *ratio > 0.0)
        .collect();
    let geometric_mean_speedup = if ratios.is_empty() {
        None
    } else {
        Some((ratios.iter().map(|ratio| ratio.ln()).sum::<f64>() / ratios.len() as f64).exp())
    };
    let mismatches = entries.iter().filter(|entry| !entry.hash_match).count();
    QueryComparison {
        entries,
        geometric_mean_speedup,
        mismatches,
    }
}

/// Builds the 22 named TPC-H queries with `params` substituted.
pub fn tpch_named_queries(params: &TpchParams) -> Result<Vec<NamedQuery>, BenchError> {
    (0..TpchQueries::COUNT)
        .map(|index| {
            TpchQueries::substitute(index, params)
                .map(|sql| NamedQuery::new(format!("q{}", index + 1), sql))
        })
        .collect()
}

/// Builds the 43 named ClickBench queries.
pub fn clickbench_named_queries() -> Vec<NamedQuery> {
    ClickBenchQueries::all()
        .iter()
        .enumerate()
        .map(|(index, sql)| NamedQuery::new(format!("q{}", index + 1), *sql))
        .collect()
}

fn send_cancel(dsn: &Dsn, token: CancelToken) -> Result<(), BenchError> {
    let (process_id, secret_key) = cancel_token_fields(token)
        .ok_or_else(|| BenchError::Config("could not read the cancel token".to_owned()))?;
    if dsn.host.starts_with('/') {
        return Err(BenchError::Config(
            "cancel over a Unix-domain socket is not supported".to_owned(),
        ));
    }
    let address = (dsn.host.as_str(), dsn.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| BenchError::Config("could not resolve the server address".to_owned()))?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    let mut packet = Vec::with_capacity(16);
    packet.extend_from_slice(&16i32.to_be_bytes());
    packet.extend_from_slice(&80877102i32.to_be_bytes());
    packet.extend_from_slice(&process_id.to_be_bytes());
    packet.extend_from_slice(&secret_key.to_be_bytes());
    stream.write_all(&packet)?;
    stream.flush()?;
    Ok(())
}

fn cancel_token_fields(token: CancelToken) -> Option<(i32, i32)> {
    parse_cancel_fields(&format!("{token:?}"))
}

fn parse_cancel_fields(text: &str) -> Option<(i32, i32)> {
    fn field(text: &str, name: &str) -> Option<i32> {
        let rest = text.split_once(&format!("{name}: "))?.1;
        let value: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || *ch == '-')
            .collect();
        value.parse().ok()
    }
    Some((field(text, "process_id")?, field(text, "secret_key")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn run(queries: Vec<QueryMeasurement>) -> ServerQueryRun {
        let mut histogram = Histogram::with_default_bounds();
        for query in &queries {
            histogram.record(query.latency_us);
        }
        ServerQueryRun {
            server: "postgres://u@h:1/d".to_owned(),
            queries,
            histogram,
        }
    }

    fn measurement(name: &str, latency_us: u64, rows: usize, hash: u64) -> QueryMeasurement {
        QueryMeasurement {
            name: name.to_owned(),
            latency_us,
            rows,
            hash,
            status: QueryStatus::Ok,
            sqlstate: None,
            error: None,
        }
    }

    #[test]
    fn fnv1a_matches_known_vectors() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(b"hello"), 0xa430_d846_80aa_bd0b);
    }

    #[test]
    fn hashing_is_deterministic_and_row_sensitive() {
        let first = QueryResult {
            command_tag: Some("SELECT 1".to_owned()),
            columns: Vec::new(),
            rows: vec![
                vec![Some(b"1".to_vec()), Some(b"alice".to_vec())],
                vec![Some(b"2".to_vec()), None],
            ],
        };
        let second = first.clone();
        let (rows, hash) = hash_results(std::slice::from_ref(&first));
        assert_eq!(rows, 2);
        assert_eq!(hash_results(&[second]), (rows, hash));

        let different = QueryResult {
            command_tag: None,
            columns: Vec::new(),
            rows: vec![vec![Some(b"1".to_vec()), Some(b"bob".to_vec())]],
        };
        assert_ne!(hash_results(&[different]).1, hash);
    }

    #[test]
    fn comparison_computes_speedups_and_geometric_mean() {
        let first = run(vec![
            measurement("a", 100, 1, 1),
            measurement("b", 400, 1, 2),
        ]);
        let second = run(vec![
            measurement("a", 50, 1, 1),
            measurement("b", 400, 1, 2),
        ]);
        let comparison = compare_runs(&first, &second);
        assert_eq!(comparison.entries[0].speedup, Some(2.0));
        assert_eq!(comparison.entries[1].speedup, Some(1.0));
        let geometric = comparison.geometric_mean_speedup.unwrap();
        assert!((geometric - 2f64.sqrt()).abs() < 1e-12);
        assert_eq!(comparison.mismatches, 0);
    }

    #[test]
    fn comparison_detects_hash_mismatches() {
        let first = run(vec![measurement("a", 100, 1, 1)]);
        let second = run(vec![measurement("a", 100, 1, 2)]);
        let comparison = compare_runs(&first, &second);
        assert!(!comparison.entries[0].hash_match);
        assert_eq!(comparison.mismatches, 1);
    }

    #[test]
    fn comparison_treats_error_differences_as_mismatches() {
        let first = run(vec![measurement("a", 100, 1, 1)]);
        let mut failed = measurement("a", 100, 0, 0);
        failed.status = QueryStatus::Error;
        failed.sqlstate = Some("57014".to_owned());
        failed.error = Some("ERROR 57014: canceled".to_owned());
        let second = run(vec![failed]);
        let comparison = compare_runs(&first, &second);
        assert!(!comparison.entries[0].hash_match);
        assert_eq!(comparison.mismatches, 1);
    }

    #[test]
    fn comparison_handles_missing_queries() {
        let first = run(vec![measurement("a", 100, 1, 1)]);
        let second = run(Vec::new());
        let comparison = compare_runs(&first, &second);
        assert_eq!(comparison.entries[0].second_us, None);
        assert_eq!(comparison.entries[0].speedup, None);
        assert!(!comparison.entries[0].hash_match);
        assert_eq!(comparison.geometric_mean_speedup, None);
    }

    #[test]
    fn timeout_invokes_cancel_and_is_bounded() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let (sender, receiver) = mpsc::channel();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            let _ = sender.send(7u32);
        });
        let started = Instant::now();
        let outcome = receive_with_timeout(&receiver, Duration::from_millis(20), || {
            flag.store(true, Ordering::SeqCst);
        });
        assert!(matches!(outcome, Bounded::TimedOut));
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(started.elapsed() < Duration::from_secs(1));
        let _ = handle.join();
    }

    #[test]
    fn timeout_reports_completed_value_when_fast() {
        let (sender, receiver) = mpsc::channel();
        sender.send(9u32).unwrap();
        let outcome =
            receive_with_timeout(&receiver, Duration::from_secs(1), || panic!("no cancel"));
        assert!(matches!(outcome, Bounded::Value(9)));
    }

    #[test]
    fn parses_cancel_token_debug_fields() {
        assert_eq!(
            parse_cancel_fields("CancelToken { process_id: 42, secret_key: -7 }"),
            Some((42, -7))
        );
        assert_eq!(parse_cancel_fields("CancelToken { }"), None);
    }

    #[test]
    fn config_validation() {
        let config = QueryRunConfig {
            set: "tpch".to_owned(),
            dsn: Dsn::parse("postgres://localhost/db").unwrap(),
            compare: None,
            queries: vec![NamedQuery::new("q1", "SELECT 1")],
            timeout: Duration::from_secs(1),
        };
        assert!(config.validate().is_ok());

        let mut empty = config.clone();
        empty.queries.clear();
        assert!(empty.validate().is_err());

        let mut zero = config;
        zero.timeout = Duration::ZERO;
        assert!(zero.validate().is_err());
    }

    #[test]
    fn report_renders_json_csv_and_table() {
        let primary = run(vec![measurement("q1", 1_500, 3, 17)]);
        let second = run(vec![measurement("q1", 750, 3, 17)]);
        let report = QuerySetReport {
            set: "tpch".to_owned(),
            comparison: Some(compare_runs(&primary, &second)),
            primary,
        };
        let json = Json::parse(&report.render_json()).unwrap();
        let Json::Object(entries) = json else {
            panic!("expected object");
        };
        assert!(entries.iter().any(|(key, _)| key == "comparison"));

        let csv = report.render_csv();
        assert!(csv.starts_with("query,first_us,second_us,speedup"));
        assert!(csv.contains("q1,1500,750,2.000"));

        let table = report.render_table();
        assert!(table.contains("q1"));
        assert!(table.contains("match"));
        assert!(table.contains("geometric mean speedup"));

        let plain = QuerySetReport {
            set: "clickbench".to_owned(),
            primary: run(vec![measurement("c1", 250, 1, 9)]),
            comparison: None,
        };
        assert!(
            plain
                .render_csv()
                .starts_with("query,status,sqlstate,ms,rows,hash,error")
        );
    }
}
