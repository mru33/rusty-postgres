//! End-to-end tests for connection-time restrictions: role login, database
//! allow_connections, and per-role/per-database connection limits.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusty_client::{Client, ClientError, ClientOptions, QueryResult, SslMode};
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
            "rusty_server_connection_limits_{}_{}",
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

fn connect_as(handle: &ServerHandle, user: &str) -> Result<Client, ClientError> {
    let port = handle.local_addr().expect("TCP listener").port();
    let options = ClientOptions::new(user)
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    Client::connect(options)
}

fn connect(handle: &ServerHandle) -> Client {
    connect_as(handle, "postgres").expect("client connects")
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn connect_until_ok(handle: &ServerHandle, user: &str) -> Client {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match connect_as(handle, user) {
            Ok(client) => return client,
            Err(error) if Instant::now() >= deadline => {
                panic!("connecting as {user} did not succeed: {error}")
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[test]
fn nologin_role_cannot_connect() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(&mut admin, "CREATE ROLE nologin_role");
    let error = connect_as(&handle, "nologin_role").expect_err("NOLOGIN role is rejected");
    assert_eq!(error.sqlstate(), Some("28000"), "{error}");
    assert!(
        error
            .to_string()
            .contains("role \"nologin_role\" is not permitted to log in"),
        "{error}"
    );

    run(&mut admin, "CREATE ROLE login_role LOGIN");
    let client = connect_as(&handle, "login_role").expect("LOGIN role connects");
    client.close().expect("clean termination");

    run(&mut admin, "ALTER ROLE login_role NOLOGIN");
    let error = connect_as(&handle, "login_role").expect_err("ALTER ROLE NOLOGIN is rejected");
    assert_eq!(error.sqlstate(), Some("28000"), "{error}");
    assert!(
        error
            .to_string()
            .contains("role \"login_role\" is not permitted to log in"),
        "{error}"
    );

    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn database_allow_connections_false_rejects_new_connections() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(
        &mut admin,
        "ALTER DATABASE postgres WITH ALLOW_CONNECTIONS false",
    );
    let error = connect_as(&handle, "postgres").expect_err("connections are disallowed");
    assert_eq!(error.sqlstate(), Some("55000"), "{error}");
    assert!(
        error
            .to_string()
            .contains("database \"postgres\" is not currently accepting connections"),
        "{error}"
    );

    run(
        &mut admin,
        "ALTER DATABASE postgres WITH ALLOW_CONNECTIONS true",
    );
    let fresh = connect_as(&handle, "postgres").expect("connections allowed again");
    fresh.close().expect("clean termination");

    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn role_connection_limit_is_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(
        &mut admin,
        "CREATE ROLE limited LOGIN CONNECTION LIMIT 1",
    );
    let first = connect_as(&handle, "limited").expect("first connection succeeds");
    let error = connect_as(&handle, "limited").expect_err("second connection is rejected");
    assert_eq!(error.sqlstate(), Some("53300"), "{error}");
    assert!(
        error
            .to_string()
            .contains("too many connections for role \"limited\""),
        "{error}"
    );

    first.close().expect("clean termination");
    let second = connect_until_ok(&handle, "limited");
    second.close().expect("clean termination");

    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn database_connection_limit_is_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(
        &mut admin,
        "CREATE ROLE db_user1 LOGIN; \
         CREATE ROLE db_user2 LOGIN; \
         ALTER DATABASE postgres CONNECTION LIMIT 2",
    );
    // The admin session already occupies one of the two database slots.
    let first = connect_as(&handle, "db_user1").expect("second slot is available");
    let error = connect_as(&handle, "db_user2").expect_err("database is full");
    assert_eq!(error.sqlstate(), Some("53300"), "{error}");
    assert!(
        error
            .to_string()
            .contains("too many connections for database \"postgres\""),
        "{error}"
    );

    // A superuser bypasses the database connection limit.
    let superuser = connect_as(&handle, "postgres").expect("superuser bypasses limit");
    superuser.close().expect("clean termination");

    first.close().expect("clean termination");
    let second = connect_until_ok(&handle, "db_user2");
    second.close().expect("clean termination");

    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn expired_role_valid_until_rejects_login() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(
        &mut admin,
        "CREATE ROLE expired_role LOGIN VALID UNTIL '2000-01-01'; \
         CREATE ROLE future_role LOGIN VALID UNTIL '2999-01-01'",
    );
    let error = connect_as(&handle, "expired_role").expect_err("expired role is rejected");
    assert_eq!(error.sqlstate(), Some("28000"), "{error}");
    assert!(
        error
            .to_string()
            .contains("user \"expired_role\" has expired"),
        "{error}"
    );

    let future = connect_as(&handle, "future_role").expect("future VALID UNTIL connects");
    future.close().expect("clean termination");

    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
