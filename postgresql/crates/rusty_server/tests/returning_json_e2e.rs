//! End-to-end tests for `RETURNING OLD/NEW`, `EXPLAIN (FORMAT JSON)` and
//! regular-expression function overloads.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_server_returning_json_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let mut options = Options::with_pgdata(&directory);
        options.username = Some("postgres".to_owned());
        options.auth_local = AuthMethod::Trust;
        options.auth_host = AuthMethod::Trust;
        options.no_locale = true;
        let mut input = Cursor::new(Vec::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        initialize(&options, &mut input, &mut out, &mut err).expect("initdb creates the cluster");
        Self { directory }
    }

    fn path(&self) -> &Path {
        &self.directory
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn start_server(cluster: &Cluster) -> ServerHandle {
    let mut config = Config::new();
    config.set("port", "0").expect("ephemeral port");
    config
        .set("listen_addresses", "127.0.0.1")
        .expect("loopback");
    config
        .set("unix_socket_directories", "")
        .expect("no unix socket");
    config
        .set(
            "data_directory",
            cluster.path().to_str().expect("utf-8 path"),
        )
        .expect("data directory");
    config.set("log_statement", "none").expect("quiet logs");
    Server::start(config).expect("server starts")
}

fn connect(handle: &ServerHandle) -> Client {
    let port = handle.local_addr().expect("TCP listener").port();
    let options = ClientOptions::new("postgres")
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    Client::connect(options).expect("client connects")
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn plan_text(result: &QueryResult) -> String {
    (0..result.rows.len())
        .map(|row| text(result, row, 0).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A minimal JSON syntax sanity check: balanced brackets/braces, balanced
/// quotes and no unescaped control characters in strings.
fn assert_valid_json(text: &str) {
    let trimmed = text.trim();
    assert!(
        trimmed.starts_with('[') || trimmed.starts_with('{'),
        "not a JSON container: {text}"
    );
    assert!(
        trimmed.ends_with(']') || trimmed.ends_with('}'),
        "unterminated JSON: {text}"
    );
    let mut stack = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for character in trimmed.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            } else {
                assert!(
                    character >= ' ',
                    "raw control character in JSON string: {text}"
                );
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '[' | '{' => stack.push(character),
            ']' => assert_eq!(stack.pop(), Some('['), "unbalanced JSON: {text}"),
            '}' => assert_eq!(stack.pop(), Some('{'), "unbalanced JSON: {text}"),
            _ => {}
        }
    }
    assert!(!in_string, "unterminated JSON string: {text}");
    assert!(stack.is_empty(), "unbalanced JSON: {text}");
}

#[test]
fn returning_old_new_insert_update_delete() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (a int, b int)");
    run(&mut client, "INSERT INTO t VALUES (1, 1), (2, 2)");

    // INSERT: OLD is NULL, NEW is the inserted row.
    let inserted = run(&mut client, "INSERT INTO t VALUES (7, 7) RETURNING OLD.a, NEW.a");
    assert_eq!(inserted[0].rows.len(), 1);
    assert_eq!(text(&inserted[0], 0, 0), None);
    assert_eq!(text(&inserted[0], 0, 1).as_deref(), Some("7"));

    let inserted_star =
        run(&mut client, "INSERT INTO t VALUES (8, 8) RETURNING OLD.*, NEW.*");
    assert_eq!(inserted_star[0].rows.len(), 1);
    assert_eq!(text(&inserted_star[0], 0, 0), None);
    assert_eq!(text(&inserted_star[0], 0, 1), None);
    assert_eq!(text(&inserted_star[0], 0, 2).as_deref(), Some("8"));
    assert_eq!(text(&inserted_star[0], 0, 3).as_deref(), Some("8"));

    // UPDATE: OLD is the row before, NEW is the row after.
    let updated = run(
        &mut client,
        "UPDATE t SET a = a + 20 WHERE a = 1 RETURNING OLD.a, NEW.a",
    );
    assert_eq!(updated[0].rows.len(), 1);
    assert_eq!(text(&updated[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&updated[0], 0, 1).as_deref(), Some("21"));

    let updated_star = run(
        &mut client,
        "UPDATE t SET a = a + 10 WHERE a = 2 RETURNING OLD.*, NEW.*",
    );
    assert_eq!(updated_star[0].rows.len(), 1);
    assert_eq!(text(&updated_star[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&updated_star[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&updated_star[0], 0, 2).as_deref(), Some("12"));
    assert_eq!(text(&updated_star[0], 0, 3).as_deref(), Some("2"));

    // DELETE: OLD is the deleted row, NEW is NULL.
    let deleted = run(
        &mut client,
        "DELETE FROM t WHERE a = 8 RETURNING OLD.a, NEW.a",
    );
    assert_eq!(deleted[0].rows.len(), 1);
    assert_eq!(text(&deleted[0], 0, 0).as_deref(), Some("8"));
    assert_eq!(text(&deleted[0], 0, 1), None);

    let deleted_star = run(&mut client, "DELETE FROM t WHERE a = 7 RETURNING OLD.*");
    assert_eq!(deleted_star[0].rows.len(), 1);
    assert_eq!(text(&deleted_star[0], 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&deleted_star[0], 0, 1).as_deref(), Some("7"));

    // Plain RETURNING * keeps its existing behavior for all three statements.
    let insert_star = run(&mut client, "INSERT INTO t VALUES (9, 9) RETURNING *");
    assert_eq!(insert_star[0].rows.len(), 1);
    assert_eq!(insert_star[0].columns.len(), 2);
    assert_eq!(text(&insert_star[0], 0, 0).as_deref(), Some("9"));
    assert_eq!(text(&insert_star[0], 0, 1).as_deref(), Some("9"));

    let update_star = run(&mut client, "UPDATE t SET b = 10 WHERE a = 12 RETURNING *");
    assert_eq!(update_star[0].rows.len(), 1);
    assert_eq!(text(&update_star[0], 0, 0).as_deref(), Some("12"));
    assert_eq!(text(&update_star[0], 0, 1).as_deref(), Some("10"));

    let delete_star = run(&mut client, "DELETE FROM t WHERE a = 9 RETURNING *");
    assert_eq!(delete_star[0].rows.len(), 1);
    assert_eq!(delete_star[0].columns.len(), 2);
    assert_eq!(text(&delete_star[0], 0, 0).as_deref(), Some("9"));
    assert_eq!(text(&delete_star[0], 0, 1).as_deref(), Some("9"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returning_old_new_on_conflict() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE oc (id int PRIMARY KEY, v int)");
    run(&mut client, "INSERT INTO oc VALUES (1, 10)");

    let updated = run(
        &mut client,
        "INSERT INTO oc VALUES (1, 20) ON CONFLICT (id) DO UPDATE SET v = excluded.v \
         RETURNING OLD.id, OLD.v, NEW.id, NEW.v",
    );
    assert_eq!(updated[0].rows.len(), 1);
    assert_eq!(text(&updated[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&updated[0], 0, 1).as_deref(), Some("10"));
    assert_eq!(text(&updated[0], 0, 2).as_deref(), Some("1"));
    assert_eq!(text(&updated[0], 0, 3).as_deref(), Some("20"));

    let inserted = run(
        &mut client,
        "INSERT INTO oc VALUES (2, 30) ON CONFLICT (id) DO UPDATE SET v = excluded.v \
         RETURNING OLD.id, NEW.id, NEW.v",
    );
    assert_eq!(inserted[0].rows.len(), 1);
    assert_eq!(text(&inserted[0], 0, 0), None);
    assert_eq!(text(&inserted[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&inserted[0], 0, 2).as_deref(), Some("30"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn explain_format_json_and_text() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Default EXPLAIN remains text.
    let text_plan = run(&mut client, "EXPLAIN SELECT 1");
    assert_eq!(text_plan[0].columns[0].name, "QUERY PLAN");
    let rendered = plan_text(&text_plan[0]);
    assert!(rendered.contains("Result"), "plan was: {rendered}");
    assert!(!rendered.trim_start().starts_with('['), "plan was: {rendered}");

    let format_text = run(&mut client, "EXPLAIN (FORMAT TEXT) SELECT 1");
    let rendered_text = plan_text(&format_text[0]);
    assert!(rendered_text.contains("Result"), "plan was: {rendered_text}");

    // FORMAT JSON for a constant select.
    let json = run(&mut client, "EXPLAIN (FORMAT JSON) SELECT 1");
    assert_eq!(json[0].columns[0].name, "QUERY PLAN");
    assert_eq!(json[0].rows.len(), 1);
    let plan = text(&json[0], 0, 0).expect("json plan text");
    assert_valid_json(&plan);
    assert!(plan.contains("\"Plan\""), "plan was: {plan}");
    assert!(plan.contains("\"Node Type\""), "plan was: {plan}");
    assert!(plan.contains("\"Result\""), "plan was: {plan}");
    assert!(plan.contains("\"Plan Rows\""), "plan was: {plan}");

    // FORMAT JSON over a table query.
    run(&mut client, "CREATE TABLE t (a int, b text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'x'), (2, 'y')");
    let json = run(
        &mut client,
        "EXPLAIN (FORMAT JSON) SELECT * FROM t WHERE a = 1",
    );
    let plan = plan_text(&json[0]);
    assert_valid_json(&plan);
    assert!(
        plan.contains("\"Seq Scan\"") || plan.contains("\"Index Scan\""),
        "plan was: {plan}"
    );
    assert!(plan.contains("\"Plan Rows\""), "plan was: {plan}");
    assert!(plan.contains("\"Node Type\""), "plan was: {plan}");

    // EXPLAIN ANALYZE with JSON includes actuals and timings.
    let json = run(&mut client, "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM t");
    let plan = plan_text(&json[0]);
    assert_valid_json(&plan);
    assert!(plan.contains("\"Actual Rows\""), "plan was: {plan}");
    assert!(plan.contains("\"Actual Loops\""), "plan was: {plan}");
    assert!(plan.contains("\"Planning Time\""), "plan was: {plan}");
    assert!(plan.contains("\"Execution Time\""), "plan was: {plan}");

    // Unsupported formats still report 0A000.
    let error = client
        .simple_query("EXPLAIN (FORMAT BOGUS) SELECT 1")
        .expect_err("unknown format is unsupported");
    assert_eq!(error.sqlstate(), Some("0A000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn regexp_function_overloads() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // regexp_replace: 3, 4 (flags / start), 5 (start, N) and 6 arguments.
    let cases = [
        ("SELECT regexp_replace('abc', 'a', 'b')", "bbc"),
        ("SELECT regexp_replace('abc', 'a', 'b', 'g')", "bbc"),
        ("SELECT regexp_replace('abc', 'a', 'b', 1, 0)", "bbc"),
        ("SELECT regexp_replace('aaa', 'a', 'b', 1, 2)", "aba"),
        ("SELECT regexp_replace('abcabc', 'a', 'x', 2)", "abcxbc"),
        ("SELECT regexp_replace('abc', '[a-c]', 'x', 'g')", "xxx"),
        ("SELECT regexp_replace('abc', '[A-C]', 'x', 'gi')", "xxx"),
        ("SELECT regexp_replace('aaa', 'a', 'b', 1, 0, 'g')", "bbb"),
        ("SELECT regexp_replace('aaa', 'a', 'b', 1, 2, 'g')", "aba"),
        ("SELECT regexp_replace('aaa', 'a', 'b', 2, 'g')", "abb"),
        // regexp_count
        ("SELECT regexp_count('abcabc', 'b')", "2"),
        ("SELECT regexp_count('abcabc', 'b', 4)", "1"),
        ("SELECT regexp_count('abcabc', 'b', 4, '')", "1"),
        ("SELECT regexp_count('ABCABC', 'b', 1, 'i')", "2"),
        // regexp_instr
        ("SELECT regexp_instr('abcabc', 'b')", "2"),
        ("SELECT regexp_instr('abcabc', 'b', 4)", "5"),
        ("SELECT regexp_instr('abcabc', 'b', 1, 2)", "5"),
        ("SELECT regexp_instr('abcabc', 'b', 1, 2, 1)", "6"),
        ("SELECT regexp_instr('ABCABC', 'b', 1, 2, 0, 'i')", "5"),
        ("SELECT regexp_instr('foobar', '(o+)(b)', 1, 1, 0, '', 2)", "4"),
        // regexp_substr
        ("SELECT regexp_substr('foobar', 'o+')", "oo"),
        ("SELECT regexp_substr('foobar', 'o+', 3)", "o"),
        ("SELECT regexp_substr('abcabc', 'b', 1, 2)", "b"),
        ("SELECT regexp_substr('abcabc', 'b', 4)", "b"),
        ("SELECT regexp_substr('foobar', 'o+', 1, 1, '', 0)", "oo"),
        ("SELECT regexp_substr('foobar', '(o+)(b)', 1, 1, '', 1)", "oo"),
        // regexp_like
        ("SELECT regexp_like('abc', 'b')", "t"),
        ("SELECT regexp_like('ABC', 'abc', 'i')", "t"),
        ("SELECT regexp_like('ABC', 'abc')", "f"),
    ];
    for (sql, expected) in cases {
        let result = run(&mut client, sql);
        assert_eq!(
            text(&result[0], 0, 0).as_deref(),
            Some(expected),
            "query: {sql}"
        );
    }

    // n must not be negative.
    let error = client
        .simple_query("SELECT regexp_replace('abc', 'a', 'b', 1, -1)")
        .expect_err("negative n is rejected");
    assert!(
        error.to_string().contains("invalid value for parameter \"n\""),
        "error was: {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
