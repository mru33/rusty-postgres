//! End-to-end tests for the SQL/JSON `JSON_TABLE` table function.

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
            "rusty_server_json_table_{}_{}",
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

fn rows(result: &QueryResult) -> Vec<Vec<Option<String>>> {
    (0..result.rows.len())
        .map(|row| {
            (0..result.columns.len())
                .map(|column| text(result, row, column))
                .collect()
        })
        .collect()
}

#[test]
fn json_table_selects_rows_and_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":1},{\"a\":2}]', '$[*]' COLUMNS (a int PATH '$.a')) AS jt ORDER BY a",
    );
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "a");
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(rows(&results[0]), vec![vec![Some("1".to_owned())], vec![Some("2".to_owned())]]);

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":1,\"b\":\"x\"},{\"a\":2,\"b\":\"y\"}]', '$[*]' COLUMNS (a int PATH '$.a', b text PATH '$.b')) AS jt ORDER BY a",
    );
    assert_eq!(results[0].columns.len(), 2);
    assert_eq!(results[0].columns[0].name, "a");
    assert_eq!(results[0].columns[1].name, "b");
    assert_eq!(results[0].columns[1].type_oid, 25);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("x".to_owned())],
            vec![Some("2".to_owned()), Some("y".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_table_ordinality_and_missing_paths() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":1},{\"a\":2}]', '$[*]' COLUMNS (n FOR ORDINALITY, a int PATH '$.a')) AS jt ORDER BY n",
    );
    assert_eq!(results[0].columns.len(), 2);
    assert_eq!(results[0].columns[0].name, "n");
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("1".to_owned())],
            vec![Some("2".to_owned()), Some("2".to_owned())],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":1}]', '$[*]' COLUMNS (a int PATH '$.a', missing text PATH '$.missing')) AS jt",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_table_supports_filtering_ordering_aggregates_and_joins() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT jt.a FROM JSON_TABLE('[{\"a\":1},{\"a\":2}]', '$[*]' COLUMNS (a int PATH '$.a')) AS jt WHERE jt.a > 1",
    );
    assert_eq!(rows(&results[0]), vec![vec![Some("2".to_owned())]]);

    let results = run(
        &mut client,
        "SELECT count(*), sum(a) FROM JSON_TABLE('[{\"a\":1},{\"a\":2}]', '$[*]' COLUMNS (a int PATH '$.a')) AS jt",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("3"));

    let results = run(
        &mut client,
        "SELECT v.k, jt.a FROM (VALUES (1), (2)) AS v(k) JOIN JSON_TABLE('[{\"a\":1},{\"a\":2}]', '$[*]' COLUMNS (a int PATH '$.a')) AS jt ON jt.a = v.k ORDER BY v.k",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("1".to_owned())],
            vec![Some("2".to_owned()), Some("2".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_table_empty_and_null_handling() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[]', '$[*]' COLUMNS (a int PATH '$.a')) AS jt",
    );
    assert!(results[0].rows.is_empty());

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":null},{\"b\":2}]', '$[*]' COLUMNS (a int PATH '$.a', b int PATH '$.b', missing text PATH '$.missing')) AS jt",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![None, None, None],
            vec![None, Some("2".to_owned()), None],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"s\":\"x\",\"t\":true,\"arr\":[1,2],\"n\":2.5}]', '$[*]' COLUMNS (s text PATH '$.s', t bool PATH '$.t', arr jsonb PATH '$.arr', n numeric PATH '$.n')) AS jt",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("[1, 2]"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("2.5"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_table_error_and_behavior_handling() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Column conversion error: default NULL ON ERROR.
    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":\"bad\"}]', '$[*]' COLUMNS (a int PATH '$.a')) AS jt",
    );
    assert_eq!(rows(&results[0]), vec![vec![None]]);

    let error = client
        .simple_query(
            "SELECT * FROM JSON_TABLE('[{\"a\":\"bad\"}]', '$[*]' COLUMNS (a int PATH '$.a' ERROR ON ERROR)) AS jt",
        )
        .expect_err("column conversion error with ERROR ON ERROR");
    assert_eq!(error.sqlstate(), Some("22P02"));

    // Row path error: default EMPTY ON ERROR yields no rows.
    let results = run(
        &mut client,
        "SELECT * FROM JSON_TABLE('[{\"a\":1}]', 'strict $.missing' COLUMNS (a int PATH '$.a')) AS jt",
    );
    assert!(results[0].rows.is_empty());

    let error = client
        .simple_query(
            "SELECT * FROM JSON_TABLE('[{\"a\":1}]', 'strict $.missing' COLUMNS (a int PATH '$.a') ERROR ON ERROR) AS jt",
        )
        .expect_err("row path error with ERROR ON ERROR");
    assert_eq!(error.sqlstate(), Some("22023"));

    // Invalid context and path syntax report 22023.
    let error = client
        .simple_query(
            "SELECT * FROM JSON_TABLE('not json', '$[*]' COLUMNS (a int PATH '$.a')) AS jt",
        )
        .expect_err("invalid JSON context");
    assert_eq!(error.sqlstate(), Some("22023"));

    let input_error = client
        .simple_query(
            "SELECT * FROM JSON_TABLE('[{\"a\":1}]', '$[' COLUMNS (a int PATH '$.a')) AS jt",
        )
        .expect_err("invalid row path");
    assert_eq!(input_error.sqlstate(), Some("22023"));

    let error = client
        .simple_query(
            "SELECT * FROM JSON_TABLE('[{\"a\":1}]', '$[*]' COLUMNS (a int PATH '$[')) AS jt",
        )
        .expect_err("invalid column path");
    assert_eq!(error.sqlstate(), Some("22023"));

    // Non-constant context is rejected with 0A000.
    let error = client
        .simple_query(
            "SELECT * FROM (VALUES ('[{\"a\":1}]')) AS v(doc), LATERAL JSON_TABLE(doc, '$[*]' COLUMNS (a int PATH '$.a')) AS jt",
        )
        .expect_err("non-constant context");
    assert_eq!(error.sqlstate(), Some("0A000"));

    // JSON_TABLE in the target list remains unsupported.
    let error = client
        .simple_query(
            "SELECT JSON_TABLE('[{\"a\":1}]', '$[*]' COLUMNS (a int PATH '$.a'))",
        )
        .expect_err("JSON_TABLE in SELECT list");
    assert_eq!(error.sqlstate(), Some("0A000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_table_can_be_described_for_extended_protocol() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let statement = client
        .prepare(
            "jt",
            "SELECT * FROM JSON_TABLE('[{\"a\":1}]', '$[*]' COLUMNS (a int PATH '$.a', b text PATH '$.b')) AS jt",
            &[],
        )
        .expect("JSON_TABLE statement can be prepared");
    assert_eq!(statement.columns.len(), 2);
    assert_eq!(statement.columns[0].name, "a");
    assert_eq!(statement.columns[0].type_oid, 23);
    assert_eq!(statement.columns[1].name, "b");
    assert_eq!(statement.columns[1].type_oid, 25);
    client.close_prepared("jt").expect("close prepared");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
