//! End-to-end tests for row-level security policies.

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
            "rusty_server_rls_{}_{}",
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

fn column_values(result: &QueryResult, column: usize) -> Vec<String> {
    (0..result.rows.len())
        .map(|row| text(result, row, column).expect("non-null value"))
        .collect()
}

#[test]
fn narrow_join_preserves_rls_snapshot_and_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut reader = connect(&handle);
    let mut writer = connect(&handle);
    let payload = "x".repeat(1100);
    run(
        &mut reader,
        &format!(
            "CREATE TABLE projection_left (id int, visible int, payload text) USING heap; \
         CREATE TABLE projection_right (fk int, value int, payload text) USING heap; \
         INSERT INTO projection_left VALUES \
             (1, 1, '{payload}'), (2, 0, '{payload}'), (3, 1, '{payload}'); \
         INSERT INTO projection_right VALUES \
             (1, 10, '{payload}'), (1, 11, '{payload}'), \
             (2, 20, '{payload}'), (3, 30, '{payload}'); \
         CREATE ROLE projection_app LOGIN; \
         GRANT SELECT ON projection_left, projection_right TO projection_app; \
         ALTER TABLE projection_left ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY projection_policy ON projection_left \
             FOR SELECT TO projection_app USING (visible = 1); \
         SET ROLE projection_app;"
        ),
    );

    let aggregate = "SELECT count(*), sum(l.id), sum(r.value) \
        FROM projection_left l JOIN projection_right r ON l.id = r.fk \
        WHERE r.value > 10";
    let full = "SELECT l.id, l.visible, l.payload, r.fk, r.value, r.payload \
        FROM projection_left l JOIN projection_right r ON l.id = r.fk \
        WHERE r.value > 10";
    let plan = run(&mut reader, &format!("EXPLAIN {aggregate}"));
    let plan_text = column_values(&plan[0], 0).join("\n");
    assert!(plan_text.starts_with("Project"), "{plan_text}");
    assert!(plan_text.contains("HashAggregate"), "{plan_text}");
    assert!(plan_text.contains("Hash Join"), "{plan_text}");
    assert!(
        plan_text.contains("Seq Scan on projection_left"),
        "{plan_text}"
    );
    assert!(
        plan_text.contains("Seq Scan on projection_right"),
        "{plan_text}"
    );

    let check = |reader: &mut Client, count: &str, ids: &str, values: &str| {
        let actual = run(reader, aggregate);
        assert_eq!(text(&actual[0], 0, 0).as_deref(), Some(count));
        assert_eq!(text(&actual[0], 0, 1).as_deref(), Some(ids));
        assert_eq!(text(&actual[0], 0, 2).as_deref(), Some(values));
        let full_rows = run(reader, full);
        let rows = &full_rows[0].rows;
        assert_eq!(rows.len(), count.parse::<usize>().unwrap());
        assert_eq!(
            rows.iter()
                .filter(|row| row[2].as_ref().is_some_and(|value| value.len() == 1100))
                .count(),
            2
        );
        let sum = |column: usize| {
            rows.iter()
                .map(|row| {
                    std::str::from_utf8(row[column].as_ref().unwrap())
                        .unwrap()
                        .parse::<i64>()
                        .unwrap()
                })
                .sum::<i64>()
                .to_string()
        };
        assert_eq!(sum(0), ids);
        assert_eq!(sum(4), values);
    };

    run(&mut reader, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    check(&mut reader, "2", "4", "41");
    run(
        &mut writer,
        "INSERT INTO projection_left VALUES (4, 1, 'h'); \
         INSERT INTO projection_right VALUES (4, 40, 'i');",
    );
    check(&mut reader, "2", "4", "41");
    run(&mut reader, "COMMIT");
    check(&mut reader, "3", "8", "81");

    let error = reader
        .simple_query(
            "SELECT sum(10 / (r.value - 11)) \
             FROM projection_left l JOIN projection_right r ON l.id = r.fk",
        )
        .expect_err("division by zero must still be reported");
    assert_eq!(error.sqlstate(), Some("22012"));

    reader.close().expect("reader terminates");
    writer.close().expect("writer terminates");
    handle.shutdown();
    handle.wait();
}

