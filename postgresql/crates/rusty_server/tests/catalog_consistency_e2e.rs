//! End-to-end tests for catalog introspection parity in `pg_proc`,
//! `pg_attribute`, `pg_opclass` and `pg_cast`.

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
            "rusty_server_catalog_consistency_{}_{}",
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
fn pg_proc_exposes_standard_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT prosecdef, proleakproof, proretset, procost, prorows, proparallel \
         FROM pg_proc WHERE proname = 'int4pl'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("100"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 0, 5).as_deref(), Some("u"));

    let results = run(
        &mut client,
        "SELECT prosecdef FROM pg_proc WHERE proname = 'abs' LIMIT 1",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn user_function_has_default_proc_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION my_f(a int) RETURNS int LANGUAGE sql AS 'SELECT a + 1'",
    );

    let results = run(
        &mut client,
        "SELECT proisstrict, prosecdef, proparallel FROM pg_proc WHERE proname = 'my_f'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("u"));

    run(&mut client, "DROP FUNCTION my_f(int)");
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'my_f'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_attribute_exposes_standard_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT attlen, atthasdef, attidentity, attgenerated FROM pg_attribute LIMIT 1",
    );
    assert_eq!(results[0].rows.len(), 1);

    run(&mut client, "CREATE TABLE t (id int DEFAULT 1, label text)");
    let results = run(
        &mut client,
        "SELECT attlen, atthasdef FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 't' AND a.attname::text = 'id'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT attlen FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 't' AND a.attname::text = 'label'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("-1"));

    run(
        &mut client,
        "CREATE TABLE ti (k int GENERATED ALWAYS AS IDENTITY, v text)",
    );
    let results = run(
        &mut client,
        "SELECT attidentity FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 'ti' AND a.attname::text = 'k'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a"));

    run(
        &mut client,
        "CREATE TABLE tg (a int, s int GENERATED ALWAYS AS (a * 2) STORED, \
         v int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    let results = run(
        &mut client,
        "SELECT attname, attgenerated FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 'tg' AND a.attname::text IN ('s', 'v') ORDER BY attname",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("s"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("v"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("s"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("v"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_opclass_and_pg_cast_are_populated() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT count(*) FROM pg_opclass");
    let opclass_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(opclass_count > 0, "expected opclasses, got {opclass_count}");

    let results = run(
        &mut client,
        "SELECT opcname FROM pg_opclass WHERE opcname = 'int4_ops' AND opcmethod = 403",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("int4_ops"));

    let results = run(
        &mut client,
        "SELECT opcname FROM pg_opclass WHERE opcname = 'int4_ops' AND opcmethod = 405",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("int4_ops"));

    let results = run(
        &mut client,
        "SELECT opcname FROM pg_opclass WHERE opcname = 'text_ops' AND opcmethod = 403",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("text_ops"));

    let results = run(&mut client, "SELECT count(*) FROM pg_cast");
    let cast_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(cast_count > 0, "expected casts, got {cast_count}");

    let results = run(
        &mut client,
        "SELECT castcontext, castmethod, castfunc FROM pg_cast \
         WHERE castsource = 23 AND casttarget = 20",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("i"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    let castfunc = text(&results[0], 0, 2).expect("castfunc value");
    assert!(
        castfunc.parse::<u32>().expect("castfunc is an OID") > 0,
        "expected a cast function OID, got {castfunc}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
