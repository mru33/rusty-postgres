//! Fuzzer, minimizer and differential-driver integration tests.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use common::TempDir;
use rusty_sql::parse_sql;
use rusty_testkit::command::CommandSpec;
use rusty_testkit::fuzz::SqlFuzzer;
use rusty_testkit::fuzz_driver::{FuzzConfig, replay, run_fuzz};

const BIN: &str = env!("CARGO_BIN_EXE_rusty_regress");

fn command(template: &str) -> CommandSpec {
    CommandSpec::parse(template).expect("valid command")
}

fn script(dir: &TempDir, name: &str, body: &str) -> PathBuf {
    let path = dir.write(name, &format!("#!/bin/sh\n{body}\n"));
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("chmod");
    path
}

/// A fake server that echoes its input and appends `DIVERGED` when the input
/// contains `fuzz_int`.
fn diverging_candidate(dir: &TempDir) -> String {
    let path = script(
        dir,
        "candidate.sh",
        "input=$(cat)\n\
         printf '%s\\n' \"$input\"\n\
         case \"$input\" in\n\
           *fuzz_int*) printf 'DIVERGED\\n' ;;\n\
         esac",
    );
    format!("'{}'", path.display())
}

fn fuzz_config(dir: &TempDir, reference: &str, candidate: &str, iterations: u64) -> FuzzConfig {
    let mut config = FuzzConfig::new(7, iterations, command(reference), command(candidate));
    config.output_dir = dir.path().join("failures");
    config.statements = 3;
    config
}

#[test]
fn generation_is_deterministic_for_a_seed() {
    let first = SqlFuzzer::new(42).generate_script();
    let second = SqlFuzzer::new(42).generate_script();
    assert_eq!(first, second);
    assert!(!first.is_empty());
}

#[test]
fn different_seeds_generate_different_scripts() {
    assert_ne!(
        SqlFuzzer::new(1).generate_script(),
        SqlFuzzer::new(2).generate_script()
    );
}

#[test]
fn generated_sql_parses_with_rusty_sql() {
    for seed in 0..100 {
        let sql = SqlFuzzer::new(seed).generate_script_with_statements(6);
        if let Err(error) = parse_sql(&sql) {
            panic!("seed {seed} produced unparsable SQL: {error}\n{sql}");
        }
    }
}

#[test]
fn schema_is_emitted_first() {
    let sql = SqlFuzzer::new(3).generate_script();
    assert!(sql.starts_with("DROP TABLE IF EXISTS fuzz_int;"), "{sql}");
    assert!(sql.contains("CREATE TABLE fuzz_text"), "{sql}");
    assert!(sql.contains("INSERT INTO fuzz_int"), "{sql}");
    assert!(sql.contains("CREATE TABLE fuzz_empty"), "{sql}");
}

#[test]
fn custom_schema_replaces_the_builtin_prefix() {
    let sql = SqlFuzzer::new(1).generate_script_with_schema("CREATE TABLE custom (x int);\n", 2);
    assert!(sql.starts_with("CREATE TABLE custom (x int);\n"), "{sql}");
    assert!(!sql.contains("CREATE TABLE fuzz_int"), "{sql}");
}

#[test]
fn grammar_covers_the_expected_constructs() {
    let mut all = String::new();
    for seed in 0..300 {
        all.push_str(&SqlFuzzer::new(seed).generate_script_with_statements(8));
        all.push('\n');
    }
    for needle in [
        "SELECT",
        "INSERT INTO",
        "UPDATE ",
        "DELETE FROM",
        "JOIN",
        " WHERE ",
        "GROUP BY",
        "HAVING",
        "ORDER BY",
        "LIMIT",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "WITH cte_",
        "OVER (",
        "PARTITION BY",
        "CASE",
        "COALESCE",
        "BETWEEN",
        "LIKE",
        " IN (",
        "EXISTS (",
        "DISTINCT",
        "FILTER (WHERE",
        "CAST(",
        "CREATE INDEX",
        "TRUNCATE",
    ] {
        assert!(all.contains(needle), "generator never produced {needle}");
    }
}

