//! Structured reporting for regression and isolation runs.
//!
//! A [`RunReport`] is built from per-test entries (status, duration, first
//! differing line, failure cause) and can be rendered as plain text, JSON or a
//! Markdown dashboard. The JSON form is also the input of
//! [`BaselineDelta`], which highlights regressions and improvements against a
//! previous run.
//!
//! The JSON schema is stable and versioned:
//!
//! ```json
//! {
//!   "schema": "rusty_testkit.report.v1",
//!   "mode": "schedule",
//!   "command": "psql \"$@\"",
//!   "summary": {
//!     "total": 1,
//!     "passed": 0,
//!     "failed": 1,
//!     "timed_out": 0,
//!     "pass_rate": 0.0,
//!     "total_duration_ms": 12
//!   },
//!   "causes": [
//!     { "cause": "ERROR: syntax error", "count": 1, "tests": ["boolean"] }
//!   ],
//!   "tests": [
//!     {
//!       "name": "boolean",
//!       "status": "FAIL",
//!       "duration_ms": 12,
//!       "first_diff": "+ERROR: syntax error",
//!       "cause": "ERROR: syntax error"
//!     }
//!   ]
//! }
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::isolation_runner::IsolationReport;
use crate::runner::{Report as RunnerReport, TestStatus};

/// JSON schema identifier written by this module.
pub const SCHEMA: &str = "rusty_testkit.report.v1";

/// Output format for a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFormat {
    /// Human-readable plain text.
    Text,
    /// Versioned JSON document.
    Json,
    /// Markdown dashboard.
    Markdown,
}

impl ReportFormat {
    /// Parse a format name (`text`, `json`, `markdown`/`md`).
    pub fn parse(value: &str) -> Result<Self, ReportError> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            "markdown" | "md" => Ok(Self::Markdown),
            other => Err(ReportError::new(format!(
                "unknown report format: {other} (expected text, json or markdown)"
            ))),
        }
    }

    /// Canonical name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Markdown => "markdown",
        }
    }
}

impl fmt::Display for ReportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Status of one reported test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryStatus {
    /// The test passed.
    Pass,
    /// The test failed.
    Fail,
    /// The test exceeded its timeout.
    Timeout,
}

impl EntryStatus {
    /// Upper-case label used in reports.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Timeout => "TIMEOUT",
        }
    }

    /// Whether this status counts as a success.
    pub fn is_pass(self) -> bool {
        self == Self::Pass
    }
}

/// One test in a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportEntry {
    /// Test name.
    pub name: String,
    /// Outcome.
    pub status: EntryStatus,
    /// Wall-clock duration.
    pub duration: Duration,
    /// First line of the diff, when one could be extracted.
    pub first_diff: Option<String>,
    /// Failure bucket, `None` for passing tests.
    pub cause: Option<String>,
}

impl ReportEntry {
    /// Build an entry from a status, duration and failure detail.
    pub fn new(
        name: impl Into<String>,
        status: EntryStatus,
        duration: Duration,
        detail: &str,
    ) -> Self {
        Self {
            name: name.into(),
            status,
            duration,
            first_diff: first_differing_line(detail),
            cause: classify_failure(status, detail),
        }
    }
}

/// Extract the first differing line from a unified diff.
///
/// `---`, `+++` and `@@` headers are skipped; the returned line keeps its
/// leading `+`/`-` marker.
pub fn first_differing_line(detail: &str) -> Option<String> {
    for line in detail.lines() {
        let line = line.trim_end();
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            continue;
        }
        if line.starts_with('+') || line.starts_with('-') {
            return Some(line.to_string());
        }
    }
    None
}

/// Classify a failure into a cause bucket.
///
/// Buckets are, in order of preference: `timeout`, `missing golden`,
/// `SQLSTATE <code>`, `ERROR: <normalized prefix>` and `diff`.
pub fn classify_failure(status: EntryStatus, detail: &str) -> Option<String> {
    if status.is_pass() {
        return None;
    }
    if status == EntryStatus::Timeout {
        return Some("timeout".to_string());
    }
    if let Some(error) = detail.lines().find_map(error_line) {
        if let Some(code) = sqlstate(error) {
            return Some(format!("SQLSTATE {code}"));
        }
        return Some(format!("ERROR: {}", error_prefix(error)));
    }
    let lowered = detail.to_ascii_lowercase();
    if lowered.contains("cannot read") || lowered.contains("missing expected") {
        return Some("missing golden".to_string());
    }
    if first_differing_line(detail).is_some() {
        return Some("diff".to_string());
    }
    Some("unknown".to_string())
}

fn error_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let trimmed = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed)
        .trim_start();
    if trimmed.starts_with("ERROR:")
        || trimmed.starts_with("FATAL:")
        || trimmed.starts_with("PANIC:")
    {
        Some(trimmed)
    } else {
        None
    }
}

fn sqlstate(error: &str) -> Option<String> {
    let bytes = error.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] != b'(' {
            continue;
        }
        let code = error.get(index + 1..index + 6)?;
        if code.len() == 5
            && code.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && bytes.get(index + 6) == Some(&b')')
        {
            return Some(code.to_string());
        }
    }
    None
}

