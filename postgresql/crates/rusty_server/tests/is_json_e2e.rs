//! End-to-end tests for the `IS [NOT] JSON` predicate.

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
            "rusty_server_is_json_{}_{}",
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
fn constant_is_json_predicates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let cases = [
        ("SELECT '{\"a\":1}' IS JSON", Some("t")),
        ("SELECT '{\"a\":1}' IS NOT JSON", Some("f")),
        ("SELECT '[1]' IS JSON", Some("t")),
        ("SELECT '1' IS JSON", Some("t")),
        ("SELECT '\"x\"' IS JSON", Some("t")),
        ("SELECT 'null' IS JSON", Some("t")),
        ("SELECT 'not json' IS JSON", Some("f")),
        ("SELECT 'not json' IS NOT JSON", Some("t")),
        ("SELECT '' IS JSON", Some("f")),
        ("SELECT '{\"a\":1}' IS JSON VALUE", Some("t")),
        ("SELECT '1' IS JSON VALUE", Some("t")),
        ("SELECT '[1]' IS JSON VALUE", Some("t")),
        ("SELECT '{\"a\":1}' IS JSON OBJECT", Some("t")),
        ("SELECT '[1]' IS JSON OBJECT", Some("f")),
        ("SELECT '1' IS JSON OBJECT", Some("f")),
        ("SELECT '[1]' IS JSON ARRAY", Some("t")),
        ("SELECT '{\"a\":1}' IS JSON ARRAY", Some("f")),
        ("SELECT '1' IS JSON ARRAY", Some("f")),
        ("SELECT '\"x\"' IS JSON SCALAR", Some("t")),
        ("SELECT '1' IS JSON SCALAR", Some("t")),
        ("SELECT 'true' IS JSON SCALAR", Some("t")),
        ("SELECT 'null' IS JSON SCALAR", Some("t")),
        ("SELECT '{\"a\":1}' IS JSON SCALAR", Some("f")),
        ("SELECT '[1]' IS JSON SCALAR", Some("f")),
        ("SELECT '{\"a\":1}' IS JSON WITH UNIQUE KEYS", Some("t")),
        ("SELECT '{\"a\":1,\"a\":2}' IS JSON WITH UNIQUE KEYS", Some("f")),
        (
            "SELECT '{\"a\":{\"x\":1,\"x\":2}}' IS JSON WITH UNIQUE KEYS",
            Some("f"),
        ),
        (
            "SELECT '{\"a\":{\"x\":1,\"y\":2}}' IS JSON WITH UNIQUE KEYS",
            Some("t"),
        ),
        (
            "SELECT '[{\"a\":1},{\"a\":2}]' IS JSON WITH UNIQUE KEYS",
            Some("t"),
        ),
        (
            "SELECT '[{\"a\":1},{\"a\":2,\"a\":3}]' IS JSON WITH UNIQUE KEYS",
            Some("f"),
        ),
        (
            "SELECT '{\"a\":1,\"a\":2}' IS JSON WITHOUT UNIQUE KEYS",
            Some("t"),
        ),
        (
            "SELECT '{\"a\":1}' IS JSON OBJECT WITH UNIQUE KEYS",
            Some("t"),
        ),
        ("SELECT NULL::text IS JSON", None),
        ("SELECT NULL::json IS JSON", None),
        ("SELECT NULL::jsonb IS JSON", None),
        ("SELECT NULL IS JSON", None),
        ("SELECT NULL::text IS NOT JSON", None),
        ("SELECT NULL::json IS NOT JSON", None),
        ("SELECT '{\"a\":1}'::json IS JSON", Some("t")),
        ("SELECT '[1]'::jsonb IS JSON ARRAY", Some("t")),
    ];
    for (sql, expected) in cases {
        assert_eq!(scalar(&mut client, sql), expected.map(str::to_owned), "{sql}");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn is_json_on_table_columns_and_where() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE docs (id int, payload text); \
         INSERT INTO docs VALUES \
            (1, '{\"a\":1}'), \
            (2, '[1,2]'), \
            (3, 'not json'), \
            (4, NULL), \
            (5, '{\"a\":1,\"a\":2}')",
    );

    let results = run(
        &mut client,
        "SELECT payload IS JSON, payload IS JSON OBJECT, payload IS NOT JSON \
         FROM docs WHERE id = 1",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT id, payload IS JSON, payload IS JSON ARRAY, payload IS JSON OBJECT \
         FROM docs WHERE id = 2",
    );
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT payload IS JSON, payload IS NOT JSON FROM docs WHERE id = 3",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT payload IS JSON, payload IS NOT JSON FROM docs WHERE id = 4",
    );
    assert!(text(&results[0], 0, 0).is_none());
    assert!(text(&results[0], 0, 1).is_none());

    let results = run(
        &mut client,
        "SELECT payload IS JSON, payload IS JSON WITH UNIQUE KEYS FROM docs WHERE id = 5",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT id FROM docs WHERE payload IS JSON OBJECT ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("5"));

    let results = run(
        &mut client,
        "SELECT id FROM docs WHERE payload IS JSON ARRAY ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    // jsonb and json columns
    run(
        &mut client,
        "CREATE TABLE j (id int, v jsonb, j json); \
         INSERT INTO j VALUES (1, '{\"a\":1}', '{\"a\":1}'), \
                                (2, '[1]', '[1]'), \
                                (3, NULL, NULL)",
    );
    let results = run(
        &mut client,
        "SELECT v IS JSON, v IS JSON OBJECT, j IS JSON ARRAY, j IS JSON SCALAR \
         FROM j WHERE id = 1",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT v IS JSON WITH UNIQUE KEYS, j IS JSON WITH UNIQUE KEYS FROM j WHERE id = 1",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT id FROM j WHERE v IS JSON ARRAY ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "SELECT v IS JSON, j IS JSON FROM j WHERE id = 3");
    assert!(text(&results[0], 0, 0).is_none());
    assert!(text(&results[0], 0, 1).is_none());

    // `json` remains usable as a column name.
    run(&mut client, "CREATE TABLE kw (json int); INSERT INTO kw VALUES (7)");
    assert_eq!(
        scalar(&mut client, "SELECT json FROM kw").as_deref(),
        Some("7")
    );

    // View creation and round-trip through deparse.
    run(
        &mut client,
        "CREATE VIEW is_json_view AS \
         SELECT id, payload IS JSON OBJECT AS is_obj, \
                payload IS NOT JSON ARRAY WITH UNIQUE KEYS AS not_arr \
         FROM docs",
    );
    let results = run(
        &mut client,
        "SELECT is_obj, not_arr FROM is_json_view WHERE id = 1",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