#[test]
fn narrow_scans_report_missing_toast_like_full_scans() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let payload = "x".repeat(1100);
    run(
        &mut client,
        &format!(
            "CREATE TABLE projection_corrupt (id int, payload text) USING heap; \
             CREATE TABLE projection_small (id int) USING heap; \
             INSERT INTO projection_corrupt VALUES (1, '{payload}'); \
             INSERT INTO projection_small VALUES (1);"
        ),
    );
    let result = run(
        &mut client,
        "SELECT oid FROM pg_class WHERE relname = 'projection_corrupt'",
    );
    let oid = text(&result[0], 0, 0).expect("relation oid");
    client.close().expect("client terminates");
    handle.shutdown();
    handle.wait();

    let toast_path = cluster.path().join("base").join(format!("{oid}.toast"));
    std::fs::OpenOptions::new()
        .write(true)
        .open(&toast_path)
        .expect("toast relation exists")
        .set_len(0)
        .expect("simulate missing toast data");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let full_error = client
        .simple_query("SELECT payload FROM projection_corrupt")
        .expect_err("full scan must report missing TOAST data");
    assert_eq!(full_error.sqlstate(), Some("XX000"));
    for sql in [
        "SELECT count(*) FROM projection_corrupt",
        "SELECT count(*) FROM projection_corrupt l \
         JOIN projection_small r ON l.id = r.id",
    ] {
        let error = client
            .simple_query(sql)
            .expect_err("narrow scan must report missing TOAST data");
        assert_eq!(error.sqlstate(), full_error.sqlstate(), "{sql}");
    }

    client.close().expect("client terminates");
    handle.shutdown();
    handle.wait();
}

