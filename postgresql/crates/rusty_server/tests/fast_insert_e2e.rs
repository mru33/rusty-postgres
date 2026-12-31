//! End-to-end tests for the direct fast path for simple multi-row VALUES INSERT.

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
            "rusty_server_fast_insert_{}_{}",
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

fn rows(result: &QueryResult) -> Vec<Vec<String>> {
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Some(bytes) => String::from_utf8_lossy(bytes).to_string(),
                    None => "NULL".to_string(),
                })
                .collect()
        })
        .collect()
}

#[test]
fn multi_row_values_insert_fast_path_shape() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    client
        .simple_query("CREATE TABLE t(id int8, v int4, name text)")
        .unwrap();

    let mut sql = String::from("INSERT INTO t(id, v, name) VALUES ");
    for i in 1..=200 {
        if i > 1 {
            sql.push_str(", ");
        }
        sql.push_str(&format!("({i}, {}, 'n{i}')", i * 10));
    }
    let tag = client.simple_query(&sql).unwrap();
    assert_eq!(tag.last().unwrap().command_tag.as_deref(), Some("INSERT 0 200"));

    let count = client
        .simple_query("SELECT count(*), min(id), max(id), sum(v) FROM t")
        .unwrap();
    assert_eq!(rows(count.last().unwrap()), vec![vec!["200".to_string(), "1".to_string(), "200".to_string(), "201000".to_string()]]);

    let sample = client
        .simple_query("SELECT id, v, name FROM t WHERE id IN (1, 100, 200) ORDER BY id")
        .unwrap();
    assert_eq!(
        rows(sample.last().unwrap()),
        vec![
            vec!["1".to_string(), "10".to_string(), "n1".to_string()],
            vec!["100".to_string(), "1000".to_string(), "n100".to_string()],
            vec!["200".to_string(), "2000".to_string(), "n200".to_string()],
        ]
    );

    client.simple_query("DROP TABLE t").unwrap();
    handle.shutdown();
}

#[test]
fn multi_row_values_insert_column_order_nulls_defaults() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    client
        .simple_query("CREATE TABLE t(a int4 DEFAULT 7, b text, c int4)")
        .unwrap();

    // column list in different order; omit a to use default
    let tag = client
        .simple_query("INSERT INTO t(c, b) VALUES (1, 'x'), (2, 'y'), (3, NULL)")
        .unwrap();
    assert_eq!(tag.last().unwrap().command_tag.as_deref(), Some("INSERT 0 3"));

    let out = client
        .simple_query("SELECT a, b, c FROM t ORDER BY c")
        .unwrap();
    assert_eq!(
        rows(out.last().unwrap()),
        vec![
            vec!["7".to_string(), "x".to_string(), "1".to_string()],
            vec!["7".to_string(), "y".to_string(), "2".to_string()],
            vec!["7".to_string(), "NULL".to_string(), "3".to_string()],
        ]
    );

    // explicit NULL
    client
        .simple_query("INSERT INTO t(a,b,c) VALUES (NULL, 'z', 4)")
        .unwrap();
    let out = client
        .simple_query("SELECT a, b, c FROM t WHERE c = 4")
        .unwrap();
    assert_eq!(rows(out.last().unwrap()), vec![vec!["NULL".to_string(), "z".to_string(), "4".to_string()]]);

    client.simple_query("DROP TABLE t").unwrap();
    handle.shutdown();
}

#[test]
fn multi_row_values_insert_fallback_cases_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    client
        .simple_query("CREATE TABLE t(id int4 primary key, v int4)")
        .unwrap();

    // expression requiring general eval (fallback) should still work
    client
        .simple_query("INSERT INTO t(id, v) VALUES (1, 1 + 1), (2, 2 + 2)")
        .unwrap();
    let out = client
        .simple_query("SELECT id, v FROM t ORDER BY id")
        .unwrap();
    assert_eq!(rows(out.last().unwrap()), vec![vec!["1".to_string(), "2".to_string()], vec!["2".to_string(), "4".to_string()]]);

    // RETURNING is not supported by fast path but must work
    let ret = client
        .simple_query("INSERT INTO t(id, v) VALUES (3, 30) RETURNING id, v")
        .unwrap();
    assert_eq!(rows(ret.last().unwrap()), vec![vec!["3".to_string(), "30".to_string()]]);

    // ON CONFLICT fallback
    let _conflict = client
        .simple_query("INSERT INTO t(id, v) VALUES (3, 99) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v")
        .unwrap();
    let out = client
        .simple_query("SELECT id, v FROM t WHERE id = 3")
        .unwrap();
    assert_eq!(rows(out.last().unwrap()), vec![vec!["3".to_string(), "99".to_string()]]);

    // INSERT ... SELECT fallback
    client
        .simple_query("CREATE TABLE t2(id int4, v int4)")
        .unwrap();
    client
        .simple_query("INSERT INTO t2(id, v) SELECT id, v FROM t WHERE id <= 2 ORDER BY id")
        .unwrap();
    let out = client
        .simple_query("SELECT id, v FROM t2 ORDER BY id")
        .unwrap();
    assert_eq!(rows(out.last().unwrap()), vec![vec!["1".to_string(), "2".to_string()], vec!["2".to_string(), "4".to_string()]]);

    client.simple_query("DROP TABLE t2").unwrap();
    client.simple_query("DROP TABLE t").unwrap();
    handle.shutdown();
}
