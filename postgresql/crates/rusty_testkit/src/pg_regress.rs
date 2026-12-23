//! `pg_regress`-style schedule execution.
//!
//! Unlike the per-file runner in [`crate::runner`], a schedule run is
//! stateful: every test is a separate psql invocation but they all talk to the
//! same database, so objects created by `test_setup` (and by earlier tests)
//! persist. Groups from the schedule run in order; tests within a group run
//! concurrently up to `max_connections` (capture mode deliberately runs each
//! group sequentially so captured goldens are deterministic).
//!
//! # psql invocation
//!
//! For every test the harness supplies these positional arguments to the
//! command template:
//!
//! ```text
//! -X -a -q -d <dbname>
//! -v HIDE_TABLEAM=on
//! -v HIDE_TOAST_COMPRESSION=on
//! - psql reads the test SQL from stdin (no -f, so messages carry no file prefix)
//! ```
//!
//! The SQL file is also connected to stdin, which keeps simple commands such
//! as `cat` usable in fixtures. The template is executed as
//! `sh -c '<template>' rusty_regress <arguments...>`, so `psql "$@"` forwards
//! the arguments to psql while `cat` ignores them.
//!
//! The environment contains `PGTZ=UTC`, `PGDATESTYLE=Postgres,MDY`,
//! `LC_MESSAGES=C`, `PGOPTIONS=-c intervalstyle=postgres_verbose` (appended to
//! any inherited options) and `PG_ABS_SRCDIR=<absolute inputdir>` (used by
//! upstream `test_setup.sql`). `PGPORT` is inherited from the parent process
//! when set (otherwise libpq's default applies).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::command::{CommandSpec, RunConfig, RunOutcome, RunStatus, run_with_env};
use crate::diff::{DEFAULT_CONTEXT, unified_diff};
use crate::expected::ExpectedResolver;
use crate::normalize::Normalizer;
use crate::report::{RunReport, parse_report};
use crate::runner::{Report, TestResult, add_path, parallel_map, write_output};
use crate::schedule::Schedule;
use crate::shard::{ShardReport, ShardSpec, filter_for_rerun, plan_shard};

/// Value of the `HIDE_TABLEAM` psql variable passed to every test.
pub const HIDE_TABLEAM: &str = "on";
/// Value of the `HIDE_TOAST_COMPRESSION` psql variable passed to every test.
pub const HIDE_TOAST_COMPRESSION: &str = "on";

/// Default database name used when `--dbname` is not given.
pub const DEFAULT_DBNAME: &str = "regression";

/// Configuration for one schedule run.
#[derive(Debug, Clone)]
pub struct ScheduleConfig {
    /// Directory containing `sql/`, `expected/`, `input/` and `resultmap`.
    pub inputdir: PathBuf,
    /// Schedule file (`parallel_schedule`, `serial_schedule`, ...).
    pub schedule: PathBuf,
    /// Expected-output directory (upstream expected or captured goldens).
    pub expected: PathBuf,
    /// Directory for actual outputs.
    pub actual: Option<PathBuf>,
    /// Command template; psql-style arguments are appended as positional
    /// parameters (see the module docs).
    pub command: CommandSpec,
    /// Maximum number of tests to run concurrently inside a group.
    pub max_connections: usize,
    /// Optional per-test timeout.
    pub timeout: Option<Duration>,
    /// Maximum captured output bytes per test.
    pub output_limit: usize,
    /// Write normalized outputs into `expected` instead of comparing.
    pub capture: bool,
    /// Use an existing database instead of creating a temporary one.
    pub use_existing: bool,
    /// Database name (base name when a temporary database is created).
    pub dbname: String,
    /// `--load-extension` is parsed but not implemented yet.
    pub load_extension: Option<String>,
    /// Tests to skip.
    pub ignores: Vec<String>,
    /// Platform triplet used for resultmap matching.
    pub platform: String,
    /// Optional shard selection as `(1-based index, total)`.
    pub shard: Option<(usize, usize)>,
    /// Where to write this shard's JSON report.
    pub shard_report: Option<PathBuf>,
    /// Previous JSON report: run only its failing tests.
    pub rerun_failed: Option<PathBuf>,
    /// Previous JSON report used for shard duration estimates.
    pub baseline: Option<PathBuf>,
}

