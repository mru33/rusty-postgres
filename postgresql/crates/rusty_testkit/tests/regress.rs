//! End-to-end tests that drive the built `rusty_regress` binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_rusty_regress");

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
            "rusty_testkit_e2e_{label}_{}_{unique}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&path, contents).expect("write fixture");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn regress(dir: &TempDir, args: &[String]) -> Output {
    Command::new(BIN)
        .current_dir(dir.path())
        .args(args)
        .output()
        .expect("run rusty_regress")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn help_lists_modes_and_options() {
    let output = Command::new(BIN).arg("--help").output().expect("run");
    assert!(output.status.success());
    let text = stdout(&output);
    for needle in ["--corpus", "--capture", "--diff-command", "--timeout"] {
        assert!(text.contains(needle), "missing {needle} in:\n{text}");
    }
}

#[test]
fn regression_reports_pass_and_fail() {
    let dir = TempDir::new("pass_fail");
    dir.write("corpus/a.sql", "SELECT 1;\n");
    dir.write("expected/a.out", "SELECT 1;\n");
    dir.write("corpus/b.sql", "SELECT 2;\n");
    dir.write("expected/b.out", "SELECT 3;\n");
    dir.write("corpus/missing.sql", "SELECT 4;\n");

    let output = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--actual",
            "actual",
            "--command",
            "cat",
            "--jobs",
            "1",
        ]),
    );
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("PASS a\n"), "{text}");
    assert!(text.contains("FAIL b\n"), "{text}");
    assert!(text.contains("FAIL missing\n"), "{text}");
    assert!(text.contains("1 passed, 2 failed"), "{text}");
    assert!(dir.path().join("actual/a.out").is_file());
    assert!(dir.path().join("actual/b.out").is_file());
}

#[test]
fn timeout_is_reported() {
    let dir = TempDir::new("timeout");
    dir.write("corpus/t.sql", "SELECT pg_sleep(5);\n");
    dir.write("expected/t.out", "ignored\n");

    let start = Instant::now();
    let output = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--command",
            "sleep 5",
            "--timeout",
            "1",
        ]),
    );
    let elapsed = start.elapsed();
    assert!(!output.status.success());
    assert!(stdout(&output).contains("TIMEOUT t\n"));
    assert!(elapsed < Duration::from_secs(4), "timeout took {elapsed:?}");
}

#[test]
fn parallel_jobs_run_every_test() {
    let dir = TempDir::new("parallel");
    for index in 0..6 {
        let sql = format!("SELECT {index};\n");
        dir.write(&format!("corpus/p{index}.sql"), &sql);
        dir.write(&format!("expected/p{index}.out"), &sql);
    }
    let output = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--actual",
            "actual",
            "--command",
            "cat",
            "--jobs",
            "4",
        ]),
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("6 passed"), "{text}");
    for index in 0..6 {
        assert!(dir.path().join(format!("actual/p{index}.out")).is_file());
    }
}

#[test]
fn capture_writes_expected_files_then_regression_passes() {
    let dir = TempDir::new("capture");
    dir.write("corpus/c.sql", "SELECT 1;\n");

    let capture = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--capture",
            "--command",
            "cat",
        ]),
    );
    assert!(capture.status.success(), "{}", stdout(&capture));
    let captured = fs::read_to_string(dir.path().join("expected/c.out")).expect("captured file");
    assert_eq!(captured, "SELECT 1;\n");

    let regression = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--expected",
            "expected",
            "--command",
            "cat",
        ]),
    );
    assert!(regression.status.success(), "{}", stdout(&regression));
    assert!(stdout(&regression).contains("PASS c\n"));
}

#[test]
fn differential_mode_compares_two_commands() {
    let dir = TempDir::new("differential");
    dir.write("corpus/d.sql", "select 1;\n");

    let same = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--diff-command",
            "cat",
            "--diff-command2",
            "cat",
        ]),
    );
    assert!(same.status.success(), "{}", stdout(&same));
    assert!(stdout(&same).contains("PASS d\n"));

    let different = regress(
        &dir,
        &strings(&[
            "--corpus",
            "corpus",
            "--diff-command",
            "cat",
            "--diff-command2",
            "tr a-z A-Z",
        ]),
    );
    assert!(!different.status.success());
    let text = stdout(&different);
    assert!(text.contains("FAIL d\n"), "{text}");
    assert!(text.contains("--- server1"), "{text}");
    assert!(text.contains("+++ server2"), "{text}");
}