#[test]
fn driver_detects_divergence_and_saves_a_failure() {
    let dir = TempDir::new("driver_divergence");
    let candidate = diverging_candidate(&dir);
    let config = fuzz_config(&dir, "cat", &candidate, 1);
    let report = run_fuzz(&config).expect("fuzz");
    assert_eq!(report.iterations, 1);
    assert_eq!(report.failures.len(), 1);
    assert!(!report.success());
    let failure = &report.failures[0];
    assert!(failure.sql_path.is_file());
    assert!(failure.expected_path.is_file());
    assert!(failure.actual_path.is_file());
    let sql = fs::read_to_string(&failure.sql_path).expect("sql");
    assert!(sql.contains("fuzz_int"), "{sql}");
    let expected = fs::read_to_string(&failure.expected_path).expect("expected");
    let actual = fs::read_to_string(&failure.actual_path).expect("actual");
    assert_ne!(expected, actual);
    assert!(actual.contains("DIVERGED"), "{actual}");
}

#[test]
fn driver_accepts_identical_commands() {
    let dir = TempDir::new("driver_same");
    let config = fuzz_config(&dir, "cat", "cat", 3);
    let report = run_fuzz(&config).expect("fuzz");
    assert_eq!(report.iterations, 3);
    assert!(report.failures.is_empty());
    assert!(report.success());
    assert!(report.render().contains("0 divergences"));
}

#[test]
fn driver_is_reproducible_for_a_seed() {
    let dir = TempDir::new("driver_repro");
    let candidate = diverging_candidate(&dir);
    let first = run_fuzz(&fuzz_config(&dir, "cat", &candidate, 1)).expect("first");
    let second = run_fuzz(&fuzz_config(&dir, "cat", &candidate, 1)).expect("second");
    let read = |failure: &rusty_testkit::fuzz_driver::Failure| {
        (
            fs::read_to_string(&failure.sql_path).expect("sql"),
            fs::read_to_string(&failure.expected_path).expect("expected"),
            fs::read_to_string(&failure.actual_path).expect("actual"),
        )
    };
    assert_eq!(read(&first.failures[0]), read(&second.failures[0]));
}

#[test]
fn keep_going_collects_every_failure() {
    let dir = TempDir::new("driver_keep_going");
    let candidate = diverging_candidate(&dir);
    let mut config = fuzz_config(&dir, "cat", &candidate, 3);
    config.keep_going = true;
    let report = run_fuzz(&config).expect("fuzz");
    assert_eq!(report.failures.len(), 3);

    let mut stop_early = fuzz_config(&dir, "cat", &candidate, 3);
    stop_early.keep_going = false;
    let report = run_fuzz(&stop_early).expect("fuzz");
    assert_eq!(report.failures.len(), 1);
}

#[test]
fn replay_renders_the_saved_failure_deterministically() {
    let dir = TempDir::new("replay_render");
    let candidate = diverging_candidate(&dir);
    let report = run_fuzz(&fuzz_config(&dir, "cat", &candidate, 1)).expect("fuzz");
    let path = &report.failures[0].sql_path;
    let first = replay(path).expect("first replay");
    let second = replay(path).expect("second replay");
    assert!(first.diverged());
    assert_eq!(first.render(), second.render());
    assert!(first.render().contains("-- diff --"), "{}", first.render());
    assert!(first.render().contains("DIVERGED"));
}

#[test]
fn replay_requires_expected_and_actual_sidecars() {
    let dir = TempDir::new("replay_missing");
    let path = dir.write("lonely.sql", "SELECT 1;\n");
    let error = replay(&path).expect_err("missing sidecars");
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn binary_fuzz_then_replay_round_trip() {
    let dir = TempDir::new("binary_round_trip");
    let candidate = diverging_candidate(&dir);
    let output = Command::new(BIN)
        .current_dir(dir.path())
        .args([
            "fuzz",
            "--seed",
            "7",
            "--iterations",
            "1",
            "--reference-cmd",
            "cat",
            "--candidate-cmd",
            &candidate,
        ])
        .output()
        .expect("run fuzz");
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(text.contains("1 divergences"), "{text}");
    let saved = dir.path().join("tmp/fuzz-failures/7.sql");
    assert!(saved.is_file(), "missing {}", saved.display());

    let replay_output = Command::new(BIN)
        .current_dir(dir.path())
        .args(["replay", "tmp/fuzz-failures/7.sql"])
        .output()
        .expect("run replay");
    assert!(!replay_output.status.success());
    let text = stdout(&replay_output);
    assert!(text.contains("-- SQL --"), "{text}");
    assert!(text.contains("-- diff --"), "{text}");
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}
