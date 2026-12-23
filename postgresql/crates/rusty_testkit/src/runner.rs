//! Test discovery and execution.
//!
//! A corpus is a directory tree of `*.sql` files. Regression mode pairs each
//! file with a `*.out` file under the expected directory, runs the configured
//! command with the SQL on stdin, normalizes the output and diffs it against
//! the normalized expected file. Capture mode writes normalized outputs into
//! the expected directory instead. Differential mode runs the same corpus
//! against two server commands and diffs their normalized outputs directly,
//! with no golden files involved.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::command::{CommandSpec, RunConfig, RunOutcome, RunStatus, run};
use crate::diff::{DEFAULT_CONTEXT, unified_diff};
use crate::normalize::Normalizer;

/// Configuration for regression and capture runs.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// Directory tree containing `*.sql` tests.
    pub corpus: PathBuf,
    /// Directory tree containing expected `*.out` files.
    pub expected: Option<PathBuf>,
    /// Directory where actual `*.out` files are written.
    pub actual: Option<PathBuf>,
    /// Command executed once per test with the SQL file on stdin.
    pub command: CommandSpec,
    /// Number of tests to run concurrently.
    pub jobs: usize,
    /// Optional per-test timeout.
    pub timeout: Option<Duration>,
    /// Maximum captured output bytes per test.
    pub output_limit: usize,
}

/// Configuration for differential-oracle runs.
#[derive(Debug, Clone)]
pub struct DifferentialConfig {
    /// Directory tree containing `*.sql` tests.
    pub corpus: PathBuf,
    /// Command for the first server (typically ours).
    pub command1: CommandSpec,
    /// Command for the second server (typically stock PostgreSQL).
    pub command2: CommandSpec,
    /// Optional directory for the two normalized outputs.
    pub actual: Option<PathBuf>,
    /// Number of tests to run concurrently.
    pub jobs: usize,
    /// Optional per-test timeout.
    pub timeout: Option<Duration>,
    /// Maximum captured output bytes per test.
    pub output_limit: usize,
}

/// Outcome of one test file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestStatus {
    /// Output matched (or was captured successfully).
    Pass,
    /// Output differed, the command failed, or setup was invalid.
    Fail,
    /// The command exceeded its timeout.
    Timeout,
}

impl TestStatus {
    /// Uppercase label used in reports.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Timeout => "TIMEOUT",
        }
    }
}

/// Result of one test file.
#[derive(Debug, Clone)]
pub struct TestResult {
    /// Test name: the corpus-relative path without its extension.
    pub name: String,
    /// Outcome.
    pub status: TestStatus,
    /// Diff or error message shown for non-passing tests.
    pub detail: String,
    /// Wall-clock time spent on this test.
    pub duration: Duration,
}

impl TestResult {
    /// Build a passing result.
    pub fn pass(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: TestStatus::Pass,
            detail: String::new(),
            duration: Duration::ZERO,
        }
    }

    /// Build a failing result with a detail message.
    pub fn fail(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: TestStatus::Fail,
            detail: detail.into(),
            duration: Duration::ZERO,
        }
    }

    /// Build a timed-out result.
    pub fn timeout(name: impl Into<String>, timeout: Option<Duration>) -> Self {
        let name = name.into();
        let detail = match timeout {
            Some(timeout) => format!("timed out after {:.3}s", timeout.as_secs_f64()),
            None => "timed out".to_string(),
        };
        Self {
            name,
            status: TestStatus::Timeout,
            detail,
            duration: Duration::ZERO,
        }
    }
}

/// Aggregate counts for a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Number of tests.
    pub total: usize,
    /// Tests that passed.
    pub passed: usize,
    /// Tests that failed.
    pub failed: usize,
    /// Tests that timed out.
    pub timed_out: usize,
}

impl Summary {
    /// Count a list of results.
    pub fn from_results(results: &[TestResult]) -> Self {
        let mut summary = Self {
            total: results.len(),
            ..Self::default()
        };
        for result in results {
            match result.status {
                TestStatus::Pass => summary.passed += 1,
                TestStatus::Fail => summary.failed += 1,
                TestStatus::Timeout => summary.timed_out += 1,
            }
        }
        summary
    }

