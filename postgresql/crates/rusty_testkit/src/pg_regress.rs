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
//! The environment follows `pg_regress`: `PGAPPNAME=pg_regress`,
//! `PGTZ=America/Los_Angeles` (unless the caller already set `PGTZ`),
//! `PGDATESTYLE=Postgres,MDY`, `LC_MESSAGES=C`,
//! `PGOPTIONS=-c intervalstyle=postgres_verbose` (appended to inherited
//! options), `PG_ABS_SRCDIR=<absolute inputdir>` and
//! `PG_ABS_BUILDDIR=<absolute build directory>`. The build directory is the
//! parent of the results directory, so `<abs_builddir>/results` is where tests
//! such as `copy` write their files; it is created before the run. Inherited
//! `PG*` variables that affect test behaviour are removed, while connection
//! settings (`PGHOST`, `PGPORT`, `PGUSER`, ...) are passed through. `PGPORT`
//! is inherited from the parent process when set (otherwise libpq's default
//! applies).
//!
//! Like `pg_regress`, the test database is created from `template0` with the C
//! locale and with `bytea_output=hex` and `timezone_abbreviations=Default`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::command::{
    CommandSpec, EnvOverlay, RunConfig, RunOutcome, RunStatus, run_with_env_overlay,
};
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

/// Environment variables kept from the caller's environment.
///
/// These select or authenticate the connection. Everything else that starts
/// with `PG` is removed so an inherited `PGDATABASE`, `PGTZ`,
/// `PGCLIENTENCODING`, `PGOPTIONS`, ... cannot silently change test output.
/// `PG_LIBDIR` and `PG_DLSUFFIX` are kept because upstream test files load
/// `regress.so` through them.
const PRESERVED_PG_VARIABLES: &[&str] = &[
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "PGSERVICE",
    "PGSERVICEFILE",
    "PGCONNECT_TIMEOUT",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGSSLCRL",
    "PGSSLCRLDIR",
    "PGSSLMINPROTOCOLVERSION",
    "PGSSLMAXPROTOCOLVERSION",
    "PGSSLCIPHER",
    "PGKRBSRVNAME",
    "PGGSSENCMODE",
    "PGGSSDELEGATION",
    "PGGSSLIB",
    "PGREQUIREPEER",
    "PGREQUIRESSL",
    "PGCHANNELBINDING",
    "PGTARGETSESSIONATTRS",
    "PGLOADBALANCEHOSTS",
    "PGTCPKEEPALIVESIDLE",
    "PGTCPKEEPALIVESINTERVAL",
    "PGTCPKEEPALIVECOUNT",
    "PG_LIBDIR",
    "PG_DLSUFFIX",
];

/// Environment variables removed regardless of prefix, mirroring
/// `pg_regress`'s translation cleanup.
const REMOVED_NON_PG_VARIABLES: &[&str] = &["LANGUAGE", "LC_ALL"];

/// Environment variables applied to every psql invocation.
pub fn psql_environment(inputdir: &Path, builddir: &Path) -> EnvOverlay {
    pg_environment(std::env::vars(), inputdir, builddir)
}

/// Pure form of [`psql_environment`] over an inherited environment.
fn pg_environment(
    inherited: impl IntoIterator<Item = (String, String)>,
    inputdir: &Path,
    builddir: &Path,
) -> EnvOverlay {
    let inherited: BTreeMap<String, String> = inherited.into_iter().collect();
    let mut env = EnvOverlay::new();

    for key in inherited.keys() {
        if key.starts_with("PG") && !PRESERVED_PG_VARIABLES.contains(&key.as_str()) {
            env.remove.push(key.clone());
        }
    }
    for key in REMOVED_NON_PG_VARIABLES {
        env.remove.push((*key).to_string());
    }

    let pgtz = inherited
        .get("PGTZ")
        .cloned()
        .unwrap_or_else(|| "America/Los_Angeles".to_string());
    env.set.push(("PGTZ".to_string(), pgtz));
    env.set
        .push(("PGDATESTYLE".to_string(), "Postgres,MDY".to_string()));
    env.set.push(("LC_MESSAGES".to_string(), "C".to_string()));
    env.set
        .push(("PGAPPNAME".to_string(), "pg_regress".to_string()));

    let mut options = inherited.get("PGOPTIONS").cloned().unwrap_or_default();
    if !options.is_empty() {
        options.push(' ');
    }
    options.push_str("-c intervalstyle=postgres_verbose");
    env.set.push(("PGOPTIONS".to_string(), options));

    let absolute_inputdir = fs::canonicalize(inputdir).unwrap_or_else(|_| inputdir.to_path_buf());
    env.set.push((
        "PG_ABS_SRCDIR".to_string(),
        absolute_inputdir.to_string_lossy().into_owned(),
    ));
    let absolute_builddir = fs::canonicalize(builddir).unwrap_or_else(|_| builddir.to_path_buf());
    env.set.push((
        "PG_ABS_BUILDDIR".to_string(),
        absolute_builddir.to_string_lossy().into_owned(),
    ));
    env
}

