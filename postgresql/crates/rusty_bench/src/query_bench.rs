//! Analytical query benchmarking against a live server.
//!
//! Fixture tables are created from the existing generators, loaded with
//! `COPY`, and then the embedded TPC-H and ClickBench query sets are run with
//! the per-query timeout and hashing from [`crate::query_runner`].

use std::collections::BTreeMap;
use std::path::Path;

use rusty_client::Client;

use crate::BenchError;
use crate::analytical::{tpch_copy_data, tpch_data_files, tsv_rows};
use crate::dsn::Dsn;
use crate::generate::{HitsConfig, Skew, generate_tpch, write_hits};
use crate::queries::TpchParams;
use crate::query_runner::{
    NamedQuery, QueryMeasurement, QueryStatus, ServerQueryRun, clickbench_named_queries,
    run_on_server, tpch_named_queries,
};
use crate::report::{Json, format_fixed, render_table};
use crate::selfbench::Environment;

/// Settings for the analytical part of a selfbench run.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryBenchConfig {
    /// TPC-H scale factor for the generated fixture data.
    pub scale: f64,
    /// Number of synthetic hits rows.
    pub hits_rows: u64,
    /// Deterministic generator seed.
    pub seed: u64,
    /// Per-query timeout.
    pub timeout: std::time::Duration,
}

/// Results for one access method.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryBenchRun {
    /// Access method used to create the fixture tables.
    pub access_method: String,
    /// TPC-H query results, when the set was attempted.
    pub tpch: Option<ServerQueryRun>,
    /// ClickBench query results, when the set was attempted.
    pub clickbench: Option<ServerQueryRun>,
    /// Fixture creation or loading failures.
    pub setup_failures: Vec<String>,
}

impl QueryBenchRun {
    /// Every measurement with its set name.
    pub fn measurements(&self) -> Vec<(&'static str, &QueryMeasurement)> {
        let mut out = Vec::new();
        if let Some(run) = &self.tpch {
            out.extend(run.queries.iter().map(|query| ("tpch", query)));
        }
        if let Some(run) = &self.clickbench {
            out.extend(run.queries.iter().map(|query| ("clickbench", query)));
        }
        out
    }
}

/// Aggregated status and latency information for one access method.
#[derive(Clone, Debug, PartialEq)]
pub struct QuerySummary {
    /// Access method.
    pub access_method: String,
    /// Queries that completed.
    pub supported: usize,
    /// Queries that returned an error.
    pub unsupported: usize,
    /// Queries that hit the timeout.
    pub timeouts: usize,
    /// Geometric mean latency in microseconds over successful queries.
    pub geometric_mean_us: Option<f64>,
    /// The five slowest queries as `(set/query, microseconds)`.
    pub slowest: Vec<(String, u64)>,
    /// SQLSTATE frequencies, including `none`.
    pub sqlstates: Vec<(String, usize)>,
    /// Grouped blocking features.
    pub blocking_features: Vec<(String, usize)>,
}

impl QuerySummary {
    /// Builds the summary for `run`.
    pub fn from_run(run: &QueryBenchRun) -> Self {
        let measurements = run.measurements();
        let supported = measurements
            .iter()
            .filter(|(_, query)| query.status == QueryStatus::Ok)
            .count();
        let unsupported = measurements
            .iter()
            .filter(|(_, query)| query.status == QueryStatus::Error)
            .count();
        let timeouts = measurements
            .iter()
            .filter(|(_, query)| query.status == QueryStatus::Timeout)
            .count();

        let latencies: Vec<f64> = measurements
            .iter()
            .filter(|(_, query)| query.status == QueryStatus::Ok)
            .map(|(_, query)| (query.latency_us.max(1)) as f64)
            .collect();
        let geometric_mean_us = geometric_mean(&latencies);

        let mut slowest: Vec<(String, u64)> = measurements
            .iter()
            .map(|(set, query)| (format!("{set}/{}", query.name), query.latency_us))
            .collect();
        slowest.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        slowest.truncate(5);

        let mut sqlstates: BTreeMap<String, usize> = BTreeMap::new();
        let mut features: BTreeMap<String, usize> = BTreeMap::new();
        for (_, query) in &measurements {
            if query.status == QueryStatus::Ok {
                continue;
            }
            let sqlstate = query.sqlstate.clone().unwrap_or_else(|| "none".to_owned());
            *sqlstates.entry(sqlstate).or_default() += 1;
            *features.entry(feature_label(query)).or_default() += 1;
        }
        let mut sqlstates: Vec<(String, usize)> = sqlstates.into_iter().collect();
        sqlstates.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        let mut blocking_features: Vec<(String, usize)> = features.into_iter().collect();
        blocking_features.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));

        Self {
            access_method: run.access_method.clone(),
            supported,
            unsupported,
            timeouts,
            geometric_mean_us,
            slowest,
            sqlstates,
            blocking_features,
        }
    }
}

