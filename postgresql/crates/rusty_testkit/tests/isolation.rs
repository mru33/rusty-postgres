//! End-to-end tests for the isolation runner.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::TempDir;
use rusty_testkit::command::CommandSpec;
use rusty_testkit::isolation_runner::{IsolationConfig, run_isolation};

fn base_config(dir: &TempDir, template: &str) -> IsolationConfig {
    IsolationConfig {
        inputdir: dir.path().join("iso"),
        expected: dir.path().join("iso/expected"),
        actual: Some(dir.path().join("iso/results")),
        schedule: dir.path().join("iso/schedule"),
        command: CommandSpec::parse(template).expect("valid command"),
        max_connections: 1,
        capture: false,
        blocked_timeout: Duration::from_secs(2),
        deadline: Duration::from_secs(5),
        ignores: Vec::new(),
        output_limit: 1 << 20,
    }
}

fn write_spec(dir: &TempDir, name: &str, text: &str) {
    dir.write(&format!("iso/specs/{name}.spec"), text);
}

fn write_schedule(dir: &TempDir, names: &[&str]) {
    let mut text = String::new();
    for name in names {
        text.push_str(&format!("test: {name}\n"));
    }
    dir.write("iso/schedule", &text);
}

fn script(dir: &TempDir, name: &str, body: &str) -> PathBuf {
    let path = dir.write(name, &format!("#!/bin/sh\n{body}\n"));
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("chmod");
    path
}

fn actual_text(dir: &TempDir, name: &str) -> String {
    fs::read_to_string(dir.path().join(format!("iso/results/{name}.out"))).expect("actual output")
}

#[test]
fn capture_then_compare_with_cat() {
    let dir = TempDir::new("iso_capture");
    write_spec(
        &dir,
        "basic",
        "session s1\nstep s1a { SELECT 1; }\npermutation s1a\n",
    );
    write_schedule(&dir, &["basic"]);

    let mut config = base_config(&dir, "cat");
    config.capture = true;
    let report = run_isolation(&config).expect("capture");
    assert!(report.success(), "{}", report.render());
    let expected = fs::read_to_string(dir.path().join("iso/expected/basic.out")).expect("expected");
    assert!(expected.contains("starting permutation: s1a"), "{expected}");
    assert!(expected.contains("step s1a: SELECT 1;"), "{expected}");

    config.capture = false;
    let report = run_isolation(&config).expect("compare");
    assert!(report.success(), "{}", report.render());
    assert!(
        report.render().contains("# 1 tests, 1 passed"),
        "{}",
        report.render()
    );
}

#[test]
fn actual_output_keeps_statement_annotations() {
    let dir = TempDir::new("iso_annotations");
    write_spec(
        &dir,
        "basic",
        "session s1\nstep s1a { SELECT 1; }\npermutation s1a\n",
    );
    write_schedule(&dir, &["basic"]);
    let mut config = base_config(&dir, "cat");
    config.capture = true;
    run_isolation(&config).expect("capture");
    let actual = actual_text(&dir, "basic");
    assert!(actual.contains("statement ok"), "{actual}");
}

#[test]
fn error_step_is_annotated() {
    let dir = TempDir::new("iso_error");
    let command = script(
        &dir,
        "fake.sh",
        "while IFS= read -r line; do\n\
           case \"$line\" in\n\
             *__RUSTY_DONE_*) printf '%s\\n' \"$line\" ;;\n\
             ERROR*) printf 'ERROR: boom\\n' ;;\n\
             *) printf 'ok\\n' ;;\n\
           esac\n\
         done",
    );
    write_spec(
        &dir,
        "bad",
        "session s1\nstep s1a { ERROR; }\npermutation s1a\n",
    );
    write_schedule(&dir, &["bad"]);
    let mut config = base_config(&dir, &format!("'{}'", command.display()));
    config.capture = true;
    run_isolation(&config).expect("capture");
    let actual = actual_text(&dir, "bad");
    assert!(actual.contains("statement error"), "{actual}");
    assert!(
        actual.contains("error in steps s1a: ERROR: boom"),
        "{actual}"
    );
}

