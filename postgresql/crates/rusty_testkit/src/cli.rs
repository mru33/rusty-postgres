//! Hand-rolled CLI parsing for the `rusty_regress` binary.
//!
//! Three modes are supported:
//!
//! * regression: `--corpus DIR --expected DIR --command 'CMD'`
//! * capture: regression plus `--capture`, which rewrites the expected files
//! * differential: `--corpus DIR --diff-command 'CMD1' --diff-command2 'CMD2'`

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::command::{CommandSpec, DEFAULT_OUTPUT_LIMIT};
use crate::isolation_runner::{DEFAULT_BLOCKED_TIMEOUT, DEFAULT_DEADLINE, IsolationConfig};
use crate::pg_regress::{DEFAULT_DBNAME, ScheduleConfig, default_platform};
use crate::report::ReportFormat;
use crate::runner::{DifferentialConfig, RunnerConfig};
use crate::shard::ShardSpec;

/// Which kind of run was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Compare against expected files.
    Regression,
    /// Write normalized output into the expected directory.
    Capture,
    /// Compare two server commands against each other.
    Differential,
    /// Run a pg_regress schedule against one database.
    Schedule,
    /// Run an isolation schedule.
    Isolation,
    /// Merge saved shard reports.
    Aggregate,
}

impl Mode {
    /// Short name used in reports and dashboards.
    pub fn label(self) -> &'static str {
        match self {
            Self::Regression => "regression",
            Self::Capture => "capture",
            Self::Differential => "differential",
            Self::Schedule => "schedule",
            Self::Isolation => "isolation",
            Self::Aggregate => "aggregate",
        }
    }
}

/// Options that only apply to `--isolation` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationOptions {
    /// Isolation schedule file.
    pub schedule: PathBuf,
    /// Directory containing `specs/` and `expected/`.
    pub inputdir: PathBuf,
    /// Maximum spec files run concurrently.
    pub max_connections: usize,
    /// Write outputs into the expected directory.
    pub capture: bool,
    /// Time a step may run before it is reported as waiting.
    pub blocked_timeout: Duration,
    /// Spec names to skip.
    pub ignores: Vec<String>,
}

/// Options that only apply to `--schedule` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOptions {
    /// Schedule file.
    pub schedule: PathBuf,
    /// Directory containing `sql/`, `expected/`, `input/` and `resultmap`.
    pub inputdir: PathBuf,
    /// Maximum concurrent tests inside a group.
    pub max_connections: usize,
    /// Use an existing database instead of creating one.
    pub use_existing: bool,
    /// Database name (base name for a temporary database).
    pub dbname: String,
    /// Unsupported extension loading request.
    pub load_extension: Option<String>,
    /// Tests to skip.
    pub ignores: Vec<String>,
    /// Platform triplet for resultmap matching.
    pub platform: String,
    /// Write normalized outputs into the expected directory.
    pub capture: bool,
}

/// Fully parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    /// Selected mode.
    pub mode: Mode,
    /// Corpus directory containing `*.sql` files.
    pub corpus: PathBuf,
    /// Expected-output directory.
    pub expected: Option<PathBuf>,
    /// Actual-output directory.
    pub actual: Option<PathBuf>,
    /// Command template for regression/capture.
    pub command: Option<CommandSpec>,
    /// First server command in differential mode.
    pub diff_command: Option<CommandSpec>,
    /// Second server command in differential mode.
    pub diff_command2: Option<CommandSpec>,
    /// Number of parallel jobs.
    pub jobs: usize,
    /// Per-test timeout.
    pub timeout: Option<Duration>,
    /// Maximum captured output bytes per test.
    pub output_limit: usize,
    /// Schedule options, present exactly when `mode` is [`Mode::Schedule`].
    pub schedule: Option<ScheduleOptions>,
    /// Isolation options, present exactly when `mode` is [`Mode::Isolation`].
    pub isolation: Option<IsolationOptions>,
    /// Structured report format.
    pub report: Option<ReportFormat>,
    /// Where to write the structured report.
    pub report_file: Option<PathBuf>,
    /// Previous JSON report for baseline comparison.
    pub compare_baseline: Option<PathBuf>,
    /// Bless expected files (implies capture).
    pub update_expected: bool,
    /// Confirmation required by `--update-expected`.
    pub confirm: bool,
    /// Optional shard selection as `(1-based index, total)`.
    pub shard: Option<(usize, usize)>,
    /// Path for this shard's JSON report.
    pub shard_report: Option<PathBuf>,
    /// Previous JSON report whose failures should be rerun.
    pub rerun_failed: Option<PathBuf>,
    /// Directory of shard reports to aggregate.
    pub aggregate_shards: Option<PathBuf>,
}

impl Cli {
    /// Build a regression/capture runner configuration.
    pub fn runner_config(&self) -> Result<RunnerConfig, CliError> {
        let command = self
            .command
            .clone()
            .ok_or_else(|| CliError::new("--command is required"))?;
        let expected = self
            .expected
            .clone()
            .ok_or_else(|| CliError::new("--expected is required"))?;
        Ok(RunnerConfig {
            corpus: self.corpus.clone(),
            expected: Some(expected),
            actual: self.actual.clone(),
            command,
            jobs: self.jobs,
            timeout: self.timeout,
            output_limit: self.output_limit,
        })
    }

    /// Build a differential runner configuration.
    pub fn differential_config(&self) -> Result<DifferentialConfig, CliError> {
        let command1 = self
            .diff_command
            .clone()
            .ok_or_else(|| CliError::new("--diff-command is required"))?;
        let command2 = self
            .diff_command2
            .clone()
            .ok_or_else(|| CliError::new("--diff-command2 is required"))?;
        Ok(DifferentialConfig {
            corpus: self.corpus.clone(),
            command1,
            command2,
            actual: self.actual.clone(),
            jobs: self.jobs,
            timeout: self.timeout,
            output_limit: self.output_limit,
        })
    }