fn error_prefix(error: &str) -> String {
    let message = error
        .split_once(':')
        .map(|(_, rest)| rest.trim())
        .unwrap_or(error)
        .trim();
    let lowered = message.to_ascii_lowercase();
    if lowered.starts_with("syntax error") {
        "syntax error".to_string()
    } else if lowered.starts_with("relation ") && lowered.contains("does not exist") {
        "relation does not exist".to_string()
    } else if lowered.starts_with("column ") && lowered.contains("does not exist") {
        "column does not exist".to_string()
    } else if lowered.starts_with("function ") && lowered.contains("does not exist") {
        "function does not exist".to_string()
    } else if lowered.contains("is not supported") {
        "unsupported feature".to_string()
    } else if lowered.starts_with("unrecognized configuration parameter") {
        "unknown GUC".to_string()
    } else if lowered.starts_with("current transaction is aborted") {
        "aborted transaction".to_string()
    } else if lowered.starts_with("operator does not exist") {
        "operator does not exist".to_string()
    } else if lowered.starts_with("invalid input syntax") {
        "invalid input syntax".to_string()
    } else {
        let words: Vec<&str> = message.split_whitespace().take(4).collect();
        words.join(" ")
    }
}

/// Aggregate counts and timing for a report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReportSummary {
    /// Number of tests.
    pub total: usize,
    /// Tests that passed.
    pub passed: usize,
    /// Tests that failed.
    pub failed: usize,
    /// Tests that timed out.
    pub timed_out: usize,
    /// Pass rate as a percentage (0.0 to 100.0).
    pub pass_rate: f64,
    /// Sum of per-test durations.
    pub total_duration: Duration,
}

impl ReportSummary {
    /// Compute a summary from entries.
    pub fn from_entries(entries: &[ReportEntry]) -> Self {
        let total = entries.len();
        let passed = entries
            .iter()
            .filter(|entry| entry.status.is_pass())
            .count();
        let timed_out = entries
            .iter()
            .filter(|entry| entry.status == EntryStatus::Timeout)
            .count();
        let failed = total - passed - timed_out;
        let pass_rate = if total == 0 {
            0.0
        } else {
            passed as f64 / total as f64 * 100.0
        };
        let total_duration = entries.iter().map(|entry| entry.duration).sum();
        Self {
            total,
            passed,
            failed,
            timed_out,
            pass_rate,
            total_duration,
        }
    }

    /// Number of non-passing tests (failed plus timed out).
    pub fn failing(&self) -> usize {
        self.failed + self.timed_out
    }
}

/// One cause bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CauseGroup {
    /// Cause label.
    pub cause: String,
    /// Number of affected tests.
    pub count: usize,
    /// Affected test names.
    pub tests: Vec<String>,
}

/// A complete report for one run.
#[derive(Debug, Clone)]
pub struct RunReport {
    /// Mode that produced the results (`schedule`, `isolation`, ...).
    pub mode: String,
    /// Command template used for the run.
    pub command: String,
    /// Per-test entries.
    pub entries: Vec<ReportEntry>,
    /// Aggregate counts.
    pub summary: ReportSummary,
}

impl RunReport {
    /// Build a report and compute its summary.
    pub fn new(
        mode: impl Into<String>,
        command: impl Into<String>,
        entries: Vec<ReportEntry>,
    ) -> Self {
        let summary = ReportSummary::from_entries(&entries);
        Self {
            mode: mode.into(),
            command: command.into(),
            entries,
            summary,
        }
    }

    /// Build a report from a per-file or schedule [`RunnerReport`](crate::runner::Report).
    pub fn from_runner(mode: &str, command: &str, report: &RunnerReport) -> Self {
        let entries = report
            .results
            .iter()
            .map(|result| {
                let status = match result.status {
                    TestStatus::Pass => EntryStatus::Pass,
                    TestStatus::Fail => EntryStatus::Fail,
                    TestStatus::Timeout => EntryStatus::Timeout,
                };
                ReportEntry::new(&result.name, status, result.duration, &result.detail)
            })
            .collect();
        Self::new(mode, command, entries)
    }

    /// Build a report from an [`IsolationReport`].
    pub fn from_isolation(command: &str, report: &IsolationReport) -> Self {
        let entries = report
            .results
            .iter()
            .map(|result| {
                let status = if result.timed_out {
                    EntryStatus::Timeout
                } else if result.passed {
                    EntryStatus::Pass
                } else {
                    EntryStatus::Fail
                };
                ReportEntry::new(&result.name, status, result.duration, &result.detail)
            })
            .collect();
        Self::new("isolation", command, entries)
    }