    /// True when nothing failed and nothing timed out.
    pub fn success(&self) -> bool {
        self.failed == 0 && self.timed_out == 0
    }
}

/// Results and summary of a complete run.
#[derive(Debug, Clone)]
pub struct Report {
    /// One result per discovered test, in discovery order.
    pub results: Vec<TestResult>,
    /// Aggregate counts.
    pub summary: Summary,
}

impl Report {
    /// Build a report from per-test results.
    pub fn new(results: Vec<TestResult>) -> Self {
        let summary = Summary::from_results(&results);
        Self { results, summary }
    }

    /// True when every test passed.
    pub fn success(&self) -> bool {
        self.summary.success()
    }

    /// Render the report as text (one status line per test plus a summary).
    pub fn render(&self) -> String {
        let mut out = String::new();
        for result in &self.results {
            out.push_str(result.status.label());
            out.push(' ');
            out.push_str(&result.name);
            out.push('\n');
            if result.status != TestStatus::Pass && !result.detail.is_empty() {
                for line in result.detail.lines() {
                    out.push_str("    ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        out.push_str(&format!(
            "# {} tests, {} passed, {} failed, {} timed out\n",
            self.summary.total, self.summary.passed, self.summary.failed, self.summary.timed_out
        ));
        out
    }

    /// Print the report to stdout.
    pub fn print(&self) {
        print!("{}", self.render());
    }
}

/// Discover every `*.sql` file under `corpus`, as corpus-relative paths.
///
/// Results are sorted, so a run is deterministic regardless of directory
/// iteration order.
pub fn discover_sql(corpus: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    discover_inner(corpus, Path::new(""), &mut found)?;
    found.sort();
    Ok(found)
}

fn discover_inner(root: &Path, relative: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    let directory = root.join(relative);
    let mut entries: Vec<_> = fs::read_dir(&directory)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_type = entry.file_type()?;
        let child = relative.join(entry.file_name());
        if file_type.is_dir() {
            discover_inner(root, &child, found)?;
        } else if file_type.is_file() && entry.path().extension().is_some_and(|ext| ext == "sql") {
            found.push(child);
        }
    }
    Ok(())
}

/// Run a regression corpus against expected files.
///
/// Fails with [`io::ErrorKind::InvalidInput`] when `expected` is not set.
pub fn run_regression(config: &RunnerConfig) -> io::Result<Report> {
    let expected = config.expected.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "regression mode requires an expected directory",
        )
    })?;
    let tests = discover_sql(&config.corpus)?;
    let normalizer = config.normalizer();
    let results = parallel_map(&tests, config.jobs, |relative| {
        let started = Instant::now();
        let mut result = regression_one(relative, config, expected, &normalizer);
        result.duration = started.elapsed();
        result
    });
    Ok(Report::new(results))
}

fn regression_one(
    relative: &Path,
    config: &RunnerConfig,
    expected_dir: &Path,
    normalizer: &Normalizer,
) -> TestResult {
    let name = display_name(relative);
    let sql_path = config.corpus.join(relative);
    let expected_path = expected_dir.join(relative).with_extension("out");
    let outcome = match run_spec(&config.command, &sql_path, config) {
        Ok(outcome) => outcome,
        Err(detail) => return TestResult::fail(name, detail),
    };
    let actual = normalizer.normalize(&outcome.output);
    if let Some(actual_dir) = &config.actual {
        let actual_path = actual_dir.join(relative).with_extension("out");
        if let Err(error) = write_output(&actual_path, &actual) {
            return TestResult::fail(
                name,
                format!("failed to write {}: {error}", actual_path.display()),
            );
        }
    }
    if outcome.status == RunStatus::TimedOut {
        return TestResult::timeout(name, config.timeout);
    }
    let expected_raw = match fs::read_to_string(&expected_path) {
        Ok(text) => text,
        Err(error) => {
            return TestResult::fail(
                name,
                format!("cannot read {}: {error}", expected_path.display()),
            );
        }
    };
    let expected = normalizer.normalize(&expected_raw);
    if actual != expected {
        return TestResult::fail(
            name,
            unified_diff(
                &format!("expected/{}", relative.with_extension("out").display()),
                &format!("actual/{}", relative.with_extension("out").display()),
                &expected,
                &actual,
                DEFAULT_CONTEXT,
            ),
        );
    }
    if !outcome.succeeded() {
        return TestResult::fail(
            name,
            format!("command exited with status {:?}", outcome.exit_code),
        );
    }
    TestResult::pass(name)
}

