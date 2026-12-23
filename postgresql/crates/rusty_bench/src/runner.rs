//! Multi-threaded workload execution.

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rusty_client::Client;

use crate::BenchError;
use crate::dsn::Dsn;
use crate::histogram::Histogram;
use crate::report::{Json, format_fixed, render_table};
use crate::workload::{Builtin, BuiltinKind, Script};

/// What each client thread should execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkloadSource {
    /// A SQL script file. Each iteration sends all statements in one round
    /// trip.
    Script(PathBuf),
    /// A built-in workload.
    Builtin(BuiltinKind),
}

/// Configuration for a benchmark run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunConfig {
    /// Server to connect to.
    pub dsn: Dsn,
    /// Workload to run.
    pub workload: WorkloadSource,
    /// Number of client threads, each with its own connection.
    pub clients: usize,
    /// Stop after this wall-clock duration.
    pub duration: Option<Duration>,
    /// Stop after this many transactions in total.
    pub transactions: Option<u64>,
    /// Scale factor for built-in workloads.
    pub scale: u32,
    /// Seed for deterministic built-in workloads.
    pub seed: u64,
    /// Create and seed the built-in schema before running.
    pub initialize: bool,
}

impl RunConfig {
    /// Checks that the configuration is complete and consistent.
    pub fn validate(&self) -> Result<(), BenchError> {
        if self.clients == 0 {
            return Err(BenchError::Config(
                "--clients must be at least 1".to_owned(),
            ));
        }
        match (self.duration, self.transactions) {
            (Some(_), Some(_)) => Err(BenchError::Config(
                "choose either --duration or --transactions, not both".to_owned(),
            )),
            (None, None) => Err(BenchError::Config(
                "one of --duration or --transactions is required".to_owned(),
            )),
            (Some(duration), None) if duration.is_zero() => Err(BenchError::Config(
                "--duration must be greater than zero".to_owned(),
            )),
            (None, Some(0)) => Err(BenchError::Config(
                "--transactions must be greater than zero".to_owned(),
            )),
            _ => Ok(()),
        }
    }
}

/// Results of a benchmark run.
#[derive(Clone, Debug)]
pub struct RunReport {
    /// Number of client threads.
    pub clients: usize,
    /// Successful transactions.
    pub transactions: u64,
    /// Failed transactions.
    pub errors: u64,
    /// Rows returned by successful transactions.
    pub rows: u64,
    /// Wall-clock duration.
    pub elapsed: Duration,
    /// Merged latency histogram, in microseconds.
    pub histogram: Histogram,
    /// The first error message, if any transaction failed.
    pub first_error: Option<String>,
}