    /// Group non-passing entries by cause, most frequent first.
    pub fn cause_groups(&self) -> Vec<CauseGroup> {
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entry in &self.entries {
            if let Some(cause) = &entry.cause {
                groups
                    .entry(cause.clone())
                    .or_default()
                    .push(entry.name.clone());
            }
        }
        let mut groups: Vec<CauseGroup> = groups
            .into_iter()
            .map(|(cause, tests)| CauseGroup {
                cause,
                count: tests.len(),
                tests,
            })
            .collect();
        groups.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.cause.cmp(&b.cause)));
        groups
    }

    /// Render in `format`.
    pub fn render(&self, format: ReportFormat) -> String {
        match format {
            ReportFormat::Text => self.to_text(),
            ReportFormat::Json => self.to_json(),
            ReportFormat::Markdown => self.to_markdown(),
        }
    }

    /// Render the plain-text report.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "rusty_testkit report ({})", self.mode);
        let _ = writeln!(out, "command: {}", self.command);
        let _ = writeln!(
            out,
            "tests: {}, passed: {}, failed: {}, timed out: {}, pass rate: {:.1}%",
            self.summary.total,
            self.summary.passed,
            self.summary.failed,
            self.summary.timed_out,
            self.summary.pass_rate
        );
        let _ = writeln!(
            out,
            "total time: {}",
            format_duration(self.summary.total_duration)
        );
        out.push('\n');
        for entry in &self.entries {
            let _ = write!(
                out,
                "{} {} ({})",
                entry.status.label(),
                entry.name,
                format_duration(entry.duration)
            );
            if let Some(cause) = &entry.cause {
                let _ = write!(out, " [{cause}]");
            }
            out.push('\n');
            if let Some(diff) = &entry.first_diff {
                let _ = writeln!(out, "  {diff}");
            }
        }
        let groups = self.cause_groups();
        if !groups.is_empty() {
            out.push_str("\nfailure causes:\n");
            for group in groups {
                let _ = writeln!(out, "  {}  {}", group.count, group.cause);
                let _ = writeln!(out, "     {}", group.tests.join(", "));
            }
        }
        let _ = writeln!(
            out,
            "\nsummary: {} tests, {} passed ({:.1}%), {} failed, {} timed out, {}",
            self.summary.total,
            self.summary.passed,
            self.summary.pass_rate,
            self.summary.failed,
            self.summary.timed_out,
            format_duration(self.summary.total_duration)
        );
        out
    }

    /// Render the versioned JSON document.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        let _ = writeln!(out, "  \"schema\": {},", json_string(SCHEMA));
        let _ = writeln!(out, "  \"mode\": {},", json_string(&self.mode));
        let _ = writeln!(out, "  \"command\": {},", json_string(&self.command));
        out.push_str("  \"summary\": {\n");
        let _ = writeln!(out, "    \"total\": {},", self.summary.total);
        let _ = writeln!(out, "    \"passed\": {},", self.summary.passed);
        let _ = writeln!(out, "    \"failed\": {},", self.summary.failed);
        let _ = writeln!(out, "    \"timed_out\": {},", self.summary.timed_out);
        let _ = writeln!(out, "    \"pass_rate\": {:.4},", self.summary.pass_rate);
        let _ = writeln!(
            out,
            "    \"total_duration_ms\": {}",
            self.summary.total_duration.as_millis()
        );
        out.push_str("  },\n");
        out.push_str("  \"causes\": [");
        let groups = self.cause_groups();
        if groups.is_empty() {
            out.push_str("],\n");
        } else {
            out.push('\n');
            for (index, group) in groups.iter().enumerate() {
                let comma = if index + 1 == groups.len() { "" } else { "," };
                let tests: Vec<String> = group.tests.iter().map(|test| json_string(test)).collect();
                let _ = writeln!(
                    out,
                    "    {{ \"cause\": {}, \"count\": {}, \"tests\": [{}] }}{comma}",
                    json_string(&group.cause),
                    group.count,
                    tests.join(", ")
                );
            }
            out.push_str("  ],\n");
        }
        out.push_str("  \"tests\": [");
        if self.entries.is_empty() {
            out.push_str("]\n");
        } else {
            out.push('\n');
            for (index, entry) in self.entries.iter().enumerate() {
                let comma = if index + 1 == self.entries.len() {
                    ""
                } else {
                    ","
                };
                let first_diff = match &entry.first_diff {
                    Some(diff) => json_string(diff),
                    None => "null".to_string(),
                };
                let cause = match &entry.cause {
                    Some(cause) => json_string(cause),
                    None => "null".to_string(),
                };
                let _ = writeln!(
                    out,
                    "    {{ \"name\": {}, \"status\": {}, \"duration_ms\": {}, \"first_diff\": {first_diff}, \"cause\": {cause} }}{comma}",
                    json_string(&entry.name),
                    json_string(entry.status.label()),
                    entry.duration.as_millis()
                );
            }
            out.push_str("  ]\n");
        }
        out.push_str("}\n");
        out
    }

    /// Render the Markdown dashboard.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# rusty_testkit regression dashboard\n\n");
        let _ = writeln!(out, "**Mode:** `{}`  ", self.mode);
        let _ = writeln!(out, "**Command:** `{}`  ", self.command);
        out.push('\n');
        out.push_str("```\n");
        out.push_str(&pass_rate_bar(self.summary.pass_rate));
        out.push('\n');
        out.push_str("```\n\n");
        out.push_str("| metric | value |\n| --- | --- |\n");
        let _ = writeln!(out, "| tests | {} |", self.summary.total);
        let _ = writeln!(out, "| passed | {} |", self.summary.passed);
        let _ = writeln!(out, "| failed | {} |", self.summary.failed);
        let _ = writeln!(out, "| timed out | {} |", self.summary.timed_out);
        let _ = writeln!(out, "| pass rate | {:.1}% |", self.summary.pass_rate);
        let _ = writeln!(
            out,
            "| total time | {} |",
            format_duration(self.summary.total_duration)
        );
        out.push('\n');
        out.push_str("## Failure causes\n\n");
        let groups = self.cause_groups();
        if groups.is_empty() {
            out.push_str("_No failures._\n");
        } else {
            out.push_str("| cause | count | tests |\n| --- | --- | --- |\n");
            for group in groups {
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} |",
                    escape_cell(&group.cause),
                    group.count,
                    escape_cell(&group.tests.join(", "))
                );
            }
        }
        out.push('\n');
        out.push_str("## Per-file results\n\n");
        out.push_str("| test | status | duration | cause | first diff |\n");
        out.push_str("| --- | --- | --- | --- | --- |\n");
        for entry in &self.entries {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                escape_cell(&entry.name),
                entry.status.label(),
                format_duration(entry.duration),
                escape_cell(entry.cause.as_deref().unwrap_or("")),
                escape_cell(entry.first_diff.as_deref().unwrap_or(""))
            );
        }
        out
    }
}

