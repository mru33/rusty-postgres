//! End-to-end tests for GIN indexes.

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
            "rusty_server_utility_{}_{}",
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
    match client.simple_query(sql) {
        Ok(results) => results,
        Err(error) => panic!("query failed: {sql}: {error}"),
    }
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn explain_text(client: &mut Client, sql: &str) -> String {
    let results = run(client, &format!("EXPLAIN {sql}"));
    results[0]
        .rows
        .iter()
        .filter_map(|row| row[0].clone())
        .map(|bytes| String::from_utf8(bytes).expect("utf-8 plan"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn ids(client: &mut Client, sql: &str) -> Vec<String> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .map(|row| text(&results[0], row, 0).expect("id"))
        .collect()
}

fn index_path(cluster: &Cluster, oid: &str) -> PathBuf {
    cluster.path().join("base").join(format!("{oid}_index"))
}

fn index_oid(client: &mut Client, name: &str) -> String {
    let results = run(
        client,
        &format!("SELECT oid FROM pg_class WHERE relname::text = '{name}'"),
    );
    text(&results[0], 0, 0).expect("index oid")
}

#[test]
fn jsonb_gin_index_operators_and_maintenance() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE docs (id int, doc jsonb)");
    run(
        &mut client,
        "INSERT INTO docs VALUES \
         (1, '{\"a\":1,\"b\":\"x\"}'), \
         (2, '{\"a\":1,\"c\":\"y\"}'), \
         (3, '{\"a\":2,\"b\":\"z\"}'), \
         (4, '{\"b\":\"x\"}'), \
         (5, '{}'), \
         (6, NULL), \
         (7, '{\"a\":1,\"b\":\"x\"}')",
    );
    run(&mut client, "CREATE INDEX docs_doc_gin ON docs USING gin (doc)");

    let plan = explain_text(
        &mut client,
        "SELECT id FROM docs WHERE doc @> '{\"a\": 1}'::jsonb",
    );
    assert!(plan.contains("docs_doc_gin"), "{plan}");
    assert!(plan.contains("Index"), "{plan}");

    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["1", "2", "7"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc <@ '{\"a\": 1, \"b\": \"x\"}'::jsonb ORDER BY id"
        ),
        ["1", "4", "5", "7"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc ? 'b' ORDER BY id"
        ),
        ["1", "3", "4", "7"]
    );
    let plan = explain_text(
        &mut client,
        "SELECT id FROM docs WHERE doc ? 'b'",
    );
    assert!(plan.contains("docs_doc_gin"), "{plan}");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc ?| ARRAY['b', 'c'] ORDER BY id"
        ),
        ["1", "2", "3", "4", "7"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc ?& ARRAY['a', 'b'] ORDER BY id"
        ),
        ["1", "3", "7"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc = '{\"a\": 1, \"b\": \"x\"}'::jsonb ORDER BY id"
        ),
        ["1", "7"]
    );
    // NULL and non-matching documents never leak into indexed results.
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"c\": \"y\"}'::jsonb ORDER BY id"
        ),
        ["2"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc = '{}'::jsonb ORDER BY id"
        ),
        ["5"]
    );

    // INSERT, UPDATE of the indexed value, UPDATE of another column,
    // DELETE and COPY all keep the GIN index in sync.
    run(
        &mut client,
        "INSERT INTO docs VALUES (8, '{\"a\": 1, \"d\": \"new\"}')",
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["1", "2", "7", "8"]
    );
    run(
        &mut client,
        "UPDATE docs SET doc = '{\"z\": 9}' WHERE id = 1",
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["2", "7", "8"]
    );
    assert_eq!(
        ids(&mut client, "SELECT id FROM docs WHERE doc ? 'z' ORDER BY id"),
        ["1"]
    );
    run(&mut client, "UPDATE docs SET id = 9 WHERE id = 2");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"c\": \"y\"}'::jsonb ORDER BY id"
        ),
        ["9"]
    );
    run(&mut client, "DELETE FROM docs WHERE id = 7");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["8", "9"]
    );
    client
        .copy_in("COPY docs FROM STDIN", b"10\t{\"a\": 1, \"copy\": true}\n")
        .expect("copy in");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"copy\": true}'::jsonb ORDER BY id"
        ),
        ["10"]
    );

    run(&mut client, "TRUNCATE docs");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        Vec::<String>::new()
    );
    run(&mut client, "INSERT INTO docs VALUES (11, '{\"fresh\": 1}')");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc ? 'fresh' ORDER BY id"
        ),
        ["11"]
    );

    run(&mut client, "REINDEX INDEX docs_doc_gin");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"fresh\": 1}'::jsonb ORDER BY id"
        ),
        ["11"]
    );
    run(&mut client, "REINDEX TABLE docs");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"fresh\": 1}'::jsonb ORDER BY id"
        ),
        ["11"]
    );

    // Nested containment and rolled-back rows.
    run(
        &mut client,
        "INSERT INTO docs VALUES (13, '{\"nested\": {\"x\": 1, \"y\": [2, 3]}}')",
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM docs WHERE doc @> '{\"nested\": {\"y\": [3]}}'::jsonb ORDER BY id"
        ),
        ["13"]
    );
    run(&mut client, "BEGIN");
    run(
        &mut client,
        "INSERT INTO docs VALUES (14, '{\"rolled\": true}')",
    );
    assert_eq!(
        ids(&mut client, "SELECT id FROM docs WHERE doc ? 'rolled' ORDER BY id"),
        ["14"]
    );
    run(&mut client, "ROLLBACK");
    assert_eq!(
        ids(&mut client, "SELECT id FROM docs WHERE doc ? 'rolled' ORDER BY id"),
        Vec::<String>::new()
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn array_gin_index_operators_maintenance_and_options() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE items (id int, tags int[])");
    run(
        &mut client,
        "INSERT INTO items VALUES \
         (1, ARRAY[1, 2]), \
         (2, ARRAY[2, 3]), \
         (3, ARRAY[4]), \
         (4, '{}'::int[]), \
         (5, NULL), \
         (6, ARRAY[1, 2])",
    );
    run(
        &mut client,
        "CREATE INDEX items_tags_gin ON items USING gin (tags) WITH (fastupdate = off)",
    );

    let plan = explain_text(
        &mut client,
        "SELECT id FROM items WHERE tags @> ARRAY[1]",
    );
    assert!(plan.contains("items_tags_gin"), "{plan}");
    assert!(plan.contains("Index"), "{plan}");

    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[1, 2] ORDER BY id"
        ),
        ["1", "6"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> '{}'::int[] ORDER BY id"
        ),
        ["1", "2", "3", "4", "6"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags && ARRAY[2, 4] ORDER BY id"
        ),
        ["1", "2", "3", "6"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags <@ ARRAY[1, 2, 3] ORDER BY id"
        ),
        ["1", "2", "4", "6"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags = ARRAY[1, 2] ORDER BY id"
        ),
        ["1", "6"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags = '{}'::int[] ORDER BY id"
        ),
        ["4"]
    );

    run(&mut client, "INSERT INTO items VALUES (7, ARRAY[7, 2])");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[2] ORDER BY id"
        ),
        ["1", "2", "6", "7"]
    );
    run(
        &mut client,
        "UPDATE items SET tags = ARRAY[5, 6] WHERE id = 1",
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[1, 2] ORDER BY id"
        ),
        ["6"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[5] ORDER BY id"
        ),
        ["1"]
    );
    run(&mut client, "UPDATE items SET id = 8 WHERE id = 2");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[3] ORDER BY id"
        ),
        ["8"]
    );
    run(&mut client, "DELETE FROM items WHERE id = 3");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[4] ORDER BY id"
        ),
        Vec::<String>::new()
    );
    client
        .copy_in("COPY items FROM STDIN", b"9\t{2,9}\n")
        .expect("copy in");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[9] ORDER BY id"
        ),
        ["9"]
    );

    run(&mut client, "TRUNCATE items");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[1] ORDER BY id"
        ),
        Vec::<String>::new()
    );
    run(&mut client, "INSERT INTO items VALUES (10, ARRAY[1])");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[1] ORDER BY id"
        ),
        ["10"]
    );

    // A table rewrite rebuilds the GIN index.
    run(&mut client, "ALTER TABLE items ALTER COLUMN id TYPE bigint");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM items WHERE tags @> ARRAY[1] ORDER BY id"
        ),
        ["10"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn text_gin_index_supports_equality() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE words (id int, body text)");
    run(
        &mut client,
        "INSERT INTO words VALUES (1, 'alpha'), (2, 'beta'), (3, 'alpha'), (4, NULL)",
    );
    run(&mut client, "CREATE INDEX words_body_gin ON words USING gin (body)");
    let plan = explain_text(
        &mut client,
        "SELECT id FROM words WHERE body = 'alpha'",
    );
    assert!(plan.contains("words_body_gin"), "{plan}");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM words WHERE body = 'alpha' ORDER BY id"
        ),
        ["1", "3"]
    );
    // Pattern predicates do not use the text GIN opclass and still filter
    // correctly on the heap.
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM words WHERE body LIKE 'al%' ORDER BY id"
        ),
        ["1", "3"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn gin_index_drop_and_rollback_remove_storage() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE dropped_docs (id int, doc jsonb)");
    run(
        &mut client,
        "INSERT INTO dropped_docs VALUES (1, '{\"a\": 1}'), (2, '{\"a\": 2}')",
    );
    run(
        &mut client,
        "CREATE INDEX dropped_docs_gin ON dropped_docs USING gin (doc)",
    );
    let oid = index_oid(&mut client, "dropped_docs_gin");
    let path = index_path(&cluster, &oid);
    assert!(path.exists(), "GIN index file exists");
    assert!(
        PathBuf::from(format!("{}.ginentry", path.display())).exists(),
        "GIN entry tree file exists"
    );

    run(&mut client, "DROP INDEX dropped_docs_gin");
    assert!(!path.exists(), "GIN index file is removed");
    assert!(
        !PathBuf::from(format!("{}.ginentry", path.display())).exists(),
        "GIN entry tree file is removed"
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM dropped_docs WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["1"]
    );
    let indexes = run(
        &mut client,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'dropped_docs_gin'",
    );
    assert_eq!(text(&indexes[0], 0, 0).as_deref(), Some("0"));
    let plan = explain_text(
        &mut client,
        "SELECT id FROM dropped_docs WHERE doc @> '{\"a\": 1}'::jsonb",
    );
    assert!(!plan.contains("dropped_docs_gin"), "{plan}");

    // Rolling back CREATE INDEX removes both GIN files.
    run(&mut client, "BEGIN");
    run(
        &mut client,
        "CREATE INDEX rolled_gin ON dropped_docs USING gin (doc)",
    );
    let rolled_oid = index_oid(&mut client, "rolled_gin");
    let rolled_path = index_path(&cluster, &rolled_oid);
    assert!(rolled_path.exists(), "GIN index file exists before rollback");
    run(&mut client, "ROLLBACK");
    assert!(!rolled_path.exists(), "rolled-back GIN file is removed");
    assert!(
        !PathBuf::from(format!("{}.ginentry", rolled_path.display())).exists(),
        "rolled-back GIN entry tree is removed"
    );
    let indexes = run(
        &mut client,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'rolled_gin'",
    );
    assert_eq!(text(&indexes[0], 0, 0).as_deref(), Some("0"));

    // Rolling back DROP INDEX restores the GIN index and its storage.
    run(
        &mut client,
        "CREATE INDEX restored_docs_gin ON dropped_docs USING gin (doc)",
    );
    let restored_oid = index_oid(&mut client, "restored_docs_gin");
    let restored_path = index_path(&cluster, &restored_oid);
    run(&mut client, "BEGIN");
    run(&mut client, "DROP INDEX restored_docs_gin");
    assert!(!restored_path.exists(), "drop removed the GIN file");
    run(&mut client, "ROLLBACK");
    assert!(restored_path.exists(), "rollback restored the GIN file");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM dropped_docs WHERE doc @> '{\"a\": 2}'::jsonb ORDER BY id"
        ),
        ["2"]
    );

    // Rolling back TRUNCATE restores both GIN files and the query results.
    run(&mut client, "BEGIN");
    run(&mut client, "TRUNCATE dropped_docs");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM dropped_docs WHERE doc @> '{\"a\": 2}'::jsonb ORDER BY id"
        ),
        Vec::<String>::new()
    );
    run(&mut client, "ROLLBACK");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM dropped_docs WHERE doc @> '{\"a\": 2}'::jsonb ORDER BY id"
        ),
        ["2"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn gin_index_survives_server_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE persisted (id int, doc jsonb, tags int[])");
    run(
        &mut client,
        "INSERT INTO persisted VALUES \
         (1, '{\"a\": 1, \"b\": \"x\"}', ARRAY[1, 2]), \
         (2, '{\"a\": 2}', ARRAY[2, 3]), \
         (3, NULL, NULL), \
         (4, '{\"a\": 1}', ARRAY[4])",
    );
    run(
        &mut client,
        "CREATE INDEX persisted_doc_gin ON persisted USING gin (doc)",
    );
    run(
        &mut client,
        "CREATE INDEX persisted_tags_gin ON persisted USING gin (tags) WITH (fastupdate = off)",
    );

    let doc_oid = index_oid(&mut client, "persisted_doc_gin");
    let doc_path = index_path(&cluster, &doc_oid);
    assert!(doc_path.exists());
    assert!(PathBuf::from(format!("{}.ginentry", doc_path.display())).exists());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let plan = explain_text(
        &mut client,
        "SELECT id FROM persisted WHERE doc @> '{\"a\": 1}'::jsonb",
    );
    assert!(plan.contains("persisted_doc_gin"), "{plan}");
    let plan = explain_text(
        &mut client,
        "SELECT id FROM persisted WHERE tags @> ARRAY[2]",
    );
    assert!(plan.contains("persisted_tags_gin"), "{plan}");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM persisted WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["1", "4"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM persisted WHERE doc ? 'b' ORDER BY id"
        ),
        ["1"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM persisted WHERE tags && ARRAY[2, 4] ORDER BY id"
        ),
        ["1", "2", "4"]
    );

    // New modifications after restart keep using the reopened GIN indexes.
    run(
        &mut client,
        "INSERT INTO persisted VALUES (5, '{\"a\": 1, \"b\": \"y\"}', ARRAY[2, 5])",
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM persisted WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["1", "4", "5"]
    );
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM persisted WHERE tags @> ARRAY[2, 5] ORDER BY id"
        ),
        ["5"]
    );
    run(&mut client, "DELETE FROM persisted WHERE id = 4");
    assert_eq!(
        ids(
            &mut client,
            "SELECT id FROM persisted WHERE doc @> '{\"a\": 1}'::jsonb ORDER BY id"
        ),
        ["1", "5"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unique_gin_index_is_rejected_and_pg_indexes_reports_definition() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE unique_docs (id int, doc jsonb)");
    run(
        &mut client,
        "INSERT INTO unique_docs VALUES (1, '{\"a\": 1}')",
    );
    let error = client
        .simple_query("CREATE UNIQUE INDEX unique_docs_gin ON unique_docs USING gin (doc)")
        .expect_err("GIN does not support unique indexes");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error.to_string().contains("does not support unique indexes"),
        "{error}"
    );

    run(
        &mut client,
        "CREATE INDEX unique_docs_gin ON unique_docs USING gin (doc) WITH (fastupdate = on)",
    );
    let results = run(
        &mut client,
        "SELECT indexname, indexdef FROM pg_indexes WHERE indexname = 'unique_docs_gin'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("unique_docs_gin"));
    let definition = text(&results[0], 0, 1).expect("definition");
    assert!(definition.contains("USING gin"), "{definition}");
    assert!(definition.contains("unique_docs_gin"), "{definition}");
    assert!(definition.contains("unique_docs"), "{definition}");

    let method = run(
        &mut client,
        "SELECT a.amname FROM pg_class c JOIN pg_am a ON a.oid = c.relam \
         WHERE c.relname = 'unique_docs_gin'",
    );
    assert_eq!(text(&method[0], 0, 0).as_deref(), Some("gin"));

    let index_col = run(
        &mut client,
        "SELECT indam FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname = 'unique_docs_gin'",
    );
    assert_eq!(text(&index_col[0], 0, 0).as_deref(), Some("783"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
