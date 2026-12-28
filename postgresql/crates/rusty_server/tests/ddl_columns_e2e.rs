//! End-to-end tests for CREATE TABLE LIKE, serial columns and constraints
//! added through ALTER TABLE ... ADD COLUMN.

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
            "rusty_server_ddl_columns_{}_{}",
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
    assert_eq!(results.len(), 1, "one result for {sql}");
    assert_eq!(results[0].rows.len(), 1, "one row for {sql}");
    text(&results[0], 0, 0)
}

#[test]
fn create_table_like_copies_columns_and_rejects_missing_source() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE base (id int, v text)");
    run(&mut client, "CREATE TABLE tlike (LIKE base)");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM information_schema.columns WHERE table_name = 'tlike'"
        )
        .as_deref(),
        Some("2")
    );
    run(&mut client, "INSERT INTO tlike VALUES (1, 'a')");
    let results = run(&mut client, "SELECT id, v FROM tlike");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));

    run(&mut client, "CREATE TABLE tlike3 (LIKE base, extra int)");
    run(&mut client, "INSERT INTO tlike3 VALUES (2, 'b', 3)");
    let results = run(&mut client, "SELECT id, v, extra FROM tlike3");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("b"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("3"));

    let error = client
        .simple_query("CREATE TABLE missinglike (LIKE nope)")
        .expect_err("missing LIKE source is rejected");
    assert_eq!(error.sqlstate(), Some("42P01"));
    assert!(
        error.to_string().contains("relation \"nope\" does not exist"),
        "{error}"
    );

    let error = client
        .simple_query("CREATE TABLE duplike (LIKE base, id int)")
        .expect_err("duplicate column is rejected");
    assert_eq!(error.sqlstate(), Some("42701"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_table_like_including_all_copies_defaults_and_checks() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE base2 (id int DEFAULT 5, v text CHECK (v <> ''))",
    );
    run(&mut client, "CREATE TABLE tlike2 (LIKE base2 INCLUDING ALL)");
    run(&mut client, "INSERT INTO tlike2 DEFAULT VALUES");
    let results = run(&mut client, "SELECT id, v FROM tlike2");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1), None);

    let error = client
        .simple_query("INSERT INTO tlike2 (v) VALUES ('')")
        .expect_err("copied CHECK constraint is enforced");
    assert_eq!(error.sqlstate(), Some("23514"));

    // Without INCLUDING options, defaults and CHECK constraints are not copied.
    run(&mut client, "CREATE TABLE tlike_default (LIKE base2)");
    run(&mut client, "INSERT INTO tlike_default (v) VALUES ('')");
    let results = run(&mut client, "SELECT id, v FROM tlike_default");
    assert_eq!(text(&results[0], 0, 0), None);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some(""));

    // Individual options select one class of copied metadata.
    run(
        &mut client,
        "CREATE TABLE tlike_defaults (LIKE base2 INCLUDING DEFAULTS)",
    );
    run(&mut client, "INSERT INTO tlike_defaults DEFAULT VALUES");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT id FROM tlike_defaults"
        )
        .as_deref(),
        Some("5")
    );
    run(
        &mut client,
        "CREATE TABLE tlike_constraints (LIKE base2 INCLUDING CONSTRAINTS)",
    );
    let error = client
        .simple_query("INSERT INTO tlike_constraints (v) VALUES ('')")
        .expect_err("INCLUDING CONSTRAINTS copies the check");
    assert_eq!(error.sqlstate(), Some("23514"));

    // INCLUDING ALL also copies indexes (including uniqueness).
    run(&mut client, "CREATE TABLE baseidx (id int)");
    run(&mut client, "CREATE UNIQUE INDEX baseidx_id ON baseidx (id)");
    run(
        &mut client,
        "CREATE TABLE tlikeidx (LIKE baseidx INCLUDING ALL)",
    );
    run(&mut client, "INSERT INTO tlikeidx VALUES (1)");
    let error = client
        .simple_query("INSERT INTO tlikeidx VALUES (1)")
        .expect_err("copied unique index is enforced");
    assert_eq!(error.sqlstate(), Some("23505"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn serial_pseudo_types_create_owned_sequences_and_defaults() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE tser (id serial, v text)");
    run(&mut client, "INSERT INTO tser (v) VALUES ('a'), ('b')");
    let results = run(&mut client, "SELECT id, v FROM tser ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    // Explicit values are allowed and do not advance the sequence.
    run(&mut client, "INSERT INTO tser (id, v) VALUES (10, 'c')");
    run(&mut client, "INSERT INTO tser (v) VALUES ('d')");
    assert_eq!(
        scalar(&mut client, "SELECT id FROM tser WHERE v = 'd'").as_deref(),
        Some("3")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT sequencename FROM pg_sequences WHERE sequencename = 'tser_id_seq'"
        )
        .as_deref(),
        Some("tser_id_seq")
    );
    let default = scalar(
        &mut client,
        "SELECT column_default FROM information_schema.columns WHERE table_name = 'tser' AND column_name = 'id'",
    )
    .expect("serial column default");
    assert!(default.contains("nextval"), "default was {default:?}");

    run(&mut client, "CREATE TABLE tbser (id bigserial, v text)");
    run(&mut client, "INSERT INTO tbser (v) VALUES ('a'), ('b')");
    let results = run(&mut client, "SELECT id, v FROM tbser ORDER BY id");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(
        scalar(
            &mut client,
            "SELECT sequencename FROM pg_sequences WHERE sequencename = 'tbser_id_seq'"
        )
        .as_deref(),
        Some("tbser_id_seq")
    );

    run(&mut client, "CREATE TABLE tsser (id smallserial, v text)");
    run(&mut client, "INSERT INTO tsser (v) VALUES ('a'), ('b')");
    let results = run(&mut client, "SELECT id, v FROM tsser ORDER BY id");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(
        scalar(
            &mut client,
            "SELECT sequencename FROM pg_sequences WHERE sequencename = 'tsser_id_seq'"
        )
        .as_deref(),
        Some("tsser_id_seq")
    );

    // ALTER TABLE ... ADD COLUMN id serial also creates a sequence and fills
    // existing rows with distinct values.
    run(&mut client, "CREATE TABLE tserial_alter (v text)");
    run(
        &mut client,
        "INSERT INTO tserial_alter (v) VALUES ('a'), ('b')",
    );
    run(
        &mut client,
        "ALTER TABLE tserial_alter ADD COLUMN id serial",
    );
    let results = run(&mut client, "SELECT id, v FROM tserial_alter ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));
    run(&mut client, "INSERT INTO tserial_alter (v) VALUES ('c')");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT id FROM tserial_alter WHERE v = 'c'"
        )
        .as_deref(),
        Some("3")
    );

    // Dropping the table drops the owned sequence.
    run(&mut client, "DROP TABLE tser");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_sequences WHERE sequencename = 'tser_id_seq'"
        )
        .as_deref(),
        Some("0")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_add_column_unique_and_primary_key() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE tcomp2 (a int, b int, PRIMARY KEY (a))",
    );
    run(&mut client, "INSERT INTO tcomp2 (a, b) VALUES (1, 2)");
    run(&mut client, "ALTER TABLE tcomp2 ADD COLUMN c int UNIQUE");
    run(&mut client, "INSERT INTO tcomp2 (a, b, c) VALUES (2, 2, 3)");
    let error = client
        .simple_query("INSERT INTO tcomp2 (a, b, c) VALUES (3, 2, 3)")
        .expect_err("duplicate unique value is rejected");
    assert_eq!(error.sqlstate(), Some("23505"));

    assert_eq!(
        scalar(
            &mut client,
            "SELECT contype FROM pg_constraint WHERE conname = 'tcomp2_c_key'"
        )
        .as_deref(),
        Some("u")
    );
    let constraint_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_constraint WHERE conname = 'tcomp2_c_key'",
    )
    .expect("unique constraint oid");
    let definition = scalar(
        &mut client,
        &format!("SELECT pg_get_constraintdef({constraint_oid}::oid)"),
    )
    .expect("unique constraint definition");
    assert!(
        definition.contains("UNIQUE") && definition.contains("c"),
        "definition was {definition:?}"
    );

    run(&mut client, "ALTER TABLE tcomp2 DROP CONSTRAINT tcomp2_c_key");
    run(&mut client, "INSERT INTO tcomp2 (a, b, c) VALUES (3, 2, 3)");

    // PRIMARY KEY added to a table: named <table>_pkey and NOT NULL.
    run(&mut client, "CREATE TABLE tpk (a int)");
    run(&mut client, "ALTER TABLE tpk ADD COLUMN id int PRIMARY KEY");
    run(&mut client, "INSERT INTO tpk (a, id) VALUES (1, 1)");
    let error = client
        .simple_query("INSERT INTO tpk (a, id) VALUES (2, 1)")
        .expect_err("duplicate primary key is rejected");
    assert_eq!(error.sqlstate(), Some("23505"));
    assert_eq!(
        scalar(
            &mut client,
            "SELECT contype FROM pg_constraint WHERE conname = 'tpk_pkey'"
        )
        .as_deref(),
        Some("p")
    );
    run(&mut client, "ALTER TABLE tpk DROP CONSTRAINT tpk_pkey");
    run(&mut client, "INSERT INTO tpk (a, id) VALUES (2, 1)");

    // Adding a primary key to a non-empty table without a default fails with
    // null values (23502).
    run(&mut client, "CREATE TABLE tpk2 (a int)");
    run(&mut client, "INSERT INTO tpk2 (a) VALUES (1)");
    let error = client
        .simple_query("ALTER TABLE tpk2 ADD COLUMN id int PRIMARY KEY")
        .expect_err("null values reject the primary key");
    assert_eq!(error.sqlstate(), Some("23502"));

    // Existing duplicate default values reject the unique index (23505).
    run(&mut client, "CREATE TABLE tdup (a int)");
    run(&mut client, "INSERT INTO tdup (a) VALUES (1), (2)");
    let error = client
        .simple_query("ALTER TABLE tdup ADD COLUMN c int DEFAULT 5 UNIQUE")
        .expect_err("duplicate default values reject the unique constraint");
    assert_eq!(error.sqlstate(), Some("23505"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_add_column_check() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE tcheck (a int)");
    run(&mut client, "INSERT INTO tcheck (a) VALUES (1)");
    run(&mut client, "ALTER TABLE tcheck ADD COLUMN d int CHECK (d > 0)");

    let error = client
        .simple_query("INSERT INTO tcheck (a, d) VALUES (2, -1)")
        .expect_err("negative value violates the check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));
    run(&mut client, "INSERT INTO tcheck (a, d) VALUES (2, 1)");

    assert_eq!(
        scalar(
            &mut client,
            "SELECT contype FROM pg_constraint WHERE conname = 'tcheck_d_check'"
        )
        .as_deref(),
        Some("c")
    );
    let constraint_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_constraint WHERE conname = 'tcheck_d_check'",
    )
    .expect("check constraint oid");
    let definition = scalar(
        &mut client,
        &format!("SELECT pg_get_constraintdef({constraint_oid}::oid)"),
    )
    .expect("check constraint definition");
    assert!(
        definition.contains("CHECK") && definition.contains("d > 0"),
        "definition was {definition:?}"
    );

    run(&mut client, "ALTER TABLE tcheck DROP CONSTRAINT tcheck_d_check");
    run(&mut client, "INSERT INTO tcheck (a, d) VALUES (3, -1)");

    // A check expression over an existing column is validated against
    // existing rows.
    run(&mut client, "CREATE TABLE tcheck2 (a int)");
    run(&mut client, "INSERT INTO tcheck2 (a) VALUES (1)");
    let error = client
        .simple_query("ALTER TABLE tcheck2 ADD COLUMN d int CHECK (a > 1)")
        .expect_err("existing row violates the check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_add_column_references() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent (id int PRIMARY KEY)");
    run(&mut client, "INSERT INTO parent (id) VALUES (1), (2)");
    run(&mut client, "CREATE TABLE child (id int)");
    run(&mut client, "INSERT INTO child (id) VALUES (1), (2)");

    run(
        &mut client,
        "ALTER TABLE child ADD COLUMN pid int REFERENCES parent(id)",
    );

    let results = run(
        &mut client,
        "SELECT conname, contype FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'child')",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("child_pid_fkey"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    let constraint_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_constraint WHERE conname = 'child_pid_fkey'",
    )
    .expect("foreign key oid");
    let definition = scalar(
        &mut client,
        &format!("SELECT pg_get_constraintdef({constraint_oid}::oid)"),
    )
    .expect("foreign key definition");
    assert!(
        definition.contains("FOREIGN KEY") && definition.contains("REFERENCES"),
        "definition was {definition:?}"
    );

    let error = client
        .simple_query("INSERT INTO child (id, pid) VALUES (3, 999)")
        .expect_err("missing parent violates the foreign key");
    assert_eq!(error.sqlstate(), Some("23503"));
    run(&mut client, "INSERT INTO child (id, pid) VALUES (3, 1)");
    run(&mut client, "INSERT INTO child (id, pid) VALUES (4, NULL)");

    run(&mut client, "ALTER TABLE child DROP CONSTRAINT child_pid_fkey");
    run(&mut client, "INSERT INTO child (id, pid) VALUES (5, 999)");

    // Existing rows with a default that violates the foreign key are rejected
    // when the column is added.
    run(&mut client, "CREATE TABLE child2 (id int)");
    run(&mut client, "INSERT INTO child2 (id) VALUES (1)");
    let error = client
        .simple_query(
            "ALTER TABLE child2 ADD COLUMN pid int DEFAULT 999 REFERENCES parent(id)",
        )
        .expect_err("existing row violates the new foreign key");
    assert_eq!(error.sqlstate(), Some("23503"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
