//! End-to-end tests for `--schedule` mode.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use common::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_rusty_regress");

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn run(dir: &TempDir, args: &[String]) -> Output {
    run_with_env(dir, args, &[])
}

fn run_with_env(dir: &TempDir, args: &[String], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BIN);
    command.current_dir(dir.path()).args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run rusty_regress")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Write `sql/<name>.sql` and a matching expected file.
fn write_corpus(dir: &TempDir, tests: &[(&str, &str)]) {
    for (name, sql) in tests {
        dir.write(&format!("regress/sql/{name}.sql"), sql);
        dir.write(&format!("regress/expected/{name}.out"), sql);
    }
}

/// Write an executable fake psql that logs its arguments and environment.
fn fake_psql(dir: &TempDir) -> String {
    let log = dir.path().join("psql.log");
    let script = format!(
        "#!/bin/sh\n\
         {{\n\
           printf 'CALL'\n\
           for arg in \"$@\"; do printf ' <%s>' \"$arg\"; done\n\
           printf '\\n'\n\
           printf 'ENV PGTZ=%s PGDATESTYLE=%s PGPORT=%s\\n' \"$PGTZ\" \"$PGDATESTYLE\" \"$PGPORT\"\n\
         }} >> '{}'\n\
         exit 0\n",
        log.display()
    );
    let path = dir.write("bin/psql", &script);
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("chmod");
    let template = format!("'{}' \"$@\"", path.display());
    template
}

#[test]
fn schedule_runs_groups_in_order_and_honors_ignore() {
    let dir = TempDir::new("schedule_order");
    write_corpus(
        &dir,
        &[
            ("test_setup", "CREATE TABLE t();\n"),
            ("alpha", "SELECT 1;\n"),
            ("beta", "SELECT 2;\n"),
        ],
    );
    dir.write(
        "regress/schedule",
        "# fixture\ntest: alpha\ntest: test_setup beta\n",
    );

    let output = run(
        &dir,
        &strings(&[
            "--schedule",
            "regress/schedule",
            "--inputdir",
            "regress",
            "--use-existing",
            "--dbname",
            "fixture",
            "--command",
            "cat",
        ]),
    );
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    let setup = text.find("PASS test_setup").expect("setup result");
    let alpha = text.find("PASS alpha").expect("alpha result");
    let beta = text.find("PASS beta").expect("beta result");
    assert!(setup < alpha && alpha < beta, "wrong order:\n{text}");

    let ignored = run(
        &dir,
        &strings(&[
            "--schedule",
            "regress/schedule",
            "--inputdir",
            "regress",
            "--use-existing",
            "--dbname",
            "fixture",
            "--command",
            "cat",
            "--ignore",
            "beta",
        ]),
    );
    assert!(ignored.status.success(), "{}", stdout(&ignored));
    let text = stdout(&ignored);
    assert!(!text.contains("beta"), "{text}");
    assert!(text.contains("2 tests, 2 passed"), "{text}");
}

#[test]
fn resultmap_selects_alternative_expected_file() {
    let dir = TempDir::new("resultmap");
    dir.write("regress/sql/gamma.sql", "SELECT 42;\n");
    dir.write("regress/expected/gamma.out", "WRONG\n");
    dir.write("regress/expected/gamma_alt.out", "SELECT 42;\n");
    dir.write("regress/resultmap", "gamma:out:.*=gamma_alt.out\n");
    dir.write("regress/schedule", "test: gamma\n");

    let output = run(
        &dir,
        &strings(&[
            "--schedule",
            "regress/schedule",
            "--inputdir",
            "regress",
            "--use-existing",
            "--command",
            "cat",
            "--platform",
            "x86_64-pc-linux-gnu",
        ]),
    );
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("PASS gamma"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn schedule_capture_writes_expected_then_regression_passes() {
    let dir = TempDir::new("schedule_capture");
    dir.write("regress/sql/one.sql", "SELECT 1;\n");
    dir.write("regress/schedule", "test: one\n");

    let common_args = strings(&[
        "--schedule",
        "regress/schedule",
        "--inputdir",
        "regress",
        "--use-existing",
        "--command",
        "cat",
    ]);
    let mut capture_args = common_args.clone();
    capture_args.push("--capture".to_string());
    let capture = run(&dir, &capture_args);
    assert!(
        capture.status.success(),
        "{}{}",
        stdout(&capture),
        stderr(&capture)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("regress/expected/one.out")).expect("captured"),
        "SELECT 1;\n"
    );

    let regression = run(&dir, &common_args);
    assert!(regression.status.success(), "{}", stdout(&regression));
    assert!(stdout(&regression).contains("PASS one"));
}

#[test]
fn fake_psql_receives_flags_and_runs_in_order() {
    let dir = TempDir::new("fake_psql");
    write_corpus(&dir, &[("test_setup", ""), ("a", ""), ("b", ""), ("c", "")]);
    dir.write("regress/schedule", "test: a\ntest: test_setup b\ntest: c\n");
    let template = fake_psql(&dir);

    let output = run_with_env(
        &dir,
        &strings(&[
            "--schedule",
            "regress/schedule",
            "--inputdir",
            "regress",
            "--use-existing",
            "--dbname",
            "mydb",
            "--max-connections",
            "1",
            "--command",
            &template,
        ]),
        &[("PGPORT", "6543")],
    );
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );

    let log = fs::read_to_string(dir.path().join("psql.log")).expect("log");
    let calls: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("CALL"))
        .collect();
    assert_eq!(calls.len(), 4, "{log}");
    for line in &calls {
        for needle in [
            "<-X>",
            "<-a>",
            "<-q>",
            "<-d>",
            "<mydb>",
            "<-v>",
            "<HIDE_TABLEAM=on>",
            "<HIDE_TOAST_COMPRESSION=on>",
        ] {
            assert!(line.contains(needle), "missing {needle} in {line}");
        }
    }
    for line in log.lines().filter(|line| line.starts_with("ENV")) {
        assert!(line.contains("PGTZ=UTC"), "{line}");
        assert!(line.contains("PGDATESTYLE=Postgres,MDY"), "{line}");
        assert!(line.contains("PGPORT=6543"), "{line}");
    }
}

#[test]
fn temporary_database_is_created_and_dropped() {
    let dir = TempDir::new("db_lifecycle");
    write_corpus(&dir, &[("sole", "")]);
    dir.write("regress/schedule", "test: sole\n");
    let template = fake_psql(&dir);

    let output = run(
        &dir,
        &strings(&[
            "--schedule",
            "regress/schedule",
            "--inputdir",
            "regress",
            "--dbname",
            "mydb",
            "--command",
            &template,
        ]),
    );
    assert!(
        output.status.success(),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );

    let log = fs::read_to_string(dir.path().join("psql.log")).expect("log");
    let calls: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("CALL"))
        .collect();
    assert_eq!(calls.len(), 3, "{log}");
    assert!(calls[0].contains("CREATE DATABASE \"mydb_"), "{}", calls[0]);
    assert!(calls[1].contains("<-d> <mydb_"), "{}", calls[1]);
    assert!(
        calls[2].contains("DROP DATABASE IF EXISTS \"mydb_"),
        "{}",
        calls[2]
    );
}

#[test]
fn load_extension_reports_unsupported() {
    let dir = TempDir::new("load_extension");
    dir.write("schedule", "test: x\n");
    let output = run(
        &dir,
        &strings(&["--schedule", "schedule", "--load-extension", "hstore"]),
    );
    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(error.contains("not supported"), "{error}");
    assert!(error.contains("hstore"), "{error}");
}