/// A best-effort default platform triplet for resultmap matching.
pub fn default_platform() -> String {
    format!(
        "{}-unknown-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}

/// The psql arguments used for one test.
///
/// The SQL file is fed on stdin, matching `pg_regress`: with `-f`, psql would
/// prefix every message with the file name and line number.
pub fn psql_args(dbname: &str, _sql_file: &Path) -> Vec<String> {
    vec![
        "-X".to_string(),
        "-a".to_string(),
        "-q".to_string(),
        "-d".to_string(),
        dbname.to_string(),
        "-v".to_string(),
        format!("HIDE_TABLEAM={HIDE_TABLEAM}"),
        "-v".to_string(),
        format!("HIDE_TOAST_COMPRESSION={HIDE_TOAST_COMPRESSION}"),
    ]
}

/// Environment variables applied to every psql invocation.
pub fn psql_environment(inputdir: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        ("PGTZ".to_string(), "UTC".to_string()),
        ("PGDATESTYLE".to_string(), "Postgres,MDY".to_string()),
        ("LC_MESSAGES".to_string(), "C".to_string()),
    ];
    let mut options = std::env::var("PGOPTIONS").unwrap_or_default();
    if !options.is_empty() {
        options.push(' ');
    }
    options.push_str("-c intervalstyle=postgres_verbose");
    env.push(("PGOPTIONS".to_string(), options));
    let absolute_inputdir = fs::canonicalize(inputdir).unwrap_or_else(|_| inputdir.to_path_buf());
    env.push((
        "PG_ABS_SRCDIR".to_string(),
        absolute_inputdir.to_string_lossy().into_owned(),
    ));
    if let Ok(port) = std::env::var("PGPORT") {
        env.push(("PGPORT".to_string(), port));
    }
    env
}

/// Run a schedule corpus.
pub fn run_schedule(config: &ScheduleConfig) -> io::Result<Report> {
    if let Some(extension) = &config.load_extension {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("--load-extension is not supported (requested \"{extension}\")"),
        ));
    }
    let schedule_text = fs::read_to_string(&config.schedule)?;
    let mut schedule = Schedule::parse(&schedule_text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    schedule = schedule.ignoring(&config.ignores);
    if let Some(path) = &config.rerun_failed {
        let text = fs::read_to_string(path)?;
        let report = parse_report(&text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let failing: BTreeSet<String> = report
            .entries
            .iter()
            .filter(|entry| !entry.status.is_pass())
            .map(|entry| entry.name.clone())
            .collect();
        schedule = filter_for_rerun(&schedule, &failing);
    }
    let mut shard_plan = None;
    let groups = if let Some((index, total)) = config.shard {
        let durations = load_durations(config.baseline.as_deref());
        let plan = plan_shard(
            &schedule,
            &config.inputdir,
            ShardSpec { index, total },
            &durations,
        );
        eprintln!("{}", plan.balance.render());
        shard_plan = Some(plan.clone());
        plan.groups
    } else {
        schedule.run_order()
    };

    let normalizer = config.normalizer();
    let resolver = ExpectedResolver::new(&config.expected, &config.platform)
        .load_from_inputdir(&config.inputdir)?;
    let environment = psql_environment(&config.inputdir);
    let database = Database::prepare(config, &environment)?;
    let dbname = database.name().to_string();

    let mut results = Vec::new();
    for group in &groups {
        let jobs = if config.capture {
            1
        } else {
            config.max_connections
        };
        let group_results = parallel_map(group, jobs, |test| {
            let started = std::time::Instant::now();
            let mut result = run_one(test, config, &normalizer, &resolver, &dbname, &environment);
            result.duration = started.elapsed();
            result
        });
        results.extend(group_results);
    }
    drop(database);
    let report = Report::new(results);
    if let Some(path) = &config.shard_report {
        let plan = shard_plan.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--shard-report requires --shard",
            )
        })?;
        let run_report = RunReport::from_runner("schedule", config.command.template(), &report);
        let shard_report = ShardReport {
            shard: plan.shard.index,
            total_shards: plan.shard.total,
            report: run_report,
            balance: plan.balance.clone(),
            dependencies: plan.dependencies.clone(),
        };
        write_output(path, &shard_report.to_json())?;
    }
    Ok(report)
}