#[test]
fn blocked_step_is_reported_and_completed() {
    let dir = TempDir::new("iso_blocked");
    let command = script(
        &dir,
        "fake.sh",
        "while IFS= read -r line; do\n\
           case \"$line\" in\n\
             *__RUSTY_DONE_*) printf '%s\\n' \"$line\" ;;\n\
             BLOCK*) sleep 0.4; printf 'blocked result\\n' ;;\n\
             *) printf 'result: %s\\n' \"$line\" ;;\n\
           esac\n\
         done",
    );
    write_spec(
        &dir,
        "blocking",
        "session s1\nstep s1b { BLOCK; }\nsession s2\nstep s2a { SELECT 2; }\n\
         permutation s1b s2a\n",
    );
    write_schedule(&dir, &["blocking"]);
    let mut config = base_config(&dir, &format!("'{}'", command.display()));
    config.capture = true;
    config.blocked_timeout = Duration::from_millis(100);
    run_isolation(&config).expect("capture");
    let actual = actual_text(&dir, "blocking");
    let waiting = actual
        .find("step s1b: BLOCK; <waiting ...>")
        .expect("waiting");
    let second = actual.find("step s2a: SELECT 2;").expect("second step");
    let completed = actual.find("step s1b: <... completed>").expect("completed");
    assert!(waiting < second && second < completed, "{actual}");
    assert!(actual.contains("blocked result"), "{actual}");
}

#[test]
fn deadline_cancels_a_stuck_permutation() {
    let dir = TempDir::new("iso_deadline");
    let command = script(
        &dir,
        "fake.sh",
        "while IFS= read -r line; do\n\
           case \"$line\" in\n\
             *__RUSTY_DONE_*) printf '%s\\n' \"$line\" ;;\n\
             HANG*) exec sleep 30 ;;\n\
             *) printf 'ok\\n' ;;\n\
           esac\n\
         done",
    );
    write_spec(
        &dir,
        "hang",
        "session s1\nstep s1h { HANG; }\npermutation s1h\n",
    );
    write_schedule(&dir, &["hang"]);
    let mut config = base_config(&dir, &format!("'{}'", command.display()));
    config.capture = true;
    config.blocked_timeout = Duration::from_millis(50);
    config.deadline = Duration::from_millis(300);
    let start = Instant::now();
    let report = run_isolation(&config).expect("run");
    let elapsed = start.elapsed();
    assert!(!report.success());
    let actual = actual_text(&dir, "hang");
    assert!(actual.contains("error:"), "{actual}");
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

#[test]
fn compare_reports_a_diff() {
    let dir = TempDir::new("iso_diff");
    write_spec(
        &dir,
        "basic",
        "session s1\nstep s1a { SELECT 1; }\npermutation s1a\n",
    );
    write_schedule(&dir, &["basic"]);
    dir.write("iso/expected/basic.out", "not what happened\n");
    let config = base_config(&dir, "cat");
    let report = run_isolation(&config).expect("compare");
    assert!(!report.success());
    let text = report.render();
    assert!(text.contains("FAIL basic"), "{text}");
    assert!(text.contains("--- expected/basic.out"), "{text}");
    assert!(text.contains("+++ actual/basic.out"), "{text}");
}

#[test]
fn ignored_specs_are_skipped() {
    let dir = TempDir::new("iso_ignore");
    for name in ["a", "b"] {
        write_spec(
            &dir,
            name,
            &format!("session s1\nstep {name}1 {{ SELECT 1; }}\npermutation {name}1\n"),
        );
    }
    write_schedule(&dir, &["a", "b"]);
    let mut config = base_config(&dir, "cat");
    config.capture = true;
    config.ignores = vec!["b".to_string()];
    let report = run_isolation(&config).expect("run");
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].name, "a");
    assert!(!dir.path().join("iso/expected/b.out").exists());
}

#[test]
fn global_steps_use_the_control_session() {
    let dir = TempDir::new("iso_global");
    write_spec(&dir, "global", "step g1 { SELECT 9; }\npermutation g1\n");
    write_schedule(&dir, &["global"]);
    let mut config = base_config(&dir, "cat");
    config.capture = true;
    let report = run_isolation(&config).expect("run");
    assert!(report.success(), "{}", report.render());
    let expected = fs::read_to_string(dir.path().join("iso/expected/global.out")).expect("golden");
    assert!(expected.contains("step g1: SELECT 9;"), "{expected}");
}