    /// Build a schedule runner configuration.
    pub fn schedule_config(&self) -> Result<ScheduleConfig, CliError> {
        let schedule = self
            .schedule
            .as_ref()
            .ok_or_else(|| CliError::new("--schedule is required"))?;
        let command = match &self.command {
            Some(command) => command.clone(),
            None => CommandSpec::parse("psql \"$@\"")
                .map_err(|error| CliError::new(error.to_string()))?,
        };
        let expected = self
            .expected
            .clone()
            .unwrap_or_else(|| schedule.inputdir.join("expected"));
        let actual = if schedule.capture {
            self.actual.clone()
        } else {
            Some(
                self.actual
                    .clone()
                    .unwrap_or_else(|| schedule.inputdir.join("results")),
            )
        };
        Ok(ScheduleConfig {
            inputdir: schedule.inputdir.clone(),
            schedule: schedule.schedule.clone(),
            expected,
            actual,
            command,
            max_connections: schedule.max_connections,
            timeout: self.timeout,
            output_limit: self.output_limit,
            capture: schedule.capture,
            use_existing: schedule.use_existing,
            dbname: schedule.dbname.clone(),
            load_extension: schedule.load_extension.clone(),
            ignores: schedule.ignores.clone(),
            platform: schedule.platform.clone(),
            shard: self.shard,
            shard_report: self.shard_report.clone(),
            rerun_failed: self.rerun_failed.clone(),
            baseline: self.compare_baseline.clone(),
        })
    }

    /// Build an isolation runner configuration.
    pub fn isolation_config(&self) -> Result<IsolationConfig, CliError> {
        let isolation = self
            .isolation
            .as_ref()
            .ok_or_else(|| CliError::new("--isolation is required"))?;
        let command = self
            .command
            .clone()
            .ok_or_else(|| CliError::new("--isolation requires --command"))?;
        let expected = self
            .expected
            .clone()
            .unwrap_or_else(|| isolation.inputdir.join("expected"));
        let actual = if isolation.capture {
            self.actual.clone()
        } else {
            Some(
                self.actual
                    .clone()
                    .unwrap_or_else(|| isolation.inputdir.join("results")),
            )
        };
        Ok(IsolationConfig {
            inputdir: isolation.inputdir.clone(),
            expected,
            actual,
            schedule: isolation.schedule.clone(),
            command,
            max_connections: isolation.max_connections,
            capture: isolation.capture,
            blocked_timeout: isolation.blocked_timeout,
            deadline: self.timeout.unwrap_or(DEFAULT_DEADLINE),
            ignores: isolation.ignores.clone(),
            output_limit: self.output_limit,
        })
    }

    /// The command template(s) shown in reports.
    pub fn command_label(&self) -> String {
        match self.mode {
            Mode::Differential => format!(
                "{} | {}",
                self.diff_command
                    .as_ref()
                    .map(|c| c.template())
                    .unwrap_or(""),
                self.diff_command2
                    .as_ref()
                    .map(|c| c.template())
                    .unwrap_or("")
            ),
            _ => self
                .command
                .as_ref()
                .map(|command| command.template().to_string())
                .unwrap_or_default(),
        }
    }

    /// The report format to emit, if any.
    ///
    /// `--report` wins; otherwise the `--report-file` extension selects JSON
    /// or Markdown, defaulting to text.
    pub fn report_format(&self) -> Option<ReportFormat> {
        if let Some(format) = self.report {
            return Some(format);
        }
        let path = self.report_file.as_ref()?;
        Some(match path.extension().and_then(|ext| ext.to_str()) {
            Some("json") => ReportFormat::Json,
            Some("md" | "markdown") => ReportFormat::Markdown,
            _ => ReportFormat::Text,
        })
    }
}

/// What the binary should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// Print usage and exit successfully.
    Help,
    /// Execute a run.
    Run(Box<Cli>),
    /// Generate and run differential fuzz iterations.
    Fuzz(Box<FuzzCli>),
    /// Replay a saved fuzz failure.
    Replay(ReplayCli),
}

/// Options for the `fuzz` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzCli {
    /// Base seed; iteration `i` uses `seed + i`.
    pub seed: u64,
    /// Number of scripts to generate.
    pub iterations: u64,
    /// Reference server command.
    pub reference: CommandSpec,
    /// Candidate server command.
    pub candidate: CommandSpec,
    /// Optional schema file replacing the built-in fixture schema.
    pub schema: Option<PathBuf>,
    /// Keep fuzzing after the first divergence.
    pub keep_going: bool,
}

/// Options for the `replay` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayCli {
    /// Saved failure SQL file (with `.expected` and `.actual` siblings).
    pub file: PathBuf,
}

/// A command-line error with a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    message: String,
}

impl CliError {
    /// Create an error with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// The `--help` text.
pub fn usage() -> &'static str {
    "\
rusty_regress - differential regression harness for Rusty PostgreSQL

USAGE:
    rusty_regress --corpus DIR --expected DIR --command 'CMD' [OPTIONS]
    rusty_regress --corpus DIR --expected DIR --capture --command 'CMD' [OPTIONS]
    rusty_regress --corpus DIR --diff-command 'CMD1' --diff-command2 'CMD2' [OPTIONS]
    rusty_regress --schedule FILE [--inputdir DIR] [SCHEDULE OPTIONS]
    rusty_regress --isolation --schedule FILE [--inputdir DIR] --command CMD [OPTIONS]