#[test]
fn select_filters_rows_and_superuser_bypasses() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, label text); \
         INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'); \
         CREATE ROLE app LOGIN; \
         GRANT ALL ON t TO app;",
    );
    let altered = run(&mut client, "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
    assert_eq!(altered[0].command_tag.as_deref(), Some("ALTER TABLE"));
    run(
        &mut client,
        "CREATE POLICY p ON t FOR SELECT TO app USING (id > 1)",
    );

    let tables = run(
        &mut client,
        "SELECT rowsecurity FROM pg_tables WHERE tablename = 't'",
    );
    assert_eq!(text(&tables[0], 0, 0).as_deref(), Some("t"));

    run(&mut client, "SET ROLE app");
    let filtered = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&filtered[0], 0), ["2", "3"]);

    run(&mut client, "RESET ROLE");
    let all = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&all[0], 0), ["1", "2", "3"]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn permissive_policies_or_and_restrictive_policies_and() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (2), (3); \
         CREATE ROLE app LOGIN; \
         GRANT ALL ON t TO app; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p1 ON t FOR SELECT TO app USING (id = 1); \
         CREATE POLICY p2 ON t FOR SELECT TO app USING (id = 2);",
    );

    run(&mut client, "SET ROLE app");
    let permissive = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&permissive[0], 0), ["1", "2"]);

    run(&mut client, "RESET ROLE");
    run(
        &mut client,
        "CREATE POLICY p_res ON t AS RESTRICTIVE FOR SELECT TO app USING (id <> 2);",
    );
    run(&mut client, "SET ROLE app");
    let restricted = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&restricted[0], 0), ["1"]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn insert_with_check_rejects_violating_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, label text); \
         CREATE ROLE app LOGIN; \
         GRANT ALL ON t TO app; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY ins ON t FOR INSERT TO app WITH CHECK (id > 10);",
    );

    run(&mut client, "SET ROLE app");
    let error = client
        .simple_query("INSERT INTO t VALUES (5, 'x')")
        .expect_err("insert violating WITH CHECK fails");
    assert_eq!(error.sqlstate(), Some("42501"));
    assert!(
        error
            .to_string()
            .contains("new row violates row-level security policy for table \"t\""),
        "unexpected error: {error}"
    );

    let inserted = run(&mut client, "INSERT INTO t VALUES (11, 'x')");
    assert_eq!(inserted[0].command_tag.as_deref(), Some("INSERT 0 1"));

    run(&mut client, "RESET ROLE");
    let rows = run(&mut client, "SELECT id, label FROM t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("11"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("x"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn update_and_delete_use_their_using_policies() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, label text); \
         INSERT INTO t VALUES (1, 'a'), (11, 'b'), (21, 'c'); \
         CREATE ROLE app LOGIN; \
         GRANT ALL ON t TO app; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY upd ON t FOR UPDATE TO app USING (id = 11); \
         CREATE POLICY del ON t FOR DELETE TO app USING (id = 11);",
    );

    run(&mut client, "SET ROLE app");
    let updated = run(&mut client, "UPDATE t SET label = 'y'");
    assert_eq!(updated[0].command_tag.as_deref(), Some("UPDATE 1"));

    run(&mut client, "RESET ROLE");
    let rows = run(&mut client, "SELECT id, label FROM t ORDER BY id");
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&rows[0], 1, 1).as_deref(), Some("y"));
    assert_eq!(text(&rows[0], 2, 1).as_deref(), Some("c"));

    run(&mut client, "SET ROLE app");
    let deleted = run(&mut client, "DELETE FROM t");
    assert_eq!(deleted[0].command_tag.as_deref(), Some("DELETE 1"));

    run(&mut client, "RESET ROLE");
    let remaining = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&remaining[0], 0), ["1", "21"]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn enabled_rls_without_policies_denies_by_default() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, label text); \
         CREATE ROLE app LOGIN; \
         GRANT ALL ON t TO app; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;",
    );

    run(&mut client, "SET ROLE app");
    let count = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("0"));

    let error = client
        .simple_query("INSERT INTO t VALUES (1, 'x')")
        .expect_err("insert without INSERT policy fails");
    assert_eq!(error.sqlstate(), Some("42501"));
    assert!(
        error
            .to_string()
            .contains("new row violates row-level security policy for table \"t\""),
        "unexpected error: {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn force_row_security_applies_to_table_owner() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE t (id int); \
         INSERT INTO t VALUES (1), (2), (3); \
         ALTER TABLE t OWNER TO app; \
         GRANT ALL ON t TO app; \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p ON t FOR SELECT TO app USING (id > 1);",
    );

    // The owner bypasses RLS unless FORCE ROW LEVEL SECURITY is set.
    run(&mut client, "SET ROLE app");
    let owner_rows = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&owner_rows[0], 0), ["1", "2", "3"]);

    run(&mut client, "RESET ROLE");
    run(&mut client, "ALTER TABLE t FORCE ROW LEVEL SECURITY");
    run(&mut client, "SET ROLE app");
    let forced = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&forced[0], 0), ["2", "3"]);

    // Superusers bypass even forced row-level security.
    run(&mut client, "RESET ROLE");
    let superuser_rows = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&superuser_rows[0], 0), ["1", "2", "3"]);

    run(&mut client, "ALTER TABLE t NO FORCE ROW LEVEL SECURITY");
    run(&mut client, "SET ROLE app");
    let owner_again = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&owner_again[0], 0), ["1", "2", "3"]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn row_security_and_policies_persist_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            "CREATE TABLE t (id int, label text); \
             INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'); \
             CREATE ROLE app LOGIN; \
             GRANT ALL ON t TO app; \
             ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY p ON t FOR SELECT TO app USING (id > 1);",
        );
        run(&mut client, "SET ROLE app");
        let filtered = run(&mut client, "SELECT id FROM t ORDER BY id");
        assert_eq!(column_values(&filtered[0], 0), ["2", "3"]);
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let tables = run(
        &mut client,
        "SELECT rowsecurity FROM pg_tables WHERE tablename = 't'",
    );
    assert_eq!(text(&tables[0], 0, 0).as_deref(), Some("t"));

    run(&mut client, "SET ROLE app");
    let filtered = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&filtered[0], 0), ["2", "3"]);

    let error = client
        .simple_query("INSERT INTO t VALUES (4, 'd')")
        .expect_err("insert has no applicable policy after restart");
    assert_eq!(error.sqlstate(), Some("42501"));

    run(&mut client, "RESET ROLE");
    let all = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(column_values(&all[0], 0), ["1", "2", "3"]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
