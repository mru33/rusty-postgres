//! End-to-end tests for per-database and per-role parameter defaults set with
//! `ALTER DATABASE ... SET/RESET` and `ALTER ROLE ... SET/RESET`.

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
            "rusty_server_role_database_settings_{}_{}",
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

fn show(client: &mut Client, name: &str) -> Option<String> {
    let results = run(client, &format!("SHOW {name}"));
    text(&results[0], 0, 0)
}

#[test]
fn database_settings_apply_only_to_new_sessions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("4096"));

    let results = run(&mut client, "ALTER DATABASE postgres SET work_mem = '8MB'");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DATABASE"));
    // The session that ran ALTER DATABASE keeps its previous value.
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("4096"));

    let mut fresh = connect(&handle);
    assert_eq!(show(&mut fresh, "work_mem").as_deref(), Some("8192"));
    // Session-level SET still overrides the database default at runtime.
    run(&mut fresh, "SET work_mem = '16MB'");
    assert_eq!(show(&mut fresh, "work_mem").as_deref(), Some("16384"));
    fresh.close().expect("clean termination");

    let mut another = connect(&handle);
    assert_eq!(show(&mut another, "work_mem").as_deref(), Some("8192"));
    // The original session is still unaffected.
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("4096"));

    another.close().expect("clean termination");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn role_settings_override_database_settings() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    let results = run(&mut admin, "ALTER DATABASE postgres SET work_mem = '8MB'");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DATABASE"));
    let mut db_only = connect(&handle);
    assert_eq!(show(&mut db_only, "work_mem").as_deref(), Some("8192"));

    let results = run(&mut admin, "ALTER ROLE postgres SET work_mem = '9MB'");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER ROLE"));
    // Existing session still has the database-only value.
    assert_eq!(show(&mut db_only, "work_mem").as_deref(), Some("8192"));

    let mut fresh = connect(&handle);
    assert_eq!(show(&mut fresh, "work_mem").as_deref(), Some("9216"));
    // Session-level SET overrides both defaults.
    run(&mut fresh, "SET work_mem = '10MB'");
    assert_eq!(show(&mut fresh, "work_mem").as_deref(), Some("10240"));
    fresh.close().expect("clean termination");

    let results = run(
        &mut admin,
        "ALTER DATABASE postgres SET application_name = 'db_app'",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DATABASE"));
    let mut db_app = connect(&handle);
    assert_eq!(
        show(&mut db_app, "application_name").as_deref(),
        Some("db_app")
    );
    db_app.close().expect("clean termination");

    let results = run(
        &mut admin,
        "ALTER ROLE postgres SET application_name = 'role_app'",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER ROLE"));
    let mut role_app = connect(&handle);
    assert_eq!(
        show(&mut role_app, "application_name").as_deref(),
        Some("role_app")
    );
    assert_eq!(show(&mut role_app, "work_mem").as_deref(), Some("9216"));

    role_app.close().expect("clean termination");
    db_only.close().expect("clean termination");
    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn reset_removes_settings() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(&mut admin, "ALTER DATABASE postgres SET work_mem = '8MB'");
    run(&mut admin, "ALTER ROLE postgres SET work_mem = '9MB'");
    let mut client = connect(&handle);
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("9216"));
    client.close().expect("clean termination");

    let results = run(&mut admin, "ALTER ROLE postgres RESET work_mem");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER ROLE"));
    let mut client = connect(&handle);
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("8192"));
    client.close().expect("clean termination");

    let results = run(&mut admin, "ALTER DATABASE postgres RESET work_mem");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DATABASE"));
    let mut client = connect(&handle);
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("4096"));
    client.close().expect("clean termination");

    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn settings_persist_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "ALTER DATABASE postgres SET work_mem = '8MB'");
    run(
        &mut client,
        "ALTER DATABASE postgres SET application_name = 'db_app'",
    );
    run(&mut client, "ALTER ROLE postgres SET work_mem = '9MB'");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("9216"));
    assert_eq!(
        show(&mut client, "application_name").as_deref(),
        Some("db_app")
    );
    // Reset the role override; the database default must still persist.
    run(&mut client, "ALTER ROLE postgres RESET work_mem");
    client.close().expect("clean termination");

    let mut client = connect(&handle);
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("8192"));
    assert_eq!(
        show(&mut client, "application_name").as_deref(),
        Some("db_app")
    );
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn invalid_parameter_name_and_value_are_rejected() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("ALTER DATABASE postgres SET no_such_parameter = '1'")
        .expect_err("unknown database setting");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("no_such_parameter"));

    let error = client
        .simple_query("ALTER ROLE postgres SET no_such_parameter = '1'")
        .expect_err("unknown role setting");
    assert_eq!(error.sqlstate(), Some("42704"));

    let error = client
        .simple_query("ALTER DATABASE postgres SET work_mem = 'abc'")
        .expect_err("invalid database setting value");
    assert_eq!(error.sqlstate(), Some("22023"));

    let error = client
        .simple_query("ALTER ROLE postgres SET work_mem = '12parsecs'")
        .expect_err("invalid role setting value");
    assert_eq!(error.sqlstate(), Some("22023"));

    // RESET of an unknown parameter is also rejected.
    let error = client
        .simple_query("ALTER ROLE postgres RESET no_such_parameter")
        .expect_err("unknown role reset");
    assert_eq!(error.sqlstate(), Some("42704"));

    // Failed ALTERs leave the session default untouched.
    let mut fresh = connect(&handle);
    assert_eq!(show(&mut fresh, "work_mem").as_deref(), Some("4096"));
    fresh.close().expect("clean termination");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
