//! Execution of isolation specifications.
//!
//! Each named session is a long-lived process (typically psql) with its own
//! stdin/stdout pipes. Steps are written to the session's stdin followed by a
//! unique `\echo <sentinel>` marker; a reader thread forwards output lines to
//! the scheduler, which considers the step finished when the marker appears.
//! A step that does not finish within the blocked timeout is reported as
//! `<waiting ...>` and polled again whenever another step runs, so a blocked
//! session never prevents the rest of the permutation from making progress.
//! A global deadline bounds every permutation and kills stuck sessions.
//!
//! Sessions are started fresh for every permutation and killed afterwards,
//! so state cannot leak between permutations. Setup and teardown scripts run
//! as one-shot invocations of the same command template.

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::command::{CommandSpec, RunConfig, RunStatus, run};
use crate::diff::{DEFAULT_CONTEXT, unified_diff};
use crate::isolation::{
    Permutation, PermutationLog, Spec, Step, StepStatus, parse_spec, project_annotations,
};
use crate::normalize::Normalizer;
use crate::runner::{add_path, parallel_map, write_output};
use crate::schedule::Schedule;

/// Default time a step may run before it is reported as waiting.
pub const DEFAULT_BLOCKED_TIMEOUT: Duration = Duration::from_secs(1);
/// Default deadline for a whole permutation.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(30);

/// Configuration for an isolation run.
#[derive(Debug, Clone)]
pub struct IsolationConfig {
    /// Directory containing `specs/` and `expected/`.
    pub inputdir: PathBuf,
    /// Expected-output directory.
    pub expected: PathBuf,
    /// Directory for actual outputs.
    pub actual: Option<PathBuf>,
    /// Isolation schedule (one `test: name` line per spec).
    pub schedule: PathBuf,
    /// Command template spawned once per session.
    pub command: CommandSpec,
    /// Maximum number of spec files run concurrently.
    pub max_connections: usize,
    /// Write outputs into `expected` instead of comparing.
    pub capture: bool,
    /// How long a step may run before being reported as waiting.
    pub blocked_timeout: Duration,
    /// Deadline for one permutation.
    pub deadline: Duration,
    /// Spec names to skip.
    pub ignores: Vec<String>,
    /// Maximum captured output bytes per command.
    pub output_limit: usize,
}

impl IsolationConfig {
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

/// Result of one spec file.
#[derive(Debug, Clone)]
pub struct SpecResult {
    /// Spec name (without extension).
    pub name: String,
    /// Whether it matched (or was captured).
    pub passed: bool,
    /// Diff or error text for failures.
    pub detail: String,
    /// Whether a permutation exceeded its deadline.
    pub timed_out: bool,
    /// Wall-clock time spent on this spec.
    pub duration: Duration,
}

impl SpecResult {
    fn new(name: &str, passed: bool, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            passed,
            detail: detail.into(),
            timed_out: false,
            duration: Duration::ZERO,
        }
    }

    fn failed(name: &str, detail: impl Into<String>) -> Self {
        Self::new(name, false, detail)
    }

    fn passed(name: &str) -> Self {
        Self::new(name, true, String::new())
    }
}

/// Aggregate counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IsolationSummary {
    /// Specs run.
    pub total: usize,
    /// Specs that passed.
    pub passed: usize,
    /// Specs that failed.
    pub failed: usize,
}

/// Results of a whole isolation run.
#[derive(Debug, Clone)]
pub struct IsolationReport {
    /// One result per spec, in schedule order.
    pub results: Vec<SpecResult>,
    /// Aggregate counts.
    pub summary: IsolationSummary,
}

impl IsolationReport {
    fn new(results: Vec<SpecResult>) -> Self {
        let total = results.len();
        let passed = results.iter().filter(|result| result.passed).count();
        Self {
            results,
            summary: IsolationSummary {
                total,
                passed,
                failed: total - passed,
            },
        }
    }

    /// True when every spec passed.
    pub fn success(&self) -> bool {
        self.summary.failed == 0
    }

    /// Render the per-spec status and the `# N tests, M passed` summary.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for result in &self.results {
            out.push_str(if result.passed { "PASS " } else { "FAIL " });
            out.push_str(&result.name);
            out.push('\n');
            if !result.passed && !result.detail.is_empty() {
                for line in result.detail.lines() {
                    out.push_str("    ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        out.push_str(&format!(
            "# {} tests, {} passed",
            self.summary.total, self.summary.passed
        ));
        if self.summary.failed > 0 {
            out.push_str(&format!(", {} failed", self.summary.failed));
        }
        out.push('\n');
        out
    }

    /// Print the report.
    pub fn print(&self) {
        print!("{}", self.render());
    }
}

