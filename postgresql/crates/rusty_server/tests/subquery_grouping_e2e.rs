//! End-to-end tests for IN/NOT IN subqueries, MERGE and grouping sets.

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
            "rusty_server_subquery_grouping_{}_{}",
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
            (0..result.rows[row].len())
                .map(|column| text(result, row, column))
                .collect()
        })
        .collect()
}

fn setup(client: &mut Client) {
    run(client, "CREATE TABLE t (id int, name text)");
    run(client, "INSERT INTO t VALUES (1,'a'),(2,'b')");
}

#[test]
fn in_subquery_returns_matching_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    let results = run(
        &mut client,
        "SELECT * FROM t WHERE id IN (SELECT id FROM t) ORDER BY id",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("a".to_owned())],
            vec![Some("2".to_owned()), Some("b".to_owned())],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM t WHERE id IN (SELECT id FROM t WHERE id > 1) ORDER BY id",
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("2".to_owned()), Some("b".to_owned())]]
    );

    let results = run(
        &mut client,
        "SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE id > 10) ORDER BY id",
    );
    assert!(results[0].rows.is_empty());
}

#[test]
fn not_in_subquery_returns_non_matching_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    let results = run(
        &mut client,
        "SELECT id FROM t WHERE id NOT IN (SELECT id FROM t WHERE id = 1) ORDER BY id",
    );
    assert_eq!(rows(&results[0]), vec![vec![Some("2".to_owned())]]);
}

#[test]
fn in_and_not_in_with_null_in_subquery_follow_three_valued_logic() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);
    run(&mut client, "CREATE TABLE tn (id int)");
    run(&mut client, "INSERT INTO tn VALUES (1), (NULL), (3)");

    let results = run(
        &mut client,
        "SELECT id FROM t WHERE id IN (SELECT id FROM tn) ORDER BY id",
    );
    assert_eq!(rows(&results[0]), vec![vec![Some("1".to_owned())]]);

    let results = run(
        &mut client,
        "SELECT id FROM t WHERE id NOT IN (SELECT id FROM tn) ORDER BY id",
    );
    assert!(results[0].rows.is_empty());
}

#[test]
fn correlated_in_and_not_in_subqueries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);
    run(&mut client, "CREATE TABLE t2 (id int, name text)");
    run(&mut client, "INSERT INTO t2 VALUES (1,'a'),(1,'x'),(2,'z')");

    let results = run(
        &mut client,
        "SELECT id FROM t WHERE id IN \
         (SELECT id FROM t2 WHERE t2.name = t.name) ORDER BY id",
    );
    assert_eq!(rows(&results[0]), vec![vec![Some("1".to_owned())]]);

    let results = run(
        &mut client,
        "SELECT id FROM t WHERE id NOT IN \
         (SELECT id FROM t2 WHERE t2.name = t.name) ORDER BY id",
    );
    assert_eq!(rows(&results[0]), vec![vec![Some("2".to_owned())]]);
}

#[test]
fn merge_matched_updates_target_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    run(
        &mut client,
        "MERGE INTO t USING (VALUES (1,'z')) AS s(id,name) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET name = s.name \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.name)",
    );

    let results = run(&mut client, "SELECT id, name FROM t ORDER BY id");
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("z".to_owned())],
            vec![Some("2".to_owned()), Some("b".to_owned())],
        ]
    );
}

#[test]
fn merge_not_matched_inserts_source_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    run(
        &mut client,
        "MERGE INTO t USING (VALUES (3,'c')) AS s(id,name) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET name = s.name \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.name)",
    );

    let results = run(&mut client, "SELECT id, name FROM t ORDER BY id");
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("a".to_owned())],
            vec![Some("2".to_owned()), Some("b".to_owned())],
            vec![Some("3".to_owned()), Some("c".to_owned())],
        ]
    );
}

#[test]
fn rollup_cube_and_grouping_sets_execute() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    let expected = vec![
        vec![Some("1".to_owned()), Some("1".to_owned())],
        vec![Some("2".to_owned()), Some("1".to_owned())],
        vec![None, Some("2".to_owned())],
    ];
    for sql in [
        "SELECT id, count(*) FROM t GROUP BY ROLLUP (id) ORDER BY id",
        "SELECT id, count(*) FROM t GROUP BY CUBE (id) ORDER BY id",
        "SELECT id, count(*) FROM t GROUP BY GROUPING SETS ((id), ()) ORDER BY id",
    ] {
        let results = run(&mut client, sql);
        assert_eq!(rows(&results[0]), expected, "{sql}");
    }

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(rows(&results[0]), vec![vec![Some("2".to_owned())]]);
}

#[test]
fn grouping_function_reports_grouping_mask() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    let results = run(
        &mut client,
        "SELECT id, GROUPING(id), count(*) FROM t GROUP BY ROLLUP (id) ORDER BY id",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![
                Some("1".to_owned()),
                Some("0".to_owned()),
                Some("1".to_owned())
            ],
            vec![
                Some("2".to_owned()),
                Some("0".to_owned()),
                Some("1".to_owned())
            ],
            vec![None, Some("1".to_owned()), Some("2".to_owned())],
        ]
    );
}

#[test]
fn grouping_function_alone_works_with_rollup() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    let results = run(
        &mut client,
        "SELECT GROUPING(id) FROM t GROUP BY ROLLUP (id)",
    );
    let mut values: Vec<Option<String>> = results[0].rows.iter().map(|_| None).collect();
    for (row, value) in values.iter_mut().enumerate() {
        *value = text(&results[0], row, 0);
    }
    values.sort();
    assert_eq!(
        values,
        vec![
            Some("0".to_owned()),
            Some("0".to_owned()),
            Some("1".to_owned())
        ]
    );
}

#[test]
fn merge_updates_and_inserts_in_one_statement() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup(&mut client);

    run(
        &mut client,
        "MERGE INTO t USING (VALUES (1,'z'),(3,'c')) AS s(id,name) ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET name = s.name \
         WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.name)",
    );

    let results = run(&mut client, "SELECT id, name FROM t ORDER BY id");
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("z".to_owned())],
            vec![Some("2".to_owned()), Some("b".to_owned())],
            vec![Some("3".to_owned()), Some("c".to_owned())],
        ]
    );
}

#[test]
fn two_column_rollup_matches_postgresql_ordering() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE t2 (a int, b int)");
    run(&mut client, "INSERT INTO t2 VALUES (1,10),(1,20),(2,10)");

    let results = run(
        &mut client,
        "SELECT a, b, count(*) FROM t2 GROUP BY ROLLUP (a, b) ORDER BY a, b",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![
                Some("1".to_owned()),
                Some("10".to_owned()),
                Some("1".to_owned())
            ],
            vec![
                Some("1".to_owned()),
                Some("20".to_owned()),
                Some("1".to_owned())
            ],
            vec![Some("1".to_owned()), None, Some("2".to_owned())],
            vec![
                Some("2".to_owned()),
                Some("10".to_owned()),
                Some("1".to_owned())
            ],
            vec![Some("2".to_owned()), None, Some("1".to_owned())],
            vec![None, None, Some("3".to_owned())],
        ]
    );
}
