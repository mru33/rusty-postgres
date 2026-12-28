//! End-to-end tests for the remaining `ALTER TABLE` actions.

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
            "rusty_server_alter_actions_{}_{}",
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

fn alter_tag(client: &mut Client, sql: &str) {
    let results = run(client, sql);
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    text(&results[0], 0, 0)
}

#[test]
fn alter_table_rename_and_validate_constraint() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE constrained (id int)");
    run(
        &mut client,
        "ALTER TABLE constrained ADD CONSTRAINT uq UNIQUE (id)",
    );
    run(&mut client, "INSERT INTO constrained VALUES (1)");

    alter_tag(&mut client, "ALTER TABLE constrained RENAME CONSTRAINT uq TO uq_new");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_constraint WHERE conname = 'uq_new'",
        )
        .as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_constraint WHERE conname = 'uq'",
        )
        .as_deref(),
        Some("0")
    );
    let constraint_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_constraint WHERE conname = 'uq_new'",
    )
    .expect("constraint oid");
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_get_constraintdef({constraint_oid}::oid)"),
        )
        .as_deref(),
        Some("UNIQUE (id)")
    );

    // Missing old constraint.
    let error = client
        .simple_query("ALTER TABLE constrained RENAME CONSTRAINT missing TO other")
        .expect_err("missing constraint");
    assert_eq!(error.sqlstate(), Some("42704"));
    // Duplicate new constraint.
    run(
        &mut client,
        "ALTER TABLE constrained ADD CONSTRAINT uq2 CHECK (id > 0)",
    );
    let error = client
        .simple_query("ALTER TABLE constrained RENAME CONSTRAINT uq_new TO uq2")
        .expect_err("duplicate constraint");
    assert_eq!(error.sqlstate(), Some("42710"));

    // Renaming a CHECK constraint updates the DDL metadata too.
    alter_tag(&mut client, "ALTER TABLE constrained RENAME CONSTRAINT uq2 TO ck_new");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_constraint WHERE conname = 'ck_new'",
        )
        .as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_constraint WHERE conname = 'uq2'",
        )
        .as_deref(),
        Some("0")
    );

    // Renaming a foreign key updates both the catalog and DDL metadata.
    run(&mut client, "CREATE TABLE fk_child (id int)");
    run(
        &mut client,
        "ALTER TABLE fk_child ADD CONSTRAINT fk_name FOREIGN KEY (id) REFERENCES constrained (id)",
    );
    alter_tag(&mut client, "ALTER TABLE fk_child RENAME CONSTRAINT fk_name TO fk_new");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_constraint WHERE conname = 'fk_new'",
        )
        .as_deref(),
        Some("1")
    );

    // VALIDATE CONSTRAINT succeeds for existing constraints.
    alter_tag(&mut client, "ALTER TABLE constrained VALIDATE CONSTRAINT uq_new");
    alter_tag(&mut client, "ALTER TABLE constrained VALIDATE CONSTRAINT ck_new");
    alter_tag(&mut client, "ALTER TABLE fk_child VALIDATE CONSTRAINT fk_new");
    let error = client
        .simple_query("ALTER TABLE constrained VALIDATE CONSTRAINT missing")
        .expect_err("missing constraint");
    assert_eq!(error.sqlstate(), Some("42704"));
    // IF EXISTS suppresses the missing error.
    alter_tag(
        &mut client,
        "ALTER TABLE constrained VALIDATE CONSTRAINT IF EXISTS missing",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_storage_parameters_and_persistence() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE storage_t (id int)");
    run(&mut client, "INSERT INTO storage_t VALUES (1)");

    alter_tag(&mut client, "ALTER TABLE storage_t SET (fillfactor = 70)");
    let results = run(&mut client, "SELECT id FROM storage_t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let error = client
        .simple_query("ALTER TABLE storage_t SET (fillfactor = 5)")
        .expect_err("fillfactor out of range");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error.to_string().contains("out of bounds for option \"fillfactor\""),
        "unexpected message: {error}"
    );

    // Unknown storage parameters are accepted without error.
    alter_tag(
        &mut client,
        "ALTER TABLE storage_t SET (autovacuum_enabled = false)",
    );
    alter_tag(&mut client, "ALTER TABLE storage_t RESET (fillfactor)");
    run(&mut client, "INSERT INTO storage_t VALUES (2)");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM storage_t").as_deref(),
        Some("2")
    );

    // SET UNLOGGED / SET LOGGED update pg_class.relpersistence.
    alter_tag(&mut client, "ALTER TABLE storage_t SET UNLOGGED");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT relpersistence FROM pg_class WHERE relname = 'storage_t'",
        )
        .as_deref(),
        Some("u")
    );
    alter_tag(&mut client, "ALTER TABLE storage_t SET LOGGED");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT relpersistence FROM pg_class WHERE relname = 'storage_t'",
        )
        .as_deref(),
        Some("p")
    );

    // SET ACCESS METHOD heap and invalid method handling.
    alter_tag(&mut client, "ALTER TABLE storage_t SET ACCESS METHOD heap");
    run(&mut client, "INSERT INTO storage_t VALUES (3)");
    let results = run(&mut client, "SELECT id FROM storage_t ORDER BY id");
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    let error = client
        .simple_query("ALTER TABLE storage_t SET ACCESS METHOD nosuchmethod")
        .expect_err("unknown access method");
    assert_eq!(error.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_cluster_and_replica_identity() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE cluster_t (id int)");
    run(&mut client, "INSERT INTO cluster_t VALUES (1), (2)");
    run(&mut client, "CREATE INDEX cluster_idx ON cluster_t (id)");

    alter_tag(&mut client, "ALTER TABLE cluster_t CLUSTER ON cluster_idx");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT indisclustered FROM pg_index \
             WHERE indexrelid = (SELECT oid FROM pg_class WHERE relname = 'cluster_idx')",
        )
        .as_deref(),
        Some("t")
    );

    let error = client
        .simple_query("ALTER TABLE cluster_t CLUSTER ON missing_idx")
        .expect_err("missing index");
    assert_eq!(error.sqlstate(), Some("42704"));

    alter_tag(&mut client, "ALTER TABLE cluster_t SET WITHOUT CLUSTER");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT indisclustered FROM pg_index \
             WHERE indexrelid = (SELECT oid FROM pg_class WHERE relname = 'cluster_idx')",
        )
        .as_deref(),
        Some("f")
    );

    alter_tag(&mut client, "ALTER TABLE cluster_t REPLICA IDENTITY DEFAULT");
    alter_tag(&mut client, "ALTER TABLE cluster_t REPLICA IDENTITY FULL");
    alter_tag(&mut client, "ALTER TABLE cluster_t REPLICA IDENTITY NOTHING");
    alter_tag(
        &mut client,
        "ALTER TABLE cluster_t REPLICA IDENTITY USING INDEX cluster_idx",
    );
    let error = client
        .simple_query("ALTER TABLE cluster_t REPLICA IDENTITY USING INDEX missing_idx")
        .expect_err("missing index");
    assert_eq!(error.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_inherit_and_no_inherit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE parent_t (id int)");
    run(&mut client, "CREATE TABLE child_t (id int)");
    run(&mut client, "INSERT INTO parent_t VALUES (1)");
    run(&mut client, "INSERT INTO child_t VALUES (2)");

    let before: i64 = scalar(&mut client, "SELECT count(*) FROM pg_inherits")
        .expect("pg_inherits count")
        .parse()
        .expect("number");

    alter_tag(&mut client, "ALTER TABLE child_t INHERIT parent_t");
    let results = run(&mut client, "SELECT id FROM parent_t ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    let after_inherit: i64 = scalar(&mut client, "SELECT count(*) FROM pg_inherits")
        .expect("pg_inherits count")
        .parse()
        .expect("number");
    assert_eq!(after_inherit, before + 1);

    // Duplicate inheritance and circular inheritance are rejected.
    let error = client
        .simple_query("ALTER TABLE child_t INHERIT parent_t")
        .expect_err("duplicate inherit");
    assert_eq!(error.sqlstate(), Some("42P07"));
    let error = client
        .simple_query("ALTER TABLE parent_t INHERIT child_t")
        .expect_err("circular inherit");
    assert_eq!(error.sqlstate(), Some("42P07"));

    alter_tag(&mut client, "ALTER TABLE child_t NO INHERIT parent_t");
    let results = run(&mut client, "SELECT id FROM parent_t ORDER BY id");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let after_no_inherit: i64 = scalar(&mut client, "SELECT count(*) FROM pg_inherits")
        .expect("pg_inherits count")
        .parse()
        .expect("number");
    assert_eq!(after_no_inherit, before);

    // Missing parent and non-table parent errors.
    let error = client
        .simple_query("ALTER TABLE child_t INHERIT missing_parent")
        .expect_err("missing parent");
    assert_eq!(error.sqlstate(), Some("42P01"));
    run(&mut client, "CREATE VIEW parent_view AS SELECT 1 AS id");
    let error = client
        .simple_query("ALTER TABLE child_t INHERIT parent_view")
        .expect_err("view parent");
    assert_eq!(error.sqlstate(), Some("42809"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_column_options_and_generated_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE col_t (id int, a int, b int)");
    run(&mut client, "INSERT INTO col_t VALUES (1, 10, 20)");

    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a SET STATISTICS 100",
    );
    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a SET STATISTICS -1",
    );
    let error = client
        .simple_query("ALTER TABLE col_t ALTER COLUMN missing SET STATISTICS 100")
        .expect_err("missing column");
    assert_eq!(error.sqlstate(), Some("42703"));
    let error = client
        .simple_query("ALTER TABLE col_t ALTER COLUMN a SET STATISTICS 20000")
        .expect_err("statistics out of range");
    assert_eq!(error.sqlstate(), Some("22023"));

    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a SET STORAGE external",
    );
    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a SET STORAGE main",
    );
    let error = client
        .simple_query("ALTER TABLE col_t ALTER COLUMN a SET STORAGE bogus")
        .expect_err("invalid storage");
    assert_eq!(error.sqlstate(), Some("22023"));

    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a SET COMPRESSION lz4",
    );
    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a SET COMPRESSION pglz",
    );
    let error = client
        .simple_query("ALTER TABLE col_t ALTER COLUMN a SET COMPRESSION zstd")
        .expect_err("invalid compression");
    assert_eq!(error.sqlstate(), Some("22023"));
    alter_tag(
        &mut client,
        "ALTER TABLE col_t ALTER COLUMN a RESET (n_distinct)",
    );

    // Generated column expression can be replaced and then dropped.
    run(
        &mut client,
        "CREATE TABLE gen_t (a int, b int GENERATED ALWAYS AS (a + 1) STORED)",
    );
    run(&mut client, "INSERT INTO gen_t (a) VALUES (1)");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM gen_t").as_deref(),
        Some("2")
    );
    alter_tag(
        &mut client,
        "ALTER TABLE gen_t ALTER COLUMN b SET EXPRESSION AS (a + 10)",
    );
    assert_eq!(
        scalar(&mut client, "SELECT b FROM gen_t").as_deref(),
        Some("11")
    );
    alter_tag(
        &mut client,
        "ALTER TABLE gen_t ALTER COLUMN b DROP EXPRESSION",
    );
    run(&mut client, "INSERT INTO gen_t (a, b) VALUES (2, 99)");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM gen_t WHERE a = 2").as_deref(),
        Some("99")
    );
    // Dropping a non-generated expression errors unless IF EXISTS.
    let error = client
        .simple_query("ALTER TABLE gen_t ALTER COLUMN b DROP EXPRESSION")
        .expect_err("not generated");
    assert_eq!(error.sqlstate(), Some("42809"));
    alter_tag(
        &mut client,
        "ALTER TABLE gen_t ALTER COLUMN b DROP EXPRESSION IF EXISTS",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_identity_actions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE ident_t (id int, v text)");
    alter_tag(
        &mut client,
        "ALTER TABLE ident_t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT attnotnull FROM pg_attribute \
             WHERE attrelid = (SELECT oid FROM pg_class WHERE relname = 'ident_t') \
             AND attname = 'id'",
        )
        .as_deref(),
        Some("t")
    );
    run(&mut client, "INSERT INTO ident_t (v) VALUES ('a')");
    assert_eq!(
        scalar(&mut client, "SELECT id FROM ident_t WHERE v = 'a'").as_deref(),
        Some("1")
    );
    // GENERATED ALWAYS rejects explicit values.
    let error = client
        .simple_query("INSERT INTO ident_t (id, v) VALUES (5, 'b')")
        .expect_err("always identity");
    assert_eq!(error.sqlstate(), Some("428C9"));
    // Switching to BY DEFAULT allows explicit values.
    alter_tag(
        &mut client,
        "ALTER TABLE ident_t ALTER COLUMN id SET GENERATED BY DEFAULT",
    );
    run(&mut client, "INSERT INTO ident_t (id, v) VALUES (5, 'b')");
    assert_eq!(
        scalar(&mut client, "SELECT id FROM ident_t WHERE v = 'b'").as_deref(),
        Some("5")
    );
    // Dropping the identity clears the default and drops the sequence.
    alter_tag(
        &mut client,
        "ALTER TABLE ident_t ALTER COLUMN id DROP IDENTITY",
    );
    run(&mut client, "INSERT INTO ident_t (id, v) VALUES (7, 'c')");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM pg_class WHERE relname = 'ident_t_id_seq'")
            .as_deref(),
        Some("0")
    );
    let error = client
        .simple_query("ALTER TABLE ident_t ALTER COLUMN id DROP IDENTITY")
        .expect_err("not identity");
    assert_eq!(error.sqlstate(), Some("42809"));
    alter_tag(
        &mut client,
        "ALTER TABLE ident_t ALTER COLUMN id DROP IDENTITY IF EXISTS",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_alter_constraint_reports_feature_not_supported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE ac_t (id int, CONSTRAINT ck CHECK (id > 0))",
    );
    let error = client
        .simple_query("ALTER TABLE ac_t ALTER CONSTRAINT ck DEFERRABLE")
        .expect_err("deferrable unsupported");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error.to_string().contains("ALTER CONSTRAINT"),
        "unexpected message: {error}"
    );
    let error = client
        .simple_query("ALTER TABLE ac_t ALTER CONSTRAINT missing DEFERRABLE")
        .expect_err("missing constraint");
    assert_eq!(error.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