fn geometric_mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some((values.iter().map(|value| value.ln()).sum::<f64>() / values.len() as f64).exp())
}

fn feature_label(query: &QueryMeasurement) -> String {
    let message = query.error.as_deref().unwrap_or("");
    let sqlstate = query.sqlstate.as_deref().unwrap_or("none");
    let feature = if query.status == QueryStatus::Timeout {
        "timeout"
    } else if message.contains("syntax error") {
        "syntax error"
    } else if matches!(sqlstate, "42P01" | "42703" | "42883") || message.contains("does not exist")
    {
        "missing object or function"
    } else if message.contains("not supported") {
        "unsupported statement or feature"
    } else if message.contains("cannot cast") {
        "type cast"
    } else if message.contains("unsupported type") {
        "unsupported type"
    } else if message.contains("permission denied") {
        "permission"
    } else if message.is_empty() {
        "unknown error"
    } else {
        "other error"
    };
    format!("{sqlstate}: {feature}")
}

/// One query paired across two access methods.
#[derive(Clone, Debug, PartialEq)]
pub struct AmComparisonEntry {
    /// Query set.
    pub set: String,
    /// Query name.
    pub query: String,
    /// Heap latency in microseconds.
    pub heap_us: Option<u64>,
    /// Columnar latency in microseconds.
    pub columnar_us: Option<u64>,
    /// `heap_us / columnar_us`; above one means columnar is faster.
    pub speedup: Option<f64>,
    /// Whether both access methods produced the same result (or the same error).
    pub hash_match: bool,
    /// Heap status.
    pub heap_status: Option<QueryStatus>,
    /// Columnar status.
    pub columnar_status: Option<QueryStatus>,
}

/// Heap-versus-columnar comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct AmComparison {
    /// One entry per query.
    pub entries: Vec<AmComparisonEntry>,
    /// Geometric mean of the available speedup ratios.
    pub geometric_mean_speedup: Option<f64>,
    /// Number of result mismatches.
    pub mismatches: usize,
}

/// The full analytical report.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryBenchReport {
    /// Machine and build profile.
    pub environment: Environment,
    /// Per-access-method runs.
    pub runs: Vec<QueryBenchRun>,
    /// Heap-versus-columnar comparison, when requested.
    pub comparison: Option<AmComparison>,
}

impl QueryBenchReport {
    /// Builds a report, optionally comparing the heap and columnar runs.
    pub fn new(environment: Environment, runs: Vec<QueryBenchRun>, compare_am: bool) -> Self {
        let comparison = compare_am.then(|| compare_access_methods(&runs));
        Self {
            environment,
            runs,
            comparison,
        }
    }

    /// Summary for every access method.
    pub fn summaries(&self) -> Vec<QuerySummary> {
        self.runs.iter().map(QuerySummary::from_run).collect()
    }