/// Run an isolation schedule.
pub fn run_isolation(config: &IsolationConfig) -> io::Result<IsolationReport> {
    let schedule_text = fs::read_to_string(&config.schedule)?;
    let schedule = Schedule::parse(&schedule_text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let filtered = schedule.ignoring(&config.ignores);
    let tests: Vec<String> = filtered
        .groups
        .iter()
        .flat_map(|group| group.tests.iter().cloned())
        .collect();
    let results = parallel_map(&tests, config.max_connections, |name| {
        let started = Instant::now();
        let mut result = run_spec(name, config);
        result.duration = started.elapsed();
        result
    });
    Ok(IsolationReport::new(results))
}

fn run_spec(name: &str, config: &IsolationConfig) -> SpecResult {
    let spec_path = config.inputdir.join("specs").join(format!("{name}.spec"));
    let text = match fs::read_to_string(&spec_path) {
        Ok(text) => text,
        Err(error) => {
            return SpecResult::failed(
                name,
                format!("cannot read {}: {error}", spec_path.display()),
            );
        }
    };
    let spec = match parse_spec(&text) {
        Ok(spec) => spec,
        Err(error) => {
            return SpecResult::failed(
                name,
                format!("cannot parse {}: {error}", spec_path.display()),
            );
        }
    };

    let mut output = format!("Parsed test spec with {} sessions\n", spec.sessions.len());
    let mut timed_out = false;
    for permutation in &spec.permutations {
        match execute_permutation(&spec, permutation, config) {
            Ok(log) => {
                timed_out |= log.timed_out();
                output.push_str(&log.render());
            }
            Err(error) => {
                output.push_str(&format!("error: could not run permutation: {error}\n"));
            }
        }
    }

    let normalizer = config.normalizer();
    let normalized = normalizer.normalize(&output);
    if let Some(actual_dir) = &config.actual {
        let actual_path = actual_dir.join(format!("{name}.out"));
        if let Err(error) = write_output(&actual_path, &normalized) {
            return SpecResult::failed(
                name,
                format!("cannot write {}: {error}", actual_path.display()),
            );
        }
    }
    let actual = project_annotations(&normalized);
    if config.capture {
        if timed_out {
            let mut result = SpecResult::failed(
                name,
                "a permutation timed out; expected output was not overwritten",
            );
            result.timed_out = true;
            return result;
        }
        let expected_path = config.expected.join(format!("{name}.out"));
        if let Err(error) = write_output(&expected_path, &actual) {
            return SpecResult::failed(
                name,
                format!("cannot write {}: {error}", expected_path.display()),
            );
        }
        return SpecResult::passed(name);
    }

    let expected_path = config.expected.join(format!("{name}.out"));
    let expected_raw = match fs::read_to_string(&expected_path) {
        Ok(text) => text,
        Err(error) => {
            return SpecResult::failed(
                name,
                format!("cannot read {}: {error}", expected_path.display()),
            );
        }
    };
    let expected = project_annotations(&normalizer.normalize(&expected_raw));
    if expected == actual {
        let mut result = SpecResult::passed(name);
        result.timed_out = timed_out;
        return result;
    }
    let mut result = SpecResult::failed(
        name,
        unified_diff(
            &format!("expected/{name}.out"),
            &format!("actual/{name}.out"),
            &expected,
            &actual,
            DEFAULT_CONTEXT,
        ),
    );
    result.timed_out = timed_out;
    result
}

fn execute_permutation(
    spec: &Spec,
    permutation: &Permutation,
    config: &IsolationConfig,
) -> io::Result<PermutationLog> {
    let mut log = PermutationLog::new(permutation);
    let temp = TempDir::new("isolation")?;

    for (index, sql) in spec.setups.iter().enumerate() {
        let output = run_once(config, &temp, sql, index, "setup");
        log.setup_output(&output);
    }

    let mut sessions: Vec<SessionProcess> = Vec::new();
    for session in &spec.sessions {
        sessions.push(SessionProcess::spawn(
            &session.name,
            &config.command,
            config.output_limit,
        )?);
    }
    if !spec.global_steps.is_empty() {
        sessions.push(SessionProcess::spawn(
            "global",
            &config.command,
            config.output_limit,
        )?);
    }

    for (index, session) in spec.sessions.iter().enumerate() {
        let Some(sql) = &session.setup else {
            continue;
        };
        let marker = next_sentinel();
        sessions[index].active = Some(ActiveStep {
            name: "setup".to_string(),
            sentinel: marker.clone(),
        });
        if sessions[index].send(sql, &marker).is_ok()
            && matches!(
                sessions[index].collect(config.blocked_timeout),
                Collect::Waiting
            )
        {
            sessions[index].kill();
            sessions[index].dead = true;
        }
        let output = sessions[index].take_output();
        log.setup_output(&output);
        sessions[index].active = None;
    }

    let deadline = Instant::now() + config.deadline;
    let mut waiting: Vec<usize> = Vec::new();
    let mut timed_out = false;

    for permutation_step in &permutation.steps {
        let Some((session_index, step)) = resolve(spec, &permutation_step.name, sessions.len())
        else {
            log.step(&permutation_step.name, "", false);
            log.output("", StepStatus::Error);
            log.error(&permutation_step.name, "unknown step");
            continue;
        };
        if sessions[session_index].active.is_some()
            && !wait_for_session(
                &mut sessions,
                &mut waiting,
                session_index,
                &mut log,
                deadline,
            )
        {
            log.timeout(format!(
                "step {} did not complete before the deadline",
                permutation_step.name
            ));
            timed_out = true;
            break;
        }
        if sessions[session_index].dead {
            log.step(&step.name, &step.sql, false);
            log.output("", StepStatus::Error);
            log.error(&step.name, "session terminated");
            continue;
        }
        let marker = next_sentinel();
        if let Err(error) = sessions[session_index].send(&step.sql, &marker) {
            log.step(&step.name, &step.sql, false);
            log.output("", StepStatus::Error);
            log.error(&step.name, &format!("failed to send step: {error}"));
            sessions[session_index].dead = true;
            continue;
        }
        sessions[session_index].active = Some(ActiveStep {
            name: step.name.clone(),
            sentinel: marker,
        });
        match sessions[session_index].collect(config.blocked_timeout) {
            Collect::Done => {
                log.step(&step.name, &step.sql, false);
                finish_step(&mut sessions[session_index], &mut log);
            }
            Collect::Waiting => {
                log.step(&step.name, &step.sql, true);
                waiting.push(session_index);
            }
            Collect::Dead => {
                log.step(&step.name, &step.sql, false);
                let output = sessions[session_index].take_output();
                log.output(&output, StepStatus::Error);
                log.error(&step.name, "session terminated");
                sessions[session_index].active = None;
                sessions[session_index].dead = true;
            }
        }
        poll_waiting(&mut sessions, &mut waiting, &mut log);
    }

    while !waiting.is_empty() {
        poll_waiting(&mut sessions, &mut waiting, &mut log);
        if waiting.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            log.timeout("permutation did not complete before the deadline");
            timed_out = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    if !timed_out {
        for (index, session) in spec.sessions.iter().enumerate() {
            let Some(sql) = &session.teardown else {
                continue;
            };
            if sessions[index].dead {
                continue;
            }
            let marker = next_sentinel();
            sessions[index].active = Some(ActiveStep {
                name: "teardown".to_string(),
                sentinel: marker.clone(),
            });
            if sessions[index].send(sql, &marker).is_ok() {
                let _ = sessions[index].collect(config.blocked_timeout);
            }
            let output = sessions[index].take_output();
            log.teardown_output(&output);
            sessions[index].active = None;
        }
        if let Some(sql) = &spec.teardown {
            let output = run_once(config, &temp, sql, 0, "teardown");
            log.teardown_output(&output);
        }
    }

    for session in &mut sessions {
        session.kill();
    }
    Ok(log)
}

fn resolve<'a>(spec: &'a Spec, name: &str, session_count: usize) -> Option<(usize, &'a Step)> {
    for (index, session) in spec.sessions.iter().enumerate() {
        if let Some(step) = session.steps.iter().find(|step| step.name == name) {
            return Some((index, step));
        }
    }
    spec.global_steps
        .iter()
        .find(|step| step.name == name)
        .map(|step| (session_count.saturating_sub(1), step))
}

fn wait_for_session(
    sessions: &mut [SessionProcess],
    waiting: &mut Vec<usize>,
    target: usize,
    log: &mut PermutationLog,
    deadline: Instant,
) -> bool {
    loop {
        if sessions[target].active.is_none() {
            return true;
        }
        poll_waiting(sessions, waiting, log);
        if sessions[target].active.is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn poll_waiting(
    sessions: &mut [SessionProcess],
    waiting: &mut Vec<usize>,
    log: &mut PermutationLog,
) {
    let mut index = 0;
    while index < waiting.len() {
        let session_index = waiting[index];
        let session = &mut sessions[session_index];
        match session.try_collect() {
            Collect::Done => {
                let name = session
                    .active
                    .take()
                    .map(|step| step.name)
                    .unwrap_or_default();
                log.completed(&name);
                let output = session.take_output();
                let status = classify(&output);
                log.output(&output, status);
                if status == StepStatus::Error {
                    log.error(&name, &first_error(&output));
                }
                waiting.remove(index);
            }
            Collect::Dead => {
                let name = session
                    .active
                    .take()
                    .map(|step| step.name)
                    .unwrap_or_default();
                let output = session.take_output();
                log.output(&output, StepStatus::Error);
                log.error(&name, "session terminated");
                session.dead = true;
                waiting.remove(index);
            }
            Collect::Waiting => index += 1,
        }
    }
}

fn finish_step(session: &mut SessionProcess, log: &mut PermutationLog) {
    let name = session
        .active
        .take()
        .map(|step| step.name)
        .unwrap_or_default();
    let output = session.take_output();
    let status = classify(&output);
    log.output(&output, status);
    if status == StepStatus::Error {
        log.error(&name, &first_error(&output));
    }
}

fn classify(output: &str) -> StepStatus {
    if output.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("ERROR:") || line.starts_with("FATAL:") || line.starts_with("PANIC:")
    }) {
        StepStatus::Error
    } else {
        StepStatus::Ok
    }
}

fn first_error(output: &str) -> String {
    output
        .lines()
        .find(|line| {
            let line = line.trim_start();
            line.starts_with("ERROR:") || line.starts_with("FATAL:") || line.starts_with("PANIC:")
        })
        .map(|line| line.trim().to_string())
        .unwrap_or_else(|| "statement failed".to_string())
}

fn run_once(
    config: &IsolationConfig,
    temp: &TempDir,
    sql: &str,
    index: usize,
    label: &str,
) -> String {
    let path = temp.path().join(format!("{label}_{index}.sql"));
    let mut contents = sql.to_string();
    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    if let Err(error) = fs::write(&path, contents) {
        return format!("-- {label} could not be written: {error}\n");
    }
    let run_config = RunConfig {
        timeout: Some(config.deadline),
        output_limit: config.output_limit,
    };
    match run(&config.command, &path, &run_config) {
        Ok(outcome) => {
            if outcome.status == RunStatus::TimedOut {
                format!("-- {label} timed out\n")
            } else {
                outcome.output
            }
        }
        Err(error) => format!("-- {label} failed: {error}\n"),
    }
}

fn next_sentinel() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!("__RUSTY_DONE_{}__", COUNTER.fetch_add(1, Ordering::Relaxed))
}