/// A previous JSON report loaded for comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    /// Tests recorded in the baseline.
    pub tests: Vec<BaselineTest>,
}

/// One test of a [`Baseline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineTest {
    /// Test name.
    pub name: String,
    /// Recorded status.
    pub status: EntryStatus,
}

/// Read the `tests` array of a JSON report.
pub fn parse_baseline(text: &str) -> Result<Baseline, ReportError> {
    let root = parse_json(text)?;
    let tests = root
        .get("tests")
        .and_then(Json::as_array)
        .ok_or_else(|| ReportError::new("baseline JSON has no `tests` array"))?;
    let mut parsed = Vec::with_capacity(tests.len());
    for (index, test) in tests.iter().enumerate() {
        let name = test
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(|| ReportError::new(format!("test {index} has no string `name`")))?;
        let status = test
            .get("status")
            .and_then(Json::as_str)
            .ok_or_else(|| ReportError::new(format!("test {index} has no string `status`")))?;
        let status = match status {
            "PASS" => EntryStatus::Pass,
            "FAIL" => EntryStatus::Fail,
            "TIMEOUT" => EntryStatus::Timeout,
            other => {
                return Err(ReportError::new(format!(
                    "test {index} has unknown status: {other}"
                )));
            }
        };
        parsed.push(BaselineTest {
            name: name.to_string(),
            status,
        });
    }
    Ok(Baseline { tests: parsed })
}

/// Read a JSON report written by [`RunReport::to_json`].
pub fn parse_report(text: &str) -> Result<RunReport, ReportError> {
    let value = parse_json(text)?;
    report_from_json(&value)
}

pub(crate) fn report_from_json(value: &Json) -> Result<RunReport, ReportError> {
    let mode = value
        .get("mode")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let command = value
        .get("command")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let tests = value
        .get("tests")
        .and_then(Json::as_array)
        .ok_or_else(|| ReportError::new("report JSON has no `tests` array"))?;
    let mut entries = Vec::with_capacity(tests.len());
    for test in tests {
        let name = test
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(|| ReportError::new("test entry has no `name`"))?;
        let status = match test.get("status").and_then(Json::as_str) {
            Some("PASS") => EntryStatus::Pass,
            Some("FAIL") => EntryStatus::Fail,
            Some("TIMEOUT") => EntryStatus::Timeout,
            other => {
                return Err(ReportError::new(format!("unknown test status: {other:?}")));
            }
        };
        let duration =
            Duration::from_millis(test.get("duration_ms").and_then(Json::as_u64).unwrap_or(0));
        let first_diff = test
            .get("first_diff")
            .and_then(Json::as_str)
            .map(str::to_string);
        let cause = test.get("cause").and_then(Json::as_str).map(str::to_string);
        entries.push(ReportEntry {
            name: name.to_string(),
            status,
            duration,
            first_diff,
            cause,
        });
    }
    let mut report = RunReport::new(mode, command, entries);
    if let Some(millis) = value
        .get("summary")
        .and_then(|summary| summary.get("total_duration_ms"))
        .and_then(Json::as_u64)
    {
        report.summary.total_duration = Duration::from_millis(millis);
    }
    Ok(report)
}