    /// The report as a JSON value.
    pub fn to_json(&self) -> Json {
        let summaries = self
            .summaries()
            .iter()
            .map(summary_json)
            .collect::<Vec<_>>();
        let results = self
            .runs
            .iter()
            .flat_map(|run| {
                run.measurements().into_iter().map(|(set, query)| {
                    Json::Object(vec![
                        ("access_method".to_owned(), Json::string(&run.access_method)),
                        ("set".to_owned(), Json::string(set)),
                        ("query".to_owned(), Json::string(&query.name)),
                        ("status".to_owned(), Json::string(query.status.as_str())),
                        (
                            "sqlstate".to_owned(),
                            query.sqlstate.clone().map_or(Json::Null, Json::String),
                        ),
                        ("us".to_owned(), Json::u64(query.latency_us)),
                        ("rows".to_owned(), Json::u64(query.rows as u64)),
                        ("hash".to_owned(), Json::u64(query.hash)),
                        (
                            "error".to_owned(),
                            query.error.clone().map_or(Json::Null, Json::String),
                        ),
                    ])
                })
            })
            .collect();
        let setup = self
            .runs
            .iter()
            .flat_map(|run| {
                run.setup_failures.iter().map(|failure| {
                    Json::Object(vec![
                        ("access_method".to_owned(), Json::string(&run.access_method)),
                        ("message".to_owned(), Json::string(failure)),
                    ])
                })
            })
            .collect::<Vec<_>>();

        Json::Object(vec![
            (
                "environment".to_owned(),
                Json::Object(vec![
                    ("cpu".to_owned(), Json::string(&self.environment.cpu)),
                    (
                        "memory_bytes".to_owned(),
                        Json::optional_u64(self.environment.memory_bytes),
                    ),
                    (
                        "profile".to_owned(),
                        Json::string(&self.environment.profile),
                    ),
                    (
                        "platform".to_owned(),
                        Json::string(&self.environment.platform),
                    ),
                ]),
            ),
            ("summaries".to_owned(), Json::Array(summaries)),
            ("results".to_owned(), Json::Array(results)),
            ("setup_failures".to_owned(), Json::Array(setup)),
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

    /// Renders the report as a human-readable text report.
    pub fn render_table(&self) -> String {
        let mut out = format!(
            "cpu: {}\nprofile: {}\nplatform: {}\n\n",
            self.environment.cpu, self.environment.profile, self.environment.platform
        );
        for summary in self.summaries() {
            out.push_str(&format!("access method: {}\n", summary.access_method));
            out.push_str(&render_table(
                &["status", "count"],
                &[
                    vec!["ok".to_owned(), summary.supported.to_string()],
                    vec!["error".to_owned(), summary.unsupported.to_string()],
                    vec!["timeout".to_owned(), summary.timeouts.to_string()],
                ],
            ));
            out.push_str(&format!(
                "geometric mean latency: {} us\n",
                summary
                    .geometric_mean_us
                    .map_or("-".to_owned(), |value| format_fixed(value, 2))
            ));
            out.push_str("slowest\n");
            let rows: Vec<Vec<String>> = summary
                .slowest
                .iter()
                .map(|(name, us)| vec![name.clone(), us.to_string()])
                .collect();
            out.push_str(&render_table(&["query", "us"], &rows));
            out.push_str("sqlstates\n");
            let rows: Vec<Vec<String>> = summary
                .sqlstates
                .iter()
                .map(|(state, count)| vec![state.clone(), count.to_string()])
                .collect();
            out.push_str(&render_table(&["sqlstate", "count"], &rows));
            out.push_str("blocking features\n");
            let rows: Vec<Vec<String>> = summary
                .blocking_features
                .iter()
                .map(|(feature, count)| vec![feature.clone(), count.to_string()])
                .collect();
            out.push_str(&render_table(&["feature", "count"], &rows));
            out.push('\n');
        }

        for run in &self.runs {
            out.push_str(&format!("queries ({})\n", run.access_method));
            let rows: Vec<Vec<String>> = run
                .measurements()
                .into_iter()
                .map(|(set, query)| {
                    vec![
                        set.to_owned(),
                        query.name.clone(),
                        query.status.to_string(),
                        query.sqlstate.clone().unwrap_or_default(),
                        format_fixed(query.latency_ms(), 3),
                        query.rows.to_string(),
                        query.hash.to_string(),
                    ]
                })
                .collect();
            out.push_str(&render_table(
                &["set", "query", "status", "sqlstate", "ms", "rows", "hash"],
                &rows,
            ));
        }

        if let Some(comparison) = &self.comparison {
            out.push_str("\nheap vs columnar\n");
            let rows: Vec<Vec<String>> = comparison
                .entries
                .iter()
                .map(|entry| {
                    vec![
                        entry.set.clone(),
                        entry.query.clone(),
                        entry
                            .heap_us
                            .map_or("-".to_owned(), |value| value.to_string()),
                        entry
                            .columnar_us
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
                &["set", "query", "heap us", "columnar us", "speedup", "hash"],
                &rows,
            ));
            out.push_str(&format!(
                "mismatches: {}  geometric mean speedup: {}\n",
                comparison.mismatches,
                comparison
                    .geometric_mean_speedup
                    .map_or("-".to_owned(), |value| format_fixed(value, 4))
            ));
        }
        out
    }

    /// Renders a Markdown report.
    pub fn render_markdown(&self) -> String {
        let mut out = String::from("# rusty_bench analytical report\n\n");
        out.push_str(&format!(
            "- CPU: {}\n- Memory: {}\n- Profile: {}\n- Platform: {}\n\n",
            self.environment.cpu,
            self.environment
                .memory_bytes
                .map_or("-".to_owned(), |value| value.to_string()),
            self.environment.profile,
            self.environment.platform,
        ));

        out.push_str("## Summary\n\n");
        out.push_str("| access method | supported | unsupported | timeout | geometric mean us |\n");
        out.push_str("| --- | --- | --- | --- | --- |\n");
        for summary in self.summaries() {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                md_cell(&summary.access_method),
                summary.supported,
                summary.unsupported,
                summary.timeouts,
                summary
                    .geometric_mean_us
                    .map_or("-".to_owned(), |value| format_fixed(value, 2)),
            ));
        }

        for summary in self.summaries() {
            out.push_str(&format!(
                "\n### Slowest queries ({})\n\n",
                summary.access_method
            ));
            out.push_str("| query | us |\n| --- | --- |\n");
            for (name, us) in &summary.slowest {
                out.push_str(&format!("| {} | {} |\n", md_cell(name), us));
            }
            out.push_str(&format!("\n### SQLSTATEs ({})\n\n", summary.access_method));
            out.push_str("| sqlstate | count |\n| --- | --- |\n");
            for (state, count) in &summary.sqlstates {
                out.push_str(&format!("| {} | {} |\n", md_cell(state), count));
            }
            out.push_str(&format!(
                "\n### Blocking features ({})\n\n",
                summary.access_method
            ));
            out.push_str("| feature | count |\n| --- | --- |\n");
            for (feature, count) in &summary.blocking_features {
                out.push_str(&format!("| {} | {} |\n", md_cell(feature), count));
            }
        }

        out.push_str("\n## Per-query results\n\n");
        out.push_str(
            "| access method | set | query | status | sqlstate | ms | rows | hash | error |\n",
        );
        out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
        for run in &self.runs {
            for (set, query) in run.measurements() {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                    md_cell(&run.access_method),
                    set,
                    md_cell(&query.name),
                    query.status,
                    md_cell(query.sqlstate.as_deref().unwrap_or("")),
                    format_fixed(query.latency_ms(), 3),
                    query.rows,
                    query.hash,
                    md_cell(query.error.as_deref().unwrap_or("")),
                ));
            }
        }

        if let Some(comparison) = &self.comparison {
            out.push_str("\n## Heap versus columnar\n\n");
            out.push_str("| set | query | heap us | columnar us | speedup | hash |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- |\n");
            for entry in &comparison.entries {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} |\n",
                    entry.set,
                    md_cell(&entry.query),
                    entry
                        .heap_us
                        .map_or("-".to_owned(), |value| value.to_string()),
                    entry
                        .columnar_us
                        .map_or("-".to_owned(), |value| value.to_string()),
                    entry
                        .speedup
                        .map_or("-".to_owned(), |value| format_fixed(value, 3)),
                    if entry.hash_match {
                        "match"
                    } else {
                        "MISMATCH"
                    },
                ));
            }
            out.push_str(&format!(
                "\nMismatches: {}  \nGeometric mean speedup: {}\n",
                comparison.mismatches,
                comparison
                    .geometric_mean_speedup
                    .map_or("-".to_owned(), |value| format_fixed(value, 4))
            ));
        }

        if !self.runs.iter().all(|run| run.setup_failures.is_empty()) {
            out.push_str("\n## Fixture failures\n\n");
            for run in &self.runs {
                for failure in &run.setup_failures {
                    out.push_str(&format!(
                        "- **{}**: {}\n",
                        md_cell(&run.access_method),
                        md_cell(failure)
                    ));
                }
            }
        }
        out
    }

    /// Writes the JSON and Markdown reports.
    pub fn write_files(&self, json: &Path, markdown: &Path) -> Result<(), BenchError> {
        write_file(json, &self.render_json())?;
        write_file(markdown, &self.render_markdown())?;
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

fn summary_json(summary: &QuerySummary) -> Json {
    Json::Object(vec![
        (
            "access_method".to_owned(),
            Json::string(&summary.access_method),
        ),
        ("supported".to_owned(), Json::u64(summary.supported as u64)),
        (
            "unsupported".to_owned(),
            Json::u64(summary.unsupported as u64),
        ),
        ("timeouts".to_owned(), Json::u64(summary.timeouts as u64)),
        (
            "geometric_mean_us".to_owned(),
            summary
                .geometric_mean_us
                .map_or(Json::Null, |value| Json::f64(value, 2)),
        ),
        (
            "slowest".to_owned(),
            Json::Array(
                summary
                    .slowest
                    .iter()
                    .map(|(name, us)| {
                        Json::Object(vec![
                            ("query".to_owned(), Json::string(name)),
                            ("us".to_owned(), Json::u64(*us)),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "sqlstates".to_owned(),
            Json::Array(
                summary
                    .sqlstates
                    .iter()
                    .map(|(state, count)| {
                        Json::Object(vec![
                            ("sqlstate".to_owned(), Json::string(state)),
                            ("count".to_owned(), Json::u64(*count as u64)),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "blocking_features".to_owned(),
            Json::Array(
                summary
                    .blocking_features
                    .iter()
                    .map(|(feature, count)| {
                        Json::Object(vec![
                            ("feature".to_owned(), Json::string(feature)),
                            ("count".to_owned(), Json::u64(*count as u64)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn comparison_json(comparison: &AmComparison) -> Json {
    let entries = comparison
        .entries
        .iter()
        .map(|entry| {
            Json::Object(vec![
                ("set".to_owned(), Json::string(&entry.set)),
                ("query".to_owned(), Json::string(&entry.query)),
                ("heap_us".to_owned(), Json::optional_u64(entry.heap_us)),
                (
                    "columnar_us".to_owned(),
                    Json::optional_u64(entry.columnar_us),
                ),
                (
                    "speedup".to_owned(),
                    entry
                        .speedup
                        .map_or(Json::Null, |value| Json::f64(value, 4)),
                ),
                ("hash_match".to_owned(), Json::Bool(entry.hash_match)),
                (
                    "heap_status".to_owned(),
                    entry
                        .heap_status
                        .map_or(Json::Null, |status| Json::string(status.as_str())),
                ),
                (
                    "columnar_status".to_owned(),
                    entry
                        .columnar_status
                        .map_or(Json::Null, |status| Json::string(status.as_str())),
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

/// Loads fixtures and runs both embedded query sets for one access method.
pub fn run_query_bench(
    dsn: &Dsn,
    fixtures: &Path,
    access_method: &str,
    config: &QueryBenchConfig,
) -> Result<QueryBenchRun, BenchError> {
    std::fs::create_dir_all(fixtures)?;
    let tpch_dir = fixtures.join("tpch");
    generate_tpch(config.scale, config.seed, &tpch_dir)?;
    let hits_path = fixtures.join("hits.tsv");
    write_hits(
        &HitsConfig {
            rows: config.hits_rows,
            seed: config.seed,
            skew: Skew::Zipf { exponent: 1.2 },
            ..HitsConfig::default()
        },
        &hits_path,
    )?;

    let mut setup_failures = Vec::new();
    let mut client = Client::connect(dsn.to_client_options())?;
    let tpch_loaded = match load_tpch(&mut client, &tpch_dir) {
        Ok(()) => true,
        Err(error) => {
            setup_failures.push(format!("TPC-H fixtures: {error}"));
            false
        }
    };
    let clickbench_loaded = match load_clickbench(&mut client, &hits_path) {
        Ok(()) => true,
        Err(error) => {
            setup_failures.push(format!("ClickBench fixtures: {error}"));
            false
        }
    };
    let _ = client.close();

    let tpch = if tpch_loaded {
        let queries = tpch_named_queries(&TpchParams::default())?;
        Some(run_on_server(dsn, &queries, config.timeout)?)
    } else {
        None
    };
    let clickbench = if clickbench_loaded {
        let queries: Vec<NamedQuery> = clickbench_named_queries();
        Some(run_on_server(dsn, &queries, config.timeout)?)
    } else {
        None
    };

    Ok(QueryBenchRun {
        access_method: access_method.to_owned(),
        tpch,
        clickbench,
        setup_failures,
    })
}

fn load_tpch(client: &mut Client, directory: &Path) -> Result<(), BenchError> {
    for statement in analytical_tpch_schema_sql() {
        client.simple_query(&statement)?;
    }
    for (table, path) in tpch_data_files(directory)? {
        let text = std::fs::read_to_string(path)?;
        let data = tpch_copy_data(&text);
        let copy = format!(
            "COPY {} FROM STDIN WITH (FORMAT text, DELIMITER '|')",
            quote_identifier(&table)
        );
        client.copy_in(&copy, data.as_bytes())?;
    }
    Ok(())
}

/// A compact TPC-H schema using types both access methods accept.
///
/// Money and discounts are `double precision`, and dates are `text`, so the
/// generated pipe-delimited data loads without casts.
pub fn analytical_tpch_schema_sql() -> Vec<String> {
    vec![
        "CREATE TABLE region (r_regionkey integer, r_name text, r_comment text)".to_owned(),
        "CREATE TABLE nation (n_nationkey integer, n_name text, n_regionkey integer, \
         n_comment text)"
            .to_owned(),
        "CREATE TABLE customer (c_custkey integer, c_name text, c_address text, \
         c_nationkey integer, c_phone text, c_acctbal double precision, \
         c_mktsegment text, c_comment text)"
            .to_owned(),
        "CREATE TABLE supplier (s_suppkey integer, s_name text, s_address text, \
         s_nationkey integer, s_phone text, s_acctbal double precision, s_comment text)"
            .to_owned(),
        "CREATE TABLE part (p_partkey integer, p_name text, p_mfgr text, p_brand text, \
         p_type text, p_size integer, p_container text, p_retailprice double precision, \
         p_comment text)"
            .to_owned(),
        "CREATE TABLE partsupp (ps_partkey integer, ps_suppkey integer, \
         ps_availqty integer, ps_supplycost double precision, ps_comment text)"
            .to_owned(),
        "CREATE TABLE orders (o_orderkey integer, o_custkey integer, o_orderstatus text, \
         o_totalprice double precision, o_orderdate text, o_orderpriority text, \
         o_clerk text, o_shippriority integer, o_comment text)"
            .to_owned(),
        "CREATE TABLE lineitem (l_orderkey integer, l_partkey integer, l_suppkey integer, \
         l_linenumber integer, l_quantity integer, l_extendedprice double precision, \
         l_discount double precision, l_tax double precision, l_returnflag text, \
         l_linestatus text, l_shipdate text, l_commitdate text, l_receiptdate text, \
         l_shipinstruct text, l_shipmode text, l_comment text)"
            .to_owned(),
    ]
}

fn load_clickbench(client: &mut Client, hits_path: &Path) -> Result<(), BenchError> {
    client.simple_query(&hits_schema_sql("hits"))?;
    let text = std::fs::read_to_string(hits_path)?;
    let rows = tsv_rows(&text);
    client.copy_in("COPY hits FROM STDIN", rows.as_bytes())?;
    Ok(())
}

/// A typed `hits` table matching the synthetic TSV columns.
pub fn hits_schema_sql(table: &str) -> String {
    format!(
        "CREATE TABLE {} (WatchID bigint, JavaEnable integer, Title text, \
         GoodEvent integer, EventTime bigint, EventDate integer, CounterID integer, \
         ClientIP bigint, RegionID integer, UserID bigint, URL text, Referer text, \
         SearchPhrase text, IsRefresh integer, RefererCategoryID integer, \
         URLCategoryID integer, ResolutionWidth integer, ResolutionHeight integer, \
         IsMobile integer, ParamPrice bigint, RefererHash bigint, URLHash bigint)",
        quote_identifier(table)
    )
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Compares the heap and columnar runs query by query.
pub fn compare_access_methods(runs: &[QueryBenchRun]) -> AmComparison {
    let heap = runs.iter().find(|run| run.access_method == "heap");
    let columnar = runs.iter().find(|run| run.access_method == "rustycolumnar");
    let mut entries = Vec::new();

    if let (Some(heap), Some(columnar)) = (heap, columnar) {
        let columnar_measurements: BTreeMap<(String, String), &QueryMeasurement> = columnar
            .measurements()
            .into_iter()
            .map(|(set, query)| ((set.to_owned(), query.name.clone()), query))
            .collect();
        for (set, query) in heap.measurements() {
            let key = (set.to_owned(), query.name.clone());
            let other = columnar_measurements.get(&key).copied();
            let columnar_us = other.map(|query| query.latency_us);
            let speedup = match (columnar_us, other) {
                (Some(columnar_us), Some(_)) if columnar_us > 0 => {
                    Some(query.latency_us as f64 / columnar_us as f64)
                }
                _ => None,
            };
            let hash_match = match (&query.error, other.and_then(|query| query.error.as_ref())) {
                (None, None) => other.is_some_and(|other| other.hash == query.hash),
                (Some(left), Some(right)) => left == right,
                _ => false,
            };
            entries.push(AmComparisonEntry {
                set: set.to_owned(),
                query: query.name.clone(),
                heap_us: Some(query.latency_us),
                columnar_us,
                speedup,
                hash_match,
                heap_status: Some(query.status),
                columnar_status: other.map(|query| query.status),
            });
        }
    }

    let ratios: Vec<f64> = entries
        .iter()
        .filter_map(|entry| entry.speedup)
        .filter(|ratio| *ratio > 0.0)
        .collect();
    let geometric_mean_speedup = geometric_mean(&ratios);
    let mismatches = entries.iter().filter(|entry| !entry.hash_match).count();
    AmComparison {
        entries,
        geometric_mean_speedup,
        mismatches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_runner::QueryStatus;
    use std::time::Duration;

    fn measurement(
        name: &str,
        latency_us: u64,
        status: QueryStatus,
        error: Option<&str>,
    ) -> QueryMeasurement {
        QueryMeasurement {
            name: name.to_owned(),
            latency_us,
            rows: usize::from(status == QueryStatus::Ok),
            hash: 1,
            status,
            sqlstate: match status {
                QueryStatus::Ok => None,
                QueryStatus::Error => Some("42P01".to_owned()),
                QueryStatus::Timeout => Some("57014".to_owned()),
            },
            error: error.map(str::to_owned),
        }
    }

    fn server_run(queries: Vec<QueryMeasurement>) -> ServerQueryRun {
        let mut histogram = crate::histogram::Histogram::with_default_bounds();
        for query in &queries {
            histogram.record(query.latency_us);
        }
        ServerQueryRun {
            server: "postgres://u@h:1/d".to_owned(),
            queries,
            histogram,
        }
    }

    fn bench_run(access_method: &str, queries: Vec<QueryMeasurement>) -> QueryBenchRun {
        QueryBenchRun {
            access_method: access_method.to_owned(),
            tpch: Some(server_run(queries)),
            clickbench: None,
            setup_failures: Vec::new(),
        }
    }

    #[test]
    fn summary_counts_statuses_and_geometric_mean() {
        let run = bench_run(
            "heap",
            vec![
                measurement("a", 100, QueryStatus::Ok, None),
                measurement("b", 400, QueryStatus::Ok, None),
                measurement("c", 50, QueryStatus::Error, Some("ERROR 42P01: missing")),
                measurement("d", 10, QueryStatus::Timeout, Some("query timed out")),
            ],
        );
        let summary = QuerySummary::from_run(&run);
        assert_eq!(summary.supported, 2);
        assert_eq!(summary.unsupported, 1);
        assert_eq!(summary.timeouts, 1);
        assert!((summary.geometric_mean_us.unwrap() - 200.0).abs() < 1e-9);
        assert_eq!(summary.slowest[0].0, "tpch/b");
        assert_eq!(summary.sqlstates[0], ("42P01".to_owned(), 1));
        assert!(
            summary
                .blocking_features
                .iter()
                .any(|(feature, count)| feature.contains("missing object") && *count == 1)
        );
    }

    #[test]
    fn geometric_mean_handles_empty_and_values() {
        assert_eq!(geometric_mean(&[]), None);
        assert!((geometric_mean(&[4.0]).unwrap() - 4.0).abs() < 1e-12);
        assert!((geometric_mean(&[1.0, 4.0, 16.0]).unwrap() - 4.0).abs() < 1e-12);
    }

    #[test]
    fn comparison_computes_speedups_and_mismatches() {
        let heap = bench_run(
            "heap",
            vec![
                measurement("a", 200, QueryStatus::Ok, None),
                measurement("b", 100, QueryStatus::Ok, None),
            ],
        );
        let columnar = bench_run(
            "rustycolumnar",
            vec![
                measurement("a", 100, QueryStatus::Ok, None),
                measurement("b", 100, QueryStatus::Ok, None),
            ],
        );
        let comparison = compare_access_methods(&[heap, columnar]);
        assert_eq!(comparison.entries[0].speedup, Some(2.0));
        assert_eq!(comparison.entries[1].speedup, Some(1.0));
        assert_eq!(comparison.mismatches, 0);
        assert!((comparison.geometric_mean_speedup.unwrap() - 2f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn comparison_flags_hash_mismatches() {
        let mut heap = bench_run("heap", vec![measurement("a", 100, QueryStatus::Ok, None)]);
        let mut columnar = bench_run(
            "rustycolumnar",
            vec![measurement("a", 100, QueryStatus::Ok, None)],
        );
        if let Some(run) = heap.tpch.as_mut() {
            run.queries[0].hash = 1;
        }
        if let Some(run) = columnar.tpch.as_mut() {
            run.queries[0].hash = 2;
        }
        let comparison = compare_access_methods(&[heap, columnar]);
        assert_eq!(comparison.mismatches, 1);
        assert!(!comparison.entries[0].hash_match);
    }

    #[test]
    fn comparison_without_both_methods_is_empty() {
        let comparison = compare_access_methods(&[bench_run(
            "heap",
            vec![measurement("a", 1, QueryStatus::Ok, None)],
        )]);
        assert!(comparison.entries.is_empty());
        assert_eq!(comparison.geometric_mean_speedup, None);
        assert_eq!(comparison.mismatches, 0);
    }

    #[test]
    fn hits_schema_lists_generated_columns() {
        let schema = hits_schema_sql("hits");
        for column in crate::generate::hits_columns() {
            assert!(schema.contains(column), "{column}");
        }
        assert!(schema.contains("\"hits\""));
    }

    #[test]
    fn analytical_tpch_schema_is_columnar_friendly() {
        let schema = analytical_tpch_schema_sql().join("\n");
        for table in [
            "region", "nation", "customer", "supplier", "part", "partsupp", "orders", "lineitem",
        ] {
            assert!(schema.contains(&format!("CREATE TABLE {table}")), "{table}");
        }
        assert!(!schema.contains("numeric"));
        assert!(schema.contains("l_extendedprice double precision"));
        assert!(schema.contains("l_shipdate text"));
    }

    #[test]
    fn report_renders_summary_and_per_query_tables() {
        let run = bench_run(
            "heap",
            vec![
                measurement("a", 100, QueryStatus::Ok, None),
                measurement("b", 50, QueryStatus::Error, Some("ERROR 42P01: missing")),
            ],
        );
        let report = QueryBenchReport::new(
            Environment {
                cpu: "cpu".to_owned(),
                memory_bytes: Some(1024),
                profile: "debug".to_owned(),
                platform: "linux".to_owned(),
            },
            vec![run],
            false,
        );
        let table = report.render_table();
        assert!(table.contains("access method: heap"));
        assert!(table.contains("geometric mean latency"));
        assert!(table.contains("blocking features"));
        assert!(table.contains("tpch/a"));

        let markdown = report.render_markdown();
        assert!(markdown.starts_with("# rusty_bench analytical report"));
        assert!(markdown.contains("## Summary"));
        assert!(markdown.contains("## Per-query results"));
        assert!(markdown.contains("### Blocking features"));

        let json = Json::parse(&report.render_json()).unwrap();
        let Json::Object(entries) = json else {
            panic!("expected object");
        };
        let keys: Vec<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "environment",
                "summaries",
                "results",
                "setup_failures",
                "comparison"
            ]
        );
    }

    #[test]
    fn timeout_is_counted_with_its_sqlstate() {
        let run = bench_run(
            "heap",
            vec![measurement(
                "slow",
                2_000,
                QueryStatus::Timeout,
                Some("query timed out after 2000 ms"),
            )],
        );
        let summary = QuerySummary::from_run(&run);
        assert_eq!(summary.supported, 0);
        assert_eq!(summary.unsupported, 0);
        assert_eq!(summary.timeouts, 1);
        assert_eq!(summary.geometric_mean_us, None);
        assert_eq!(summary.sqlstates, [("57014".to_owned(), 1)]);
        assert!(
            summary
                .blocking_features
                .iter()
                .any(|(feature, count)| feature.contains("timeout") && *count == 1)
        );
    }

    #[test]
    fn no_server_produces_error_measurements() {
        let dsn = Dsn::parse("postgres://postgres@127.0.0.1:1/postgres?sslmode=disable").unwrap();
        let queries = vec![NamedQuery::new("q1", "SELECT 1")];
        let run = run_on_server(&dsn, &queries, Duration::from_millis(500)).unwrap();
        assert_eq!(run.queries.len(), 1);
        assert_eq!(run.queries[0].status, QueryStatus::Error);
        assert!(run.queries[0].error.is_some());
    }
}
