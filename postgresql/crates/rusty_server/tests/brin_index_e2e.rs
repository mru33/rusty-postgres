//! End-to-end tests for BRIN indexes.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_index::BrinIndex;
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("rusty_server_brin_{}_{}", std::process::id(), id));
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

fn column_values(client: &mut Client, sql: &str) -> Vec<String> {
    let results = run(client, sql);
    results[0]
        .rows
        .iter()
        .map(|row| {
            row[0]
                .as_ref()
                .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
                .unwrap_or_else(|| "NULL".to_owned())
        })
        .collect()
}

fn count(client: &mut Client, sql: &str) -> String {
    column_values(client, sql).remove(0)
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

fn index_oid(client: &mut Client, name: &str) -> u32 {
    count(
        client,
        &format!("SELECT oid FROM pg_class WHERE relname = '{name}'"),
    )
    .parse()
    .expect("index oid")
}

fn index_path(cluster: &Cluster, name: &str, client: &mut Client) -> PathBuf {
    cluster
        .path()
        .join("base")
        .join(format!("{}_index", index_oid(client, name)))
}

fn padded(label: &str) -> String {
    format!("{label}-{}", "x".repeat(180))
}

fn insert_padded_rows(client: &mut Client, table: &str, start: i32, end: i32) {
    for chunk_start in (start..=end).step_by(50) {
        let chunk_end = (chunk_start + 49).min(end);
        let values = (chunk_start..=chunk_end)
            .map(|id| {
                format!(
                    "({id}, 'label-{id:04}', '{}')",
                    padded(&format!("payload-{id:04}"))
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        run(client, &format!("INSERT INTO {table} VALUES {values}"));
    }
}

#[test]
fn brin_index_supports_integer_and_text_and_explains() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    run(
        &mut client,
        "CREATE TABLE items (id int, label text, payload text)",
    );
    insert_padded_rows(&mut client, "items", 1, 320);
    run(
        &mut client,
        "CREATE INDEX items_id_brin ON items USING brin (id) WITH (pages_per_range = 1)",
    );
    run(
        &mut client,
        "CREATE INDEX items_label_brin ON items USING brin (label) WITH (pages_per_range = 1)",
    );

    let definitions = column_values(
        &mut client,
        "SELECT indexdef FROM pg_indexes WHERE tablename = 'items' ORDER BY indexname",
    );
    assert_eq!(definitions.len(), 2);
    assert!(
        definitions
            .iter()
            .any(|definition| definition.contains("USING brin")
                && definition.contains("items_id_brin")),
        "{definitions:?}"
    );
    assert!(
        definitions
            .iter()
            .any(|definition| definition.contains("USING brin")
                && definition.contains("items_label_brin")),
        "{definitions:?}"
    );

    let id_path = index_path(&cluster, "items_id_brin", &mut client);
    let label_path = index_path(&cluster, "items_label_brin", &mut client);
    assert!(id_path.exists(), "{id_path:?}");
    assert!(label_path.exists(), "{label_path:?}");
    {
        let mut brin = BrinIndex::open(&id_path).expect("integer BRIN index opens");
        assert_eq!(brin.pages_per_range(), 1);
        brin.check().expect("integer BRIN index is valid");
    }
    {
        let mut brin = BrinIndex::open(&label_path).expect("text BRIN index opens");
        assert_eq!(brin.pages_per_range(), 1);
        brin.check().expect("text BRIN index is valid");
    }

    assert_eq!(
        column_values(&mut client, "SELECT id FROM items WHERE id = 123"),
        vec!["123"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE id BETWEEN 200 AND 205 ORDER BY id"
        ),
        vec!["200", "201", "202", "203", "204", "205"]
    );
    assert_eq!(
        column_values(&mut client, "SELECT id FROM items WHERE id < 3 ORDER BY id"),
        vec!["1", "2"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE id <= 3 ORDER BY id"
        ),
        vec!["1", "2", "3"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE id > 318 ORDER BY id"
        ),
        vec!["319", "320"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE id >= 319 ORDER BY id"
        ),
        vec!["319", "320"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE label = 'label-0150'"
        ),
        vec!["150"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT label FROM items WHERE label BETWEEN 'label-0200' AND 'label-0202' ORDER BY label"
        ),
        vec!["label-0200", "label-0201", "label-0202"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE label < 'label-0003' ORDER BY id"
        ),
        vec!["1", "2"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM items WHERE label >= 'label-0319' ORDER BY id"
        ),
        vec!["319", "320"]
    );

    let id_plan = explain_text(
        &mut client,
        "SELECT * FROM items WHERE id BETWEEN 150 AND 250",
    );
    assert!(id_plan.contains("items_id_brin"), "{id_plan}");
    assert!(id_plan.contains("Index"), "{id_plan}");
    let label_plan = explain_text(
        &mut client,
        "SELECT * FROM items WHERE label BETWEEN 'label-0150' AND 'label-0250'",
    );
    assert!(label_plan.contains("items_label_brin"), "{label_plan}");
    assert!(label_plan.contains("Index"), "{label_plan}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn brin_index_tracks_insert_update_delete_copy_truncate_and_reindex() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    run(&mut client, "CREATE TABLE maint (id int, label text)");
    let initial = (1..=20)
        .map(|id| format!("({id}, 'row-{id}')"))
        .collect::<Vec<_>>()
        .join(", ");
    run(&mut client, &format!("INSERT INTO maint VALUES {initial}"));
    run(&mut client, "INSERT INTO maint VALUES (NULL, 'null-row')");
    run(
        &mut client,
        "CREATE INDEX maint_id_brin ON maint USING brin (id) WITH (pages_per_range = 1)",
    );

    // NULL never matches a range predicate.
    assert_eq!(
        count(&mut client, "SELECT count(*) FROM maint WHERE id < 100"),
        "20"
    );
    assert_eq!(
        count(&mut client, "SELECT count(*) FROM maint WHERE id > -100"),
        "20"
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM maint WHERE id BETWEEN -100 AND 100"
        ),
        "20"
    );
    assert_eq!(
        count(&mut client, "SELECT count(*) FROM maint WHERE id IS NULL"),
        "1"
    );

    // INSERT.
    let more = (21..=40)
        .map(|id| format!("({id}, 'row-{id}')"))
        .collect::<Vec<_>>()
        .join(", ");
    run(&mut client, &format!("INSERT INTO maint VALUES {more}"));
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM maint WHERE id >= 39 ORDER BY id"
        ),
        vec!["39", "40"]
    );

    // UPDATE moving a row to a different key (and new heap location).
    run(&mut client, "UPDATE maint SET id = 500 WHERE id = 5");
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id = 5"),
        Vec::<String>::new()
    );
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id = 500"),
        vec!["500"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM maint WHERE id > 400 ORDER BY id"
        ),
        vec!["500"]
    );
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id < 3 ORDER BY id"),
        vec!["1", "2"]
    );

    // DELETE.
    run(&mut client, "DELETE FROM maint WHERE id = 10");
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id = 10"),
        Vec::<String>::new()
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM maint WHERE id BETWEEN 9 AND 11"
        ),
        "2"
    );

    // COPY inserts more rows through the BRIN maintenance path.
    let copy_rows = (101..=140)
        .map(|id| format!("{id}\tcopy-{id}"))
        .collect::<Vec<_>>()
        .join("\n");
    client
        .copy_in("COPY maint FROM STDIN", format!("{copy_rows}\n").as_bytes())
        .expect("copy into table with BRIN index");
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM maint WHERE id BETWEEN 138 AND 141 ORDER BY id"
        ),
        vec!["138", "139", "140"]
    );

    // REINDEX keeps the index and its maintenance intact.
    run(&mut client, "REINDEX INDEX maint_id_brin");
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id = 500"),
        vec!["500"]
    );
    assert_eq!(
        count(&mut client, "SELECT count(*) FROM maint WHERE id > 100"),
        "41"
    );
    run(&mut client, "REINDEX TABLE maint");
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM maint WHERE id BETWEEN 139 AND 140 ORDER BY id"
        ),
        vec!["139", "140"]
    );

    // ALTER TABLE rewrite keeps BRIN answers exact.
    run(&mut client, "ALTER TABLE maint ALTER COLUMN id TYPE bigint");
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id = 500"),
        vec!["500"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM maint WHERE id BETWEEN 139 AND 140 ORDER BY id"
        ),
        vec!["139", "140"]
    );

    let path = index_path(&cluster, "maint_id_brin", &mut client);
    {
        let mut brin = BrinIndex::open(&path).expect("BRIN index opens after maintenance");
        brin.check().expect("BRIN index is valid after maintenance");
    }

    // TRUNCATE clears the index; it stays usable for later rows.
    run(&mut client, "TRUNCATE TABLE maint");
    assert_eq!(count(&mut client, "SELECT count(*) FROM maint"), "0");
    assert_eq!(
        count(&mut client, "SELECT count(*) FROM maint WHERE id < 1000"),
        "0"
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'maint_id_brin'"
        ),
        "1"
    );
    run(
        &mut client,
        "INSERT INTO maint VALUES (7, 'after-truncate')",
    );
    run(
        &mut client,
        "INSERT INTO maint VALUES (NULL, 'null-after-truncate')",
    );
    assert_eq!(
        column_values(&mut client, "SELECT id FROM maint WHERE id <= 10"),
        vec!["7"]
    );
    assert_eq!(
        count(&mut client, "SELECT count(*) FROM maint WHERE id < 10"),
        "1"
    );

    // COPY after TRUNCATE too.
    client
        .copy_in("COPY maint FROM STDIN", b"42\tafter-copy\n")
        .expect("copy after truncate");
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM maint WHERE id >= 40 ORDER BY id"
        ),
        vec!["42"]
    );
    {
        let mut brin = BrinIndex::open(&path).expect("BRIN index opens after truncate");
        brin.check().expect("BRIN index is valid after truncate");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn dropping_and_rolling_back_brin_index_removes_storage() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE dropme (id int, label text)");
    let rows = (1..=40)
        .map(|id| format!("({id}, 'drop-{id}')"))
        .collect::<Vec<_>>()
        .join(", ");
    run(&mut client, &format!("INSERT INTO dropme VALUES {rows}"));

    run(
        &mut client,
        "CREATE INDEX dropme_id_brin ON dropme USING brin (id) WITH (pages_per_range = 2)",
    );
    let path = index_path(&cluster, "dropme_id_brin", &mut client);
    assert!(path.exists(), "{path:?}");
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM dropme WHERE id BETWEEN 10 AND 12 ORDER BY id"
        ),
        vec!["10", "11", "12"]
    );

    run(&mut client, "DROP INDEX dropme_id_brin");
    assert!(!path.exists(), "{path:?}");
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'dropme_id_brin'"
        ),
        "0"
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM dropme WHERE id BETWEEN 10 AND 12 ORDER BY id"
        ),
        vec!["10", "11", "12"]
    );

    // Rolled-back CREATE INDEX also removes its file.
    run(&mut client, "BEGIN");
    run(
        &mut client,
        "CREATE INDEX dropme_tx_brin ON dropme USING brin (id)",
    );
    let tx_path = index_path(&cluster, "dropme_tx_brin", &mut client);
    assert!(tx_path.exists(), "{tx_path:?}");
    run(&mut client, "ROLLBACK");
    assert!(!tx_path.exists(), "{tx_path:?}");
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'dropme_tx_brin'"
        ),
        "0"
    );
    assert_eq!(
        column_values(&mut client, "SELECT id FROM dropme WHERE id = 20"),
        vec!["20"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn brin_index_persists_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    run(
        &mut client,
        "CREATE TABLE persistent (id int, label text, payload text)",
    );
    insert_padded_rows(&mut client, "persistent", 1, 240);
    run(
        &mut client,
        "CREATE INDEX persistent_id_brin ON persistent USING brin (id) WITH (pages_per_range = 2)",
    );
    let path = index_path(&cluster, "persistent_id_brin", &mut client);
    {
        let brin = BrinIndex::open(&path).expect("BRIN index opens before restart");
        assert_eq!(brin.pages_per_range(), 2);
    }
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM persistent WHERE id BETWEEN 100 AND 102 ORDER BY id"
        ),
        vec!["100", "101", "102"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    {
        let brin = BrinIndex::open(&path).expect("BRIN index opens after restart");
        assert_eq!(brin.pages_per_range(), 2);
    }
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'persistent_id_brin'"
        ),
        "1"
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM persistent WHERE id BETWEEN 100 AND 102 ORDER BY id"
        ),
        vec!["100", "101", "102"]
    );
    assert_eq!(
        column_values(&mut client, "SELECT id FROM persistent WHERE id = 240"),
        vec!["240"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM persistent WHERE id > 238 ORDER BY id"
        ),
        vec!["239", "240"]
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM persistent WHERE id < 2 ORDER BY id"
        ),
        vec!["1"]
    );

    // Rows added after restart are found through the reopened BRIN index.
    run(
        &mut client,
        &format!(
            "INSERT INTO persistent VALUES (241, 'label-0241', '{}')",
            padded("payload-0241")
        ),
    );
    assert_eq!(
        column_values(
            &mut client,
            "SELECT id FROM persistent WHERE id >= 241 ORDER BY id"
        ),
        vec!["241"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unique_brin_index_is_rejected_and_pg_indexes_reports_definition() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE uniq (id int, label text)");
    run(&mut client, "INSERT INTO uniq VALUES (1, 'a'), (2, 'b')");
    let error = client
        .simple_query("CREATE UNIQUE INDEX uniq_brin ON uniq USING brin (id)")
        .expect_err("BRIN does not support unique indexes");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error
            .to_string()
            .contains("access method \"brin\" does not support unique indexes"),
        "{error}"
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'uniq_brin'"
        ),
        "0"
    );

    run(
        &mut client,
        "CREATE INDEX uniq_id_brin ON uniq USING brin (id) WITH (pages_per_range = 1)",
    );
    let definition = column_values(
        &mut client,
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'uniq_id_brin'",
    );
    assert_eq!(definition.len(), 1);
    let definition = &definition[0];
    assert!(definition.contains("uniq_id_brin"), "{definition}");
    assert!(definition.contains("USING brin"), "{definition}");
    assert!(definition.contains("id"), "{definition}");

    assert_eq!(
        column_values(&mut client, "SELECT id FROM uniq WHERE id < 2 ORDER BY id"),
        vec!["1"]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