impl RunReport {
    /// Successful transactions per second.
    pub fn tps(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.transactions as f64 / seconds
        } else {
            0.0
        }
    }

    /// Rows returned per second.
    pub fn rows_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.rows as f64 / seconds
        } else {
            0.0
        }
    }

    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        let histogram = &self.histogram;
        Json::Object(vec![
            ("clients".to_owned(), Json::u64(self.clients as u64)),
            ("transactions".to_owned(), Json::u64(self.transactions)),
            ("errors".to_owned(), Json::u64(self.errors)),
            ("rows".to_owned(), Json::u64(self.rows)),
            (
                "rows_per_second".to_owned(),
                Json::f64(self.rows_per_second(), 2),
            ),
            (
                "elapsed_ms".to_owned(),
                Json::f64(self.elapsed.as_secs_f64() * 1000.0, 3),
            ),
            ("tps".to_owned(), Json::f64(self.tps(), 2)),
            (
                "latency_us".to_owned(),
                Json::Object(vec![
                    ("count".to_owned(), Json::u64(histogram.count())),
                    ("min".to_owned(), Json::optional_u64(histogram.min())),
                    ("max".to_owned(), Json::optional_u64(histogram.max())),
                    (
                        "mean".to_owned(),
                        histogram
                            .mean()
                            .map_or(Json::Null, |mean| Json::f64(mean, 2)),
                    ),
                    (
                        "p50".to_owned(),
                        Json::optional_u64(histogram.percentile(50.0)),
                    ),
                    (
                        "p95".to_owned(),
                        Json::optional_u64(histogram.percentile(95.0)),
                    ),
                    (
                        "p99".to_owned(),
                        Json::optional_u64(histogram.percentile(99.0)),
                    ),
                    (
                        "p999".to_owned(),
                        Json::optional_u64(histogram.percentile(99.9)),
                    ),
                ]),
            ),
            (
                "first_error".to_owned(),
                self.first_error.clone().map_or(Json::Null, Json::String),
            ),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders a human-readable summary table.
    pub fn render_table(&self) -> String {
        let summary = vec![
            vec!["clients".to_owned(), self.clients.to_string()],
            vec!["transactions".to_owned(), self.transactions.to_string()],
            vec!["errors".to_owned(), self.errors.to_string()],
            vec!["rows".to_owned(), self.rows.to_string()],
            vec![
                "elapsed".to_owned(),
                format!(
                    "{} ms",
                    format_fixed(self.elapsed.as_secs_f64() * 1000.0, 3)
                ),
            ],
            vec!["tps".to_owned(), format_fixed(self.tps(), 2)],
        ];
        let mut out = render_table(&["metric", "value"], &summary);
        out.push('\n');

        let histogram = &self.histogram;
        let latency = vec![vec![
            histogram.count().to_string(),
            histogram
                .min()
                .map_or("-".to_owned(), |value| value.to_string()),
            histogram
                .max()
                .map_or("-".to_owned(), |value| value.to_string()),
            histogram
                .mean()
                .map_or("-".to_owned(), |value| format_fixed(value, 2)),
            histogram
                .percentile(50.0)
                .map_or("-".to_owned(), |value| value.to_string()),
            histogram
                .percentile(95.0)
                .map_or("-".to_owned(), |value| value.to_string()),
            histogram
                .percentile(99.0)
                .map_or("-".to_owned(), |value| value.to_string()),
            histogram
                .percentile(99.9)
                .map_or("-".to_owned(), |value| value.to_string()),
        ]];
        out.push_str(&render_table(
            &["count", "min", "max", "mean", "p50", "p95", "p99", "p999"],
            &latency,
        ));
        out.push_str("\nlatencies in microseconds\n");
        out
    }
}

struct ClientResult {
    histogram: Histogram,
    transactions: u64,
    errors: u64,
    rows: u64,
    first_error: Option<String>,
}

/// Runs a benchmark and merges the per-client results.
pub fn run(config: &RunConfig) -> Result<RunReport, BenchError> {
    config.validate()?;

    let script_sql = match &config.workload {
        WorkloadSource::Script(path) => {
            if config.initialize {
                return Err(BenchError::Config(
                    "--initialize only applies to built-in workloads".to_owned(),
                ));
            }
            let script = Script::from_path(path)?;
            if script.is_empty() {
                return Err(BenchError::Config(format!(
                    "script {} contains no statements",
                    path.display()
                )));
            }
            Some(script.as_sql())
        }
        WorkloadSource::Builtin(kind) => {
            if config.initialize {
                let mut client = Client::connect(config.dsn.to_client_options())?;
                let builtin = Builtin::new(*kind, config.scale, config.seed);
                for statement in builtin.setup_sql() {
                    client.simple_query(&statement).map_err(|error| {
                        BenchError::Config(format!(
                            "initialize failed for statement {statement:?}: {error}"
                        ))
                    })?;
                }
                let _ = client.close();
            }
            None
        }
    };

    let start = Instant::now();
    let deadline = config.duration.map(|duration| start + duration);

    let mut handles = Vec::with_capacity(config.clients);
    for index in 0..config.clients {
        let clients = config.clients as u64;
        let quota = config.transactions.map_or(0, |total| {
            total / clients + u64::from((index as u64) < total % clients)
        });
        let config = config.clone();
        let script_sql = script_sql.clone();
        handles.push(thread::spawn(move || {
            run_client(
                &config,
                index as u64,
                quota,
                deadline,
                script_sql.as_deref(),
            )
        }));
    }

    let mut histogram = Histogram::with_default_bounds();
    let mut transactions = 0u64;
    let mut errors = 0u64;
    let mut rows = 0u64;
    let mut first_error = None;

    for handle in handles {
        let result = handle
            .join()
            .map_err(|_| BenchError::Config("client thread panicked".to_owned()))??;
        histogram.merge(&result.histogram)?;
        transactions += result.transactions;
        errors += result.errors;
        rows += result.rows;
        if first_error.is_none() {
            first_error = result.first_error;
        }
    }

    Ok(RunReport {
        clients: config.clients,
        transactions,
        errors,
        rows,
        elapsed: start.elapsed(),
        histogram,
        first_error,
    })
}

fn run_client(
    config: &RunConfig,
    index: u64,
    quota: u64,
    deadline: Option<Instant>,
    script_sql: Option<&str>,
) -> Result<ClientResult, BenchError> {
    let mut client = Client::connect(config.dsn.to_client_options())?;
    let mut histogram = Histogram::with_default_bounds();
    let mut transactions = 0u64;
    let mut errors = 0u64;
    let mut rows = 0u64;
    let mut first_error = None;

    let seed = config.seed.wrapping_add(index.wrapping_mul(0x9E37_79B9));
    let mut builtin = match &config.workload {
        WorkloadSource::Builtin(kind) => Some(Builtin::new(*kind, config.scale, seed)),
        WorkloadSource::Script(_) => None,
    };

    loop {
        if let Some(deadline) = deadline {
            if Instant::now() >= deadline {
                break;
            }
        } else if transactions + errors >= quota {
            break;
        }

        let sql = match (script_sql, builtin.as_mut()) {
            (Some(sql), _) => sql.to_owned(),
            (None, Some(workload)) => workload.next_transaction(),
            (None, None) => {
                return Err(BenchError::Config(
                    "no workload configured for the client".to_owned(),
                ));
            }
        };

        let started = Instant::now();
        let result = client.simple_query(&sql);
        let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        match result {
            Ok(results) => {
                transactions += 1;
                rows += results
                    .iter()
                    .map(|result| result.rows.len() as u64)
                    .sum::<u64>();
                histogram.record(micros);
            }
            Err(error) => {
                errors += 1;
                if first_error.is_none() {
                    first_error = Some(error.to_string());
                }
            }
        }
    }

    let _ = client.close();
    Ok(ClientResult {
        histogram,
        transactions,
        errors,
        rows,
        first_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> RunConfig {
        RunConfig {
            dsn: Dsn::parse("postgres://localhost/app").unwrap(),
            workload: WorkloadSource::Builtin(BuiltinKind::Tpcb),
            clients: 2,
            duration: Some(Duration::from_secs(1)),
            transactions: None,
            scale: 1,
            seed: 1,
            initialize: false,
        }
    }

    #[test]
    fn validate_accepts_a_complete_config() {
        assert!(config().validate().is_ok());
        let mut counted = config();
        counted.duration = None;
        counted.transactions = Some(10);
        assert!(counted.validate().is_ok());
    }

    #[test]
    fn validate_rejects_bad_configs() {
        let mut bad = config();
        bad.clients = 0;
        assert!(matches!(bad.validate(), Err(BenchError::Config(_))));

        let mut bad = config();
        bad.transactions = Some(10);
        assert!(matches!(bad.validate(), Err(BenchError::Config(_))));

        let mut bad = config();
        bad.duration = None;
        assert!(matches!(bad.validate(), Err(BenchError::Config(_))));

        let mut bad = config();
        bad.duration = Some(Duration::ZERO);
        assert!(matches!(bad.validate(), Err(BenchError::Config(_))));

        let mut bad = config();
        bad.duration = None;
        bad.transactions = Some(0);
        assert!(matches!(bad.validate(), Err(BenchError::Config(_))));
    }

    #[test]
    fn tps_is_transactions_over_elapsed() {
        let report = RunReport {
            clients: 1,
            transactions: 100,
            errors: 0,
            rows: 0,
            elapsed: Duration::from_secs(2),
            histogram: Histogram::with_default_bounds(),
            first_error: None,
        };
        assert_eq!(report.tps(), 50.0);
    }

    #[test]
    fn json_and_table_include_latency_summary() {
        let mut histogram = Histogram::with_default_bounds();
        for value in [100, 200, 300, 400] {
            histogram.record(value);
        }
        let report = RunReport {
            clients: 4,
            transactions: 4,
            errors: 1,
            rows: 8,
            elapsed: Duration::from_millis(500),
            histogram,
            first_error: Some("boom".to_owned()),
        };
        let json = report.render_json();
        assert!(json.contains("\"transactions\": 4"));
        assert!(json.contains("\"tps\": 8.00"));
        assert!(json.contains("\"rows_per_second\": 16.00"));
        assert!(json.contains("\"p99\""));
        assert!(json.contains("\"first_error\": \"boom\""));

        let table = report.render_table();
        assert!(table.contains("tps"));
        assert!(table.contains("p999"));
        assert!(table.contains("latencies in microseconds"));
    }
}