fn load_durations(path: Option<&Path>) -> BTreeMap<String, Duration> {
    let Some(path) = path else {
        return BTreeMap::new();
    };
    let parsed = fs::read_to_string(path).and_then(|text| {
        parse_report(&text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    });
    match parsed {
        Ok(report) => report
            .entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.duration))
            .collect(),
        Err(error) => {
            eprintln!(
                "warning: cannot use {} for shard duration estimates: {error}",
                path.display()
            );
            BTreeMap::new()
        }
    }
}

fn run_one(
    test: &str,
    config: &ScheduleConfig,
    normalizer: &Normalizer,
    resolver: &ExpectedResolver,
    dbname: &str,
    environment: &[(String, String)],
) -> TestResult {
    let sql_path = config.inputdir.join("sql").join(format!("{test}.sql"));
    let stdin = match fs::File::open(&sql_path) {
        Ok(file) => Stdio::from(file),
        Err(error) => {
            return TestResult::fail(test, format!("cannot open {}: {error}", sql_path.display()));
        }
    };
    let args = psql_args(dbname, &sql_path);
    let run_config = RunConfig {
        timeout: config.timeout,
        output_limit: config.output_limit,
    };
    let outcome = match run_with_env(&config.command, stdin, &args, environment, &run_config) {
        Ok(outcome) => outcome,
        Err(error) => {
            return TestResult::fail(test, format!("failed to execute command: {error}"));
        }
    };
    let actual = normalizer.normalize(&outcome.output);

    if let Some(actual_dir) = &config.actual {
        let actual_path = actual_dir.join(format!("{test}.out"));
        if let Err(error) = write_output(&actual_path, &actual) {
            return TestResult::fail(
                test,
                format!("failed to write {}: {error}", actual_path.display()),
            );
        }
    }

    if outcome.status == RunStatus::TimedOut {
        return TestResult::timeout(test, config.timeout);
    }

    if config.capture {
        let expected_path = config.expected.join(format!("{test}.out"));
        if let Err(error) = write_output(&expected_path, &actual) {
            return TestResult::fail(
                test,
                format!("failed to write {}: {error}", expected_path.display()),
            );
        }
        return if outcome.succeeded() {
            TestResult::pass(test)
        } else {
            TestResult::fail(test, exit_detail(&outcome))
        };
    }

    let candidates = resolver.candidates(test);
    let mut best: Option<(usize, PathBuf, String)> = None;
    let mut saw_expected = false;
    for candidate in candidates {
        let Ok(raw) = fs::read_to_string(&candidate) else {
            continue;
        };
        saw_expected = true;
        let expected = normalizer.normalize(&raw);
        if expected == actual {
            return if outcome.succeeded() {
                TestResult::pass(test)
            } else {
                TestResult::fail(test, exit_detail(&outcome))
            };
        }
        let expected_name = candidate
            .strip_prefix(&config.expected)
            .unwrap_or(&candidate)
            .display();
        let diff = unified_diff(
            &format!("expected/{expected_name}"),
            &format!("actual/{test}.out"),
            &expected,
            &actual,
            DEFAULT_CONTEXT,
        );
        let line_count = diff.lines().count();
        if best
            .as_ref()
            .is_none_or(|(best_count, ..)| line_count < *best_count)
        {
            best = Some((line_count, candidate, diff));
        }
    }

    if let Some((_, _, diff)) = best {
        TestResult::fail(test, diff)
    } else if saw_expected {
        TestResult::fail(test, exit_detail(&outcome))
    } else {
        TestResult::fail(
            test,
            format!(
                "missing expected file for {test} under {}",
                config.expected.display()
            ),
        )
    }
}

fn exit_detail(outcome: &RunOutcome) -> String {
    format!("command exited with status {:?}", outcome.exit_code)
}

impl ScheduleConfig {
    fn normalizer(&self) -> Normalizer {
        let mut normalizer = Normalizer::new();
        add_path(&mut normalizer, &self.inputdir, "<INPUTDIR>");
        add_path(&mut normalizer, &self.expected, "<EXPECTED>");
        if let Some(actual) = &self.actual {
            add_path(&mut normalizer, actual, "<ACTUAL>");
        }
        normalizer
    }
}

