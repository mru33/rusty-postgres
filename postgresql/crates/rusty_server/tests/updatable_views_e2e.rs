//! End-to-end tests for DML through views: auto-updatable simple views and
//! `INSTEAD OF` triggers.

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
            "rusty_server_updatable_views_{}_{}",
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
fn simple_updatable_view_insert_update_delete() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(&mut client, "CREATE VIEW vv AS SELECT id, v FROM t");

    let results = run(&mut client, "INSERT INTO vv VALUES (3, 'c')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("c"));

    let results = run(&mut client, "UPDATE vv SET v = 'z' WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("z"));

    let results = run(&mut client, "DELETE FROM vv WHERE id = 2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(
        &mut client,
        "INSERT INTO vv (id, v) VALUES (4, 'd') RETURNING id, v",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("d"));

    let results = run(&mut client, "SELECT id, v FROM vv ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("z"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("c"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("d"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn updatable_view_with_where_filter() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(&mut client, "CREATE VIEW vpos AS SELECT id, v FROM t WHERE id > 0");

    let results = run(&mut client, "INSERT INTO vpos VALUES (5, 'e')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 5");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "UPDATE vpos SET v = 'q' WHERE id = 5");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 5");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("q"));

    run(&mut client, "INSERT INTO t VALUES (-1, 'neg')");
    let results = run(&mut client, "UPDATE vpos SET v = 'changed' WHERE id = -1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 0"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = -1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("neg"));

    let results = run(&mut client, "DELETE FROM vpos WHERE id = 5");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 5");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let results = run(&mut client, "DELETE FROM vpos WHERE id = -1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 0"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = -1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn instead_of_insert_trigger_on_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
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
    let results = run(&mut client, "SELECT id, v FROM t WHERE id = 107");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("107"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("io-x"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 7");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn instead_of_update_and_delete_triggers_on_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (msg text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(&mut client, "CREATE VIEW vv AS SELECT id, v FROM t");
    run(
        &mut client,
        "CREATE FUNCTION trg_upd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('upd ' || OLD.id::text || ':' || OLD.v || '->' || NEW.v); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION trg_del() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('del ' || OLD.id::text || ':' || OLD.v); RETURN OLD; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_vu INSTEAD OF UPDATE ON vv FOR EACH ROW EXECUTE FUNCTION trg_upd()",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_vd INSTEAD OF DELETE ON vv FOR EACH ROW EXECUTE FUNCTION trg_del()",
    );

    let results = run(&mut client, "UPDATE vv SET v = 'z' WHERE id = 2");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "DELETE FROM vv WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT msg FROM log ORDER BY msg");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("del 1:a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("upd 2:b->z"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn view_column_aliases_defaults_and_returning_star() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text, extra int DEFAULT 9)");
    run(
        &mut client,
        "CREATE VIEW vv (vid, val) AS SELECT id, v FROM t",
    );

    let results = run(&mut client, "INSERT INTO vv (val, vid) VALUES ('x', 1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT id, v, extra FROM t");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("x"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("9"));

    let results = run(
        &mut client,
        "UPDATE vv SET val = val || '!' WHERE vid = 1 RETURNING vid, val",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("x!"));

    let results = run(&mut client, "INSERT INTO vv VALUES (2, 'y') RETURNING *");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("y"));

    let results = run(&mut client, "DELETE FROM vv WHERE vid = 2 RETURNING *");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("y"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn instead_of_insert_trigger_on_aggregate_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE VIEW vagg AS SELECT count(*) AS n FROM t");
    run(
        &mut client,
        "CREATE FUNCTION trg_agg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t VALUES (NEW.n, 'agg'); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_agg INSTEAD OF INSERT ON vagg FOR EACH ROW EXECUTE FUNCTION trg_agg()",
    );

    let results = run(&mut client, "INSERT INTO vagg VALUES (42)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT id, v FROM t WHERE id = 42");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("agg"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn non_updatable_view_dml_rejected() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");
    run(&mut client, "CREATE VIEW vagg AS SELECT count(*) AS n FROM t");

    let error = client
        .simple_query("INSERT INTO vagg VALUES (1)")
        .expect_err("aggregate view is not insertable");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error
            .to_string()
            .contains("cannot insert into view \"vagg\""),
        "got {error}"
    );

    let error = client
        .simple_query("UPDATE vagg SET n = 2")
        .expect_err("aggregate view is not updatable");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error
            .to_string()
            .contains("cannot update view \"vagg\""),
        "got {error}"
    );

    let error = client
        .simple_query("DELETE FROM vagg WHERE n = 1")
        .expect_err("aggregate view is not deletable");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error
            .to_string()
            .contains("cannot delete from view \"vagg\""),
        "got {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn materialized_view_dml_rejected() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t");

    let error = client
        .simple_query("INSERT INTO mv VALUES (1)")
        .expect_err("materialized view is not insertable");
    assert_eq!(error.sqlstate(), Some("42809"));
    assert!(
        error
            .to_string()
            .contains("cannot change materialized view \"mv\""),
        "got {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