#[test]
fn multiple_permutations_render_in_order() {
    let dir = TempDir::new("iso_permutations");
    write_spec(
        &dir,
        "many",
        "session s1\nstep a { SELECT 1; }\nstep b { SELECT 2; }\n\
         permutation a b\npermutation b a\n",
    );
    write_schedule(&dir, &["many"]);
    let mut config = base_config(&dir, "cat");
    config.capture = true;
    run_isolation(&config).expect("run");
    let actual = actual_text(&dir, "many");
    let first = actual.find("starting permutation: a b").expect("first");
    let second = actual.find("starting permutation: b a").expect("second");
    assert!(first < second, "{actual}");
}

#[test]
fn setup_and_teardown_run_in_order() {
    let dir = TempDir::new("iso_setup_order");
    let log = dir.path().join("order.log");
    let command = script(
        &dir,
        "fake.sh",
        &format!(
            "LOG='{}'\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 *__RUSTY_DONE_*) printf '%s\\n' \"$line\" ;;\n\
                 *) printf '%s\\n' \"$line\" >> \"$LOG\"; printf 'ok\\n' ;;\n\
               esac\n\
             done",
            log.display()
        ),
    );
    write_spec(
        &dir,
        "ordered",
        "setup { SETUP_MARKER; }\n\
         teardown { TEARDOWN_MARKER; }\n\
         session s1\n\
         setup { SESSION_SETUP_MARKER; }\n\
         step s1a { STEP_MARKER; }\n\
         teardown { SESSION_TEARDOWN_MARKER; }\n\
         permutation s1a\n",
    );
    write_schedule(&dir, &["ordered"]);
    let mut config = base_config(&dir, &format!("'{}'", command.display()));
    config.capture = true;
    run_isolation(&config).expect("run");
    let log = fs::read_to_string(&log).expect("log");
    let markers: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("MARKER"))
        .collect();
    let actual = actual_text(&dir, "ordered");
    assert_eq!(
        markers,
        vec![
            "SETUP_MARKER;",
            "SESSION_SETUP_MARKER;",
            "STEP_MARKER;",
            "SESSION_TEARDOWN_MARKER;",
            "TEARDOWN_MARKER;",
        ],
        "log:\n{log}\nactual:\n{actual}"
    );
}

#[test]
fn specs_run_with_parallel_connections() {
    let dir = TempDir::new("iso_parallel");
    for index in 0..4 {
        write_spec(
            &dir,
            &format!("p{index}"),
            &format!("session s1\nstep s{index} {{ SELECT {index}; }}\npermutation s{index}\n"),
        );
    }
    write_schedule(&dir, &["p0", "p1", "p2", "p3"]);
    let mut config = base_config(&dir, "cat");
    config.capture = true;
    config.max_connections = 4;
    let report = run_isolation(&config).expect("run");
    assert_eq!(report.summary.total, 4);
    assert_eq!(report.summary.passed, 4);
    for index in 0..4 {
        assert!(
            dir.path()
                .join(format!("iso/expected/p{index}.out"))
                .is_file()
        );
    }
}

#[test]
fn session_output_is_capped() {
    let dir = TempDir::new("iso_cap");
    let command = script(
        &dir,
        "fake.sh",
        "while IFS= read -r line; do\n\
           case \"$line\" in\n\
             *__RUSTY_DONE_*) printf '%s\\n' \"$line\" ;;\n\
             *) printf '%0100d\\n' 0 ;;\n\
           esac\n\
         done",
    );
    write_spec(
        &dir,
        "cap",
        "session s1\nstep s1a { SELECT 1; }\npermutation s1a\n",
    );
    write_schedule(&dir, &["cap"]);
    let mut config = base_config(&dir, &format!("'{}'", command.display()));
    config.capture = true;
    config.output_limit = 20;
    run_isolation(&config).expect("run");
    let actual = actual_text(&dir, "cap");
    assert!(actual.contains("-- output truncated --"), "{actual}");
}

#[test]
fn missing_spec_file_is_reported() {
    let dir = TempDir::new("iso_missing");
    write_schedule(&dir, &["absent"]);
    let config = base_config(&dir, "cat");
    let report = run_isolation(&config).expect("run");
    assert!(!report.success());
    assert!(
        report.render().contains("cannot read"),
        "{}",
        report.render()
    );
}
