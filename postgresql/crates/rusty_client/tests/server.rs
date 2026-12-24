//! End-to-end tests against a real Rusty PostgreSQL server.
//!
//! Each test creates a fresh cluster with the `rusty_initdb` library, starts
//! the server on an ephemeral port with a Unix socket in the cluster
//! directory, and talks to it through `rusty_client`.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rusty_client::{
    BinaryValue, Client, ClientError, ClientOptions, CopyFormat, CopyOptions, FormatCode,
    QueryResult, SslMode, TransactionStatus, Value,
};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static SERVER_LOCK: Mutex<()> = Mutex::new(());

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        Self::new_with(AuthMethod::Trust, AuthMethod::Trust, None)
    }

    fn new_with(auth_local: AuthMethod, auth_host: AuthMethod, password: Option<&str>) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("rusty_client_e2e_{}_{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&directory);
        let mut options = Options::with_pgdata(&directory);
        options.username = Some("postgres".to_owned());
        options.auth_local = auth_local;
        options.auth_host = auth_host;
        options.pwprompt = password.is_some();
        options.no_locale = true;
        let input_bytes = password
            .map(|password| format!("{password}\n").into_bytes())
            .unwrap_or_default();
        let mut input = Cursor::new(input_bytes);
        let mut out = Vec::new();
        let mut err = Vec::new();
        initialize(&options, &mut input, &mut out, &mut err).unwrap_or_else(|error| {
            panic!("initdb failed: {error}\n{}", String::from_utf8_lossy(&err))
        });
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

struct TestServer {
    handle: ServerHandle,
    _cluster: Cluster,
    _guard: MutexGuard<'static, ()>,
}

impl TestServer {
    fn start() -> Self {
        Self::start_with(AuthMethod::Trust, AuthMethod::Trust, None, false)
    }

    fn start_with(
        auth_local: AuthMethod,
        auth_host: AuthMethod,
        password: Option<&str>,
        ssl: bool,
    ) -> Self {
        let guard = SERVER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cluster = Cluster::new_with(auth_local, auth_host, password);
        let sockets = cluster.path().join("sockets");
        std::fs::create_dir_all(&sockets).expect("socket directory");
        let mut config = Config::new();
        config.set("port", "0").expect("ephemeral port");
        config
            .set("listen_addresses", "127.0.0.1")
            .expect("loopback listener");
        config
            .set(
                "unix_socket_directories",
                sockets.to_str().expect("utf-8 socket path"),
            )
            .expect("unix socket directory");
        config
            .set(
                "data_directory",
                cluster.path().to_str().expect("utf-8 data path"),
            )
            .expect("data directory");
        config.set("log_statement", "none").expect("quiet logs");
        if ssl {
            config.set("ssl", "on").expect("enable ssl");
        }
        let handle = Server::start(config).expect("server starts");
        Self {
            handle,
            _cluster: cluster,
            _guard: guard,
        }
    }

    fn port(&self) -> u16 {
        self.handle.local_addr().expect("TCP listener").port()
    }

    fn socket_path(&self) -> &Path {
        self.handle.socket_path().expect("Unix listener")
    }

    fn connect_tcp(&self) -> Client {
        Client::connect(
            ClientOptions::new("postgres")
                .with_host("127.0.0.1")
                .with_port(self.port())
                .with_database("postgres")
                .with_sslmode(SslMode::Disable),
        )
        .expect("client connects over TCP")
    }

    fn connect_unix(&self) -> Client {
        Client::connect(
            ClientOptions::new("postgres")
                .with_host(self.socket_path().to_string_lossy().into_owned())
                .with_database("postgres")
                .with_sslmode(SslMode::Disable),
        )
        .expect("client connects over the Unix socket")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.handle.wait();
    }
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
fn tcp_connection_runs_simple_queries() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let results = run(&mut client, "SELECT 1");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(client.transaction_status(), TransactionStatus::Idle);
    assert!(client.parameter("server_version").is_some());

    client.close().expect("clean termination");
}

#[test]
fn unix_socket_connection_runs_simple_queries() {
    let server = TestServer::start();
    let mut client = server.connect_unix();

    let results = run(&mut client, "SELECT 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    client.close().expect("clean termination");
}

#[test]
fn prepared_statement_roundtrip() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let statement = client
        .prepare("e2e_stmt", "SELECT 1", &[])
        .expect("statement prepares");
    assert_eq!(statement.name, "e2e_stmt");
    assert_eq!(statement.columns.len(), 1);

    let result = client
        .execute_prepared("e2e_stmt", &[])
        .expect("statement executes");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("1"));
    client.close_prepared("e2e_stmt").expect("statement closes");

    let result = run(&mut client, "SELECT 3");
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("3"));
    client.close().expect("clean termination");
}