/// The results directory for a run: `actual` when set, otherwise
/// `<inputdir>/results` (pg_regress's default output directory).
pub fn results_directory(config: &ScheduleConfig) -> PathBuf {
    config
        .actual
        .clone()
        .unwrap_or_else(|| config.inputdir.join("results"))
}

/// The build/output directory whose `results/` subdirectory receives files
/// written by tests. It is the parent of the results directory.
pub fn build_directory(results: &Path) -> PathBuf {
    results
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| results.to_path_buf())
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
    let results = results_directory(config);
    fs::create_dir_all(&results)?;
    let builddir = build_directory(&results);
    let environment = psql_environment(&config.inputdir, &builddir);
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
    environment: &EnvOverlay,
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
    let outcome =
        match run_with_env_overlay(&config.command, stdin, &args, environment, &run_config) {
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
    environment: EnvOverlay,
    output_limit: usize,
}

impl Database {
    fn prepare(config: &ScheduleConfig, environment: &EnvOverlay) -> io::Result<Self> {
        if config.use_existing {
            return Ok(Self {
                name: config.dbname.clone(),
                drop_command: None,
            });
        }
        let name = config.dbname.clone();
        let drop = format!("DROP DATABASE IF EXISTS {}", quote_ident(&name));
        // pg_regress drops any leftover database of the same name before
        // creating it; failures here are reported by the create step.
        let _ = run_admin(
            &config.command,
            &["SET client_min_messages = warning".to_string(), drop],
            environment,
            config.output_limit,
        );
        let mut statements = vec![format!(
            "CREATE DATABASE {} TEMPLATE=template0 LOCALE='C'",
            quote_ident(&name)
        )];
        statements.extend(database_settings(&name));
        let outcome = run_admin(
            &config.command,
            &statements,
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
                environment: environment.clone(),
                output_limit: config.output_limit,
            }),
        })
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Database-level settings applied by `pg_regress` after creating the test
/// database.
fn database_settings(name: &str) -> Vec<String> {
    let quoted = quote_ident(name);
    let mut statements: Vec<String> = ["lc_messages", "lc_monetary", "lc_numeric", "lc_time"]
        .iter()
        .map(|setting| format!("ALTER DATABASE {quoted} SET {setting} TO 'C'"))
        .collect();
    statements.push(format!("ALTER DATABASE {quoted} SET bytea_output TO 'hex'"));
    statements.push(format!(
        "ALTER DATABASE {quoted} SET timezone_abbreviations TO 'Default'"
    ));
    statements
}