/// Run a corpus and write normalized outputs into the expected directory.
///
/// Fails with [`io::ErrorKind::InvalidInput`] when `expected` is not set.
pub fn capture(config: &RunnerConfig) -> io::Result<Report> {
    let expected = config.expected.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "capture mode requires an expected directory",
        )
    })?;
    let tests = discover_sql(&config.corpus)?;
    let normalizer = config.normalizer();
    let results = parallel_map(&tests, config.jobs, |relative| {
        let started = Instant::now();
        let mut result = capture_one(relative, config, expected, &normalizer);
        result.duration = started.elapsed();
        result
    });
    Ok(Report::new(results))
}

fn capture_one(
    relative: &Path,
    config: &RunnerConfig,
    expected_dir: &Path,
    normalizer: &Normalizer,
) -> TestResult {
    let name = display_name(relative);
    let sql_path = config.corpus.join(relative);
    let outcome = match run_spec(&config.command, &sql_path, config) {
        Ok(outcome) => outcome,
        Err(detail) => return TestResult::fail(name, detail),
    };
    if outcome.status == RunStatus::TimedOut {
        return TestResult::timeout(name, config.timeout);
    }
    let normalized = normalizer.normalize(&outcome.output);
    let expected_path = expected_dir.join(relative).with_extension("out");
    if let Err(error) = write_output(&expected_path, &normalized) {
        return TestResult::fail(
            name,
            format!("failed to write {}: {error}", expected_path.display()),
        );
    }
    if outcome.succeeded() {
        TestResult::pass(name)
    } else {
        TestResult::fail(
            name,
            format!("command exited with status {:?}", outcome.exit_code),
        )
    }
}

/// Run the same corpus against two commands and diff their outputs.
pub fn run_differential(config: &DifferentialConfig) -> io::Result<Report> {
    let tests = discover_sql(&config.corpus)?;
    let normalizer = differential_normalizer(config);
    let results = parallel_map(&tests, config.jobs, |relative| {
        let started = Instant::now();
        let mut result = differential_one(relative, config, &normalizer);
        result.duration = started.elapsed();
        result
    });
    Ok(Report::new(results))
}

fn differential_one(
    relative: &Path,
    config: &DifferentialConfig,
    normalizer: &Normalizer,
) -> TestResult {
    let name = display_name(relative);
    let sql_path = config.corpus.join(relative);
    let first = match run_spec(&config.command1, &sql_path, config) {
        Ok(outcome) => outcome,
        Err(detail) => return TestResult::fail(name, format!("server1: {detail}")),
    };
    let second = match run_spec(&config.command2, &sql_path, config) {
        Ok(outcome) => outcome,
        Err(detail) => return TestResult::fail(name, format!("server2: {detail}")),
    };
    let first_output = normalizer.normalize(&first.output);
    let second_output = normalizer.normalize(&second.output);
    if let Some(actual_dir) = &config.actual {
        for (suffix, contents) in [("out", &first_output), ("2.out", &second_output)] {
            let path = actual_dir.join(relative).with_extension(suffix);
            if let Err(error) = write_output(&path, contents) {
                return TestResult::fail(
                    name,
                    format!("failed to write {}: {error}", path.display()),
                );
            }
        }
    }
    if first.status == RunStatus::TimedOut || second.status == RunStatus::TimedOut {
        return TestResult::timeout(name, config.timeout);
    }
    if first_output != second_output {
        return TestResult::fail(
            name,
            unified_diff(
                "server1",
                "server2",
                &first_output,
                &second_output,
                DEFAULT_CONTEXT,
            ),
        );
    }
    TestResult::pass(name)
}

fn run_spec(
    command: &CommandSpec,
    sql_path: &Path,
    config: &impl ExecLimits,
) -> Result<RunOutcome, String> {
    let run_config = RunConfig {
        timeout: config.limits_timeout(),
        output_limit: config.limits_output(),
    };
    run(command, sql_path, &run_config)
        .map_err(|error| format!("failed to execute command: {error}"))
}

trait ExecLimits {
    fn limits_timeout(&self) -> Option<Duration>;
    fn limits_output(&self) -> usize;
}