enum Collect {
    Done,
    Waiting,
    Dead,
}

struct ActiveStep {
    name: String,
    sentinel: String,
}

struct SessionProcess {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Option<String>>,
    active: Option<ActiveStep>,
    buffer: String,
    limit: usize,
    truncated: bool,
    dead: bool,
}

impl SessionProcess {
    fn spawn(name: &str, command: &CommandSpec, limit: usize) -> io::Result<Self> {
        let script = format!("exec 2>&1; {}", command.template());
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("session stdin was not captured"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("session stdout was not captured"))?;
        let (tx, rx) = mpsc::sync_channel(1024);
        let thread_name = name.to_string();
        thread::Builder::new()
            .name(format!("isolation-reader-{thread_name}"))
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    match line {
                        Ok(line) => {
                            if tx.send(Some(line)).is_err() {
                                return;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.send(None);
            })?;
        Ok(Self {
            child,
            stdin,
            lines: rx,
            active: None,
            buffer: String::new(),
            limit,
            truncated: false,
            dead: false,
        })
    }

    fn send(&mut self, sql: &str, sentinel: &str) -> io::Result<()> {
        writeln!(self.stdin, "{sql}")?;
        writeln!(self.stdin, "\\echo {sentinel}")?;
        self.stdin.flush()
    }

    fn collect(&mut self, timeout: Duration) -> Collect {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Collect::Waiting;
            }
            match self.lines.recv_timeout(remaining) {
                Ok(Some(line)) => {
                    if self.push_line(line) {
                        return Collect::Done;
                    }
                }
                Ok(None) => return Collect::Dead,
                Err(RecvTimeoutError::Timeout) => return Collect::Waiting,
                Err(RecvTimeoutError::Disconnected) => return Collect::Dead,
            }
        }
    }

    fn try_collect(&mut self) -> Collect {
        loop {
            match self.lines.try_recv() {
                Ok(Some(line)) => {
                    if self.push_line(line) {
                        return Collect::Done;
                    }
                }
                Ok(None) => return Collect::Dead,
                Err(TryRecvError::Empty) => return Collect::Waiting,
                Err(TryRecvError::Disconnected) => return Collect::Dead,
            }
        }
    }

    fn push_line(&mut self, line: String) -> bool {
        if let Some(active) = &self.active {
            if line.contains(&active.sentinel) {
                return true;
            }
        }
        if self.buffer.len() + line.len() < self.limit {
            self.buffer.push_str(&line);
            self.buffer.push('\n');
        } else {
            self.truncated = true;
        }
        false
    }

    fn take_output(&mut self) -> String {
        let mut output = std::mem::take(&mut self.buffer);
        if self.truncated {
            output.push_str("-- output truncated --\n");
            self.truncated = false;
        }
        output
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty_testkit_{label}_{}_{unique}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