/// Difference between the current report and a baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineDelta {
    /// Tests in the baseline.
    pub baseline_total: usize,
    /// Baseline passes.
    pub baseline_passed: usize,
    /// Tests in the current report.
    pub current_total: usize,
    /// Current passes.
    pub current_passed: usize,
    /// Tests that passed before and do not pass now.
    pub newly_failing: Vec<String>,
    /// Tests that did not pass before and pass now.
    pub newly_passing: Vec<String>,
    /// Tests that did not pass in either run.
    pub still_failing: Vec<String>,
    /// Tests that passed in both runs.
    pub still_passing: usize,
    /// Tests present only in the current report.
    pub added: Vec<String>,
    /// Tests present only in the baseline.
    pub removed: Vec<String>,
}

impl BaselineDelta {
    /// Compare `current` with `baseline`.
    pub fn compute(current: &RunReport, baseline: &Baseline) -> Self {
        let previous: BTreeMap<&str, EntryStatus> = baseline
            .tests
            .iter()
            .map(|test| (test.name.as_str(), test.status))
            .collect();
        let mut seen = Vec::new();
        let mut newly_failing = Vec::new();
        let mut newly_passing = Vec::new();
        let mut still_failing = Vec::new();
        let mut still_passing = 0usize;
        for entry in &current.entries {
            seen.push(entry.name.as_str());
            match previous.get(entry.name.as_str()).copied() {
                Some(old) if old.is_pass() && !entry.status.is_pass() => {
                    newly_failing.push(entry.name.clone());
                }
                Some(old) if !old.is_pass() && entry.status.is_pass() => {
                    newly_passing.push(entry.name.clone());
                }
                Some(old) if !old.is_pass() && !entry.status.is_pass() => {
                    still_failing.push(entry.name.clone());
                }
                Some(_) => still_passing += 1,
                None => {}
            }
        }
        let added = current
            .entries
            .iter()
            .filter(|entry| !previous.contains_key(entry.name.as_str()))
            .map(|entry| entry.name.clone())
            .collect();
        let removed = baseline
            .tests
            .iter()
            .filter(|test| !seen.contains(&test.name.as_str()))
            .map(|test| test.name.clone())
            .collect();
        Self {
            baseline_total: baseline.tests.len(),
            baseline_passed: baseline
                .tests
                .iter()
                .filter(|test| test.status.is_pass())
                .count(),
            current_total: current.entries.len(),
            current_passed: current.summary.passed,
            newly_failing,
            newly_passing,
            still_failing,
            still_passing,
            added,
            removed,
        }
    }

    /// Change in the number of passing tests (current minus baseline).
    pub fn passing_delta(&self) -> isize {
        self.current_passed as isize - self.baseline_passed as isize
    }

    /// Render a plain-text delta summary.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "baseline: {} tests, {} passed",
            self.baseline_total, self.baseline_passed
        );
        let _ = writeln!(
            out,
            "current:  {} tests, {} passed",
            self.current_total, self.current_passed
        );
        let _ = writeln!(out, "delta:    {:+} passed", self.passing_delta());
        let _ = writeln!(out, "newly failing ({}):", self.newly_failing.len());
        write_names(&mut out, &self.newly_failing);
        let _ = writeln!(out, "newly passing ({}):", self.newly_passing.len());
        write_names(&mut out, &self.newly_passing);
        let _ = writeln!(out, "still failing ({}):", self.still_failing.len());
        write_names(&mut out, &self.still_failing);
        let _ = writeln!(out, "new tests ({}):", self.added.len());
        write_names(&mut out, &self.added);
        let _ = writeln!(out, "removed tests ({}):", self.removed.len());
        write_names(&mut out, &self.removed);
        out
    }

    /// Render a Markdown delta summary.
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("## Baseline comparison\n\n");
        out.push_str("| metric | baseline | current | delta |\n");
        out.push_str("| --- | --- | --- | --- |\n");
        let _ = writeln!(
            out,
            "| tests | {} | {} | {:+} |",
            self.baseline_total,
            self.current_total,
            self.current_total as isize - self.baseline_total as isize
        );
        let _ = writeln!(
            out,
            "| passed | {} | {} | {:+} |",
            self.baseline_passed,
            self.current_passed,
            self.passing_delta()
        );
        let _ = writeln!(
            out,
            "| failing | {} | {} | {:+} |",
            self.baseline_total - self.baseline_passed,
            self.current_total - self.current_passed,
            (self.current_total - self.current_passed) as isize
                - (self.baseline_total - self.baseline_passed) as isize
        );
        out.push('\n');
        let _ = writeln!(out, "**Newly failing ({}):**", self.newly_failing.len());
        out.push_str(&markdown_names(&self.newly_failing));
        let _ = writeln!(out, "**Newly passing ({}):**", self.newly_passing.len());
        out.push_str(&markdown_names(&self.newly_passing));
        let _ = writeln!(out, "**Still failing ({}):**", self.still_failing.len());
        out.push_str(&markdown_names(&self.still_failing));
        out
    }
}

fn write_names(out: &mut String, names: &[String]) {
    if names.is_empty() {
        out.push_str("  -\n");
    } else {
        let _ = writeln!(out, "  {}", names.join(", "));
    }
}

