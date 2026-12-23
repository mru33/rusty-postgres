//! End-to-end tests for the queryable system catalogs.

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
            "rusty_server_catalog_{}_{}",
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

fn column(result: &QueryResult, column: usize) -> Vec<Option<String>> {
    (0..result.rows.len())
        .map(|row| text(result, row, column))
        .collect()
}

#[test]
fn system_catalogs_track_ddl() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE people (id int, name text)");

    let results = run(
        &mut client,
        "SELECT relname, relkind FROM pg_class WHERE relname::text = 'people'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("people"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("r"));

    let results = run(
        &mut client,
        "SELECT n.nspname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname::text = 'people'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));

    for sql in [
        "SELECT attnum FROM pg_attribute LIMIT 1",
        "SELECT attnum, attname FROM pg_attribute LIMIT 1",
        "SELECT attnum, attname FROM pg_attribute ORDER BY attnum LIMIT 5",
    ] {
        match client.simple_query(sql) {
            Ok(results) => eprintln!("{sql}: {} rows", results[0].rows.len()),
            Err(error) => eprintln!("{sql}: ERROR {error}"),
        }
    }
    let direct = run(
        &mut client,
        "SELECT attnum, attname FROM pg_attribute ORDER BY attnum LIMIT 5",
    );
    assert!(!direct[0].rows.is_empty());

    let results = run(
        &mut client,
        "SELECT a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 'people' AND a.attnum > 0 ORDER BY a.attnum",
    );
    assert_eq!(
        column(&results[0], 0),
        vec![Some("id".to_owned()), Some("name".to_owned())]
    );

    run(&mut client, "CREATE INDEX people_id ON people (id)");
    let results = run(
        &mut client,
        "SELECT indexname, indisunique FROM pg_index WHERE indexname::text = 'people_id'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("people_id"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));

    run(&mut client, "DROP INDEX people_id");
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_index WHERE indexname::text = 'people_id'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn catalog_changes_are_transactional_and_persist() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE TABLE in_txn (id int)");
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname::text = 'in_txn'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    run(&mut client, "COMMIT");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname::text = 'in_txn'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn system_catalogs_are_read_only() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for sql in [
        "INSERT INTO pg_class (oid, relname) VALUES (1, 'x')",
        "UPDATE pg_class SET relname = 'x' WHERE oid = 1",
        "DELETE FROM pg_class WHERE oid = 1",
    ] {
        let error = client
            .simple_query(sql)
            .expect_err("system catalog is read-only");
        assert_eq!(error.sqlstate(), Some("42501"), "{sql}");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn psql_catalog_queries_return_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE people (id int, name text)");

    let tables = "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", \
         CASE c.relkind::text WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' \
         WHEN 'f' THEN 'foreign table' END AS \"Type\", r.rolname AS \"Owner\" \
         FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = c.relowner \
         WHERE c.relkind::text IN ('r', 'p', 'v', 'm', 'S', 'f', 'i', 'I') \
         AND n.nspname::text NOT IN ('pg_catalog', 'information_schema') \
         AND n.nspname::text NOT LIKE 'pg_toast%' ORDER BY 1, 2";
    let results = run(&mut client, tables);
    let names = column(&results[0], 1);
    assert!(names.contains(&Some("people".to_owned())), "{names:?}");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));

    let describe = "SELECT a.attname AS \"Column\", t.typname AS \"Type\", \
         CASE WHEN a.attnotnull THEN 'not null' ELSE '' END AS \"Nullable\", \
         a.atthasdef AS \"Has default\" \
         FROM pg_catalog.pg_attribute a \
         LEFT JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
         WHERE c.relname::text = 'people' AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum";
    let results = run(&mut client, describe);
    assert_eq!(
        column(&results[0], 0),
        vec![Some("id".to_owned()), Some("name".to_owned())]
    );
    assert_eq!(
        column(&results[0], 1),
        vec![Some("int4".to_owned()), Some("text".to_owned())]
    );

    let databases = "SELECT d.datname AS \"Name\", r.rolname AS \"Owner\", d.encoding AS \"Encoding\", \
         d.datcollate AS \"Collate\", d.datctype AS \"Ctype\", d.datacl AS \"Access privileges\" \
         FROM pg_catalog.pg_database d \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = d.datdba ORDER BY 1";
    let results = run(&mut client, databases);
    assert!(
        column(&results[0], 0).contains(&Some("postgres".to_owned())),
        "{:?}",
        column(&results[0], 0)
    );

    let schemas = "SELECT n.nspname AS \"Name\", r.rolname AS \"Owner\" \
         FROM pg_catalog.pg_namespace n \
         LEFT JOIN pg_catalog.pg_authid r ON r.oid = n.nspowner \
         WHERE n.nspname::text NOT LIKE 'pg_%' AND n.nspname::text <> 'information_schema' \
         ORDER BY 1";
    let results = run(&mut client, schemas);
    assert!(column(&results[0], 0).contains(&Some("public".to_owned())));

    let roles = "SELECT r.rolname AS \"Role name\", r.rolsuper AS \"Superuser\", \
         r.rolinherit AS \"Inherit\", r.rolcreaterole AS \"Create role\", \
         r.rolcreatedb AS \"Create DB\", r.rolcanlogin AS \"Login\", \
         r.rolconnlimit AS \"Conn limit\", r.rolvaliduntil AS \"Valid until\" \
         FROM pg_catalog.pg_authid r ORDER BY 1";
    let results = run(&mut client, roles);
    assert!(!results[0].rows.is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