    Command templates are run through `sh -c`. In schedule mode the psql
    arguments are passed as shell positional parameters, so use
    `--command 'psql \"$@\"'` to forward them.

COMMON OPTIONS:
    --corpus DIR          Directory containing *.sql test files
    --expected DIR        Expected-output directory
    --actual DIR          Directory for actual *.out files [default: results next to corpus]
    --command 'CMD'       Command run once per test (schedule default: psql \"$@\")
    --jobs N              Parallel jobs for per-file mode [default: 1]
    --timeout SECS        Per-test timeout in seconds [default: none]
    --output-limit BYTES  Maximum captured output per test [default: 67108864]
    --capture             Write normalized outputs into --expected instead of comparing
    --diff-command 'CMD'  First server command for differential mode
    --diff-command2 'CMD' Second server command for differential mode

SCHEDULE OPTIONS:
    --schedule FILE       pg_regress schedule (parallel_schedule, serial_schedule, ...)
    --inputdir DIR        Directory with sql/, expected/, input/ and resultmap
                          [default: the schedule file's directory]
    --max-connections N   Maximum tests running at once inside a group
                          [default: --jobs, or 1]
    --use-existing        Use --dbname instead of creating a temporary database
    --dbname NAME         Database name [default: regression]
    --load-extension NAME Accepted but not implemented; errors clearly if used
    --ignore TEST         Skip TEST (repeatable)
    --platform TRIPLET    Platform for resultmap matching
                          [default: derived from the build target]

    Schedule groups run in order. Tests inside a group run concurrently in
    regression mode, and sequentially in --capture mode so goldens are
    deterministic. test_setup is hoisted to run first. Without --use-existing
    a uniquely named database is created and dropped afterwards (best effort).

SHARDING OPTIONS:
    --shard N/M           Run only shard N of M (requires --schedule)
    --shard-report PATH   Write this shard's JSON report
    --rerun-failed FILE   Run only tests that failed in a previous JSON report
    --aggregate-shards DIR
                          Merge saved shard reports (*.json) from DIR

    Shards preserve group order and keep dependent groups together.
    test_setup runs first in every shard, so each shard needs its own
    database (or shards must run sequentially). --compare-baseline supplies
    per-test durations for balance estimates; a warning is printed when the
    imbalance exceeds 25%.

ISOLATION OPTIONS:
    --isolation           Run an isolation schedule (requires --schedule)
    --blocked-timeout S   Seconds a step may run before being reported as
                          waiting [default: 1]
    --timeout SECS        Deadline for one permutation [default: 30]

    In isolation mode --command is spawned once per session (it must keep
    reading stdin, e.g. psql) and once for setup/teardown. --max-connections
    limits how many spec files run concurrently. --capture writes the
    normalized output to --expected instead of comparing.

REPORTING OPTIONS:
    --report FORMAT       Structured report: text, json or markdown
    --report-file PATH    Write the report to PATH instead of stdout
    --compare-baseline FILE
                          Compare against a previous JSON report and print
                          newly failing / newly passing / still failing tests
    --update-expected     Rewrite expected files (implies --capture)
    --confirm             Required confirmation for --update-expected

    -h, --help            Print this help

SUBCOMMANDS:
    fuzz --seed N --iterations N --reference-cmd CMD --candidate-cmd CMD
         [--schema FILE] [--keep-going]
        Generate seeded SQL, run it against both commands, minimize and save
        divergences under tmp/fuzz-failures/<seed>.sql with .expected/.actual.

    replay FILE
        Render a saved failure (SQL, outputs and diff).
"
}

/// Parse arguments, excluding the program name.
pub fn parse<I, S>(args: I) -> Result<Invocation, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args: Vec<String> = args.into_iter().map(Into::into).collect();
    if !args.is_empty() {
        let subcommand = args.remove(0);
        match subcommand.as_str() {
            "fuzz" => return parse_fuzz(args),
            "replay" => return parse_replay(args),
            _ => args.insert(0, subcommand),
        }
    }
    let mut corpus: Option<PathBuf> = None;
    let mut expected: Option<PathBuf> = None;
    let mut actual: Option<PathBuf> = None;
    let mut command: Option<CommandSpec> = None;
    let mut diff_command: Option<CommandSpec> = None;
    let mut diff_command2: Option<CommandSpec> = None;
    let mut capture = false;
    let mut jobs = 1usize;
    let mut timeout: Option<Duration> = None;
    let mut output_limit = DEFAULT_OUTPUT_LIMIT;
    let mut schedule_path: Option<PathBuf> = None;
    let mut inputdir: Option<PathBuf> = None;
    let mut max_connections: Option<usize> = None;
    let mut use_existing = false;
    let mut dbname: Option<String> = None;
    let mut load_extension: Option<String> = None;
    let mut ignores: Vec<String> = Vec::new();
    let mut platform: Option<String> = None;
    let mut isolation = false;
    let mut blocked_timeout: Option<Duration> = None;
    let mut report: Option<ReportFormat> = None;
    let mut report_file: Option<PathBuf> = None;
    let mut compare_baseline: Option<PathBuf> = None;
    let mut update_expected = false;
    let mut confirm = false;
    let mut shard: Option<(usize, usize)> = None;
    let mut shard_report: Option<PathBuf> = None;
    let mut rerun_failed: Option<PathBuf> = None;
    let mut aggregate_shards: Option<PathBuf> = None;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "--corpus" => corpus = Some(PathBuf::from(next_value(&mut args, "--corpus")?)),
            "--expected" => expected = Some(PathBuf::from(next_value(&mut args, "--expected")?)),
            "--actual" => actual = Some(PathBuf::from(next_value(&mut args, "--actual")?)),
            "--command" => {
                command = Some(parse_command(&next_value(&mut args, "--command")?)?);
            }
            "--diff-command" => {
                diff_command = Some(parse_command(&next_value(&mut args, "--diff-command")?)?);
            }
            "--diff-command2" => {
                diff_command2 = Some(parse_command(&next_value(&mut args, "--diff-command2")?)?);
            }
            "--capture" => capture = true,
            "--jobs" => {
                let value = next_value(&mut args, "--jobs")?;
                jobs = value
                    .parse::<usize>()
                    .map_err(|_| CliError::new(format!("invalid value for --jobs: {value}")))?;
            }
            "--timeout" => {
                let value = next_value(&mut args, "--timeout")?;
                let seconds = value
                    .parse::<u64>()
                    .map_err(|_| CliError::new(format!("invalid value for --timeout: {value}")))?;
                if seconds == 0 {
                    return Err(CliError::new(
                        "--timeout must be a positive number of seconds",
                    ));
                }
                timeout = Some(Duration::from_secs(seconds));
            }
            "--output-limit" => {
                let value = next_value(&mut args, "--output-limit")?;
                output_limit = value.parse::<usize>().map_err(|_| {
                    CliError::new(format!("invalid value for --output-limit: {value}"))
                })?;
            }
            "--schedule" => {
                schedule_path = Some(PathBuf::from(next_value(&mut args, "--schedule")?));
            }
            "--inputdir" => {
                inputdir = Some(PathBuf::from(next_value(&mut args, "--inputdir")?));
            }
            "--max-connections" => {
                let value = next_value(&mut args, "--max-connections")?;
                max_connections = Some(value.parse::<usize>().map_err(|_| {
                    CliError::new(format!("invalid value for --max-connections: {value}"))
                })?);
            }
            "--use-existing" => use_existing = true,
            "--dbname" => dbname = Some(next_value(&mut args, "--dbname")?),
            "--load-extension" => {
                load_extension = Some(next_value(&mut args, "--load-extension")?);
            }
            "--ignore" => ignores.push(next_value(&mut args, "--ignore")?),
            "--platform" => platform = Some(next_value(&mut args, "--platform")?),
            "--isolation" => isolation = true,
            "--blocked-timeout" => {
                let value = next_value(&mut args, "--blocked-timeout")?;
                let seconds = value.parse::<u64>().map_err(|_| {
                    CliError::new(format!("invalid value for --blocked-timeout: {value}"))
                })?;
                if seconds == 0 {
                    return Err(CliError::new(
                        "--blocked-timeout must be a positive number of seconds",
                    ));
                }
                blocked_timeout = Some(Duration::from_secs(seconds));
            }
            "--report" => {
                let value = next_value(&mut args, "--report")?;
                report = Some(
                    ReportFormat::parse(&value)
                        .map_err(|error| CliError::new(error.to_string()))?,
                );
            }
            "--report-file" => {
                report_file = Some(PathBuf::from(next_value(&mut args, "--report-file")?));
            }
            "--compare-baseline" => {
                compare_baseline =
                    Some(PathBuf::from(next_value(&mut args, "--compare-baseline")?));
            }
            "--update-expected" => update_expected = true,
            "--confirm" => confirm = true,
            "--shard" => {
                let value = next_value(&mut args, "--shard")?;
                let spec =
                    ShardSpec::parse(&value).map_err(|error| CliError::new(error.to_string()))?;
                shard = Some((spec.index, spec.total));
            }
            "--shard-report" => {
                shard_report = Some(PathBuf::from(next_value(&mut args, "--shard-report")?));
            }
            "--rerun-failed" => {
                rerun_failed = Some(PathBuf::from(next_value(&mut args, "--rerun-failed")?));
            }
            "--aggregate-shards" => {
                aggregate_shards =
                    Some(PathBuf::from(next_value(&mut args, "--aggregate-shards")?));
            }
            other => {
                return Err(CliError::new(format!(
                    "unknown argument: {other}\n\n{}",
                    usage()
                )));
            }
        }
    }

    if jobs == 0 {
        return Err(CliError::new("--jobs must be at least 1"));
    }
    if output_limit == 0 {
        return Err(CliError::new("--output-limit must be at least 1"));
    }
    if update_expected && !confirm {
        return Err(CliError::new("--update-expected requires --confirm"));
    }
    if confirm && !update_expected {
        return Err(CliError::new("--confirm requires --update-expected"));
    }
    if update_expected {
        capture = true;
    }

    let has_diff1 = diff_command.is_some();
    let has_diff2 = diff_command2.is_some();
    if shard_report.is_some() && shard.is_none() {
        return Err(CliError::new("--shard-report requires --shard"));
    }
    if (shard.is_some() || shard_report.is_some() || rerun_failed.is_some())
        && schedule_path.is_none()
    {
        return Err(CliError::new(
            "--shard, --shard-report and --rerun-failed require --schedule",
        ));
    }
    if aggregate_shards.is_some() {
        if schedule_path.is_some() || corpus.is_some() {
            return Err(CliError::new(
                "--aggregate-shards cannot be combined with --schedule or --corpus",
            ));
        }
        if has_diff1 || has_diff2 {
            return Err(CliError::new(
                "--aggregate-shards cannot be combined with --diff-command",
            ));
        }
        if update_expected {
            return Err(CliError::new(
                "--aggregate-shards cannot be combined with --update-expected",
            ));
        }
        if shard.is_some() || shard_report.is_some() || rerun_failed.is_some() {
            return Err(CliError::new(
                "--aggregate-shards cannot be combined with shard options",
            ));
        }
        return Ok(Invocation::Run(Box::new(Cli {
            mode: Mode::Aggregate,
            corpus: PathBuf::new(),
            expected,
            actual,
            command,
            diff_command,
            diff_command2,
            jobs,
            timeout,
            output_limit,
            schedule: None,
            isolation: None,
            report,
            report_file,
            compare_baseline,
            update_expected,
            confirm,
            shard,
            shard_report,
            rerun_failed,
            aggregate_shards,
        })));
    }
    if isolation && schedule_path.is_none() {
        return Err(CliError::new("--isolation requires --schedule"));
    }
    if blocked_timeout.is_some() && !isolation {
        return Err(CliError::new("--blocked-timeout requires --isolation"));
    }
    let schedule_only_used = inputdir.is_some()
        || max_connections.is_some()
        || use_existing
        || dbname.is_some()
        || load_extension.is_some()
        || !ignores.is_empty()
        || platform.is_some();
    if schedule_path.is_none() && schedule_only_used {
        return Err(CliError::new(
            "--inputdir, --max-connections, --use-existing, --dbname, --load-extension, --ignore and --platform require --schedule",
        ));
    }

    let (mode, corpus, schedule, isolation_options) = if let Some(schedule_path) = schedule_path {
        if has_diff1 || has_diff2 {
            return Err(CliError::new(
                "--schedule cannot be combined with --diff-command",
            ));
        }
        if corpus.is_some() {
            return Err(CliError::new(
                "--corpus cannot be combined with --schedule; use --inputdir",
            ));
        }
        let inputdir = inputdir.unwrap_or_else(|| match schedule_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        });
        let max_connections = max_connections.unwrap_or(jobs);
        if max_connections == 0 {
            return Err(CliError::new("--max-connections must be at least 1"));
        }
        if isolation {
            if shard.is_some() || shard_report.is_some() || rerun_failed.is_some() {
                return Err(CliError::new(
                    "--shard, --shard-report and --rerun-failed are not supported with --isolation",
                ));
            }
            if use_existing {
                return Err(CliError::new(
                    "--use-existing is not supported with --isolation",
                ));
            }
            if dbname.is_some() {
                return Err(CliError::new("--dbname is not supported with --isolation"));
            }
            if load_extension.is_some() {
                return Err(CliError::new(
                    "--load-extension is not supported with --isolation",
                ));
            }
            if platform.is_some() {
                return Err(CliError::new(
                    "--platform is not supported with --isolation",
                ));
            }
            if command.is_none() {
                return Err(CliError::new("--isolation requires --command"));
            }
            let options = IsolationOptions {
                schedule: schedule_path,
                inputdir,
                max_connections,
                capture,
                blocked_timeout: blocked_timeout.unwrap_or(DEFAULT_BLOCKED_TIMEOUT),
                ignores,
            };
            (Mode::Isolation, PathBuf::new(), None, Some(options))
        } else {
            let schedule = ScheduleOptions {
                schedule: schedule_path,
                inputdir,
                max_connections,
                use_existing,
                dbname: dbname.unwrap_or_else(|| DEFAULT_DBNAME.to_string()),
                load_extension,
                ignores,
                platform: platform.unwrap_or_else(default_platform),
                capture,
            };
            (Mode::Schedule, PathBuf::new(), Some(schedule), None)
        }
    } else {
        let corpus = corpus.ok_or_else(|| CliError::new("--corpus is required"))?;
        if corpus.as_os_str().is_empty() {
            return Err(CliError::new("--corpus must not be empty"));
        }
        let mode = if has_diff1 || has_diff2 {
            if capture {
                return Err(CliError::new(
                    "--capture cannot be combined with --diff-command",
                ));
            }
            if command.is_some() {
                return Err(CliError::new(
                    "--command cannot be combined with --diff-command",
                ));
            }
            if !has_diff1 {
                return Err(CliError::new(
                    "--diff-command is required when --diff-command2 is given",
                ));
            }
            if !has_diff2 {
                return Err(CliError::new(
                    "--diff-command2 is required when --diff-command is given",
                ));
            }
            Mode::Differential
        } else if capture {
            if command.is_none() {
                return Err(CliError::new("--capture requires --command"));
            }
            Mode::Capture
        } else {
            if command.is_none() {
                return Err(CliError::new(
                    "--command is required (or use --diff-command/--diff-command2)",
                ));
            }
            Mode::Regression
        };
        if mode != Mode::Differential && expected.is_none() {
            return Err(CliError::new(
                "--expected is required in regression and capture modes",
            ));
        }
        (mode, corpus, None, None)
    };

    let actual = if matches!(mode, Mode::Capture | Mode::Schedule | Mode::Isolation) {
        actual
    } else {
        Some(actual.unwrap_or_else(|| default_actual(&corpus)))
    };

    Ok(Invocation::Run(Box::new(Cli {
        mode,
        corpus,
        expected,
        actual,
        command,
        diff_command,
        diff_command2,
        jobs,
        timeout,
        output_limit,
        schedule,
        isolation: isolation_options,
        report,
        report_file,
        compare_baseline,
        update_expected,
        confirm,
        shard,
        shard_report,
        rerun_failed,
        aggregate_shards,
    })))
}

