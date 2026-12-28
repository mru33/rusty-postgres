//! End-to-end tests for the `pg_extension` catalog and `pg_available_extensions`.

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
            "rusty_server_extension_catalog_{}_{}",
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
fn fresh_server_has_plpgsql_installed() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT count(*) FROM pg_extension");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(
        &mut client,
        "SELECT extname, extversion FROM pg_extension ORDER BY extname",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("plpgsql"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1.0"));

    let results = run(
        &mut client,
        "SELECT extowner, extnamespace, extrelocatable, extconfig IS NULL, extcondition IS NULL \
         FROM pg_extension WHERE extname = 'plpgsql'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("10"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("11"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT name, default_version, installed_version FROM pg_available_extensions \
         WHERE name = 'plpgsql'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("plpgsql"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1.0"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("1.0"));

    let results = run(
        &mut client,
        "SELECT comment FROM pg_available_extensions WHERE name = 'plpgsql'",
    );
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("PL/pgSQL procedural language")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_extension_reports_duplicates_and_unknown_extensions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("CREATE EXTENSION plpgsql")
        .expect_err("plpgsql already exists");
    assert_eq!(error.sqlstate(), Some("42710"));
    assert!(
        error
            .to_string()
            .contains("extension \"plpgsql\" already exists"),
        "{error}"
    );

    let results = run(&mut client, "CREATE EXTENSION IF NOT EXISTS plpgsql");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE EXTENSION")
    );

    let error = client
        .simple_query("CREATE EXTENSION nosuch")
        .expect_err("unknown extension");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error
            .to_string()
            .contains("extension \"nosuch\" is not available"),
        "{error}"
    );

    let error = client
        .simple_query("CREATE EXTENSION plpgsql VERSION '2.0'")
        .expect_err("unknown version");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let results = run(&mut client, "SELECT count(*) FROM pg_extension");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_extension_removes_catalog_row_and_updates_available_view() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "DROP EXTENSION plpgsql");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP EXTENSION"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_extension WHERE extname = 'plpgsql'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    let results = run(
        &mut client,
        "SELECT installed_version FROM pg_available_extensions WHERE name = 'plpgsql'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0), None);

    let error = client
        .simple_query("DROP EXTENSION plpgsql")
        .expect_err("already dropped");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(
        error
            .to_string()
            .contains("extension \"plpgsql\" does not exist"),
        "{error}"
    );

    let results = run(&mut client, "DROP EXTENSION IF EXISTS plpgsql");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP EXTENSION"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_alter_extension_manage_catalog_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "DROP EXTENSION plpgsql");
    let results = run(&mut client, "CREATE EXTENSION plpgsql");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE EXTENSION")
    );

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_extension WHERE extname = 'plpgsql'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "ALTER EXTENSION plpgsql UPDATE");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER EXTENSION")
    );

    let results = run(&mut client, "ALTER EXTENSION plpgsql UPDATE TO '1.0'");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER EXTENSION")
    );

    let results = run(&mut client, "ALTER EXTENSION plpgsql SET SCHEMA public");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER EXTENSION")
    );
    let results = run(
        &mut client,
        "SELECT extnamespace FROM pg_extension WHERE extname = 'plpgsql'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2200"));

    let error = client
        .simple_query("ALTER EXTENSION missing UPDATE")
        .expect_err("missing extension");
    assert_eq!(error.sqlstate(), Some("42704"));

    let error = client
        .simple_query("ALTER EXTENSION plpgsql SET SCHEMA nope")
        .expect_err("missing schema");
    assert_eq!(error.sqlstate(), Some("3F000"));

    run(&mut client, "DROP EXTENSION plpgsql");
    let error = client
        .simple_query("CREATE EXTENSION plpgsql SCHEMA nope")
        .expect_err("missing schema");
    assert_eq!(error.sqlstate(), Some("3F000"));

    let results = run(&mut client, "CREATE EXTENSION plpgsql SCHEMA public");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE EXTENSION")
    );
    let results = run(
        &mut client,
        "SELECT extnamespace, extversion FROM pg_extension WHERE extname = 'plpgsql'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2200"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1.0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn extension_state_persists_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(&mut client, "DROP EXTENSION plpgsql");
        let results = run(
            &mut client,
            "SELECT count(*) FROM pg_extension WHERE extname = 'plpgsql'",
        );
        assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        let results = run(
            &mut client,
            "SELECT count(*) FROM pg_extension WHERE extname = 'plpgsql'",
        );
        assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
        let results = run(
            &mut client,
            "SELECT installed_version FROM pg_available_extensions WHERE name = 'plpgsql'",
        );
        assert_eq!(text(&results[0], 0, 0), None);

        let results = run(&mut client, "CREATE EXTENSION plpgsql");
        assert_eq!(
            results[0].command_tag.as_deref(),
            Some("CREATE EXTENSION")
        );
        let results = run(&mut client, "ALTER EXTENSION plpgsql SET SCHEMA public");
        assert_eq!(
            results[0].command_tag.as_deref(),
            Some("ALTER EXTENSION")
        );
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        let results = run(
            &mut client,
            "SELECT extname, extversion, extnamespace::text FROM pg_extension ORDER BY extname",
        );
        assert_eq!(results[0].rows.len(), 1);
        assert_eq!(text(&results[0], 0, 0).as_deref(), Some("plpgsql"));
        assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1.0"));
        assert_eq!(text(&results[0], 0, 2).as_deref(), Some("2200"));

        let results = run(
            &mut client,
            "SELECT name, default_version, installed_version FROM pg_available_extensions \
             WHERE name = 'plpgsql'",
        );
        assert_eq!(results[0].rows.len(), 1);
        assert_eq!(text(&results[0], 0, 0).as_deref(), Some("plpgsql"));
        assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1.0"));
        assert_eq!(text(&results[0], 0, 2).as_deref(), Some("1.0"));
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}