#[test]
fn named_portal_roundtrip() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    run(&mut client, "BEGIN");
    client
        .prepare("portal_stmt", "SELECT 4", &[])
        .expect("statement prepares");
    client
        .bind_portal("portal_name", "portal_stmt", &[])
        .expect("portal binds");
    let result = client
        .execute_portal("portal_name", 0)
        .expect("portal executes");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("4"));
    client.close_portal("portal_name").expect("portal closes");
    client
        .close_prepared("portal_stmt")
        .expect("statement closes");
    run(&mut client, "COMMIT");

    client.close().expect("clean termination");
}

#[test]
fn text_query_parameters_are_rejected_cleanly() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let error = client
        .execute("SELECT $1::int4", &[Some("7")])
        .expect_err("the server does not accept query parameters");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
}

#[test]
fn pipeline_returns_results_in_order() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    client.enter_pipeline().expect("pipeline enters");
    client.send("SELECT 1", &[]).expect("first batch queued");
    client.send("SELECT 2", &[]).expect("second batch queued");
    client.sync().expect("sync queued");
    let results = client.read_results().expect("results drain");
    assert_eq!(results.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[1], 0, 0).as_deref(), Some("2"));
    client.exit_pipeline().expect("pipeline exits");

    client.close().expect("clean termination");
}

#[test]
fn copy_text_in_and_out() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    run(&mut client, "CREATE TABLE text_copy (id int, name text)");
    client
        .copy_in("COPY text_copy FROM STDIN", b"1\tone\n2\t\\N\n")
        .expect("text COPY in");
    let results = run(
        &mut client,
        "SELECT id, name IS NULL FROM text_copy ORDER BY id",
    );
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("t"));

    let copied = client
        .copy_out("COPY text_copy TO STDOUT")
        .expect("text COPY out");
    let data = String::from_utf8(copied.data).expect("utf-8 COPY data");
    assert!(data.contains("1\tone\n"), "{data}");
    assert!(data.contains("2\t\\N\n"), "{data}");

    client.close().expect("clean termination");
}

#[test]
fn copy_csv_in_and_out_with_options() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    run(&mut client, "CREATE TABLE csv_copy (id int, name text)");
    let options = CopyOptions {
        format: CopyFormat::Csv,
        header: true,
        ..CopyOptions::default()
    };
    client
        .copy_in_with_options(
            "COPY csv_copy FROM STDIN",
            &options,
            b"id,name\n1,one\n2,\"two, three\"\n3,\n",
        )
        .expect("CSV COPY in");

    let results = run(&mut client, "SELECT id, name FROM csv_copy ORDER BY id");
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("two, three"));
    assert_eq!(text(&results[0], 2, 1), None);

    let copied = client
        .copy_out_with_options("COPY csv_copy TO STDOUT", &options)
        .expect("CSV COPY out");
    let data = String::from_utf8(copied.data).expect("utf-8 COPY data");
    assert!(data.starts_with("id,name\n"), "{data}");
    assert!(data.contains("\"two, three\""), "{data}");

    client.close().expect("clean termination");
}

#[test]
fn copy_binary_is_rejected_cleanly() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    run(&mut client, "CREATE TABLE binary_copy (id int)");
    let error = client
        .copy_in_binary(
            "COPY binary_copy FROM STDIN WITH (FORMAT binary)",
            &[vec![Some(1i32.to_be_bytes().to_vec())]],
        )
        .expect_err("the server does not accept binary COPY input");
    assert!(
        matches!(error, ClientError::Unsupported(_)),
        "unexpected error: {error:?}"
    );

    let error = client
        .copy_out_binary("COPY binary_copy TO STDOUT WITH (FORMAT binary)")
        .expect_err("the server does not produce binary COPY output");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
}

#[test]
fn binary_parameter_and_result_formats_are_rejected_cleanly() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let error = client
        .execute_typed(
            "SELECT $1::int4",
            &[Value::Binary(BinaryValue::Int4(7))],
            &[],
        )
        .expect_err("the server does not accept binary parameters");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let error = client
        .execute_typed("SELECT 1", &[], &[FormatCode::Binary])
        .expect_err("the server does not produce binary results");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
}

#[test]
fn transaction_status_transitions() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    assert_eq!(client.transaction_status(), TransactionStatus::Idle);
    run(&mut client, "BEGIN");
    assert_eq!(
        client.transaction_status(),
        TransactionStatus::InTransaction
    );

    let error = client
        .simple_query("SELECT FROM")
        .expect_err("syntax error fails");
    assert_eq!(error.sqlstate(), Some("42601"));
    assert_eq!(
        client.transaction_status(),
        TransactionStatus::FailedTransaction
    );

    run(&mut client, "ROLLBACK");
    assert_eq!(client.transaction_status(), TransactionStatus::Idle);

    client.close().expect("clean termination");
}

