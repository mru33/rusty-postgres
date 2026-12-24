//! End-to-end tests of the engine-backed server over a real data directory.
//!
//! Each test creates a fresh cluster with `rusty_initdb`, starts the server on
//! an ephemeral port, and talks to it with `rusty_client`.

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
        let directory =
            std::env::temp_dir().join(format!("rusty_server_engine_{}_{}", std::process::id(), id));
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

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

#[test]
fn tables_transactions_and_plans_work_end_to_end() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, name text)");
    run(
        &mut client,
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    );

    let results = run(
        &mut client,
        "SELECT id, name FROM t WHERE id >= 2 ORDER BY id DESC LIMIT 1",
    );
    let rows = &results[0];
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(text(rows, 0, 0).as_deref(), Some("3"));
    assert_eq!(text(rows, 0, 1).as_deref(), Some("c"));

    let results = run(&mut client, "SELECT count(*), sum(id) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("6"));

    run(&mut client, "CREATE TABLE u (id int, label text)");
    run(&mut client, "INSERT INTO u VALUES (1, 'one'), (3, 'three')");
    let results = run(
        &mut client,
        "SELECT t.id, u.label FROM t JOIN u ON t.id = u.id ORDER BY t.id",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("one"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("three"));

    run(&mut client, "UPDATE t SET name = 'changed' WHERE id = 2");
    let results = run(&mut client, "SELECT name FROM t WHERE id = 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("changed"));

    run(&mut client, "DELETE FROM t WHERE id = 1");
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    // A rolled-back transaction is never visible.
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO t VALUES (99, 'gone')");
    run(&mut client, "ROLLBACK");
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 99");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // A committed transaction is.
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO t VALUES (100, 'kept')");
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SELECT name FROM t WHERE id = 100");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("kept"));

    run(&mut client, "CREATE TABLE g (k text, v int)");
    run(
        &mut client,
        "INSERT INTO g VALUES ('a', 1), ('a', 2), ('b', 5)",
    );
    let results = run(
        &mut client,
        "SELECT k, count(*), sum(v) FROM g GROUP BY k ORDER BY k",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("b"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("1"));

    let results = run(&mut client, "SELECT * FROM t ORDER BY id LIMIT 2");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "EXPLAIN SELECT * FROM t WHERE id = 2");
    let output: Vec<String> = results[0]
        .rows
        .iter()
        .filter_map(|row| row[0].clone())
        .map(|bytes| String::from_utf8(bytes).expect("utf-8 plan"))
        .collect();
    let joined = output.join("\n");
    assert!(joined.contains("Seq Scan on t"), "{joined}");
    assert!(joined.contains("Filter:"), "{joined}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn repeatable_read_keeps_one_snapshot() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut first = connect(&handle);
    let mut second = connect(&handle);

    run(&mut first, "CREATE TABLE rr (id int)");
    run(&mut first, "INSERT INTO rr VALUES (1)");
    run(&mut second, "INSERT INTO rr VALUES (2)");

    run(&mut first, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    let results = run(&mut first, "SELECT count(*) FROM rr");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut second, "INSERT INTO rr VALUES (3)");
    let results = run(&mut first, "SELECT count(*) FROM rr");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("2"),
        "the repeatable-read snapshot must not see the new commit"
    );
    run(&mut first, "COMMIT");

    let results = run(&mut first, "SELECT count(*) FROM rr");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    first.close().expect("first terminates");
    second.close().expect("second terminates");
    handle.shutdown();
    handle.wait();
}

#[test]
fn failed_transaction_requires_rollback() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE failed (id int)");
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO failed VALUES (1)");
    let error = client
        .simple_query("SELECT 1/0")
        .expect_err("division by zero fails");
    assert_eq!(error.sqlstate(), Some("22012"));

    let error = client
        .simple_query("SELECT count(*) FROM failed")
        .expect_err("a failed transaction rejects further statements");
    assert_eq!(error.sqlstate(), Some("25P02"));

    run(&mut client, "ROLLBACK");
    let results = run(&mut client, "SELECT count(*) FROM failed");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn data_directory_survives_a_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE persisted (id int, note text)");
    run(&mut client, "INSERT INTO persisted VALUES (1, 'kept')");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT note FROM persisted WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("kept"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn batch_size_one_matches_the_default() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE batches (id int, name text)");
    for id in 0..20 {
        run(
            &mut client,
            &format!("INSERT INTO batches VALUES ({id}, 'row-{id}')"),
        );
    }

    let sql = "SELECT id, name FROM batches WHERE id % 3 = 0 ORDER BY id DESC LIMIT 5";
    run(&mut client, "SET vectorized_batch_size = 1");
    let small = run(&mut client, sql);
    run(&mut client, "SET vectorized_batch_size = 1024");
    let large = run(&mut client, sql);
    assert_eq!(small[0].rows, large[0].rows);
    assert_eq!(small[0].rows.len(), 5);

    run(&mut client, "SET vectorized_batch_size = 1");
    let small = run(
        &mut client,
        "SELECT count(*), sum(id) FROM batches GROUP BY name IS NULL",
    );
    run(&mut client, "SET vectorized_batch_size = 1024");
    let large = run(
        &mut client,
        "SELECT count(*), sum(id) FROM batches GROUP BY name IS NULL",
    );
    assert_eq!(small[0].rows, large[0].rows);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returning_reports_modified_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE returned (id int, name text)");
    let results = run(
        &mut client,
        "INSERT INTO returned VALUES (1, 'a'), (2, 'b') RETURNING id, name",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(
        &mut client,
        "UPDATE returned SET name = 'changed' WHERE id = 2 RETURNING id, name",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("changed"));

    let results = run(
        &mut client,
        "DELETE FROM returned WHERE id = 1 RETURNING id",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_roundtrips_text_and_csv() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE copied (id int, name text)");
    client
        .copy_in("COPY copied FROM STDIN", b"1\tone\n2\t\\N\n")
        .expect("text copy in");
    let check = run(
        &mut client,
        "SELECT id, name IS NULL FROM copied ORDER BY id",
    );
    assert_eq!(text(&check[0], 1, 1).as_deref(), Some("t"));
    let out = client
        .copy_out("COPY copied TO STDOUT")
        .expect("text copy out");
    let text_out = String::from_utf8(out.data).expect("utf-8 copy");
    assert!(text_out.contains("1\tone\n"), "{text_out}");
    assert!(text_out.contains("2\t\\N\n"), "{text_out}");

    let out = client
        .copy_out("COPY copied TO STDOUT (FORMAT csv)")
        .expect("csv copy out");
    let csv_out = String::from_utf8(out.data).expect("utf-8 copy");
    assert!(csv_out.contains("1,one\n"), "{csv_out}");

    run(&mut client, "CREATE TABLE copied_csv (id int, name text)");
    client
        .copy_in(
            "COPY copied_csv FROM STDIN (FORMAT csv)",
            b"1,one\n2,\"two, three\"\n3,\n",
        )
        .expect("csv copy in");
    let results = run(&mut client, "SELECT id, name FROM copied_csv ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("two, three"));
    assert_eq!(text(&results[0], 2, 1), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn access_method_guc_selects_storage() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SHOW default_table_access_method");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("rustycolumnar"));

    run(&mut client, "CREATE TABLE columnar_table (id int)");
    run(&mut client, "INSERT INTO columnar_table VALUES (1)");
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE heap_table (id int)");
    run(&mut client, "INSERT INTO heap_table VALUES (2)");
    let results = run(&mut client, "SELECT count(*) FROM columnar_table");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let results = run(&mut client, "SELECT count(*) FROM heap_table");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

fn script_results(access_method: &str) -> Vec<String> {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        &format!("SET default_table_access_method = '{access_method}'"),
    );
    let mut output = Vec::new();
    for sql in [
        "CREATE TABLE differential (id int, name text)",
        "INSERT INTO differential VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'a')",
        "SELECT id, name FROM differential WHERE id >= 2 ORDER BY id DESC LIMIT 2",
        "SELECT count(*), sum(id) FROM differential",
        "SELECT name, count(*) FROM differential GROUP BY name ORDER BY name",
        "UPDATE differential SET name = 'changed' WHERE id = 2 RETURNING id, name",
        "DELETE FROM differential WHERE id = 1 RETURNING id",
        "SELECT * FROM differential ORDER BY id",
        "BEGIN",
        "INSERT INTO differential VALUES (9, 'rolled back')",
        "ROLLBACK",
        "SELECT count(*) FROM differential",
    ] {
        let results = run(&mut client, sql);
        for result in results {
            output.push(format!(
                "{:?}|{:?}",
                result.command_tag,
                result
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|value| {
                                value
                                    .as_ref()
                                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            ));
        }
    }
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
    output
}

#[test]
fn heap_and_columnar_agree_on_every_supported_statement() {
    let columnar = script_results("rustycolumnar");
    let heap = script_results("heap");
    assert_eq!(columnar, heap);
    assert!(!columnar.is_empty());
}

#[test]
fn heap_access_method_supports_copy_and_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(
        &mut client,
        "CREATE TABLE heap_persisted (id int, name text)",
    );
    run(
        &mut client,
        "INSERT INTO heap_persisted VALUES (1, 'one'), (2, 'two')",
    );
    run(
        &mut client,
        "UPDATE heap_persisted SET name = 'changed' WHERE id = 2",
    );
    run(&mut client, "DELETE FROM heap_persisted WHERE id = 1");
    let out = client
        .copy_out("COPY heap_persisted TO STDOUT")
        .expect("copy out");
    assert!(String::from_utf8(out.data).unwrap().contains("2\tchanged"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT name FROM heap_persisted WHERE id = 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("changed"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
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

fn value_at(results: &[QueryResult], row: usize, column: usize) -> Option<String> {
    results[0].rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

#[test]
fn btree_index_is_used_and_maintained() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE indexed (id int, name text)");
    let values = (1..=50)
        .map(|id| format!("({id}, 'row-{id}')"))
        .collect::<Vec<_>>()
        .join(", ");
    run(&mut client, &format!("INSERT INTO indexed VALUES {values}"));
    run(&mut client, "CREATE INDEX indexed_id_idx ON indexed (id)");

    let plan = explain_text(&mut client, "SELECT name FROM indexed WHERE id = 25");
    assert!(plan.contains("indexed_id_idx"), "{plan}");
    assert!(plan.contains("Index"), "{plan}");

    run(&mut client, "INSERT INTO indexed VALUES (51, 'row-51')");
    run(
        &mut client,
        "UPDATE indexed SET name = 'changed' WHERE id = 25",
    );
    run(&mut client, "DELETE FROM indexed WHERE id = 26");
    let results = run(&mut client, "SELECT name FROM indexed WHERE id = 25");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("changed"));
    let results = run(&mut client, "SELECT count(*) FROM indexed WHERE id = 26");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT name FROM indexed WHERE id = 51");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("row-51"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unique_index_reports_violations_and_survives_rollback() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE uniq (id int)");
    run(&mut client, "INSERT INTO uniq VALUES (1)");
    run(&mut client, "CREATE UNIQUE INDEX uniq_id ON uniq (id)");

    let error = client
        .simple_query("INSERT INTO uniq VALUES (1)")
        .expect_err("duplicate key");
    assert_eq!(error.sqlstate(), Some("23505"));
    assert!(error.to_string().contains("uniq_id"), "{error}");

    run(&mut client, "BEGIN");
    let error = client
        .simple_query("INSERT INTO uniq VALUES (1)")
        .expect_err("duplicate key in transaction");
    assert_eq!(error.sqlstate(), Some("23505"));
    run(&mut client, "ROLLBACK");

    let results = run(&mut client, "SELECT count(*) FROM uniq");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("1"));
    run(&mut client, "INSERT INTO uniq VALUES (2)");
    let results = run(&mut client, "SELECT count(*) FROM uniq");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_and_duplicate_index_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE dropped (id int)");
    run(&mut client, "CREATE INDEX dropped_id ON dropped (id)");
    let error = client
        .simple_query("CREATE INDEX dropped_id ON dropped (id)")
        .expect_err("duplicate index");
    assert_eq!(error.sqlstate(), Some("42P07"));

    run(&mut client, "DROP INDEX dropped_id");
    let error = client
        .simple_query("DROP INDEX dropped_id")
        .expect_err("missing index");
    assert_eq!(error.sqlstate(), Some("42704"));
    let plan = explain_text(&mut client, "SELECT * FROM dropped WHERE id = 1");
    assert!(!plan.contains("Index Scan"), "{plan}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn index_scan_matches_sequential_scan_on_both_ams() {
    for access_method in ["heap", "rustycolumnar"] {
        let cluster = Cluster::new();
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            &format!("SET default_table_access_method = '{access_method}'"),
        );
        run(&mut client, "CREATE TABLE compare (id int, name text)");
        let values = (1..=30)
            .map(|id| format!("({id}, 'name-{}')", id % 4))
            .collect::<Vec<_>>()
            .join(", ");
        run(&mut client, &format!("INSERT INTO compare VALUES {values}"));

        let sql = "SELECT id, name FROM compare WHERE id >= 10 AND id <= 20 ORDER BY id";
        let sequential = run(&mut client, sql);
        run(&mut client, "CREATE INDEX compare_id ON compare (id)");
        let indexed = run(&mut client, sql);
        assert_eq!(
            sequential[0].rows, indexed[0].rows,
            "index and sequential scans differ on {access_method}"
        );

        let plan = explain_text(&mut client, "SELECT name FROM compare WHERE id = 12");
        assert!(plan.contains("Index"), "{access_method}: {plan}");

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}

#[test]
fn index_survives_restart_and_copy() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE copied_index (id int, name text)");
    run(
        &mut client,
        "CREATE UNIQUE INDEX copied_index_id ON copied_index (id)",
    );
    client
        .copy_in("COPY copied_index FROM STDIN", b"1\tone\n2\ttwo\n")
        .expect("copy in");
    let plan = explain_text(&mut client, "SELECT name FROM copied_index WHERE id = 2");
    assert!(plan.contains("copied_index_id"), "{plan}");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let plan = explain_text(&mut client, "SELECT name FROM copied_index WHERE id = 2");
    assert!(plan.contains("copied_index_id"), "{plan}");
    let results = run(&mut client, "SELECT name FROM copied_index WHERE id = 2");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("two"));
    let error = client
        .simple_query("INSERT INTO copied_index VALUES (2, 'duplicate')")
        .expect_err("duplicate key after restart");
    assert_eq!(error.sqlstate(), Some("23505"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn concurrent_sessions_see_committed_rows_only() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut writer = connect(&handle);
    let mut reader = connect(&handle);

    run(&mut writer, "CREATE TABLE items (id int)");
    run(&mut writer, "BEGIN");
    run(&mut writer, "INSERT INTO items VALUES (1)");

    // The inserting transaction is in progress: the other session must not
    // see the row.
    let results = run(&mut reader, "SELECT count(*) FROM items");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut writer, "COMMIT");
    let results = run(&mut reader, "SELECT count(*) FROM items");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    // An aborted insert stays invisible.
    run(&mut writer, "BEGIN");
    run(&mut writer, "INSERT INTO items VALUES (2)");
    run(&mut writer, "ROLLBACK");
    let results = run(&mut reader, "SELECT count(*) FROM items");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    writer.close().expect("writer terminates");
    reader.close().expect("reader terminates");
    handle.shutdown();
    handle.wait();
}

#[test]
fn publications_and_subscriptions_are_catalogued() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE accounts (id int, account_owner text)",
    );
    run(
        &mut client,
        "CREATE PUBLICATION accounts_pub FOR TABLE accounts WITH (publish = 'insert, update')",
    );

    let results = run(
        &mut client,
        "SELECT pubname, puballtables, pubinsert, pubupdate, pubdelete \
         FROM pg_publication WHERE pubname = 'accounts_pub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("accounts_pub"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_publication_rel WHERE prpubid = \
         (SELECT oid FROM pg_publication WHERE pubname = 'accounts_pub')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let duplicate = client
        .simple_query("CREATE PUBLICATION accounts_pub")
        .expect_err("duplicate publication");
    assert_eq!(duplicate.sqlstate(), Some("42710"));

    run(
        &mut client,
        "ALTER PUBLICATION accounts_pub SET (publish = 'delete')",
    );
    let results = run(
        &mut client,
        "SELECT pubinsert, pubdelete FROM pg_publication WHERE pubname = 'accounts_pub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));

    run(
        &mut client,
        "CREATE SUBSCRIPTION accounts_sub CONNECTION 'host=127.0.0.1 dbname=postgres' \
         PUBLICATION accounts_pub WITH (connect = false, slot_name = 'accounts_slot')",
    );
    let results = run(
        &mut client,
        "SELECT subname, subenabled, subslotname, subpublications FROM pg_subscription \
         WHERE subname = 'accounts_sub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("accounts_sub"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("accounts_slot"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("{accounts_pub}"));

    run(&mut client, "ALTER SUBSCRIPTION accounts_sub DISABLE");
    let results = run(
        &mut client,
        "SELECT subenabled FROM pg_subscription WHERE subname = 'accounts_sub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    run(&mut client, "DROP SUBSCRIPTION accounts_sub");
    run(&mut client, "DROP PUBLICATION accounts_pub");
    let results = run(&mut client, "SELECT count(*) FROM pg_publication");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
