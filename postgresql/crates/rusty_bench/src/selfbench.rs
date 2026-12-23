//! A self-contained benchmark of a locally started server.
//!
//! The harness locates or builds the `postgres` and `initdb` binaries, creates
//! a temporary data directory, starts the server on an ephemeral port, waits
//! for readiness with a bounded timeout, runs the built-in workloads through
//! [`crate::runner`], measures storage through [`crate::storage`], and repeats
//! the workload set for each configured table access method. The server is
//! stopped and the temporary directory removed by a Drop guard on success and
//! on error.

use std::fs::File;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusty_client::Client;

use crate::BenchError;
use crate::dsn::Dsn;
use crate::report::{Json, format_fixed, render_table};
use crate::runner::{self, RunConfig, RunReport, WorkloadSource};
use crate::storage;
use crate::workload::{Builtin, BuiltinKind};

/// Default client counts.
pub const DEFAULT_CLIENTS: [usize; 3] = [1, 4, 8];
/// Default access methods.
pub const DEFAULT_ACCESS_METHODS: [&str; 2] = ["heap", "rustycolumnar"];

/// Configuration for the selfbench command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfbenchConfig {
    /// Explicit `postgres` binary, or `None` to locate or build it.
    pub server_bin: Option<PathBuf>,
    /// Explicit `initdb` binary, or `None` to locate or build it.
    pub initdb_bin: Option<PathBuf>,
    /// Client counts to run for every workload.
    pub clients: Vec<usize>,
    /// Table access methods to compare.
    pub access_methods: Vec<String>,
    /// Duration of each workload case.
    pub duration: Option<Duration>,
    /// Transaction count of each workload case, instead of a duration.
    pub transactions: Option<u64>,
    /// Scale factor for the built-in workloads.
    pub scale: u32,
    /// Deterministic workload seed.
    pub seed: u64,
    /// How long to wait for the server to accept queries.
    pub ready_timeout: Duration,
    /// How long one workload case may run before it is abandoned.
    pub query_timeout: Duration,
    /// JSON report path.
    pub json_output: PathBuf,
    /// Markdown report path.
    pub markdown_output: PathBuf,
    /// Keep the temporary data directory (useful for debugging).
    pub keep_data_dir: bool,
}

impl Default for SelfbenchConfig {
    fn default() -> Self {
        Self {
            server_bin: None,
            initdb_bin: None,
            clients: DEFAULT_CLIENTS.to_vec(),
            access_methods: DEFAULT_ACCESS_METHODS
                .iter()
                .map(|method| (*method).to_owned())
                .collect(),
            duration: Some(Duration::from_secs(2)),
            transactions: None,
            scale: 1,
            seed: 1,
            ready_timeout: Duration::from_secs(30),
            query_timeout: Duration::from_secs(60),
            json_output: PathBuf::from("tmp/bench-report.json"),
            markdown_output: PathBuf::from("tmp/bench-report.md"),
            keep_data_dir: false,
        }
    }
}

impl SelfbenchConfig {
    /// Validates the configuration.
    pub fn validate(&self) -> Result<(), BenchError> {
        if self.clients.is_empty() || self.clients.contains(&0) {
            return Err(BenchError::Config(
                "client counts must be non-empty and greater than zero".to_owned(),
            ));
        }
        if self.access_methods.is_empty() {
            return Err(BenchError::Config(
                "at least one access method is required".to_owned(),
            ));
        }
        match (self.duration, self.transactions) {
            (Some(_), Some(_)) => Err(BenchError::Config(
                "choose either a duration or a transaction count, not both".to_owned(),
            )),
            (None, None) => Err(BenchError::Config(
                "a duration or transaction count is required".to_owned(),
            )),
            (Some(duration), None) if duration.is_zero() => Err(BenchError::Config(
                "duration must be greater than zero".to_owned(),
            )),
            (None, Some(0)) => Err(BenchError::Config(
                "transaction count must be greater than zero".to_owned(),
            )),
            _ if self.ready_timeout.is_zero() => Err(BenchError::Config(
                "ready timeout must be greater than zero".to_owned(),
            )),
            _ if self.query_timeout.is_zero() => Err(BenchError::Config(
                "query timeout must be greater than zero".to_owned(),
            )),
            _ => Ok(()),
        }
    }
}

/// Parses a comma-separated client list such as `1,4,8`.
pub fn parse_clients(value: &str) -> Result<Vec<usize>, BenchError> {
    let mut clients = Vec::new();
    for item in value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let count: usize = item.parse().map_err(|error| {
            BenchError::Config(format!("invalid client count {item:?}: {error}"))
        })?;
        if count == 0 {
            return Err(BenchError::Config(
                "client counts must be greater than zero".to_owned(),
            ));
        }
        if !clients.contains(&count) {
            clients.push(count);
        }
    }
    if clients.is_empty() {
        return Err(BenchError::Config("no client counts were given".to_owned()));
    }
    Ok(clients)
}

/// Parses a comma-separated access-method list.
pub fn parse_access_methods(value: &str) -> Result<Vec<String>, BenchError> {
    let mut methods = Vec::new();
    for item in value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let method = match item {
            "heap" => "heap",
            "rustycolumnar" | "columnar" => "rustycolumnar",
            other => {
                return Err(BenchError::Config(format!(
                    "unknown access method {other:?}; expected heap or rustycolumnar"
                )));
            }
        };
        if !methods.iter().any(|existing| existing == method) {
            methods.push(method.to_owned());
        }
    }
    if methods.is_empty() {
        return Err(BenchError::Config(
            "no access methods were given".to_owned(),
        ));
    }
    Ok(methods)
}

