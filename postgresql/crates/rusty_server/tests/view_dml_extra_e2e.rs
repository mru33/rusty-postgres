//! End-to-end tests for view chains, `ON CONFLICT` through views, `MERGE`
//! through views and `WITH CHECK OPTION`.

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
            "rusty_server_view_dml_extra_{}_{}",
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
fn view_chain_insert_update_delete() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(
        &mut client,
        "CREATE VIEW v1 AS SELECT id, v FROM t WHERE id > 0",
    );
    run(
        &mut client,
        "CREATE VIEW v2 AS SELECT id, v FROM v1 WHERE id < 100",
    );

    let results = run(&mut client, "INSERT INTO v2 VALUES (3, 'c')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT id, v FROM v2 ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("c"));

    let results = run(&mut client, "UPDATE v2 SET v = 'z' WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("z"));

    run(&mut client, "INSERT INTO t VALUES (200, 'outside')");
    let results = run(&mut client, "UPDATE v2 SET v = 'nope' WHERE id = 200");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 0"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 200");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("outside"));

    let results = run(&mut client, "DELETE FROM v2 WHERE id = 2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let results = run(
        &mut client,
        "INSERT INTO v2 VALUES (4, 'd') RETURNING id, v",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("d"));

    let results = run(
        &mut client,
        "SELECT id, v FROM t WHERE id IN (1, 3, 4) ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("z"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("c"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("d"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn view_chain_renamed_reordered_columns_and_returning() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(
        &mut client,
        "CREATE VIEW v1 (vid, val) AS SELECT id, v FROM t",
    );
    run(
        &mut client,
        "CREATE VIEW v2 (a, b) AS SELECT val, vid FROM v1",
    );

    let results = run(
        &mut client,
        "INSERT INTO v2 (a, b) VALUES ('q', 7) RETURNING a, b",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("q"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("7"));

    let results = run(&mut client, "SELECT id, v FROM t WHERE id = 7");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("q"));

    let results = run(
        &mut client,
        "UPDATE v2 SET a = 'w' WHERE b = 7 RETURNING a, b",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("w"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("7"));

    let results = run(
        &mut client,
        "DELETE FROM v2 WHERE b = 7 RETURNING a, b",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("w"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("7"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn insert_on_conflict_through_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");
    run(&mut client, "CREATE VIEW v AS SELECT id, v FROM t");

    run(
        &mut client,
        "INSERT INTO v VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v",
    );
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("b"));

    let results = run(
        &mut client,
        "INSERT INTO v VALUES (1, 'c') ON CONFLICT (id) DO NOTHING",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 0"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("b"));

    run(
        &mut client,
        "CREATE VIEW v2 (vid, val) AS SELECT id, v FROM t",
    );
    let results = run(
        &mut client,
        "INSERT INTO v2 (vid, val) VALUES (1, 'd') ON CONFLICT (vid) DO UPDATE SET val = EXCLUDED.val WHERE v2.val = 'b' RETURNING vid, val",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("d"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("d"));

    run(
        &mut client,
        "CREATE VIEW vex (id, w) AS SELECT id, v || 'x' AS w FROM t",
    );
    let error = client
        .simple_query("INSERT INTO vex (id) VALUES (3) ON CONFLICT (w) DO NOTHING")
        .expect_err("expression column is not a valid conflict target");
    assert_eq!(error.sqlstate(), Some("55000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn merge_through_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");
    run(&mut client, "CREATE VIEW v AS SELECT id, v FROM t");

    let results = run(
        &mut client,
        "MERGE INTO v USING (VALUES (1, 'z'), (2, 'y')) AS s(id, v) ON v.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v) RETURNING id, v",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("MERGE 2"));
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("z"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("y"));
    let results = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("z"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("y"));

    run(&mut client, "CREATE TABLE m (id int PRIMARY KEY, v text)");
    run(
        &mut client,
        "CREATE VIEW m1 (vid, val) AS SELECT id, v FROM m",
    );
    run(
        &mut client,
        "CREATE VIEW m2 (id, v) AS SELECT vid, val FROM m1",
    );
    let results = run(
        &mut client,
        "MERGE INTO m2 AS tgt USING (VALUES (1, 'q')) AS s(id, v) ON tgt.id = s.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("MERGE 1"));
    let results = run(
        &mut client,
        "MERGE INTO m2 AS tgt USING (VALUES (1, 'r'), (2, 's')) AS s(id, v) ON tgt.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("MERGE 2"));
    let results = run(&mut client, "SELECT id, v FROM m ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("r"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("s"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn with_check_option_on_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");
    run(
        &mut client,
        "CREATE VIEW vchk AS SELECT id, v FROM t WHERE id > 0 WITH CHECK OPTION",
    );

    let error = client
        .simple_query("INSERT INTO vchk VALUES (-1, 'x')")
        .expect_err("insert violating check option fails");
    assert_eq!(error.sqlstate(), Some("44000"));
    assert!(
        error
            .to_string()
            .contains("new row violates check option for view \"vchk\""),
        "got {error}"
    );

    let results = run(&mut client, "INSERT INTO vchk VALUES (10, 'ok')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let error = client
        .simple_query("UPDATE vchk SET id = -1 WHERE id = 10")
        .expect_err("update violating check option fails");
    assert_eq!(error.sqlstate(), Some("44000"));
    assert!(
        error
            .to_string()
            .contains("new row violates check option for view \"vchk\""),
        "got {error}"
    );

    let results = run(&mut client, "UPDATE vchk SET id = 11 WHERE id = 10");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("11"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("ok"));

    let error = client
        .simple_query(
            "INSERT INTO vchk VALUES (11, 'x') ON CONFLICT (id) DO UPDATE SET id = -2",
        )
        .expect_err("on-conflict update violating check option fails");
    assert_eq!(error.sqlstate(), Some("44000"));
    let error = client
        .simple_query(
            "MERGE INTO vchk USING (VALUES (-3, 'x')) AS s(id, v) ON vchk.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v)",
        )
        .expect_err("merge insert violating check option fails");
    assert_eq!(error.sqlstate(), Some("44000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn check_option_persists_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(
        &mut client,
        "CREATE VIEW vchk AS SELECT id, v FROM t WHERE id > 0 WITH CHECK OPTION",
    );
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let error = client
        .simple_query("INSERT INTO vchk VALUES (-1, 'x')")
        .expect_err("persisted check option still rejects insert");
    assert_eq!(error.sqlstate(), Some("44000"));
    let results = run(&mut client, "INSERT INTO vchk VALUES (1, 'ok')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn chained_check_option_local_and_cascaded() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // LOCAL only checks the view being written, not an underlying view
    // without a check option.
    run(&mut client, "CREATE TABLE tl (id int PRIMARY KEY, v text)");
    run(
        &mut client,
        "CREATE VIEW l1 AS SELECT id, v FROM tl WHERE id > 0",
    );
    run(
        &mut client,
        "CREATE VIEW l2 AS SELECT id, v FROM l1 WHERE id < 100 WITH LOCAL CHECK OPTION",
    );
    let results = run(&mut client, "INSERT INTO l2 VALUES (-1, 'neg')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT count(*) FROM tl WHERE id = -1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let error = client
        .simple_query("INSERT INTO l2 VALUES (200, 'big')")
        .expect_err("local check option rejects row outside l2");
    assert_eq!(error.sqlstate(), Some("44000"));
    assert!(
        error
            .to_string()
            .contains("new row violates check option for view \"l2\""),
        "got {error}"
    );

    // CASCADED also checks underlying views without check options.
    run(&mut client, "CREATE TABLE tc (id int PRIMARY KEY, v text)");
    run(
        &mut client,
        "CREATE VIEW c1 AS SELECT id, v FROM tc WHERE id > 0",
    );
    run(
        &mut client,
        "CREATE VIEW c2 AS SELECT id, v FROM c1 WHERE id < 100 WITH CASCADED CHECK OPTION",
    );
    let error = client
        .simple_query("INSERT INTO c2 VALUES (-1, 'neg')")
        .expect_err("cascaded check option checks underlying view");
    assert_eq!(error.sqlstate(), Some("44000"));
    assert!(
        error
            .to_string()
            .contains("new row violates check option for view \"c1\""),
        "got {error}"
    );
    let error = client
        .simple_query("INSERT INTO c2 VALUES (200, 'big')")
        .expect_err("cascaded check option checks own predicate");
    assert_eq!(error.sqlstate(), Some("44000"));
    assert!(
        error
            .to_string()
            .contains("new row violates check option for view \"c2\""),
        "got {error}"
    );
    let results = run(&mut client, "INSERT INTO c2 VALUES (5, 'ok')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let error = client
        .simple_query("UPDATE c2 SET id = -5 WHERE id = 5")
        .expect_err("cascaded check option checks updated rows");
    assert_eq!(error.sqlstate(), Some("44000"));
    let results = run(&mut client, "SELECT id, v FROM tc");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("ok"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn view_dml_guards_and_instead_of_trigger() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int PRIMARY KEY, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");
    run(&mut client, "CREATE VIEW vagg AS SELECT count(*) AS n FROM t");
    let error = client
        .simple_query("INSERT INTO vagg VALUES (1)")
        .expect_err("aggregate view is not insertable");
    assert_eq!(error.sqlstate(), Some("55000"));

    run(&mut client, "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t");
    let error = client
        .simple_query("INSERT INTO mv VALUES (1)")
        .expect_err("materialized view is not insertable");
    assert_eq!(error.sqlstate(), Some("42809"));

    run(&mut client, "CREATE VIEW vv AS SELECT id, v FROM t");
    run(
        &mut client,
        "CREATE FUNCTION trg_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t VALUES (NEW.id + 100, 'io-' || NEW.v); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_v INSTEAD OF INSERT ON vv FOR EACH ROW EXECUTE FUNCTION trg_io()",
    );
    let results = run(&mut client, "INSERT INTO vv VALUES (7, 'x')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 107");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("io-x"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 7");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let error = client
        .simple_query(
            "MERGE INTO vv USING (VALUES (1, 'z')) AS s(id, v) ON vv.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v",
        )
        .expect_err("MERGE with INSTEAD OF triggers is rejected");
    assert!(
        matches!(error.sqlstate(), Some("0A000") | Some("55000")),
        "got {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