/// Owns a database for the duration of a run.
struct Database {
    name: String,
    drop_command: Option<DropCommand>,
}

struct DropCommand {
    command: CommandSpec,
    environment: Vec<(String, String)>,
    output_limit: usize,
}

impl Database {
    fn prepare(config: &ScheduleConfig, environment: &[(String, String)]) -> io::Result<Self> {
        if config.use_existing {
            return Ok(Self {
                name: config.dbname.clone(),
                drop_command: None,
            });
        }
        let name = unique_database_name(&config.dbname);
        let sql = format!("CREATE DATABASE {}", quote_ident(&name));
        let outcome = run_admin(
            &config.command,
            &admin_args(&sql),
            environment,
            config.output_limit,
        )?;
        if !outcome.succeeded() {
            return Err(io::Error::other(format!(
                "could not create database {name}: {}",
                outcome.output.trim()
            )));
        }
        Ok(Self {
            name,
            drop_command: Some(DropCommand {
                command: config.command.clone(),
                environment: environment.to_vec(),
                output_limit: config.output_limit,
            }),
        })
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let Some(spec) = self.drop_command.take() else {
            return;
        };
        let sql = format!("DROP DATABASE IF EXISTS {}", quote_ident(&self.name));
        let outcome = run_admin(
            &spec.command,
            &admin_args(&sql),
            &spec.environment,
            spec.output_limit,
        );
        match outcome {
            Ok(outcome) if outcome.succeeded() => {}
            Ok(outcome) => eprintln!(
                "warning: could not drop database {}: {}",
                self.name,
                outcome.output.trim()
            ),
            Err(error) => {
                eprintln!("warning: could not drop database {}: {error}", self.name);
            }
        }
    }
}

fn run_admin(
    command: &CommandSpec,
    args: &[String],
    environment: &[(String, String)],
    output_limit: usize,
) -> io::Result<RunOutcome> {
    let config = RunConfig {
        // Administrative commands are independent of the per-test timeout.
        timeout: Some(Duration::from_secs(60)),
        output_limit,
    };
    run_with_env(command, Stdio::null(), args, environment, &config)
}

fn admin_args(sql: &str) -> Vec<String> {
    vec![
        "-X".to_string(),
        "-q".to_string(),
        "-d".to_string(),
        "postgres".to_string(),
        "-v".to_string(),
        "ON_ERROR_STOP=1".to_string(),
        "-c".to_string(),
        sql.to_string(),
    ]
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn unique_database_name(base: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut safe: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        safe.push_str("regression");
    }
    // Leave room for the suffix inside PostgreSQL's 63-byte identifier limit.
    safe.truncate(32);
    format!("{safe}_{}_{count}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psql_args_follow_pg_regress_conventions() {
        let args = psql_args("regression", Path::new("/corpus/sql/boolean.sql"));
        assert_eq!(
            args,
            vec![
                "-X",
                "-a",
                "-q",
                "-d",
                "regression",
                "-v",
                "HIDE_TABLEAM=on",
                "-v",
                "HIDE_TOAST_COMPRESSION=on",
            ]
        );
    }

    #[test]
    fn database_names_are_unique_and_safe() {
        let first = unique_database_name("my db-name");
        let second = unique_database_name("my db-name");
        assert_ne!(first, second);
        assert!(first.starts_with("my_db_name_"), "{first}");
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    #[test]
    fn identifiers_are_quoted() {
        assert_eq!(quote_ident("simple"), "\"simple\"");
        assert_eq!(quote_ident("weird\"name"), "\"weird\"\"name\"");
    }

    #[test]
    fn environment_sets_pg_regress_variables() {
        let env = psql_environment(Path::new("."));
        assert!(env.contains(&("PGTZ".to_string(), "UTC".to_string())));
        assert!(env.contains(&("PGDATESTYLE".to_string(), "Postgres,MDY".to_string())));
        assert!(env.contains(&("LC_MESSAGES".to_string(), "C".to_string())));
        assert!(
            env.iter().any(|(key, value)| key == "PGOPTIONS"
                && value.contains("intervalstyle=postgres_verbose"))
        );
        assert!(env.iter().any(|(key, _)| key == "PG_ABS_SRCDIR"));
    }

    #[test]
    fn default_platform_is_non_empty() {
        assert!(!default_platform().is_empty());
    }
}
