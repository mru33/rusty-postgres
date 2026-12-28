//! End-to-end tests for FOREIGN KEY constraints.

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
            "rusty_server_fk_constraints_{}_{}",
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
fn column_and_table_level_foreign_keys_enforce_inserts() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child (pid int REFERENCES parent(id), note text)",
    );
    run(
        &mut client,
        "CREATE TABLE child2 (pid int, CONSTRAINT fk_child2_parent FOREIGN KEY (pid) REFERENCES parent(id))",
    );
    run(&mut client, "INSERT INTO parent VALUES (1)");

    let results = run(&mut client, "INSERT INTO child VALUES (1, 'ok')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "INSERT INTO child VALUES (NULL, 'null ok')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "INSERT INTO child2 VALUES (1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let error = client
        .simple_query("INSERT INTO child VALUES (99, 'bad')")
        .expect_err("missing parent violates the foreign key");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error
            .to_string()
            .contains("violates foreign key constraint"),
        "error was {error}"
    );
    assert!(
        error.to_string().contains(
            "insert or update on table \"child\" violates foreign key constraint \"child_pid_fkey\""
        ),
        "error was {error}"
    );

    let error = client
        .simple_query("INSERT INTO child2 VALUES (99)")
        .expect_err("missing parent violates the named foreign key");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error
            .to_string()
            .contains("violates foreign key constraint \"fk_child2_parent\""),
        "error was {error}"
    );

    run(&mut client, "INSERT INTO child2 VALUES (NULL)");
    let results = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn update_child_enforces_foreign_key() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child (id int, pid int REFERENCES parent(id))",
    );
    run(&mut client, "INSERT INTO parent VALUES (1), (2)");
    run(&mut client, "INSERT INTO child VALUES (1, 1)");

    let error = client
        .simple_query("UPDATE child SET pid = 99 WHERE id = 1")
        .expect_err("update to missing parent fails");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error
            .to_string()
            .contains("violates foreign key constraint")
    );

    let results = run(&mut client, "UPDATE child SET pid = 2 WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT pid FROM child WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "UPDATE child SET pid = NULL WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn delete_parent_no_action_cascade_and_set_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child_no_action (pid int REFERENCES parent(id))",
    );
    run(
        &mut client,
        "CREATE TABLE child_cascade (pid int REFERENCES parent(id) ON DELETE CASCADE)",
    );
    run(
        &mut client,
        "CREATE TABLE child_null (pid int REFERENCES parent(id) ON DELETE SET NULL)",
    );
    run(&mut client, "INSERT INTO parent VALUES (1), (2), (3)");
    run(&mut client, "INSERT INTO child_no_action VALUES (1)");
    run(&mut client, "INSERT INTO child_cascade VALUES (2)");
    run(&mut client, "INSERT INTO child_null VALUES (3)");

    let error = client
        .simple_query("DELETE FROM parent WHERE id = 1")
        .expect_err("default NO ACTION blocks the delete");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error
            .to_string()
            .contains("update or delete on table \"parent\" violates foreign key constraint"),
        "error was {error}"
    );
    let results = run(&mut client, "SELECT count(*) FROM parent WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "DELETE FROM parent WHERE id = 2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM child_cascade");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let results = run(&mut client, "DELETE FROM parent WHERE id = 3");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM child_null WHERE pid IS NULL",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn update_parent_cascade_and_restrict() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child (pid int REFERENCES parent(id) ON UPDATE CASCADE)",
    );
    run(&mut client, "INSERT INTO parent VALUES (1)");
    run(&mut client, "INSERT INTO child VALUES (1)");

    let results = run(&mut client, "UPDATE parent SET id = 10 WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT pid FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("10"));

    run(
        &mut client,
        "CREATE TABLE child_no_action (pid int REFERENCES parent(id))",
    );
    run(&mut client, "INSERT INTO child_no_action VALUES (10)");
    let error = client
        .simple_query("UPDATE parent SET id = 20 WHERE id = 10")
        .expect_err("NO ACTION blocks updating a referenced key");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error
            .to_string()
            .contains("update or delete on table \"parent\" violates foreign key constraint"),
        "error was {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_add_and_drop_foreign_key() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(&mut client, "CREATE TABLE child (pid int)");
    run(&mut client, "INSERT INTO parent VALUES (1)");
    run(&mut client, "INSERT INTO child VALUES (1), (99)");

    let error = client
        .simple_query(
            "ALTER TABLE child ADD CONSTRAINT fk_child_parent FOREIGN KEY (pid) REFERENCES parent(id)",
        )
        .expect_err("existing orphan row blocks adding the foreign key");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error
            .to_string()
            .contains("violates foreign key constraint")
    );

    run(&mut client, "DELETE FROM child WHERE pid = 99");
    let results = run(
        &mut client,
        "ALTER TABLE child ADD CONSTRAINT fk_child_parent FOREIGN KEY (pid) REFERENCES parent(id)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    let error = client
        .simple_query("INSERT INTO child VALUES (99)")
        .expect_err("foreign key is enforced after ALTER TABLE ADD CONSTRAINT");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(error.to_string().contains("fk_child_parent"));

    let results = run(
        &mut client,
        "ALTER TABLE child DROP CONSTRAINT fk_child_parent",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));
    run(&mut client, "INSERT INTO child VALUES (99)");

    let error = client
        .simple_query("ALTER TABLE child DROP CONSTRAINT missing_fk")
        .expect_err("dropping a missing constraint fails");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(
        error
            .to_string()
            .contains("constraint \"missing_fk\" of relation \"child\" does not exist")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn foreign_key_visible_in_catalog_and_survives_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child (pid int, CONSTRAINT fk_child_parent FOREIGN KEY (pid) REFERENCES parent(id) ON DELETE CASCADE)",
    );
    run(&mut client, "INSERT INTO parent VALUES (1)");
    run(&mut client, "INSERT INTO child VALUES (1)");

    let results = run(
        &mut client,
        "SELECT conname, contype FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'child')",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("fk_child_parent"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    let results = run(
        &mut client,
        "SELECT oid FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'child')",
    );
    let constraint_oid = text(&results[0], 0, 0).expect("constraint oid");
    let results = run(
        &mut client,
        &format!("SELECT pg_get_constraintdef({constraint_oid}::oid)"),
    );
    let definition = text(&results[0], 0, 0).expect("constraint definition");
    assert!(
        definition.contains("FOREIGN KEY"),
        "definition was {definition:?}"
    );
    assert!(
        definition.contains("REFERENCES"),
        "definition was {definition:?}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'child')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let error = client
        .simple_query("INSERT INTO child VALUES (99)")
        .expect_err("foreign key is still enforced after restart");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(error.to_string().contains("fk_child_parent"));

    let results = run(&mut client, "DELETE FROM parent WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn foreign_key_target_validation_and_drop_table_dependency() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE parent (id int PRIMARY KEY, name text)",
    );
    run(&mut client, "CREATE TABLE parent_no_pk (id int)");

    let error = client
        .simple_query("CREATE TABLE bad (pid int REFERENCES missing(id))")
        .expect_err("missing referenced table");
    assert_eq!(error.sqlstate(), Some("42P01"));

    let error = client
        .simple_query("CREATE TABLE bad (pid int REFERENCES parent(nope))")
        .expect_err("missing referenced column");
    assert_eq!(error.sqlstate(), Some("42703"));

    let error = client
        .simple_query("CREATE TABLE bad (pid int REFERENCES parent_no_pk)")
        .expect_err("referenced table has no primary key");
    assert_eq!(error.sqlstate(), Some("42830"));
    assert!(
        error
            .to_string()
            .contains("there is no primary key for referenced table \"parent_no_pk\""),
        "error was {error}"
    );

    let error = client
        .simple_query("CREATE TABLE bad (pid int REFERENCES parent(name))")
        .expect_err("referenced columns are not unique");
    assert_eq!(error.sqlstate(), Some("42830"));
    assert!(
        error.to_string().contains(
            "there is no unique constraint matching given keys for referenced table \"parent\""
        ),
        "error was {error}"
    );

    let error = client
        .simple_query("CREATE TABLE bad (pid text REFERENCES parent(id))")
        .expect_err("incompatible column types");
    assert_eq!(error.sqlstate(), Some("42804"));

    run(
        &mut client,
        "CREATE TABLE child (pid int REFERENCES parent(id))",
    );
    let error = client
        .simple_query("DROP TABLE parent")
        .expect_err("dropping a referenced table requires CASCADE");
    assert_eq!(error.sqlstate(), Some("2BP01"));
    assert!(error.to_string().contains("other objects depend on it"));

    let results = run(&mut client, "DROP TABLE parent CASCADE");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TABLE"));
    let results = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn delete_and_update_set_default_and_set_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child_del_default (id int, pid int DEFAULT 0 REFERENCES parent(id) ON DELETE SET DEFAULT)",
    );
    run(
        &mut client,
        "CREATE TABLE child_del_null (id int, pid int REFERENCES parent(id) ON DELETE SET NULL)",
    );
    run(
        &mut client,
        "CREATE TABLE child_upd_default (id int, pid int DEFAULT 0 REFERENCES parent(id) ON UPDATE SET DEFAULT)",
    );
    run(
        &mut client,
        "CREATE TABLE child_upd_null (id int, pid int REFERENCES parent(id) ON UPDATE SET NULL)",
    );
    run(
        &mut client,
        "INSERT INTO parent VALUES (0), (1), (2), (3), (4)",
    );
    run(
        &mut client,
        "INSERT INTO child_del_default VALUES (1, 0), (2, 1)",
    );
    run(&mut client, "INSERT INTO child_del_null VALUES (1, 2)");
    run(&mut client, "INSERT INTO child_upd_default VALUES (1, 3)");
    run(&mut client, "INSERT INTO child_upd_null VALUES (1, 4)");

    let results = run(&mut client, "DELETE FROM parent WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(
        &mut client,
        "SELECT pid FROM child_del_default WHERE id = 2",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let results = run(&mut client, "DELETE FROM parent WHERE id = 2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM child_del_null WHERE pid IS NULL",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "UPDATE parent SET id = 30 WHERE id = 3");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(
        &mut client,
        "SELECT pid FROM child_upd_default WHERE id = 1",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let results = run(&mut client, "UPDATE parent SET id = 40 WHERE id = 4");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM child_upd_null WHERE pid IS NULL",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn references_without_columns_multilevel_cascade_and_default_names() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child (id int PRIMARY KEY, pid int REFERENCES parent ON DELETE CASCADE)",
    );
    run(
        &mut client,
        "CREATE TABLE grandchild (id int PRIMARY KEY, cid int REFERENCES child(id) ON DELETE CASCADE)",
    );
    run(
        &mut client,
        "CREATE TABLE composite_parent (a int, b int, UNIQUE (a, b))",
    );
    run(
        &mut client,
        "CREATE TABLE composite_child (a int, b int, FOREIGN KEY (a, b) REFERENCES composite_parent(a, b))",
    );
    run(&mut client, "INSERT INTO parent VALUES (1)");
    run(&mut client, "INSERT INTO child VALUES (10, 1)");
    run(&mut client, "INSERT INTO grandchild VALUES (100, 10)");

    let results = run(&mut client, "DELETE FROM parent WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT count(*) FROM grandchild");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let error = client
        .simple_query("INSERT INTO composite_child VALUES (1, 1)")
        .expect_err("composite foreign key is enforced");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error.to_string().contains("composite_child_a_b_fkey"),
        "error was {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn foreign_keys_work_with_heap_access_method() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(
        &mut client,
        "CREATE TABLE child (pid int REFERENCES parent(id) ON DELETE CASCADE ON UPDATE CASCADE)",
    );
    run(&mut client, "INSERT INTO parent VALUES (1)");
    run(&mut client, "INSERT INTO child VALUES (1)");

    let error = client
        .simple_query("INSERT INTO child VALUES (2)")
        .expect_err("heap foreign key rejects orphans");
    assert_eq!(error.sqlstate(), Some("23503"));

    let results = run(&mut client, "UPDATE parent SET id = 5 WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT pid FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));

    let results = run(&mut client, "DELETE FROM parent WHERE id = 5");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));
    let results = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