/// One built-in workload in the selfbench matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkloadSpec {
    /// Report name.
    pub name: &'static str,
    /// Built-in workload kind.
    pub kind: BuiltinKind,
}

/// The workloads run at every client count.
pub fn workload_specs() -> [WorkloadSpec; 3] {
    [
        WorkloadSpec {
            name: "tpcb",
            kind: BuiltinKind::Tpcb,
        },
        WorkloadSpec {
            name: "oltp",
            kind: BuiltinKind::Oltp,
        },
        WorkloadSpec {
            name: "scan",
            kind: BuiltinKind::Scan,
        },
    ]
}

/// The tables created by one workload.
pub fn workload_tables(kind: BuiltinKind) -> &'static [&'static str] {
    match kind {
        BuiltinKind::Tpcb => &[
            "pgbench_accounts",
            "pgbench_branches",
            "pgbench_tellers",
            "pgbench_history",
        ],
        BuiltinKind::Oltp => &["oltp_kv"],
        BuiltinKind::Scan => &["scan_data"],
    }
}

/// Located server binaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryPaths {
    /// The `postgres` server binary.
    pub server: PathBuf,
    /// The `initdb` binary.
    pub initdb: PathBuf,
}

/// One measured benchmark case.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchmarkCase {
    /// Access method used when the tables were created.
    pub access_method: String,
    /// Workload name.
    pub workload: String,
    /// Number of client threads.
    pub clients: usize,
    /// Successful transactions.
    pub transactions: u64,
    /// Failed transactions.
    pub errors: u64,
    /// Successful transactions per second.
    pub tps: f64,
    /// 50th percentile latency in microseconds.
    pub p50_us: Option<u64>,
    /// 95th percentile latency in microseconds.
    pub p95_us: Option<u64>,
    /// 99th percentile latency in microseconds.
    pub p99_us: Option<u64>,
    /// Rows returned per second (meaningful for the scan workload).
    pub rows_per_second: Option<f64>,
    /// First transaction error, if any.
    pub error: Option<String>,
}

/// Storage measured after a set of workloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageResult {
    /// Access method.
    pub access_method: String,
    /// `pg_database_size` of the benchmark database.
    pub database_bytes: Option<u64>,
    /// Sum of `pg_total_relation_size` over the benchmark tables.
    pub table_bytes: Option<u64>,
    /// Error from the size mode, if it failed.
    pub error: Option<String>,
}

/// A failed selfbench step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfbenchFailure {
    /// Where the failure happened.
    pub stage: String,
    /// The error message, including SQLSTATE when the server reported one.
    pub message: String,
}

/// The full selfbench result.
#[derive(Clone, Debug, PartialEq)]
pub struct SelfbenchReport {
    /// Server command description.
    pub server: String,
    /// Client counts that were run.
    pub clients: Vec<usize>,
    /// Access methods that were run.
    pub access_methods: Vec<String>,
    /// Benchmark cases.
    pub cases: Vec<BenchmarkCase>,
    /// Storage measurements per access method.
    pub storage: Vec<StorageResult>,
    /// Failures that did not abort the whole run.
    pub failures: Vec<SelfbenchFailure>,
}