impl Drop for Database {
    fn drop(&mut self) {
        let Some(spec) = self.drop_command.take() else {
            return;
        };
        let sql = format!("DROP DATABASE IF EXISTS {}", quote_ident(&self.name));
        let outcome = run_admin(&spec.command, &[sql], &spec.environment, spec.output_limit);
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
    statements: &[String],
    environment: &EnvOverlay,
    output_limit: usize,
) -> io::Result<RunOutcome> {
    let config = RunConfig {
        // Administrative commands are independent of the per-test timeout.
        timeout: Some(Duration::from_secs(60)),
        output_limit,
    };
    run_with_env_overlay(
        command,
        Stdio::null(),
        &admin_args(statements),
        environment,
        &config,
    )
}

fn admin_args(statements: &[String]) -> Vec<String> {
    let mut args = vec![
        "-X".to_string(),
        "-q".to_string(),
        "-d".to_string(),
        "postgres".to_string(),
        "-v".to_string(),
        "ON_ERROR_STOP=1".to_string(),
    ];
    for statement in statements {
        args.push("-c".to_string());
        args.push(statement.clone());
    }
    args
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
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
    fn identifiers_are_quoted() {
        assert_eq!(quote_ident("simple"), "\"simple\"");
        assert_eq!(quote_ident("weird\"name"), "\"weird\"\"name\"");
    }

    #[test]
    fn environment_sets_pg_regress_variables() {
        let inherited = vec![
            ("PGPORT".to_string(), "6543".to_string()),
            ("PGDATABASE".to_string(), "wrong".to_string()),
            ("PGCLIENTENCODING".to_string(), "LATIN1".to_string()),
            ("PGTZ".to_string(), "Europe/Berlin".to_string()),
        ];
        let env = pg_environment(inherited, Path::new("."), Path::new("."));
        assert!(
            env.set
                .contains(&("PGTZ".to_string(), "Europe/Berlin".to_string()))
        );
        assert!(
            env.set
                .contains(&("PGDATESTYLE".to_string(), "Postgres,MDY".to_string()))
        );
        assert!(
            env.set
                .contains(&("LC_MESSAGES".to_string(), "C".to_string()))
        );
        assert!(
            env.set
                .contains(&("PGAPPNAME".to_string(), "pg_regress".to_string()))
        );
        assert!(
            env.set.iter().any(|(key, value)| key == "PGOPTIONS"
                && value.contains("intervalstyle=postgres_verbose"))
        );
        assert!(env.set.iter().any(|(key, _)| key == "PG_ABS_SRCDIR"));
        assert!(env.set.iter().any(|(key, _)| key == "PG_ABS_BUILDDIR"));
        assert!(env.remove.contains(&"PGDATABASE".to_string()));
        assert!(env.remove.contains(&"PGCLIENTENCODING".to_string()));
        assert!(!env.remove.contains(&"PGPORT".to_string()));
        // PGTZ is replaced after removal; the overlay sets the final value.
        assert_eq!(
            env.set
                .iter()
                .find(|(key, _)| key == "PGTZ")
                .map(|(_, value)| value.as_str()),
            Some("Europe/Berlin")
        );
    }

    #[test]
    fn default_timezone_is_pg_regress_default() {
        let env = pg_environment(Vec::new(), Path::new("."), Path::new("."));
        assert!(
            env.set
                .contains(&("PGTZ".to_string(), "America/Los_Angeles".to_string()))
        );
    }

    #[test]
    fn inherited_pgoptions_are_preserved_and_extended() {
        let inherited = vec![("PGOPTIONS".to_string(), "-c search_path=public".to_string())];
        let env = pg_environment(inherited, Path::new("."), Path::new("."));
        let options = env
            .set
            .iter()
            .find(|(key, _)| key == "PGOPTIONS")
            .map(|(_, value)| value.as_str())
            .expect("PGOPTIONS");
        assert!(options.contains("search_path=public"), "{options}");
        assert!(
            options.contains("intervalstyle=postgres_verbose"),
            "{options}"
        );
    }

    #[test]
    fn build_directory_is_the_parent_of_results() {
        let results = Path::new("/tmp/regress-input/results");
        assert_eq!(
            build_directory(results),
            PathBuf::from("/tmp/regress-input")
        );
        assert_eq!(build_directory(Path::new("results")), PathBuf::from(""));
    }

    #[test]
    fn database_is_created_from_template0_with_pg_regress_settings() {
        let create = format!(
            "CREATE DATABASE {} TEMPLATE=template0 LOCALE='C'",
            quote_ident("regression")
        );
        let statements = database_settings("regression");
        let sql = std::iter::once(create)
            .chain(statements)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sql.contains("TEMPLATE=template0"), "{sql}");
        assert!(sql.contains("LOCALE='C'"), "{sql}");
        for setting in [
            "lc_messages TO 'C'",
            "lc_monetary TO 'C'",
            "lc_numeric TO 'C'",
            "lc_time TO 'C'",
            "bytea_output TO 'hex'",
            "timezone_abbreviations TO 'Default'",
        ] {
            assert!(sql.contains(setting), "missing {setting} in {sql}");
        }
    }

    #[test]
    fn admin_arguments_keep_statements_separate() {
        let args = admin_args(&[
            "CREATE DATABASE x".to_string(),
            "ALTER DATABASE x SET a TO 'b'".to_string(),
        ]);
        let commands: Vec<&str> = args
            .windows(2)
            .filter(|pair| pair[0] == "-c")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(
            commands,
            vec!["CREATE DATABASE x", "ALTER DATABASE x SET a TO 'b'"]
        );
    }

    #[test]
    fn default_platform_is_non_empty() {
        assert!(!default_platform().is_empty());
    }
}
