//! End-to-end tests for the direct index fast path for simple UPDATE/DELETE.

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
            "rusty_server_fast_dml_{}_{}",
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
fn fast_update_delete_range_and_equality() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    client
        .simple_query("CREATE TABLE bench_items(id int4 primary key, v int4)")
        .unwrap();
    for i in 1..=10 {
        client.simple_query(&format!("INSERT INTO bench_items VALUES ({i}, {i})")).unwrap();
    }

    let updated = client
        .simple_query("UPDATE bench_items SET v = v + 1 WHERE id <= 3")
        .unwrap();
    assert_eq!(updated.last().unwrap().command_tag.as_deref(), Some("UPDATE 3"));

    let selected = client
        .simple_query("SELECT id, v FROM bench_items WHERE id <= 4 ORDER BY id")
        .unwrap();
    assert_eq!(
        rows(selected.last().unwrap()),
        vec![
            vec!["1".into(), "2".to_string()],
            vec!["2".into(), "3".to_string()],
            vec!["3".into(), "4".to_string()],
            vec!["4".into(), "4".to_string()],
        ]
    );

    let updated_eq = client
        .simple_query("UPDATE bench_items SET v = 99 WHERE id = 5")
        .unwrap();
    assert_eq!(updated_eq.last().unwrap().command_tag.as_deref(), Some("UPDATE 1"));
    let selected = client
        .simple_query("SELECT v FROM bench_items WHERE id = 5")
        .unwrap();
    assert_eq!(rows(selected.last().unwrap()), vec![vec!["99".to_string()]]);

    let deleted = client
        .simple_query("DELETE FROM bench_items WHERE id <= 2")
        .unwrap();
    assert_eq!(deleted.last().unwrap().command_tag.as_deref(), Some("DELETE 2"));
    let selected = client
        .simple_query("SELECT id FROM bench_items")
        .unwrap();
    let mut got = rows(selected.last().unwrap());
    got.sort_by_key(|r| r[0].parse::<i32>().unwrap());
    assert_eq!(
        got,
        vec![
            vec!["3".to_string()],
            vec!["4".to_string()],
            vec!["5".to_string()],
            vec!["6".to_string()],
            vec!["7".to_string()],
            vec!["8".to_string()],
            vec!["9".to_string()],
            vec!["10".to_string()],
        ]
    );

    let none = client
        .simple_query("DELETE FROM bench_items WHERE id = 999")
        .unwrap();
    assert_eq!(none.last().unwrap().command_tag.as_deref(), Some("DELETE 0"));

    handle.shutdown();
}

#[test]
fn fast_delete_range_visibility_after_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut c1 = connect(&handle);
    let mut c2 = connect(&handle);

    c1.simple_query("CREATE TABLE bench_delete(id int4 primary key, payload text)").unwrap();
    for i in 1..=5 {
        c1.simple_query(&format!("INSERT INTO bench_delete VALUES ({i}, 'x')")).unwrap();
    }

    c1.simple_query("BEGIN").unwrap();
    let deleted = c1.simple_query("DELETE FROM bench_delete WHERE id <= 2").unwrap();
    assert_eq!(deleted.last().unwrap().command_tag.as_deref(), Some("DELETE 2"));

    let c2_seen = c2.simple_query("SELECT count(*) FROM bench_delete").unwrap();
    assert_eq!(rows(c2_seen.last().unwrap()), vec![vec!["5".to_string()]]);

    c1.simple_query("COMMIT").unwrap();
    let c2_seen = c2.simple_query("SELECT count(*) FROM bench_delete").unwrap();
    assert_eq!(rows(c2_seen.last().unwrap()), vec![vec!["3".to_string()]]);

    handle.shutdown();
}