impl ExecLimits for RunnerConfig {
    fn limits_timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn limits_output(&self) -> usize {
        self.output_limit
    }
}

impl ExecLimits for DifferentialConfig {
    fn limits_timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn limits_output(&self) -> usize {
        self.output_limit
    }
}

impl RunnerConfig {
    fn normalizer(&self) -> Normalizer {
        let mut normalizer = Normalizer::new();
        add_path(&mut normalizer, &self.corpus, "<CORPUS>");
        if let Some(expected) = &self.expected {
            add_path(&mut normalizer, expected, "<EXPECTED>");
        }
        if let Some(actual) = &self.actual {
            add_path(&mut normalizer, actual, "<ACTUAL>");
        }
        normalizer
    }
}

fn differential_normalizer(config: &DifferentialConfig) -> Normalizer {
    let mut normalizer = Normalizer::new();
    add_path(&mut normalizer, &config.corpus, "<CORPUS>");
    if let Some(actual) = &config.actual {
        add_path(&mut normalizer, actual, "<ACTUAL>");
    }
    normalizer
}

pub(crate) fn add_path(normalizer: &mut Normalizer, path: &Path, placeholder: &str) {
    normalizer.add_path(path.to_string_lossy(), placeholder);
    if let Ok(canonical) = fs::canonicalize(path) {
        normalizer.add_path(canonical.to_string_lossy(), placeholder);
    }
}

fn display_name(relative: &Path) -> String {
    relative
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn write_output(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)
}

pub(crate) fn parallel_map<I, F, T>(items: &[I], jobs: usize, f: F) -> Vec<T>
where
    I: Sync,
    F: Fn(&I) -> T + Sync,
    T: Send,
{
    if items.is_empty() {
        return Vec::new();
    }
    let jobs = jobs.clamp(1, items.len());
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..jobs {
            let tx = tx.clone();
            let next = &next;
            let f = &f;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= items.len() {
                        break;
                    }
                    if tx.send((index, f(&items[index]))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let mut results: Vec<Option<T>> = (0..items.len()).map(|_| None).collect();
        for (index, result) in rx {
            results[index] = Some(result);
        }
        results
            .into_iter()
            .map(|result| result.expect("every worker result is collected"))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn summary_counts_statuses() {
        let results = vec![
            TestResult::pass("a"),
            TestResult::fail("b", "nope"),
            TestResult::timeout("c", Some(Duration::from_secs(1))),
        ];
        let summary = Summary::from_results(&results);
        assert_eq!(
            summary,
            Summary {
                total: 3,
                passed: 1,
                failed: 1,
                timed_out: 1
            }
        );
        assert!(!summary.success());
    }

    #[test]
    fn report_renders_status_lines_and_summary() {
        let report = Report::new(vec![
            TestResult::pass("ok"),
            TestResult::fail("bad", "detail"),
        ]);
        let text = report.render();
        assert!(text.contains("PASS ok\n"));
        assert!(text.contains("FAIL bad\n    detail\n"));
        assert!(text.contains("# 2 tests, 1 passed, 1 failed, 0 timed out\n"));
    }

    #[test]
    fn discovery_is_recursive_and_sorted() {
        let dir = temp_dir("discover");
        fs::create_dir_all(dir.join("sub")).expect("mkdir");
        fs::write(dir.join("b.sql"), "").expect("write");
        fs::write(dir.join("a.sql"), "").expect("write");
        fs::write(dir.join("sub/c.sql"), "").expect("write");
        fs::write(dir.join("ignored.out"), "").expect("write");
        let found = discover_sql(&dir).expect("discover");
        assert_eq!(
            found,
            vec![
                PathBuf::from("a.sql"),
                PathBuf::from("b.sql"),
                PathBuf::from("sub/c.sql")
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_map_preserves_input_order() {
        let items = vec![
            PathBuf::from("a"),
            PathBuf::from("b"),
            PathBuf::from("c"),
            PathBuf::from("d"),
        ];
        let results = parallel_map(&items, 3, |path| path.to_string_lossy().to_uppercase());
        assert_eq!(results, vec!["A", "B", "C", "D"]);
    }

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty_testkit_runner_{label}_{}_{unique}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }
}
