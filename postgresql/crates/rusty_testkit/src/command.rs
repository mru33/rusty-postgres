//! Running an external command for one test file.
//!
//! A [`CommandSpec`] is a shell command template, executed as
//! `sh -c '<template> 2>&1'` with the SQL file connected to stdin. stderr is
//! merged into stdout by the shell so the combined stream keeps its original
//! ordering.
//!
//! Execution is bounded in two ways:
//!
//! * an optional timeout, enforced by a waiter thread that polls the child and
//!   kills its whole process group when the deadline passes. The child is
//!   started in a fresh process group (and therefore cannot signal the
//!   harness's own group), so helpers it spawned are terminated too instead of
//!   lingering and poisoning later tests;
//! * an output size cap: everything beyond the cap is drained and discarded so
//!   the child can never block on a full pipe, but only the first
//!   `output_limit` bytes are retained.
//!
//! Process-group cleanup is local to the machine running the harness. When the
//! command crosses a container boundary (`docker exec ... psql`), the process
//! inside the container is not part of the local group; the command template
//! must then enforce its own in-container timeout (for example
//! `docker exec ... sh -c 'exec timeout -s KILL 300 psql ...'`).

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// Default cap on captured output per test: 64 MiB.
pub const DEFAULT_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// How often the waiter thread checks a running child.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Grace period for the reader thread once the child is gone.
const READER_GRACE: Duration = Duration::from_secs(5);

/// Shorter grace period after a timeout: a surviving grandchild may keep the
/// pipe open, and the harness should not wait for it.
const READER_GRACE_AFTER_TIMEOUT: Duration = Duration::from_millis(100);

/// A parsed command template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    template: String,
}

impl CommandSpec {
    /// Parse a command template such as
    /// `psql -X -q -A -t -v ON_ERROR_STOP=0 --dbname rusty_test -f -`.
    ///
    /// The template is not tokenized: it is handed to `sh -c` verbatim, so
    /// quoting and redirections work as in a shell.
    pub fn parse(template: &str) -> Result<Self, CommandError> {
        if template.trim().is_empty() {
            return Err(CommandError::EmptyTemplate);
        }
        Ok(Self {
            template: template.to_string(),
        })
    }

    /// The original template.
    pub fn template(&self) -> &str {
        &self.template
    }
}

impl fmt::Display for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.template)
    }
}

/// Errors from parsing a [`CommandSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandError {
    /// The template was empty or only whitespace.
    EmptyTemplate,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTemplate => f.write_str("command template must not be empty"),
        }
    }
}

impl std::error::Error for CommandError {}

/// How a command finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// The child exited (possibly with a non-zero code).
    Exited,
    /// The deadline passed and the child was killed.
    TimedOut,
}

/// Limits and timeout for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunConfig {
    /// Per-run timeout; `None` waits forever.
    pub timeout: Option<Duration>,
    /// Maximum number of output bytes retained.
    pub output_limit: usize,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            timeout: None,
            output_limit: DEFAULT_OUTPUT_LIMIT,
        }
    }
}

impl RunConfig {
    /// Set the timeout, returning the config for chaining.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Result of one command run.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// Whether the command exited or timed out.
    pub status: RunStatus,
    /// Exit code, when the platform reported one.
    pub exit_code: Option<i32>,
    /// Merged stdout/stderr, lossily decoded as UTF-8.
    pub output: String,
    /// Whether output beyond the configured cap was discarded.
    pub truncated: bool,
}

impl RunOutcome {
    /// True when the command exited successfully (status 0).
    pub fn succeeded(&self) -> bool {
        self.status == RunStatus::Exited && self.exit_code == Some(0)
    }
}

/// Environment changes applied to a command: variables to set and variables
/// to remove from the inherited environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvOverlay {
    /// Variables to set (or replace).
    pub set: Vec<(String, String)>,
    /// Variables to remove from the inherited environment.
    pub remove: Vec<String>,
}

impl EnvOverlay {
    /// An empty overlay.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `key` to `value`.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.set.push((key.into(), value.into()));
        self
    }

    /// Remove `key` from the inherited environment.
    pub fn without(mut self, key: impl Into<String>) -> Self {
        self.remove.push(key.into());
        self
    }
}

/// Run `spec` with `stdin_path` connected to stdin.
pub fn run(spec: &CommandSpec, stdin_path: &Path, config: &RunConfig) -> io::Result<RunOutcome> {
    let stdin = File::open(stdin_path)?;
    run_with_stdin(spec, Stdio::from(stdin), config)
}

