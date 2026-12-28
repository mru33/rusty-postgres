//! End-to-end tests for `ORDER BY` and `DISTINCT` inside aggregate calls.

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
            "rusty_server_agg_order_{}_{}",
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
fn aggregate_order_by_and_distinct() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE a (id int, v text)");
    run(&mut client, "INSERT INTO a VALUES (1,'a'),(2,'b'),(3,'c')");

    // Controls.
    assert_eq!(
        scalar(&mut client, "SELECT array_agg(v) FROM a").as_deref(),
        Some("{a,b,c}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT json_agg(v) FROM a").as_deref(),
        Some("[\"a\",\"b\",\"c\"]")
    );
    let controls = run(
        &mut client,
        "SELECT count(DISTINCT id), sum(DISTINCT id), avg(DISTINCT id) FROM a",
    );
    assert_eq!(text(&controls[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&controls[0], 0, 1).as_deref(), Some("6"));
    assert_eq!(
        text(&controls[0], 0, 2).as_deref(),
        Some("2.0000000000000000")
    );

    // ORDER BY inside aggregate calls.
    assert_eq!(
        scalar(&mut client, "SELECT array_agg(v ORDER BY id DESC) FROM a").as_deref(),
        Some("{c,b,a}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT string_agg(v, ',' ORDER BY id DESC) FROM a"
        )
        .as_deref(),
        Some("c,b,a")
    );
    assert_eq!(
        scalar(&mut client, "SELECT json_agg(id ORDER BY id DESC) FROM a").as_deref(),
        Some("[3,2,1]")
    );
    assert_eq!(
        scalar(&mut client, "SELECT jsonb_agg(id ORDER BY id DESC) FROM a").as_deref(),
        Some("[3, 2, 1]")
    );

    // DISTINCT inside aggregate calls.
    assert_eq!(
        scalar(&mut client, "SELECT array_agg(DISTINCT v) FROM a").as_deref(),
        Some("{a,b,c}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT string_agg(DISTINCT v, ',') FROM a").as_deref(),
        Some("a,b,c")
    );

    // Combined DISTINCT and ORDER BY.
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_agg(DISTINCT v ORDER BY v DESC) FROM a"
        )
        .as_deref(),
        Some("{c,b,a}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT string_agg(DISTINCT v, ',' ORDER BY v DESC) FROM a"
        )
        .as_deref(),
        Some("c,b,a")
    );

    // FILTER together with aggregate ORDER BY.
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_agg(v ORDER BY id) FILTER (WHERE id > 1) FROM a"
        )
        .as_deref(),
        Some("{b,c}")
    );

    // DISTINCT removes duplicates, also when combined with ORDER BY.
    run(&mut client, "CREATE TABLE dup (id int, v text)");
    run(
        &mut client,
        "INSERT INTO dup VALUES (1,'a'),(2,'b'),(3,'a'),(4,'b')",
    );
    assert_eq!(
        scalar(&mut client, "SELECT array_agg(DISTINCT v) FROM dup").as_deref(),
        Some("{a,b}")
    );
    assert_eq!(
        scalar(&mut client, "SELECT string_agg(DISTINCT v, ',') FROM dup").as_deref(),
        Some("a,b")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_agg(DISTINCT v ORDER BY v DESC) FROM dup"
        )
        .as_deref(),
        Some("{b,a}")
    );

    // NULLS FIRST / NULLS LAST are honored per aggregate ORDER BY key.
    run(&mut client, "CREATE TABLE n (id int, v text)");
    run(&mut client, "INSERT INTO n VALUES (1,NULL),(2,'b'),(3,'a')");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_agg(v ORDER BY v ASC NULLS FIRST) FROM n"
        )
        .as_deref(),
        Some("{NULL,a,b}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_agg(v ORDER BY v DESC NULLS LAST) FROM n"
        )
        .as_deref(),
        Some("{b,a,NULL}")
    );

    // Each group orders its own rows.
    run(&mut client, "CREATE TABLE g (grp int, id int, v text)");
    run(
        &mut client,
        "INSERT INTO g VALUES (1,1,'a'),(1,2,'b'),(2,3,'x'),(2,4,'y')",
    );
    let grouped = run(
        &mut client,
        "SELECT grp, array_agg(v ORDER BY id DESC) FROM g GROUP BY grp ORDER BY grp",
    );
    assert_eq!(grouped[0].rows.len(), 2);
    assert_eq!(text(&grouped[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&grouped[0], 0, 1).as_deref(), Some("{b,a}"));
    assert_eq!(text(&grouped[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&grouped[0], 1, 1).as_deref(), Some("{y,x}"));

    // DISTINCT in a scalar function is still rejected.
    let error = client
        .simple_query("SELECT abs(DISTINCT -1)")
        .expect_err("DISTINCT is only valid in aggregate calls");
    assert_eq!(error.sqlstate(), Some("0A000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
