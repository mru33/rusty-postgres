//! End-to-end tests for pattern/regex `ANY`/`ALL` and `INSERT ... OVERRIDING`.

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
            "rusty_server_expr_leftovers_{}_{}",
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

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    text(&results[0], 0, 0)
}

#[test]
fn like_ilike_similar_and_regex_support_any_all_arrays() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let cases = [
        ("SELECT 'abc' LIKE ANY (ARRAY['a%','b%'])", Some("t")),
        ("SELECT 'abc' LIKE ALL (ARRAY['a%','%c'])", Some("t")),
        ("SELECT 'abc' LIKE ALL (ARRAY['a%','b'])", Some("f")),
        ("SELECT 'ABC' ILIKE ANY (ARRAY['a%','x%'])", Some("t")),
        ("SELECT 'abc' NOT LIKE ANY (ARRAY['x%','y%'])", Some("t")),
        ("SELECT 'abc' NOT LIKE ALL (ARRAY['x%','y%'])", Some("t")),
        ("SELECT 'abc' LIKE ANY (ARRAY['x%', NULL])", None),
        ("SELECT 'abc' LIKE ALL (ARRAY['a%', NULL])", None),
        ("SELECT 'abc' SIMILAR TO ANY (ARRAY['a%','b%'])", Some("t")),
        (
            "SELECT 'abc' SIMILAR TO ALL (ARRAY['a%','%c'])",
            Some("t"),
        ),
        (
            "SELECT 'abc' NOT SIMILAR TO ANY (ARRAY['x%','y%'])",
            Some("t"),
        ),
        (
            "SELECT 'abc' NOT ILIKE ANY (ARRAY['X%','Y%'])",
            Some("t"),
        ),
        ("SELECT 'abc' ~ ANY (ARRAY['^a','^b'])", Some("t")),
        ("SELECT 'abc' ~ ALL (ARRAY['^a','c$'])", Some("t")),
        ("SELECT 'xyz' ~* ANY (ARRAY['^A'])", Some("f")),
        ("SELECT 'abc' !~ ANY (ARRAY['z'])", Some("t")),
        ("SELECT 'abc' !~* ALL (ARRAY['Z', '^x'])", Some("t")),
        ("SELECT 'abc' ~ ANY (ARRAY['^a', NULL])", Some("t")),
        ("SELECT 'xyz' ~ ANY (ARRAY['^a', NULL])", None),
        // NOT LIKE is the `!~~` operator applied to each element, so ANY
        // succeeds when any element does not match.
        (
            "SELECT 'abc' NOT LIKE ANY (ARRAY['a%','x%'])",
            Some("t"),
        ),
        (
            "SELECT 'abc' NOT LIKE ALL (ARRAY['a%','x%'])",
            Some("f"),
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(scalar(&mut client, sql).as_deref(), expected, "{sql}");
    }

    // Empty arrays follow PostgreSQL's ANY/ALL identities.
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' LIKE ANY (ARRAY[])").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'abc' LIKE ALL (ARRAY[])").as_deref(),
        Some("t")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn like_and_regex_any_all_work_in_table_queries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE words (name text)");
    run(&mut client, "INSERT INTO words VALUES ('abc'), ('xyz')");

    let results = run(
        &mut client,
        "SELECT name LIKE ANY (ARRAY['a%','b%']) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT name ILIKE ALL (ARRAY['A%','%C']) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT name ~ ANY (ARRAY['^a','^b']) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT name ~ ALL (ARRAY['^a','c$']) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT name NOT LIKE ANY (ARRAY['x%','y%']) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("t"));

    // NULL semantics in the executor path too.
    let results = run(
        &mut client,
        "SELECT name LIKE ANY (ARRAY['a%', NULL]) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0), None);

    let results = run(
        &mut client,
        "SELECT name LIKE ALL (ARRAY['a%', NULL]) FROM words ORDER BY name",
    );
    assert_eq!(text(&results[0], 0, 0), None);
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("f"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn insert_overriding_system_and_user_value_for_identity_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE ident (id int GENERATED ALWAYS AS IDENTITY, v text)",
    );
    run(&mut client, "INSERT INTO ident (v) VALUES ('a')");
    run(
        &mut client,
        "INSERT INTO ident (id, v) OVERRIDING SYSTEM VALUE VALUES (10, 'b')",
    );
    run(&mut client, "INSERT INTO ident (v) VALUES ('c')");
    let error = client
        .simple_query("INSERT INTO ident (id, v) VALUES (20, 'd')")
        .expect_err("explicit ALWAYS identity value is still rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));

    let results = run(&mut client, "SELECT id, v FROM ident ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("c"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("10"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("b"));

    // OVERRIDING SYSTEM VALUE also works for INSERT ... SELECT.
    run(
        &mut client,
        "INSERT INTO ident (id, v) OVERRIDING SYSTEM VALUE SELECT 30, 'e'",
    );
    assert_eq!(
        scalar(&mut client, "SELECT id FROM ident WHERE v = 'e'").as_deref(),
        Some("30")
    );

    // Updating an ALWAYS identity column to a non-DEFAULT value still fails.
    let error = client
        .simple_query("UPDATE ident SET id = 99 WHERE v = 'a'")
        .expect_err("always identity update is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));

    run(
        &mut client,
        "CREATE TABLE ident2 (id int GENERATED BY DEFAULT AS IDENTITY, v text)",
    );
    run(&mut client, "INSERT INTO ident2 (v) VALUES ('a')");
    run(
        &mut client,
        "INSERT INTO ident2 (id, v) OVERRIDING USER VALUE VALUES (50, 'b')",
    );
    run(&mut client, "INSERT INTO ident2 (id, v) VALUES (50, 'c')");
    run(
        &mut client,
        "INSERT INTO ident2 (id, v) OVERRIDING USER VALUE SELECT 70, 'd'",
    );
    let results = run(&mut client, "SELECT id, v FROM ident2 ORDER BY id");
    assert_eq!(results[0].rows.len(), 4);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("d"));
    assert_eq!(text(&results[0], 3, 0).as_deref(), Some("50"));
    assert_eq!(text(&results[0], 3, 1).as_deref(), Some("c"));

    // OVERRIDING SYSTEM VALUE on a BY DEFAULT identity column has no effect.
    run(
        &mut client,
        "INSERT INTO ident2 (id, v) OVERRIDING SYSTEM VALUE VALUES (60, 'e')",
    );
    assert_eq!(
        scalar(&mut client, "SELECT id FROM ident2 WHERE v = 'e'").as_deref(),
        Some("60")
    );

    // OVERRIDING USER VALUE on an ALWAYS identity ignores the supplied value.
    run(
        &mut client,
        "CREATE TABLE ident3 (id int GENERATED ALWAYS AS IDENTITY, v text)",
    );
    run(
        &mut client,
        "INSERT INTO ident3 (id, v) OVERRIDING USER VALUE VALUES (80, 'a')",
    );
    assert_eq!(
        scalar(&mut client, "SELECT id FROM ident3 WHERE v = 'a'").as_deref(),
        Some("1")
    );

    // The clause is accepted and ignored for tables without identity columns.
    run(&mut client, "CREATE TABLE plain (a int)");
    run(
        &mut client,
        "INSERT INTO plain (a) OVERRIDING SYSTEM VALUE VALUES (1)",
    );
    assert_eq!(scalar(&mut client, "SELECT a FROM plain").as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