/// Run `spec` with an already prepared stdin.
pub fn run_with_stdin(
    spec: &CommandSpec,
    stdin: Stdio,
    config: &RunConfig,
) -> io::Result<RunOutcome> {
    run_with_env(spec, stdin, &[], &[], config)
}

/// Run `spec` with stdin, extra shell positional arguments and environment
/// variables.
///
/// `args` are passed as `$1`, `$2`, ... after `sh -c <template> rusty_regress`,
/// so a template such as `psql "$@"` forwards them to psql while a template
/// such as `cat` simply ignores them. `envs` are set on the shell process.
pub fn run_with_env(
    spec: &CommandSpec,
    stdin: Stdio,
    args: &[String],
    envs: &[(String, String)],
    config: &RunConfig,
) -> io::Result<RunOutcome> {
    let env = EnvOverlay {
        set: envs.to_vec(),
        remove: Vec::new(),
    };
    run_with_env_overlay(spec, stdin, args, &env, config)
}

/// Like [`run_with_env`], but the overlay can also remove inherited variables.
pub fn run_with_env_overlay(
    spec: &CommandSpec,
    stdin: Stdio,
    args: &[String],
    env: &EnvOverlay,
    config: &RunConfig,
) -> io::Result<RunOutcome> {
    // Merge stderr into stdout at the shell level so interleaving is
    // preserved. Doing it first (rather than appending `2>&1`) keeps a
    // template's own `>&2` redirections inside the merged stream.
    let script = format!("exec 2>&1; {}", spec.template);
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(&script).arg("rusty_regress");
    shell.args(args);
    for key in &env.remove {
        shell.env_remove(key);
    }
    for (key, value) in &env.set {
        shell.env(key, value);
    }
    // Put the child in its own process group so a timeout can terminate the
    // whole tree it spawned, not just the direct child.
    #[cfg(unix)]
    shell.process_group(0);
    let mut child = shell
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout was not captured"))?;

    let limit = config.output_limit.max(1);
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let (buffer, truncated) = read_capped(stdout, limit);
        let _ = tx.send((buffer, truncated));
    });

    let timeout = config.timeout;
    let waiter = thread::spawn(move || wait_with_timeout(&mut child, timeout));
    let (status, exit_code) = waiter.join().unwrap_or((RunStatus::TimedOut, None));

    let grace = if status == RunStatus::TimedOut {
        READER_GRACE_AFTER_TIMEOUT
    } else {
        READER_GRACE
    };
    let (buffer, truncated) = rx.recv_timeout(grace).unwrap_or_default();
    // The reader normally finishes at EOF; if a grandchild still holds the
    // pipe open we deliberately detach instead of blocking the harness.
    drop(reader);

    Ok(RunOutcome {
        status,
        exit_code,
        output: String::from_utf8_lossy(&buffer).into_owned(),
        truncated,
    })
}

