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
use crate::runner::{DifferentialConfig, RunnerConfig};

/// Which kind of run was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Compare against expected files.
    Regression,
    /// Write normalized output into the expected directory.
    Capture,
    /// Compare two server commands against each other.
    Differential,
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
}

/// What the binary should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// Print usage and exit successfully.
    Help,
    /// Execute a run.
    Run(Cli),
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

    Command templates are run through `sh -c` with the SQL file on stdin.

OPTIONS:
    --corpus DIR          Directory containing *.sql test files (required)
    --expected DIR        Directory containing expected *.out files
    --actual DIR          Directory for actual *.out files [default: results next to corpus]
    --command 'CMD'       Command run once per test (regression and capture)
    --jobs N              Number of parallel jobs [default: 1]
    --timeout SECS        Per-test timeout in seconds [default: none]
    --output-limit BYTES  Maximum captured output per test [default: 67108864]
    --capture             Write normalized outputs into --expected instead of comparing
    --diff-command 'CMD'  First server command for differential mode
    --diff-command2 'CMD' Second server command for differential mode
    -h, --help            Print this help
"
}

/// Parse arguments, excluding the program name.
pub fn parse<I, S>(args: I) -> Result<Invocation, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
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

    let mut args = args.into_iter().map(Into::into);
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
            other => {
                return Err(CliError::new(format!(
                    "unknown argument: {other}\n\n{}",
                    usage()
                )));
            }
        }
    }

    let corpus = corpus.ok_or_else(|| CliError::new("--corpus is required"))?;
    if corpus.as_os_str().is_empty() {
        return Err(CliError::new("--corpus must not be empty"));
    }
    if jobs == 0 {
        return Err(CliError::new("--jobs must be at least 1"));
    }
    if output_limit == 0 {
        return Err(CliError::new("--output-limit must be at least 1"));
    }

    let has_diff1 = diff_command.is_some();
    let has_diff2 = diff_command2.is_some();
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

    let actual = if mode == Mode::Capture {
        actual
    } else {
        Some(actual.unwrap_or_else(|| default_actual(&corpus)))
    };

    Ok(Invocation::Run(Cli {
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
    }))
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
            Invocation::Run(cli) => Ok(cli),
            Invocation::Help => Err(CliError::new("unexpected help")),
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
}