fn markdown_names(names: &[String]) -> String {
    if names.is_empty() {
        "-\n\n".to_string()
    } else {
        format!("{}\n\n", escape_cell(&names.join(", ")))
    }
}

/// Render a textual pass-rate bar such as `[####....] 50.0%`.
pub fn pass_rate_bar(rate: f64) -> String {
    const WIDTH: usize = 40;
    let rate = rate.clamp(0.0, 100.0);
    let filled = ((rate / 100.0) * WIDTH as f64).round() as usize;
    let mut bar = String::from("[");
    for index in 0..WIDTH {
        bar.push(if index < filled { '#' } else { '.' });
    }
    bar.push(']');
    let _ = write!(bar, " {rate:.1}%");
    bar
}

/// Write a rendered report, creating parent directories.
pub fn write_report(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, contents)
}

fn format_duration(duration: Duration) -> String {
    if duration.as_secs() == 0 {
        format!("{}ms", duration.as_millis())
    } else {
        format!("{:.3}s", duration.as_secs_f64())
    }
}

fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

pub(crate) fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Error from report parsing or rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportError {
    /// Human-readable description.
    pub message: String,
}

impl ReportError {
    /// Create an error with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReportError {}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub(crate) fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(value) => Some(*value as u64),
            _ => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }
}

pub(crate) fn parse_json(text: &str) -> Result<Json, ReportError> {
    let mut parser = JsonParser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
    };
    let value = parser.value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(parser.error("trailing characters after JSON value"));
    }
    Ok(value)
}