fn read_capped(mut reader: impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(buffer.len());
                if remaining > 0 {
                    buffer.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                if n > remaining {
                    truncated = true;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (buffer, truncated)
}

fn wait_with_timeout(child: &mut Child, timeout: Option<Duration>) -> (RunStatus, Option<i32>) {
    let Some(timeout) = timeout else {
        let status = child.wait().ok();
        return (RunStatus::Exited, status.and_then(|s| s.code()));
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (RunStatus::Exited, status.code()),
            Ok(None) => {}
            Err(_) => {
                kill_tree(child);
                let status = child.wait().ok();
                return (RunStatus::Exited, status.and_then(|s| s.code()));
            }
        }
        if Instant::now() >= deadline {
            kill_tree(child);
            let status = child.wait().ok();
            return (RunStatus::TimedOut, status.and_then(|s| s.code()));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Terminate the child's process group, falling back to the child itself.
///
/// The child is spawned with `process_group(0)`, so its pid is also the group
/// id. `kill` is a shell builtin, which keeps this crate free of `unsafe` and
/// of a libc dependency.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = child.id();
        let _ = Command::new("sh")
            .arg("-c")
            .arg(format!("kill -KILL -{group}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "rusty_testkit_cmd_{label}_{}_{unique}_{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn file(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, contents).expect("write temp file");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn spec(template: &str) -> CommandSpec {
        CommandSpec::parse(template).expect("valid command")
    }

    #[test]
    fn empty_template_is_rejected() {
        assert_eq!(CommandSpec::parse("   "), Err(CommandError::EmptyTemplate));
    }

    #[test]
    fn captures_exit_code() {
        let dir = TempDir::new("exit");
        let sql = dir.file("t.sql", "");
        let outcome = run(&spec("exit 3"), &sql, &RunConfig::default()).expect("run");
        assert_eq!(outcome.status, RunStatus::Exited);
        assert_eq!(outcome.exit_code, Some(3));
        assert!(!outcome.succeeded());
    }

    #[test]
    fn merges_stdout_and_stderr() {
        let dir = TempDir::new("merge");
        let sql = dir.file("t.sql", "");
        let outcome =
            run(&spec("echo out; echo err >&2"), &sql, &RunConfig::default()).expect("run");
        assert!(outcome.output.contains("out"));
        assert!(outcome.output.contains("err"));
    }

    #[test]
    fn stdin_receives_the_sql_file() {
        let dir = TempDir::new("stdin");
        let sql = dir.file("t.sql", "SELECT 1;\n");
        let outcome = run(&spec("cat"), &sql, &RunConfig::default()).expect("run");
        assert_eq!(outcome.output, "SELECT 1;\n");
    }

    #[test]
    fn timeout_kills_the_child() {
        let dir = TempDir::new("timeout");
        let sql = dir.file("t.sql", "");
        let config = RunConfig::default().with_timeout(Duration::from_millis(200));
        let start = Instant::now();
        let outcome = run(&spec("sleep 5"), &sql, &config).expect("run");
        assert_eq!(outcome.status, RunStatus::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn timeout_kills_the_whole_process_group() {
        let dir = TempDir::new("timeout_group");
        let sql = dir.file("t.sql", "");
        let pidfile = dir.0.join("grandchild.pid");
        let template = format!("sleep 5 & echo $! > '{}'; wait", pidfile.display());
        let config = RunConfig::default().with_timeout(Duration::from_millis(300));
        let outcome = run(&spec(&template), &sql, &config).expect("run");
        assert_eq!(outcome.status, RunStatus::TimedOut);
        let pid = fs::read_to_string(&pidfile).expect("pid file");
        let pid = pid.trim();
        let mut alive = true;
        for _ in 0..50 {
            let status = Command::new("sh")
                .arg("-c")
                .arg(format!("kill -0 {pid}"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("kill -0");
            if !status.success() {
                alive = false;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive, "grandchild {pid} survived the timeout");
    }

    #[test]
    fn env_overlay_sets_and_removes_variables() {
        let dir = TempDir::new("env_overlay");
        let sql = dir.file("t.sql", "");
        let stdin = Stdio::from(File::open(&sql).expect("open"));
        let env = EnvOverlay::new()
            .with("PGTZ", "America/Los_Angeles")
            .without("PGDATABASE");
        let outcome = run_with_env_overlay(
            &spec("printf 'tz=%s db=%s' \"$PGTZ\" \"${PGDATABASE-unset}\""),
            stdin,
            &[],
            &env,
            &RunConfig::default(),
        )
        .expect("run");
        assert_eq!(outcome.output, "tz=America/Los_Angeles db=unset");
    }

    #[test]
    fn output_is_capped_and_flagged() {
        let dir = TempDir::new("cap");
        let sql = dir.file("t.sql", "");
        let config = RunConfig {
            timeout: None,
            output_limit: 100,
        };
        let outcome = run(
            &spec("i=0; while [ $i -lt 100 ]; do printf 0123456789; i=$((i+1)); done"),
            &sql,
            &config,
        )
        .expect("run");
        assert!(outcome.truncated);
        assert_eq!(outcome.output.len(), 100);
    }

    #[test]
    fn passes_positional_args_and_environment() {
        let dir = TempDir::new("args");
        let sql = dir.file("t.sql", "");
        let stdin = Stdio::from(File::open(&sql).expect("open"));
        let args = vec!["-X".to_string(), "value with spaces".to_string()];
        let envs = vec![("PGTZ".to_string(), "UTC".to_string())];
        let outcome = run_with_env(
            &spec("printf '[%s]' \"$@\"; printf ' tz=%s' \"$PGTZ\""),
            stdin,
            &args,
            &envs,
            &RunConfig::default(),
        )
        .expect("run");
        assert_eq!(outcome.output, "[-X][value with spaces] tz=UTC");
    }

    #[test]
    fn missing_stdin_file_is_an_error() {
        let config = RunConfig::default();
        let result = run(&spec("cat"), Path::new("/definitely/not/here.sql"), &config);
        assert!(result.is_err());
    }
}