#[test]
fn error_sqlstate_and_connection_recovery() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let error = client
        .simple_query("SELECT * FROM missing_relation")
        .expect_err("missing relation fails");
    assert!(error.sqlstate().is_some(), "{error:?}");

    let error = client
        .simple_query("SELECT FROM")
        .expect_err("syntax error");
    assert_eq!(error.sqlstate(), Some("42601"));

    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
}

#[test]
fn poll_notifications_times_out_without_blocking() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let start = Instant::now();
    let notifications = client
        .poll_notifications(Duration::from_millis(100))
        .expect("poll succeeds");
    let elapsed = start.elapsed();
    assert!(notifications.is_empty());
    assert!(
        elapsed >= Duration::from_millis(90),
        "returned too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "returned too late: {elapsed:?}"
    );

    client.close().expect("clean termination");
}

#[test]
fn cancel_request_is_accepted() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    assert!(client.cancel_token().is_some());
    client.cancel().expect("cancel request is sent");
    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
}

#[test]
fn pgpass_lookup_supplies_a_password() {
    let server = TestServer::start();
    let options = ClientOptions::new("postgres")
        .with_host("127.0.0.1")
        .with_port(server.port())
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);

    let path = std::env::temp_dir().join(format!(
        "rusty_client_pgpass_{}_{}.conf",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(
        &path,
        format!("127.0.0.1:{}:postgres:postgres:secret\n", server.port()),
    )
    .expect("write pgpass");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("pgpass permissions");
    }

    let password = options
        .pgpass_password_from_file(&path)
        .expect("pgpass lookup")
        .expect("matching pgpass entry");
    assert_eq!(password, "secret");

    let mut client = Client::connect(options.with_password(password)).expect("client connects");
    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn replication_startup_is_rejected() {
    let server = TestServer::start();
    let error = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::Disable)
            .with_replication("database"),
    )
    .expect_err("replication connections are rejected");
    assert_eq!(error.sqlstate(), Some("0A000"));
}

#[test]
fn function_call_reports_server_unsupported() {
    use rusty_client::FunctionCall;

    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let error = client
        .function_call(&FunctionCall::new(1))
        .expect_err("the server does not implement FunctionCall");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");
}

#[test]
fn notice_handler_is_installed_and_released() {
    let server = TestServer::start();
    let mut client = server.connect_tcp();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    client.set_notice_handler(move |notice| {
        handler_seen
            .lock()
            .expect("notice lock")
            .push(notice.message.clone());
    });
    run(&mut client, "SELECT 1");
    client.clear_notice_handler();
    assert!(client.notices().is_empty());
    assert!(seen.lock().expect("notice lock").is_empty());

    client.close().expect("clean termination");
}


#[test]
fn scram_sha256_authentication_is_negotiated() {
    let server = TestServer::start_with(
        AuthMethod::Trust,
        AuthMethod::ScramSha256,
        Some("s3cret"),
        false,
    );

    let connect = |password: Option<&str>| {
        let mut options = ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::Disable);
        if let Some(password) = password {
            options = options.with_password(password);
        }
        Client::connect(options)
    };

    let mut client = connect(Some("s3cret")).expect("correct password connects");
    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");

    let error = connect(Some("wrong"))
        .err()
        .expect("wrong password is rejected");
    assert_eq!(error.sqlstate(), Some("28P01"), "{error:?}");

    let error = connect(None).err().expect("missing password is rejected");
    assert!(matches!(error, ClientError::Auth(_)), "{error:?}");

    // The local socket still uses trust.
    let mut local = server.connect_unix();
    let results = run(&mut local, "SELECT 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    local.close().expect("clean termination");
}

#[test]
fn tls_negotiation_against_the_real_server() {
    let server = TestServer::start_with(AuthMethod::Trust, AuthMethod::Trust, None, true);

    let mut require = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::Require),
    )
    .expect("require negotiates TLS");
    let results = run(&mut require, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    require.close().expect("clean termination");

    let mut prefer = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::Prefer),
    )
    .expect("prefer negotiates TLS");
    let results = run(&mut prefer, "SELECT 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    prefer.close().expect("clean termination");

    let error = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::VerifyFull),
    )
    .err()
    .expect("verify-full without a CA is rejected");
    assert!(matches!(error, ClientError::Tls(_)), "{error:?}");
}

#[test]
fn ssl_prefer_falls_back_and_require_fails_when_server_has_no_tls() {
    let server = TestServer::start();
    let mut client = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::Prefer),
    )
    .expect("prefer falls back to plaintext");
    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    client.close().expect("clean termination");

    let error = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("postgres")
            .with_sslmode(SslMode::Require),
    )
    .err()
    .expect("require fails without TLS");
    assert!(matches!(error, ClientError::Unsupported(_)), "{error:?}");
}