impl SelfbenchReport {
    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        Json::Object(vec![
            ("server".to_owned(), Json::string(&self.server)),
            (
                "clients".to_owned(),
                Json::Array(
                    self.clients
                        .iter()
                        .map(|count| Json::u64(*count as u64))
                        .collect(),
                ),
            ),
            (
                "access_methods".to_owned(),
                Json::Array(self.access_methods.iter().map(Json::string).collect()),
            ),
            (
                "results".to_owned(),
                Json::Array(
                    self.cases
                        .iter()
                        .map(|case| {
                            Json::Object(vec![
                                (
                                    "access_method".to_owned(),
                                    Json::string(&case.access_method),
                                ),
                                ("workload".to_owned(), Json::string(&case.workload)),
                                ("clients".to_owned(), Json::u64(case.clients as u64)),
                                ("transactions".to_owned(), Json::u64(case.transactions)),
                                ("errors".to_owned(), Json::u64(case.errors)),
                                ("tps".to_owned(), Json::f64(case.tps, 2)),
                                ("p50_us".to_owned(), Json::optional_u64(case.p50_us)),
                                ("p95_us".to_owned(), Json::optional_u64(case.p95_us)),
                                ("p99_us".to_owned(), Json::optional_u64(case.p99_us)),
                                (
                                    "rows_per_second".to_owned(),
                                    case.rows_per_second
                                        .map_or(Json::Null, |value| Json::f64(value, 2)),
                                ),
                                (
                                    "error".to_owned(),
                                    case.error.clone().map_or(Json::Null, Json::String),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "storage".to_owned(),
                Json::Array(
                    self.storage
                        .iter()
                        .map(|storage| {
                            Json::Object(vec![
                                (
                                    "access_method".to_owned(),
                                    Json::string(&storage.access_method),
                                ),
                                (
                                    "database_bytes".to_owned(),
                                    Json::optional_u64(storage.database_bytes),
                                ),
                                (
                                    "table_bytes".to_owned(),
                                    Json::optional_u64(storage.table_bytes),
                                ),
                                (
                                    "error".to_owned(),
                                    storage.error.clone().map_or(Json::Null, Json::String),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "failures".to_owned(),
                Json::Array(
                    self.failures
                        .iter()
                        .map(|failure| {
                            Json::Object(vec![
                                ("stage".to_owned(), Json::string(&failure.stage)),
                                ("message".to_owned(), Json::string(&failure.message)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    /// Renders the report as pretty JSON.
    pub fn render_json(&self) -> String {
        self.to_json().render()
    }

    /// Renders the report as a human-readable text report.
    pub fn render_table(&self) -> String {
        let mut out = format!("server: {}\n\nresults\n", self.server);
        let rows: Vec<Vec<String>> = self
            .cases
            .iter()
            .map(|case| {
                vec![
                    case.access_method.clone(),
                    case.workload.clone(),
                    case.clients.to_string(),
                    format_fixed(case.tps, 2),
                    case.p50_us
                        .map_or("-".to_owned(), |value| value.to_string()),
                    case.p95_us
                        .map_or("-".to_owned(), |value| value.to_string()),
                    case.p99_us
                        .map_or("-".to_owned(), |value| value.to_string()),
                    case.errors.to_string(),
                    case.rows_per_second
                        .map_or("-".to_owned(), |value| format_fixed(value, 2)),
                ]
            })
            .collect();
        out.push_str(&render_table(
            &[
                "am", "workload", "clients", "tps", "p50", "p95", "p99", "errors", "rows/s",
            ],
            &rows,
        ));
        out.push('\n');

        if !self.storage.is_empty() {
            out.push_str("storage\n");
            let rows: Vec<Vec<String>> = self
                .storage
                .iter()
                .map(|storage| {
                    vec![
                        storage.access_method.clone(),
                        storage
                            .database_bytes
                            .map_or("-".to_owned(), |value| value.to_string()),
                        storage
                            .table_bytes
                            .map_or("-".to_owned(), |value| value.to_string()),
                        storage.error.clone().unwrap_or_default(),
                    ]
                })
                .collect();
            out.push_str(&render_table(
                &["am", "database bytes", "table bytes", "error"],
                &rows,
            ));
            out.push('\n');
        }

        if !self.failures.is_empty() {
            out.push_str("failures\n");
            let rows: Vec<Vec<String>> = self
                .failures
                .iter()
                .map(|failure| vec![failure.stage.clone(), failure.message.clone()])
                .collect();
            out.push_str(&render_table(&["stage", "message"], &rows));
        }
        out
    }

    /// Renders a Markdown report.
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# rusty_bench selfbench\n\n");
        out.push_str(&format!("Server: `{}`\n\n", self.server));
        out.push_str(&format!(
            "Clients: {}\n\nAccess methods: {}\n\n",
            self.clients
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            self.access_methods.join(", ")
        ));

        out.push_str("## Results\n\n");
        out.push_str(
            "| access method | workload | clients | tps | p50 us | p95 us | p99 us | errors | rows/s |\n",
        );
        out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
        for case in &self.cases {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                md_cell(&case.access_method),
                md_cell(&case.workload),
                case.clients,
                format_fixed(case.tps, 2),
                case.p50_us
                    .map_or("-".to_owned(), |value| value.to_string()),
                case.p95_us
                    .map_or("-".to_owned(), |value| value.to_string()),
                case.p99_us
                    .map_or("-".to_owned(), |value| value.to_string()),
                case.errors,
                case.rows_per_second
                    .map_or("-".to_owned(), |value| format_fixed(value, 2)),
            ));
        }

        out.push_str("\n## Storage\n\n");
        out.push_str("| access method | database bytes | table bytes | error |\n");
        out.push_str("| --- | --- | --- | --- |\n");
        for storage in &self.storage {
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                md_cell(&storage.access_method),
                storage
                    .database_bytes
                    .map_or("-".to_owned(), |value| value.to_string()),
                storage
                    .table_bytes
                    .map_or("-".to_owned(), |value| value.to_string()),
                md_cell(storage.error.as_deref().unwrap_or("")),
            ));
        }

        out.push_str("\n## Failures\n\n");
        if self.failures.is_empty() {
            out.push_str("No failures.\n");
        } else {
            for failure in &self.failures {
                out.push_str(&format!(
                    "- **{}**: {}\n",
                    md_cell(&failure.stage),
                    md_cell(&failure.message)
                ));
            }
        }
        out
    }

    /// Writes the JSON and Markdown reports.
    pub fn write_files(&self, config: &SelfbenchConfig) -> Result<(), BenchError> {
        write_file(&config.json_output, &self.render_json())?;
        write_file(&config.markdown_output, &self.render_markdown())?;
        Ok(())
    }
}

fn md_cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

fn write_file(path: &Path, contents: &str) -> Result<(), BenchError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, contents)?;
    Ok(())
}

/// Runs the selfbench matrix and writes the reports.
///
/// Returns an error when no benchmark case could run; the report files are
/// still written first so the collected failures are available.
pub fn run_selfbench(config: &SelfbenchConfig) -> Result<SelfbenchReport, BenchError> {
    config.validate()?;
    let binaries = locate_binaries(config.server_bin.as_deref(), config.initdb_bin.as_deref())?;
    let mut report = SelfbenchReport {
        server: format!(
            "{} + {}",
            binaries.server.display(),
            binaries.initdb.display()
        ),
        clients: config.clients.clone(),
        access_methods: config.access_methods.clone(),
        cases: Vec::new(),
        storage: Vec::new(),
        failures: Vec::new(),
    };

    for access_method in &config.access_methods {
        match run_access_method(config, &binaries, access_method) {
            Ok(outcome) => {
                report.cases.extend(outcome.cases);
                report.storage.push(outcome.storage);
                report.failures.extend(outcome.failures);
            }
            Err(error) => report.failures.push(SelfbenchFailure {
                stage: format!("access method {access_method}"),
                message: error.to_string(),
            }),
        }
    }

    report.write_files(config)?;

    if report.cases.is_empty() {
        let messages = report
            .failures
            .iter()
            .map(|failure| format!("{}: {}", failure.stage, failure.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(BenchError::Config(if messages.is_empty() {
            "selfbench produced no results".to_owned()
        } else {
            format!("selfbench produced no results: {messages}")
        }));
    }
    Ok(report)
}

struct AccessMethodOutcome {
    cases: Vec<BenchmarkCase>,
    storage: StorageResult,
    failures: Vec<SelfbenchFailure>,
}

fn run_access_method(
    config: &SelfbenchConfig,
    binaries: &BinaryPaths,
    access_method: &str,
) -> Result<AccessMethodOutcome, BenchError> {
    let mut session = ServerSession::start(config, binaries, access_method)?;
    let dsn = session.dsn.clone();
    let mut cases = Vec::new();
    let mut failures = Vec::new();

    for spec in workload_specs() {
        if let Err(error) = setup_workload(&dsn, spec, config) {
            failures.push(SelfbenchFailure {
                stage: format!("setup {}", spec.name),
                message: error.to_string(),
            });
            continue;
        }
        for &clients in &config.clients {
            let run_config = RunConfig {
                dsn: dsn.clone(),
                workload: WorkloadSource::Builtin(spec.kind),
                clients,
                duration: config.duration,
                transactions: config.transactions,
                scale: config.scale,
                seed: config.seed,
                initialize: false,
            };
            match run_bounded(run_config, config.query_timeout) {
                Ok(report) => {
                    cases.push(case_from_report(access_method, spec.name, clients, &report))
                }
                Err(BoundedRunError::Timeout) => {
                    session.stop();
                    return Err(BenchError::Config(format!(
                        "{} with {clients} client(s) exceeded the query timeout of {} ms",
                        spec.name,
                        config.query_timeout.as_millis()
                    )));
                }
                Err(BoundedRunError::Failed(error)) => failures.push(SelfbenchFailure {
                    stage: format!("{} clients={clients}", spec.name),
                    message: error.to_string(),
                }),
            }
        }
    }

    let tables: Vec<String> = workload_specs()
        .iter()
        .flat_map(|spec| {
            workload_tables(spec.kind)
                .iter()
                .map(|table| (*table).to_owned())
        })
        .collect();
    let storage = measure_storage(&dsn, access_method, &tables);

    session.stop();
    Ok(AccessMethodOutcome {
        cases,
        storage,
        failures,
    })
}

fn measure_storage(dsn: &Dsn, access_method: &str, tables: &[String]) -> StorageResult {
    let mut client = match Client::connect(dsn.to_client_options()) {
        Ok(client) => client,
        Err(error) => {
            return StorageResult {
                access_method: access_method.to_owned(),
                database_bytes: None,
                table_bytes: None,
                error: Some(error.to_string()),
            };
        }
    };
    let database = storage::database_sizes(&mut client, &["postgres".to_owned()]);
    let table = storage::table_sizes(&mut client, tables);
    let _ = client.close();

    let mut errors = Vec::new();
    let database_bytes = match database {
        Ok(sizes) => sizes.first().map(|database| database.bytes),
        Err(error) => {
            errors.push(format!("database size: {error}"));
            None
        }
    };
    let table_bytes = match table {
        Ok(sizes) => Some(sizes.iter().map(|table| table.total).sum()),
        Err(error) => {
            errors.push(format!("table size: {error}"));
            None
        }
    };
    StorageResult {
        access_method: access_method.to_owned(),
        database_bytes,
        table_bytes,
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        },
    }
}

fn case_from_report(
    access_method: &str,
    workload: &str,
    clients: usize,
    report: &RunReport,
) -> BenchmarkCase {
    BenchmarkCase {
        access_method: access_method.to_owned(),
        workload: workload.to_owned(),
        clients,
        transactions: report.transactions,
        errors: report.errors,
        tps: report.tps(),
        p50_us: report.histogram.percentile(50.0),
        p95_us: report.histogram.percentile(95.0),
        p99_us: report.histogram.percentile(99.0),
        rows_per_second: (workload == "scan").then(|| report.rows_per_second()),
        error: report.first_error.clone(),
    }
}

fn setup_workload(
    dsn: &Dsn,
    spec: WorkloadSpec,
    config: &SelfbenchConfig,
) -> Result<(), BenchError> {
    let mut client = Client::connect(dsn.to_client_options())?;
    for statement in setup_statements(spec, config) {
        client.simple_query(&statement).map_err(|error| {
            BenchError::Config(format!("statement {statement:?} failed: {error}"))
        })?;
    }
    for seed in seed_tables(spec.kind, config.scale) {
        let copy = format!("COPY {} ({}) FROM STDIN", seed.table, seed.columns);
        client
            .copy_in(&copy, seed.data.as_bytes())
            .map_err(|error| {
                BenchError::Config(format!("seeding {} failed: {error}", seed.table))
            })?;
    }
    let _ = client.close();
    Ok(())
}

/// Schema statements for a fresh cluster.
///
/// The `DROP TABLE IF EXISTS` statements and `generate_series` bulk inserts
/// from the generator's setup are skipped: selfbench starts each access method
/// from a new data directory and seeds the tables through `COPY`. Declarative
/// primary-key, foreign-key and default clauses are dropped because a target
/// server may not implement them; column types and the workload SQL are
/// unchanged.
fn setup_statements(spec: WorkloadSpec, config: &SelfbenchConfig) -> Vec<String> {
    Builtin::new(spec.kind, config.scale, config.seed)
        .setup_sql()
        .into_iter()
        .filter(|statement| !is_drop_statement(statement))
        .filter(|statement| !statement.contains("generate_series"))
        .filter(|statement| !is_create_index(statement))
        .map(|statement| portable_statement(&statement))
        .collect()
}

fn is_drop_statement(statement: &str) -> bool {
    statement
        .trim_start()
        .to_ascii_uppercase()
        .starts_with("DROP TABLE")
}

fn is_create_index(statement: &str) -> bool {
    statement
        .trim_start()
        .to_ascii_uppercase()
        .starts_with("CREATE INDEX")
}

fn portable_statement(statement: &str) -> String {
    statement
        .replace(" PRIMARY KEY", "")
        .replace(" REFERENCES pgbench_branches (bid)", "")
        .replace(" DEFAULT 0", "")
        .replace(" DEFAULT ''", "")
        .replace("mtime timestamp", "mtime text")
}

struct SeedTable {
    table: &'static str,
    columns: &'static str,
    data: String,
}

fn seed_tables(kind: BuiltinKind, scale: u32) -> Vec<SeedTable> {
    let scale = u64::from(scale.max(1));
    match kind {
        BuiltinKind::Tpcb => {
            let branches = scale;
            let tellers = scale * 10;
            let accounts = scale * 100_000;
            let mut branch_data = String::new();
            for bid in 1..=branches {
                branch_data.push_str(&format!("{bid}\t0\t\n"));
            }
            let mut teller_data = String::new();
            for tid in 1..=tellers {
                let bid = (tid - 1) / 10 + 1;
                teller_data.push_str(&format!("{tid}\t{bid}\t0\t\n"));
            }
            let mut account_data = String::new();
            for aid in 1..=accounts {
                let bid = (aid - 1) / 100_000 + 1;
                account_data.push_str(&format!("{aid}\t{bid}\t0\t\n"));
            }
            vec![
                SeedTable {
                    table: "pgbench_branches",
                    columns: "bid, bbalance, filler",
                    data: branch_data,
                },
                SeedTable {
                    table: "pgbench_tellers",
                    columns: "tid, bid, tbalance, filler",
                    data: teller_data,
                },
                SeedTable {
                    table: "pgbench_accounts",
                    columns: "aid, bid, abalance, filler",
                    data: account_data,
                },
            ]
        }
        BuiltinKind::Oltp => {
            let mut data = String::new();
            for id in 1..=scale * 10_000 {
                data.push_str(&format!("{id}\t{}\tseed\n", id % 1000));
            }
            vec![SeedTable {
                table: "oltp_kv",
                columns: "id, value, note",
                data,
            }]
        }
        BuiltinKind::Scan => {
            let mut data = String::new();
            for id in 1..=scale * 100_000 {
                data.push_str(&format!("{id}\tpayload-{id}\t{}\n", id % 1000));
            }
            vec![SeedTable {
                table: "scan_data",
                columns: "id, payload, amount",
                data,
            }]
        }
    }
}

enum BoundedRunError {
    Failed(BenchError),
    Timeout,
}

fn run_bounded(config: RunConfig, timeout: Duration) -> Result<RunReport, BoundedRunError> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(runner::run(&config));
    });
    match receiver.recv_timeout(timeout) {
        Ok(result) => result.map_err(BoundedRunError::Failed),
        Err(_) => Err(BoundedRunError::Timeout),
    }
}

fn locate_binaries(
    server: Option<&Path>,
    initdb: Option<&Path>,
) -> Result<BinaryPaths, BenchError> {
    let dirs = binary_search_dirs();
    let server = locate_one("postgres", server, &dirs)?;
    let initdb = locate_one("initdb", initdb, &dirs)?;
    Ok(BinaryPaths { server, initdb })
}

fn locate_one(
    name: &str,
    explicit: Option<&Path>,
    dirs: &[PathBuf],
) -> Result<PathBuf, BenchError> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(BenchError::Config(format!(
            "{} does not exist",
            path.display()
        )));
    }
    if let Some(path) = std::env::var_os(format!("RUSTY_{}_BIN", name.to_ascii_uppercase()))
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        return Ok(path);
    }
    if let Some(path) = find_binary(name, dirs) {
        return Ok(path);
    }

    build_binaries()?;
    find_binary(name, dirs).ok_or_else(|| {
        BenchError::Config(format!(
            "could not find the {name} binary after building the workspace"
        ))
    })
}

fn find_binary(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    dirs.iter()
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
}

fn binary_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.to_path_buf());
        }
    }
    if let Some(target) = std::env::var_os("CARGO_TARGET_DIR") {
        dirs.push(PathBuf::from(target).join("debug"));
    }
    let root = workspace_root();
    dirs.push(root.join("target").join("debug"));
    dirs.push(root.join("target").join("rusty_bench").join("debug"));
    let mut unique = Vec::new();
    for dir in dirs {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    unique
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn build_binaries() -> Result<(), BenchError> {
    let root = workspace_root();
    let output = Command::new("cargo")
        .current_dir(&root)
        .arg("build")
        .arg("-p")
        .arg("rusty_server")
        .arg("-p")
        .arg("rusty_initdb")
        .arg("--bins")
        .output()?;
    if !output.status.success() {
        return Err(BenchError::Config(format!(
            "building the server binaries failed: {}",
            output_tail(&output.stderr)
        )));
    }
    Ok(())
}

fn output_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(20);
    lines[start..].join("\n")
}

fn ephemeral_port() -> Result<u16, BenchError> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

struct ServerSession {
    root: TempDir,
    child: Child,
    dsn: Dsn,
}

impl ServerSession {
    fn start(
        config: &SelfbenchConfig,
        binaries: &BinaryPaths,
        access_method: &str,
    ) -> Result<Self, BenchError> {
        let root = TempDir::create("server", config.keep_data_dir)?;
        let data_dir = root.path.join("data");
        let socket_dir = root.path.join("socket");
        std::fs::create_dir_all(&socket_dir)?;

        let initdb = Command::new(&binaries.initdb)
            .arg("-D")
            .arg(&data_dir)
            .arg("-U")
            .arg("postgres")
            .arg("--auth=trust")
            .arg("--no-locale")
            .output()?;
        if !initdb.status.success() {
            return Err(BenchError::Config(format!(
                "initdb failed: {}{}",
                output_tail(&initdb.stdout),
                output_tail(&initdb.stderr)
            )));
        }

        let port = ephemeral_port()?;
        let stdout_path = root.path.join("server.stdout.log");
        let stderr_path = root.path.join("server.stderr.log");
        let stdout = File::create(&stdout_path)?;
        let stderr = File::create(&stderr_path)?;
        let child = Command::new(&binaries.server)
            .arg("-D")
            .arg(&data_dir)
            .arg("-p")
            .arg(port.to_string())
            .arg("-h")
            .arg("127.0.0.1")
            .arg("-k")
            .arg(&socket_dir)
            .arg("-c")
            .arg(format!("default_table_access_method={access_method}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()?;

        let dsn = Dsn::parse(&format!(
            "postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"
        ))?;
        let mut session = Self { root, child, dsn };
        if let Err(error) = wait_for_ready(&mut session.child, &session.dsn, config.ready_timeout) {
            let logs = session.logs();
            session.stop();
            return Err(BenchError::Config(format!(
                "{error}\nserver output:\n{logs}"
            )));
        }
        Ok(session)
    }

    fn logs(&self) -> String {
        let mut out = String::new();
        for name in ["server.stdout.log", "server.stderr.log"] {
            let path = self.root.path.join(name);
            if let Ok(text) = std::fs::read_to_string(&path) {
                if !text.is_empty() {
                    out.push_str(&format!("[{name}]\n{text}\n"));
                }
            }
        }
        out
    }

    fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        if let Some(mut stdin) = self.child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(b"quit\n");
            let _ = stdin.flush();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {}
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServerSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_for_ready(child: &mut Child, dsn: &Dsn, timeout: Duration) -> Result<(), BenchError> {
    let deadline = Instant::now() + timeout;
    let mut last_error = String::from("no connection attempt completed");
    loop {
        if Instant::now() >= deadline {
            return Err(BenchError::Config(format!(
                "server did not become ready within {} ms: {last_error}",
                timeout.as_millis()
            )));
        }
        if let Some(status) = child.try_wait()? {
            return Err(BenchError::Config(format!(
                "server exited during startup with {status}"
            )));
        }
        let options = dsn
            .to_client_options()
            .with_connect_timeout(Duration::from_millis(250));
        match Client::connect(options) {
            Ok(mut client) => match client.simple_query("SELECT 1") {
                Ok(_) => {
                    let _ = client.close();
                    return Ok(());
                }
                Err(error) => last_error = error.to_string(),
            },
            Err(error) => last_error = error.to_string(),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl TempDir {
    fn create(prefix: &str, keep: bool) -> Result<Self, BenchError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "rusty_bench_{prefix}_{}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path, keep })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rusty_bench_selfbench_test_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn parses_client_matrix() {
        assert_eq!(parse_clients("1,4,8").unwrap(), vec![1, 4, 8]);
        assert_eq!(parse_clients(" 8, 1, 4, 8 ").unwrap(), vec![8, 1, 4]);
        assert!(parse_clients("").is_err());
        assert!(parse_clients("0").is_err());
        assert!(parse_clients("1,x").is_err());
    }

    #[test]
    fn parses_access_methods() {
        assert_eq!(
            parse_access_methods("heap,rustycolumnar").unwrap(),
            vec!["heap", "rustycolumnar"]
        );
        assert_eq!(
            parse_access_methods("columnar,heap,heap").unwrap(),
            vec!["rustycolumnar", "heap"]
        );
        assert!(parse_access_methods("").is_err());
        assert!(parse_access_methods("btree").is_err());
    }

    #[test]
    fn default_config_is_the_client_matrix() {
        let config = SelfbenchConfig::default();
        assert_eq!(config.clients, vec![1, 4, 8]);
        assert_eq!(config.access_methods, vec!["heap", "rustycolumnar"]);
        assert!(config.validate().is_ok());
        assert_eq!(workload_specs().len(), 3);
        assert_eq!(workload_specs()[0].kind, BuiltinKind::Tpcb);
    }

    #[test]
    fn validates_selfbench_config() {
        assert!(
            SelfbenchConfig {
                clients: Vec::new(),
                ..SelfbenchConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SelfbenchConfig {
                transactions: Some(10),
                ..SelfbenchConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SelfbenchConfig {
                duration: None,
                ..SelfbenchConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SelfbenchConfig {
                query_timeout: Duration::ZERO,
                ..SelfbenchConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SelfbenchConfig {
                access_methods: Vec::new(),
                ..SelfbenchConfig::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn workload_tables_cover_each_workload() {
        assert_eq!(workload_tables(BuiltinKind::Tpcb).len(), 4);
        assert_eq!(workload_tables(BuiltinKind::Oltp), ["oltp_kv"]);
        assert_eq!(workload_tables(BuiltinKind::Scan), ["scan_data"]);
    }

    #[test]
    fn fresh_setup_skips_drop_statements() {
        let config = SelfbenchConfig::default();
        for spec in workload_specs() {
            let statements = setup_statements(spec, &config);
            assert!(!statements.is_empty());
            assert!(
                statements
                    .iter()
                    .all(|statement| !is_drop_statement(statement))
            );
            assert!(
                statements
                    .iter()
                    .all(|statement| !statement.contains("PRIMARY KEY"))
            );
            assert!(
                statements
                    .iter()
                    .all(|statement| !statement.contains("REFERENCES"))
            );
            assert!(
                statements
                    .iter()
                    .all(|statement| !statement.to_ascii_uppercase().contains("CREATE INDEX"))
            );
            assert!(
                statements
                    .iter()
                    .any(|statement| statement.contains("CREATE TABLE"))
            );
        }
        assert!(is_drop_statement("  drop table if exists t"));
        assert!(!is_drop_statement("CREATE TABLE t (id int)"));
        assert_eq!(
            portable_statement("CREATE TABLE t (id integer PRIMARY KEY, other integer)"),
            "CREATE TABLE t (id integer, other integer)"
        );
        assert_eq!(
            portable_statement("CREATE TABLE t (id integer NOT NULL DEFAULT 0)"),
            "CREATE TABLE t (id integer NOT NULL)"
        );
        assert_eq!(
            portable_statement("CREATE TABLE t (mtime timestamp NOT NULL)"),
            "CREATE TABLE t (mtime text NOT NULL)"
        );
    }

    #[test]
    fn seed_data_has_expected_rows_and_keys() {
        let tpcb = seed_tables(BuiltinKind::Tpcb, 1);
        assert_eq!(tpcb.len(), 3);
        let rows = |table: &SeedTable| table.data.lines().count() as u64;
        assert_eq!(rows(&tpcb[0]), 1);
        assert_eq!(rows(&tpcb[1]), 10);
        assert_eq!(rows(&tpcb[2]), 100_000);
        for line in tpcb[2].data.lines() {
            let fields: Vec<u64> = line
                .split('\t')
                .take(2)
                .map(|field| field.parse().unwrap())
                .collect();
            assert!(fields[0] >= 1);
            assert_eq!((fields[0] - 1) / 100_000 + 1, fields[1]);
        }
        for line in tpcb[1].data.lines() {
            let fields: Vec<u64> = line
                .split('\t')
                .take(2)
                .map(|field| field.parse().unwrap())
                .collect();
            assert_eq!((fields[0] - 1) / 10 + 1, fields[1]);
        }

        let oltp = seed_tables(BuiltinKind::Oltp, 1);
        assert_eq!(oltp[0].data.lines().count(), 10_000);
        let scan = seed_tables(BuiltinKind::Scan, 1);
        assert_eq!(scan[0].data.lines().count(), 100_000);
        assert!(scan[0].data.starts_with("1\tpayload-1\t1\n"));
    }

    #[test]
    fn finds_binaries_in_search_directories() {
        let dir = temp_dir("bins");
        let name = if cfg!(windows) {
            "postgres.exe"
        } else {
            "postgres"
        };
        std::fs::write(dir.join(name), b"fake").unwrap();
        assert_eq!(
            find_binary("postgres", std::slice::from_ref(&dir)),
            Some(dir.join(name))
        );
        assert_eq!(find_binary("initdb", std::slice::from_ref(&dir)), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn report_renders_all_sections() {
        let report = SelfbenchReport {
            server: "postgres + initdb".to_owned(),
            clients: vec![1, 4],
            access_methods: vec!["heap".to_owned(), "rustycolumnar".to_owned()],
            cases: vec![BenchmarkCase {
                access_method: "heap".to_owned(),
                workload: "scan".to_owned(),
                clients: 4,
                transactions: 10,
                errors: 1,
                tps: 20.5,
                p50_us: Some(100),
                p95_us: Some(200),
                p99_us: Some(300),
                rows_per_second: Some(1000.0),
                error: Some("boom".to_owned()),
            }],
            storage: vec![StorageResult {
                access_method: "heap".to_owned(),
                database_bytes: Some(4096),
                table_bytes: Some(2048),
                error: None,
            }],
            failures: vec![SelfbenchFailure {
                stage: "setup tpcb".to_owned(),
                message: "ERROR 42883: missing function".to_owned(),
            }],
        };
        let table = report.render_table();
        assert!(table.contains("results"));
        assert!(table.contains("scan"));
        assert!(table.contains("1000.00"));
        assert!(table.contains("storage"));
        assert!(table.contains("4096"));
        assert!(table.contains("failures"));
        assert!(table.contains("42883"));

        let markdown = report.render_markdown();
        assert!(markdown.starts_with("# rusty_bench selfbench"));
        assert!(markdown.contains("| heap | scan | 4 | 20.50 |"));
        assert!(markdown.contains("## Storage"));
        assert!(markdown.contains("**setup tpcb**: ERROR 42883"));
    }

    #[test]
    fn json_schema_has_the_expected_shape() {
        let report = SelfbenchReport {
            server: "server".to_owned(),
            clients: vec![1],
            access_methods: vec!["heap".to_owned()],
            cases: vec![BenchmarkCase {
                access_method: "heap".to_owned(),
                workload: "oltp".to_owned(),
                clients: 1,
                transactions: 2,
                errors: 0,
                tps: 1.5,
                p50_us: Some(10),
                p95_us: Some(20),
                p99_us: Some(30),
                rows_per_second: None,
                error: None,
            }],
            storage: vec![StorageResult {
                access_method: "heap".to_owned(),
                database_bytes: Some(1),
                table_bytes: Some(2),
                error: None,
            }],
            failures: Vec::new(),
        };
        let json = Json::parse(&report.render_json()).unwrap();
        let Json::Object(entries) = json else {
            panic!("expected object");
        };
        let keys: Vec<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "server",
                "clients",
                "access_methods",
                "results",
                "storage",
                "failures"
            ]
        );
        let results = entries.iter().find(|(key, _)| key == "results").unwrap();
        let Json::Array(cases) = &results.1 else {
            panic!("expected results array");
        };
        let Json::Object(case) = &cases[0] else {
            panic!("expected case object");
        };
        let case_keys: Vec<&str> = case.iter().map(|(key, _)| key.as_str()).collect();
        assert!(case_keys.contains(&"tps"));
        assert!(case_keys.contains(&"p99_us"));
        assert!(case_keys.contains(&"rows_per_second"));
    }

    #[test]
    fn report_files_are_written() {
        let dir = temp_dir("files");
        let config = SelfbenchConfig {
            json_output: dir.join("nested/report.json"),
            markdown_output: dir.join("report.md"),
            ..SelfbenchConfig::default()
        };
        let report = SelfbenchReport {
            server: "server".to_owned(),
            clients: vec![1],
            access_methods: vec!["heap".to_owned()],
            cases: Vec::new(),
            storage: Vec::new(),
            failures: Vec::new(),
        };
        report.write_files(&config).unwrap();
        assert!(dir.join("nested/report.json").is_file());
        assert!(dir.join("report.md").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cleanup_guard_removes_the_directory() {
        let dir = temp_dir("cleanup");
        let path = dir.clone();
        {
            let guard = TempDir {
                path: dir,
                keep: false,
            };
            std::fs::write(guard.path.join("file"), b"data").unwrap();
        }
        assert!(!path.exists());
    }

    #[test]
    fn keep_guard_leaves_the_directory() {
        let dir = temp_dir("keep");
        let path = dir.clone();
        {
            let _guard = TempDir {
                path: dir,
                keep: true,
            };
        }
        assert!(path.exists());
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[cfg(unix)]
    fn fake_command(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-server.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn readiness_times_out_with_a_fake_command() {
        let dir = temp_dir("ready");
        let script = fake_command(
            &dir,
            "while read line; do [ \"$line\" = quit ] && exit 0; done",
        );
        let mut child = Command::new(&script).stdin(Stdio::piped()).spawn().unwrap();
        let dsn = Dsn::parse("postgres://postgres@127.0.0.1:1/postgres?sslmode=disable").unwrap();
        let started = Instant::now();
        let error = wait_for_ready(&mut child, &dsn, Duration::from_millis(200)).unwrap_err();
        assert!(
            error.to_string().contains("did not become ready"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn server_session_cleans_up_on_drop() {
        let dir = temp_dir("session");
        let script = fake_command(
            &dir,
            "while read line; do [ \"$line\" = quit ] && exit 0; done",
        );
        let child = Command::new(&script).stdin(Stdio::piped()).spawn().unwrap();
        let root_path = dir.join("root");
        std::fs::create_dir_all(&root_path).unwrap();
        let started = Instant::now();
        {
            let _session = ServerSession {
                root: TempDir {
                    path: root_path.clone(),
                    keep: false,
                },
                child,
                dsn: Dsn::parse("postgres://postgres@127.0.0.1:1/postgres").unwrap(),
            };
        }
        assert!(!root_path.exists());
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