struct JsonParser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl JsonParser<'_> {
    fn error(&self, message: impl Into<String>) -> ReportError {
        ReportError::new(format!("{} at byte {}", message.into(), self.pos))
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self) -> Result<Json, ReportError> {
        self.skip_ws();
        match self.bytes.get(self.pos).copied() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(byte) if byte == b'-' || byte.is_ascii_digit() => self.number(),
            Some(_) => Err(self.error("unexpected character")),
            None => Err(self.error("unexpected end of input")),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, ReportError> {
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(value)
        } else {
            Err(self.error(format!("expected `{word}`")))
        }
    }

    fn number(&mut self) -> Result<Json, ReportError> {
        let start = self.pos;
        while let Some(byte) = self.bytes.get(self.pos).copied() {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.text[start..self.pos]
            .parse::<f64>()
            .map(Json::Number)
            .map_err(|_| self.error("invalid number"))
    }

    fn string(&mut self) -> Result<String, ReportError> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(self.error("expected string"));
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.bytes.get(self.pos).copied() {
                None => return Err(self.error("unterminated string")),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    self.escape(&mut out)?;
                }
                Some(_) => {
                    let ch = self.text[self.pos..].chars().next().expect("in bounds");
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<(), ReportError> {
        let Some(byte) = self.bytes.get(self.pos).copied() else {
            return Err(self.error("unterminated escape"));
        };
        self.pos += 1;
        match byte {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{08}'),
            b'f' => out.push('\u{0c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let hex = self
                    .text
                    .get(self.pos..self.pos + 4)
                    .ok_or_else(|| self.error("short unicode escape"))?;
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|_| self.error("invalid unicode escape"))?;
                self.pos += 4;
                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            }
            _ => return Err(self.error("invalid escape")),
        }
        Ok(())
    }

    fn array(&mut self) -> Result<Json, ReportError> {
        self.pos += 1;
        let mut values = Vec::new();
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) == Some(&b']') {
                self.pos += 1;
                return Ok(Json::Array(values));
            }
            values.push(self.value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(values));
                }
                _ => return Err(self.error("expected `,` or `]`")),
            }
        }
    }

    fn object(&mut self) -> Result<Json, ReportError> {
        self.pos += 1;
        let mut fields = Vec::new();
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) == Some(&b'}') {
                self.pos += 1;
                return Ok(Json::Object(fields));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(self.error("expected `:`"));
            }
            self.pos += 1;
            let value = self.value()?;
            fields.push((key, value));
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(fields));
                }
                _ => return Err(self.error("expected `,` or `}`")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn entry(name: &str, status: EntryStatus, millis: u64, detail: &str) -> ReportEntry {
        ReportEntry::new(name, status, Duration::from_millis(millis), detail)
    }

    fn sample_report() -> RunReport {
        RunReport::new(
            "schedule",
            "cat",
            vec![
                entry("alpha", EntryStatus::Pass, 12, ""),
                entry(
                    "beta",
                    EntryStatus::Fail,
                    340,
                    "--- expected/beta.out\n+++ actual/beta.out\n@@ -1 +1 @@\n-old\n+ERROR: syntax error at or near \"FUNCTION\"\n",
                ),
                entry(
                    "gamma",
                    EntryStatus::Timeout,
                    30000,
                    "timed out after 30.000s",
                ),
            ],
        )
    }

    #[test]
    fn json_roundtrip_preserves_entries() {
        let report = sample_report();
        let json = report.to_json();
        let baseline = parse_baseline(&json).expect("parse");
        assert_eq!(baseline.tests.len(), 3);
        assert_eq!(baseline.tests[0].name, "alpha");
        assert_eq!(baseline.tests[0].status, EntryStatus::Pass);
        assert_eq!(baseline.tests[1].status, EntryStatus::Fail);
        assert_eq!(baseline.tests[2].status, EntryStatus::Timeout);
    }

    #[test]
    fn json_contains_schema_summary_and_causes() {
        let json = sample_report().to_json();
        assert!(
            json.contains("\"schema\": \"rusty_testkit.report.v1\""),
            "{json}"
        );
        assert!(json.contains("\"total\": 3"), "{json}");
        assert!(json.contains("\"pass_rate\": 33.3333"), "{json}");
        assert!(json.contains("\"cause\": \"timeout\""), "{json}");
        assert!(json.contains("\"first_diff\": \"-old\""), "{json}");
        assert!(
            json.contains("\"cause\": \"ERROR: syntax error\""),
            "{json}"
        );
    }

    #[test]
    fn markdown_dashboard_golden() {
        let report = RunReport::new(
            "schedule",
            "cat",
            vec![entry("alpha", EntryStatus::Pass, 12, "")],
        );
        let expected = "\
# rusty_testkit regression dashboard

**Mode:** `schedule`  
**Command:** `cat`  

```
[########################################] 100.0%
```

| metric | value |
| --- | --- |
| tests | 1 |
| passed | 1 |
| failed | 0 |
| timed out | 0 |
| pass rate | 100.0% |
| total time | 12ms |

## Failure causes

_No failures._

## Per-file results

| test | status | duration | cause | first diff |
| --- | --- | --- | --- | --- |
| alpha | PASS | 12ms |  |  |
";
        assert_eq!(report.to_markdown(), expected);
    }

    #[test]
    fn markdown_dashboard_sections() {
        let report = RunReport::new(
            "schedule",
            "cat",
            vec![
                entry("alpha", EntryStatus::Pass, 12, ""),
                entry(
                    "beta",
                    EntryStatus::Fail,
                    340,
                    "--- e\n+++ a\n@@ -1 +1 @@\n-x\n+y\n",
                ),
            ],
        );
        let markdown = report.to_markdown();
        assert!(
            markdown.starts_with("# rusty_testkit regression dashboard\n"),
            "{markdown}"
        );
        assert!(markdown.contains("**Mode:** `schedule`"), "{markdown}");
        assert!(
            markdown.contains("[####################....................] 50.0%"),
            "{markdown}"
        );
        assert!(markdown.contains("| tests | 2 |"), "{markdown}");
        assert!(
            markdown.contains("| beta | FAIL | 340ms | diff | -x |"),
            "{markdown}"
        );
        assert!(markdown.contains("| `diff` | 1 | beta |"), "{markdown}");
    }

    #[test]
    fn text_report_lists_statuses_and_summary() {
        let text = sample_report().to_text();
        assert!(text.contains("PASS alpha (12ms)"), "{text}");
        assert!(
            text.contains("FAIL beta (340ms) [ERROR: syntax error]"),
            "{text}"
        );
        assert!(text.contains("TIMEOUT gamma (30.000s) [timeout]"), "{text}");
        assert!(
            text.contains("summary: 3 tests, 1 passed (33.3%)"),
            "{text}"
        );
    }

    #[test]
    fn pass_rate_bar_has_fixed_width() {
        assert_eq!(
            pass_rate_bar(50.0),
            "[####################....................] 50.0%"
        );
        assert_eq!(
            pass_rate_bar(0.0),
            "[........................................] 0.0%"
        );
        assert_eq!(
            pass_rate_bar(100.0),
            "[########################################] 100.0%"
        );
        assert_eq!(
            pass_rate_bar(150.0),
            "[########################################] 100.0%"
        );
    }

    #[test]
    fn classifies_sqlstate_first() {
        let cause = classify_failure(
            EntryStatus::Fail,
            "ERROR:  relation \"foo\" does not exist (42P01)",
        );
        assert_eq!(cause.as_deref(), Some("SQLSTATE 42P01"));
    }

    #[test]
    fn classifies_error_prefixes() {
        assert_eq!(
            classify_failure(
                EntryStatus::Fail,
                "ERROR:  syntax error at or near \"FUNCTION\""
            ),
            Some("ERROR: syntax error".to_string())
        );
        assert_eq!(
            classify_failure(
                EntryStatus::Fail,
                "ERROR:  relation \"tenk1\" does not exist"
            ),
            Some("ERROR: relation does not exist".to_string())
        );
        assert_eq!(
            classify_failure(EntryStatus::Fail, "ERROR:  type point is not supported yet"),
            Some("ERROR: unsupported feature".to_string())
        );
        assert_eq!(
            classify_failure(
                EntryStatus::Fail,
                "ERROR:  unrecognized configuration parameter \"foo\""
            ),
            Some("ERROR: unknown GUC".to_string())
        );
    }

    #[test]
    fn classifies_timeout() {
        assert_eq!(
            classify_failure(EntryStatus::Timeout, "timed out after 30.000s"),
            Some("timeout".to_string())
        );
    }

    #[test]
    fn classifies_missing_golden() {
        assert_eq!(
            classify_failure(
                EntryStatus::Fail,
                "cannot read /expected/foo.out: No such file or directory"
            ),
            Some("missing golden".to_string())
        );
    }

    #[test]
    fn passing_entries_have_no_cause() {
        assert_eq!(classify_failure(EntryStatus::Pass, "anything"), None);
        let entry = entry("a", EntryStatus::Pass, 1, "");
        assert_eq!(entry.cause, None);
        assert_eq!(entry.first_diff, None);
    }

    #[test]
    fn first_differing_line_skips_headers() {
        let detail = "--- expected\n+++ actual\n@@ -1 +1 @@\n context\n-old\n+new\n";
        assert_eq!(first_differing_line(detail).as_deref(), Some("-old"));
        assert_eq!(first_differing_line("no diff here"), None);
    }

    #[test]
    fn baseline_delta_reports_changes() {
        let baseline = Baseline {
            tests: vec![
                BaselineTest {
                    name: "kept".into(),
                    status: EntryStatus::Pass,
                },
                BaselineTest {
                    name: "fixed".into(),
                    status: EntryStatus::Fail,
                },
                BaselineTest {
                    name: "worse".into(),
                    status: EntryStatus::Pass,
                },
                BaselineTest {
                    name: "same".into(),
                    status: EntryStatus::Fail,
                },
                BaselineTest {
                    name: "gone".into(),
                    status: EntryStatus::Pass,
                },
            ],
        };
        let current = RunReport::new(
            "schedule",
            "cat",
            vec![
                entry("kept", EntryStatus::Pass, 1, ""),
                entry("fixed", EntryStatus::Pass, 1, ""),
                entry("worse", EntryStatus::Fail, 1, "ERROR: boom"),
                entry("same", EntryStatus::Fail, 1, "ERROR: boom"),
                entry("new", EntryStatus::Timeout, 1, "timed out"),
            ],
        );
        let delta = BaselineDelta::compute(&current, &baseline);
        assert_eq!(delta.newly_failing, vec!["worse"]);
        assert_eq!(delta.newly_passing, vec!["fixed"]);
        assert_eq!(delta.still_failing, vec!["same"]);
        assert_eq!(delta.still_passing, 1);
        assert_eq!(delta.added, vec!["new"]);
        assert_eq!(delta.removed, vec!["gone"]);
        assert_eq!(delta.passing_delta(), -1);
    }

    #[test]
    fn baseline_delta_renders_counts() {
        let baseline = Baseline {
            tests: vec![BaselineTest {
                name: "a".into(),
                status: EntryStatus::Pass,
            }],
        };
        let current = RunReport::new(
            "schedule",
            "cat",
            vec![entry("a", EntryStatus::Fail, 1, "ERROR: boom")],
        );
        let delta = BaselineDelta::compute(&current, &baseline);
        let text = delta.render_text();
        assert!(text.contains("baseline: 1 tests, 1 passed"), "{text}");
        assert!(text.contains("current:  1 tests, 0 passed"), "{text}");
        assert!(text.contains("delta:    -1 passed"), "{text}");
        assert!(text.contains("newly failing (1):\n  a"), "{text}");
        let markdown = delta.render_markdown();
        assert!(markdown.contains("| passed | 1 | 0 | -1 |"), "{markdown}");
    }

    #[test]
    fn per_test_durations_reach_the_summary() {
        let report = RunReport::new(
            "schedule",
            "cat",
            vec![
                entry("a", EntryStatus::Pass, 100, ""),
                entry("b", EntryStatus::Fail, 250, "ERROR: x"),
            ],
        );
        assert_eq!(report.entries[0].duration, Duration::from_millis(100));
        assert_eq!(report.summary.total_duration, Duration::from_millis(350));
    }

    #[test]
    fn report_file_is_written_with_parent_directories() {
        let dir = temp_dir("report_file");
        let path = dir.join("nested/report.json");
        write_report(&path, &sample_report().to_json()).expect("write");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"schema\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_json_is_rejected() {
        let error = parse_baseline("{\"tests\": [}").expect_err("invalid");
        assert!(error.to_string().contains("byte"), "{error}");
        let error = parse_baseline("{}").expect_err("no tests");
        assert!(error.to_string().contains("tests"), "{error}");
    }

    #[test]
    fn unknown_status_is_rejected() {
        let error = parse_baseline("{\"tests\": [{\"name\": \"a\", \"status\": \"MAYBE\"}]}")
            .expect_err("invalid");
        assert!(error.to_string().contains("unknown status"), "{error}");
    }

    #[test]
    fn format_names_roundtrip() {
        for format in [
            ReportFormat::Text,
            ReportFormat::Json,
            ReportFormat::Markdown,
        ] {
            assert_eq!(ReportFormat::parse(format.name()), Ok(format));
        }
        assert!(ReportFormat::parse("yaml").is_err());
    }

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty_testkit_report_{label}_{}_{unique}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }
}