fn parse_fuzz(args: Vec<String>) -> Result<Invocation, CliError> {
    let mut seed = 1u64;
    let mut iterations = 1u64;
    let mut reference: Option<CommandSpec> = None;
    let mut candidate: Option<CommandSpec> = None;
    let mut schema: Option<PathBuf> = None;
    let mut keep_going = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "--seed" => {
                let value = next_value(&mut args, "--seed")?;
                seed = parse_u64(&value, "--seed")?;
            }
            "--iterations" => {
                let value = next_value(&mut args, "--iterations")?;
                iterations = parse_u64(&value, "--iterations")?;
            }
            "--reference-cmd" => {
                reference = Some(parse_command(&next_value(&mut args, "--reference-cmd")?)?);
            }
            "--candidate-cmd" => {
                candidate = Some(parse_command(&next_value(&mut args, "--candidate-cmd")?)?);
            }
            "--schema" => {
                schema = Some(PathBuf::from(next_value(&mut args, "--schema")?));
            }
            "--keep-going" => keep_going = true,
            other => {
                return Err(CliError::new(format!("unknown argument for fuzz: {other}")));
            }
        }
    }
    let reference = reference.ok_or_else(|| CliError::new("fuzz requires --reference-cmd"))?;
    let candidate = candidate.ok_or_else(|| CliError::new("fuzz requires --candidate-cmd"))?;
    Ok(Invocation::Fuzz(Box::new(FuzzCli {
        seed,
        iterations,
        reference,
        candidate,
        schema,
        keep_going,
    })))
}

