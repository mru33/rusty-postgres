//! End-to-end tests for data-modifying statements in `WITH` clauses.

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
            "rusty_server_dml_ctes_{}_{}",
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

#[test]
fn insert_cte_returns_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    let results = run(
        &mut client,
        "WITH ins AS (INSERT INTO t VALUES (1,'a'),(2,'b') RETURNING id, v) \
         SELECT id, v FROM ins ORDER BY id",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));
    assert_eq!(results[0].columns[0].name, "id");
    assert_eq!(results[0].columns[1].name, "v");

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
}

#[test]
fn update_cte_returns_rows_and_updates_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1,'a'),(2,'b')");

    let results = run(
        &mut client,
        "WITH upd AS (UPDATE t SET v = upper(v) WHERE id = 1 RETURNING id, v) \
         SELECT * FROM upd",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("A"));

    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("A"));

    // An update matching no rows yields an empty, correctly-shaped result.
    let results = run(
        &mut client,
        "WITH upd AS (UPDATE t SET v = 'z' WHERE id = 999 RETURNING id, v) \
         SELECT * FROM upd",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 0);
    assert_eq!(results[0].columns[0].name, "id");
    assert_eq!(results[0].columns[1].name, "v");
}

#[test]
fn delete_cte_returns_rows_and_deletes_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1,'a'),(2,'b')");

    let results = run(
        &mut client,
        "WITH del AS (DELETE FROM t WHERE id = 2 RETURNING id) SELECT * FROM del",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
}

#[test]
fn multiple_dml_ctes_execute() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1,'a'),(2,'b')");

    let results = run(
        &mut client,
        "WITH a AS (INSERT INTO t VALUES (3,'c') RETURNING id), \
              b AS (INSERT INTO t VALUES (4,'d') RETURNING id) \
         SELECT id FROM a UNION ALL SELECT id FROM b ORDER BY id",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("4"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
}

#[test]
fn unreferenced_dml_ctes_execute_once_with_snapshot_isolation() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1,'a'),(2,'b')");

    // The main query uses the pre-statement snapshot and cannot see row 9.
    let results = run(
        &mut client,
        "WITH ins AS (INSERT INTO t VALUES (9,'x') RETURNING *) SELECT count(*) FROM t",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 9");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x"));

    // A DML CTE without RETURNING still executes when unreferenced.
    let results = run(
        &mut client,
        "WITH ins AS (INSERT INTO t VALUES (10,'y')) SELECT count(*) FROM t",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
}

#[test]
fn dml_cte_with_select_cte() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");

    let results = run(
        &mut client,
        "WITH c AS (SELECT 1 AS k), \
              ins AS (INSERT INTO t VALUES (7,'g') RETURNING id) \
         SELECT k, id FROM c, ins",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("7"));

    // A DML CTE can read from an earlier SELECT CTE in the same WITH clause.
    let results = run(
        &mut client,
        "WITH c AS (SELECT 8 AS id, 'h' AS v), \
              ins AS (INSERT INTO t SELECT id, v FROM c RETURNING id, v) \
         SELECT * FROM ins",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("h"));

    // A DML CTE can also consume the RETURNING rows of an earlier DML CTE.
    let results = run(
        &mut client,
        "WITH a AS (INSERT INTO t VALUES (5,'e') RETURNING id, v), \
              b AS (INSERT INTO t SELECT id + 10, v FROM a RETURNING id, v) \
         SELECT * FROM b",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("15"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("e"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
}

#[test]
fn dml_cte_preserves_types_nulls_and_executes_once() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE typed (id int, flag bool, note text, day date) USING heap",
    );
    let results = run(
        &mut client,
        "WITH ins AS (INSERT INTO typed VALUES \
             (1, true, NULL, '2024-01-02'), (2, false, 'a''b', NULL) \
             RETURNING id, flag, note, day) \
         SELECT id, flag, note, day FROM ins ORDER BY id",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2), None);
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("2024-01-02"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some("a'b"));
    assert_eq!(text(&results[0], 1, 3), None);

    let results = run(
        &mut client,
        "WITH ins(x, y) AS (INSERT INTO typed VALUES (3, true, 'c', '2024-01-03') \
             RETURNING id, note) \
         SELECT x, y FROM ins",
    );
    assert_eq!(results[0].columns[0].name, "x");
    assert_eq!(results[0].columns[1].name, "y");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("c"));

    // Referencing the same DML CTE twice still executes the DML once.
    let results = run(
        &mut client,
        "WITH ins AS (INSERT INTO typed VALUES (4, true, 'd', '2024-01-04') \
             RETURNING id) \
         SELECT id FROM ins UNION ALL SELECT id FROM ins",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("4"));
    let results = run(&mut client, "SELECT count(*) FROM typed WHERE id = 4");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
}

#[test]
fn referencing_dml_cte_without_returning_is_an_error() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1,'a')");

    let error = client
        .simple_query("WITH ins AS (INSERT INTO t VALUES (10,'z')) SELECT * FROM ins")
        .expect_err("referencing a DML CTE without RETURNING fails");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error.to_string().contains("does not have a RETURNING clause"),
        "unexpected message: {error}"
    );

    // The statement fails before executing the DML CTE.
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
}