fn parse_replay(args: Vec<String>) -> Result<Invocation, CliError> {
    let mut file: Option<PathBuf> = None;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            other if !other.starts_with('-') => {
                if file.is_some() {
                    return Err(CliError::new(format!("unexpected argument: {other}")));
                }
                file = Some(PathBuf::from(other));
            }
            other => {
                return Err(CliError::new(format!(
                    "unknown argument for replay: {other}"
                )));
            }
        }
    }
    let file = file.ok_or_else(|| CliError::new("replay requires a FILE argument"))?;
    Ok(Invocation::Replay(ReplayCli { file }))
}

fn parse_u64(value: &str, option: &str) -> Result<u64, CliError> {
    value
        .parse::<u64>()
        .map_err(|_| CliError::new(format!("invalid value for {option}: {value}")))
}

/// Default actual-output directory: `results` next to the corpus directory.
pub fn default_actual(corpus: &Path) -> PathBuf {
    match corpus.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("results"),
        _ => PathBuf::from("results"),
    }
}

fn parse_command(template: &str) -> Result<CommandSpec, CliError> {
    CommandSpec::parse(template).map_err(|error| CliError::new(error.to_string()))
}

fn next_value(args: &mut impl Iterator<Item = String>, option: &str) -> Result<String, CliError> {
    args.next()
        .ok_or_else(|| CliError::new(format!("missing value for {option}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Cli, CliError> {
        match parse(args.iter().copied())? {
            Invocation::Run(cli) => Ok(*cli),
            Invocation::Help => Err(CliError::new("unexpected help")),
            _ => Err(CliError::new("unexpected subcommand")),
        }
    }

    fn fuzz(args: &[&str]) -> Result<FuzzCli, CliError> {
        match parse(args.iter().copied())? {
            Invocation::Fuzz(options) => Ok(*options),
            _ => Err(CliError::new("expected fuzz")),
        }
    }

    #[test]
    fn help_is_recognized() {
        assert_eq!(parse(["--help"]), Ok(Invocation::Help));
        assert_eq!(parse(["-h"]), Ok(Invocation::Help));
    }

    #[test]
    fn regression_defaults_are_applied() {
        let cli = run(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--command",
            "cat",
        ])
        .expect("valid");
        assert_eq!(cli.mode, Mode::Regression);
        assert_eq!(cli.jobs, 1);
        assert_eq!(cli.timeout, None);
        assert_eq!(cli.output_limit, DEFAULT_OUTPUT_LIMIT);
        assert_eq!(cli.actual, Some(PathBuf::from("results")));
    }

    #[test]
    fn capture_mode_requires_no_actual_dir() {
        let cli = run(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--capture",
            "--command",
            "cat",
        ])
        .expect("valid");
        assert_eq!(cli.mode, Mode::Capture);
        assert_eq!(cli.actual, None);
    }

    #[test]
    fn differential_mode_is_detected() {
        let cli = run(&[
            "--corpus",
            "corpus",
            "--diff-command",
            "cat",
            "--diff-command2",
            "cat",
        ])
        .expect("valid");
        assert_eq!(cli.mode, Mode::Differential);
        assert_eq!(cli.actual, Some(PathBuf::from("results")));
    }

    #[test]
    fn differential_mode_requires_both_commands() {
        let error = run(&["--corpus", "c", "--diff-command", "cat"]).expect_err("invalid");
        assert!(error.to_string().contains("--diff-command2"), "{error}");
    }

    #[test]
    fn command_and_diff_command_are_exclusive() {
        let error = run(&[
            "--corpus",
            "c",
            "--command",
            "cat",
            "--diff-command",
            "cat",
            "--diff-command2",
            "cat",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--command"), "{error}");
    }

    #[test]
    fn corpus_is_required() {
        let error = run(&["--expected", "e", "--command", "cat"]).expect_err("invalid");
        assert!(error.to_string().contains("--corpus"), "{error}");
    }

    #[test]
    fn expected_is_required_in_regression_mode() {
        let error = run(&["--corpus", "c", "--command", "cat"]).expect_err("invalid");
        assert!(error.to_string().contains("--expected"), "{error}");
    }

    #[test]
    fn jobs_must_be_positive() {
        let error = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--jobs",
            "0",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--jobs"), "{error}");
    }

    #[test]
    fn non_numeric_jobs_is_rejected() {
        let error = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--jobs",
            "many",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("invalid value"), "{error}");
    }

    #[test]
    fn timeout_must_be_positive() {
        let base = [
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--timeout",
        ];
        for value in ["0", "abc", "-1"] {
            let mut args = base.to_vec();
            args.push(value);
            let error = run(&args).expect_err("invalid");
            assert!(error.to_string().contains("--timeout"), "{error}");
        }
    }

    #[test]
    fn missing_option_value_is_reported() {
        let error = run(&["--corpus"]).expect_err("invalid");
        assert!(error.to_string().contains("missing value"), "{error}");
    }

    #[test]
    fn unknown_argument_is_reported() {
        let error = run(&["--nope"]).expect_err("invalid");
        assert!(error.to_string().contains("unknown argument"), "{error}");
    }

    #[test]
    fn runner_config_is_built_from_cli() {
        let cli = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--jobs",
            "2",
        ])
        .expect("valid");
        let config = cli.runner_config().expect("config");
        assert_eq!(config.jobs, 2);
        assert_eq!(config.expected, Some(PathBuf::from("e")));
    }

    #[test]
    fn schedule_mode_defaults_are_applied() {
        let cli = run(&["--schedule", "/corpus/parallel_schedule"]).expect("valid");
        assert_eq!(cli.mode, Mode::Schedule);
        let schedule = cli.schedule.as_ref().expect("schedule options");
        assert_eq!(schedule.inputdir, PathBuf::from("/corpus"));
        assert_eq!(schedule.max_connections, 1);
        assert_eq!(schedule.dbname, DEFAULT_DBNAME);
        assert!(!schedule.use_existing);
        assert_eq!(schedule.ignores, Vec::<String>::new());
        let config = cli.schedule_config().expect("config");
        assert_eq!(config.expected, PathBuf::from("/corpus/expected"));
        assert_eq!(config.actual, Some(PathBuf::from("/corpus/results")));
        assert_eq!(config.command.template(), "psql \"$@\"");
    }

    #[test]
    fn schedule_options_are_collected() {
        let cli = run(&[
            "--schedule",
            "s",
            "--inputdir",
            "in",
            "--max-connections",
            "8",
            "--use-existing",
            "--dbname",
            "mydb",
            "--load-extension",
            "hstore",
            "--ignore",
            "create_index",
            "--ignore",
            "vacuum",
            "--platform",
            "x86_64-pc-linux-gnu",
            "--capture",
            "--command",
            "psql \"$@\"",
        ])
        .expect("valid");
        let schedule = cli.schedule.as_ref().expect("schedule options");
        assert_eq!(schedule.max_connections, 8);
        assert!(schedule.use_existing);
        assert_eq!(schedule.dbname, "mydb");
        assert_eq!(schedule.load_extension.as_deref(), Some("hstore"));
        assert_eq!(schedule.ignores, vec!["create_index", "vacuum"]);
        assert_eq!(schedule.platform, "x86_64-pc-linux-gnu");
        let config = cli.schedule_config().expect("config");
        assert!(config.capture);
        assert_eq!(config.actual, None);
    }

    #[test]
    fn schedule_options_require_schedule() {
        for args in [
            vec!["--inputdir", "in"],
            vec!["--max-connections", "2"],
            vec!["--use-existing"],
            vec!["--dbname", "db"],
            vec!["--load-extension", "hstore"],
            vec!["--ignore", "test"],
        ] {
            let error = run(&args).expect_err("invalid");
            assert!(error.to_string().contains("--schedule"), "{error}");
        }
    }

    #[test]
    fn schedule_rejects_corpus_and_differential_commands() {
        let error = run(&["--schedule", "s", "--corpus", "c"]).expect_err("invalid");
        assert!(error.to_string().contains("--inputdir"), "{error}");
        let error = run(&[
            "--schedule",
            "s",
            "--diff-command",
            "cat",
            "--diff-command2",
            "cat",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--schedule"), "{error}");
    }

    #[test]
    fn schedule_max_connections_must_be_positive() {
        let error = run(&["--schedule", "s", "--max-connections", "0"]).expect_err("invalid");
        assert!(error.to_string().contains("--max-connections"), "{error}");
    }

    #[test]
    fn isolation_options_are_collected() {
        let cli = run(&[
            "--isolation",
            "--schedule",
            "sched",
            "--inputdir",
            "in",
            "--command",
            "cat",
            "--max-connections",
            "4",
            "--blocked-timeout",
            "2",
            "--ignore",
            "skipme",
        ])
        .expect("valid");
        assert_eq!(cli.mode, Mode::Isolation);
        let isolation = cli.isolation.as_ref().expect("isolation options");
        assert_eq!(isolation.max_connections, 4);
        assert_eq!(isolation.blocked_timeout, Duration::from_secs(2));
        assert_eq!(isolation.ignores, vec!["skipme"]);
        assert!(!isolation.capture);
        let config = cli.isolation_config().expect("config");
        assert_eq!(config.expected, PathBuf::from("in/expected"));
        assert_eq!(config.actual, Some(PathBuf::from("in/results")));

        let captured = run(&[
            "--isolation",
            "--schedule",
            "sched",
            "--command",
            "cat",
            "--capture",
        ])
        .expect("valid");
        assert!(captured.isolation.as_ref().expect("options").capture);
        assert_eq!(captured.isolation_config().expect("config").actual, None);
    }

    #[test]
    fn isolation_requires_schedule_and_command() {
        let error = run(&["--isolation"]).expect_err("invalid");
        assert!(error.to_string().contains("--schedule"), "{error}");
        let error = run(&["--isolation", "--schedule", "s"]).expect_err("invalid");
        assert!(error.to_string().contains("--command"), "{error}");
    }

    #[test]
    fn blocked_timeout_requires_isolation() {
        let error = run(&["--schedule", "s", "--blocked-timeout", "1"]).expect_err("invalid");
        assert!(error.to_string().contains("--isolation"), "{error}");
    }

    #[test]
    fn isolation_rejects_schedule_database_options() {
        let error = run(&[
            "--isolation",
            "--schedule",
            "s",
            "--command",
            "cat",
            "--use-existing",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--use-existing"), "{error}");
    }

    #[test]
    fn report_options_are_collected() {
        let cli = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--report",
            "json",
            "--report-file",
            "out.json",
            "--compare-baseline",
            "base.json",
        ])
        .expect("valid");
        assert_eq!(cli.report, Some(ReportFormat::Json));
        assert_eq!(cli.report_file, Some(PathBuf::from("out.json")));
        assert_eq!(cli.compare_baseline, Some(PathBuf::from("base.json")));
        assert_eq!(cli.report_format(), Some(ReportFormat::Json));
    }

    #[test]
    fn report_file_extension_selects_format() {
        let cli = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--report-file",
            "dash.md",
        ])
        .expect("valid");
        assert_eq!(cli.report, None);
        assert_eq!(cli.report_format(), Some(ReportFormat::Markdown));
    }

    #[test]
    fn invalid_report_format_is_rejected() {
        let error = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--report",
            "yaml",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("yaml"), "{error}");
    }

    #[test]
    fn update_expected_requires_confirmation() {
        let error = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--update-expected",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--confirm"), "{error}");

        let cli = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--update-expected",
            "--confirm",
        ])
        .expect("valid");
        assert_eq!(cli.mode, Mode::Capture);
        assert!(cli.update_expected);
        assert!(cli.confirm);
    }

    #[test]
    fn confirm_requires_update_expected() {
        let error = run(&[
            "--corpus",
            "c",
            "--expected",
            "e",
            "--command",
            "cat",
            "--confirm",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--update-expected"), "{error}");
    }

    #[test]
    fn shard_options_are_collected() {
        let cli = run(&[
            "--schedule",
            "s",
            "--shard",
            "2/4",
            "--shard-report",
            "out.json",
            "--rerun-failed",
            "prev.json",
        ])
        .expect("valid");
        assert_eq!(cli.shard, Some((2, 4)));
        assert_eq!(cli.shard_report, Some(PathBuf::from("out.json")));
        assert_eq!(cli.rerun_failed, Some(PathBuf::from("prev.json")));
        let config = cli.schedule_config().expect("config");
        assert_eq!(config.shard, Some((2, 4)));
        assert_eq!(config.shard_report, Some(PathBuf::from("out.json")));
    }

    #[test]
    fn shard_report_requires_shard() {
        let error = run(&["--schedule", "s", "--shard-report", "out.json"]).expect_err("invalid");
        assert!(error.to_string().contains("--shard"), "{error}");
    }

    #[test]
    fn shard_options_require_schedule() {
        let error = run(&["--shard", "1/2"]).expect_err("invalid");
        assert!(error.to_string().contains("--schedule"), "{error}");
    }

    #[test]
    fn invalid_shard_spec_is_rejected() {
        for value in ["0/2", "3/2", "x/2", "1", "1/0"] {
            let error = run(&["--schedule", "s", "--shard", value]).expect_err("invalid");
            assert!(!error.to_string().is_empty(), "{value}");
        }
    }

    #[test]
    fn aggregate_shards_selects_a_mode() {
        let cli = run(&["--aggregate-shards", "dir"]).expect("valid");
        assert_eq!(cli.mode, Mode::Aggregate);
        assert_eq!(cli.aggregate_shards, Some(PathBuf::from("dir")));
    }

    #[test]
    fn aggregate_shards_rejects_schedule() {
        let error = run(&["--aggregate-shards", "dir", "--schedule", "s"]).expect_err("invalid");
        assert!(error.to_string().contains("--aggregate-shards"), "{error}");
    }

    #[test]
    fn fuzz_subcommand_parses() {
        let options = fuzz(&[
            "fuzz",
            "--seed",
            "5",
            "--iterations",
            "3",
            "--reference-cmd",
            "cat",
            "--candidate-cmd",
            "cat",
            "--schema",
            "schema.sql",
            "--keep-going",
        ])
        .expect("valid");
        assert_eq!(options.seed, 5);
        assert_eq!(options.iterations, 3);
        assert_eq!(options.reference.template(), "cat");
        assert_eq!(options.candidate.template(), "cat");
        assert_eq!(options.schema, Some(PathBuf::from("schema.sql")));
        assert!(options.keep_going);
    }

    #[test]
    fn fuzz_defaults_are_applied() {
        let options =
            fuzz(&["fuzz", "--reference-cmd", "cat", "--candidate-cmd", "cat"]).expect("valid");
        assert_eq!(options.seed, 1);
        assert_eq!(options.iterations, 1);
        assert_eq!(options.schema, None);
        assert!(!options.keep_going);
    }

    #[test]
    fn fuzz_requires_both_commands() {
        let error = fuzz(&["fuzz", "--reference-cmd", "cat"]).expect_err("invalid");
        assert!(error.to_string().contains("--candidate-cmd"), "{error}");
        let error = fuzz(&["fuzz", "--candidate-cmd", "cat"]).expect_err("invalid");
        assert!(error.to_string().contains("--reference-cmd"), "{error}");
    }

    #[test]
    fn fuzz_rejects_non_numeric_seed() {
        let error = fuzz(&[
            "fuzz",
            "--seed",
            "abc",
            "--reference-cmd",
            "cat",
            "--candidate-cmd",
            "cat",
        ])
        .expect_err("invalid");
        assert!(error.to_string().contains("--seed"), "{error}");
    }

    #[test]
    fn replay_subcommand_parses() {
        assert_eq!(
            parse(["replay", "failure.sql"]),
            Ok(Invocation::Replay(ReplayCli {
                file: PathBuf::from("failure.sql")
            }))
        );
    }

    #[test]
    fn replay_requires_a_file() {
        let error = parse(["replay"]).expect_err("invalid");
        assert!(error.to_string().contains("FILE"), "{error}");
    }
}
