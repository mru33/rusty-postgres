//! End-to-end tests for the `pg_stat_get_*` statistics functions.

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
            "rusty_server_stat_funcs_{}_{}",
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
fn stat_get_functions_report_live_server_statistics() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");
    let count = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("2"));

    // Relation counters for the table created after startup.
    let results = run(
        &mut client,
        "SELECT pg_stat_get_tuples_inserted(oid) FROM pg_class WHERE relname::text = 't'",
    );
    let inserted: i64 = text(&results[0], 0, 0)
        .expect("inserted counter")
        .parse()
        .expect("integer");
    assert!(inserted >= 2, "tuples_inserted = {inserted}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_live_tuples(oid) FROM pg_class WHERE relname::text = 't'",
    );
    let live: i64 = text(&results[0], 0, 0)
        .expect("live tuples")
        .parse()
        .expect("integer");
    assert!(live >= 2, "live_tuples = {live}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_numscans(oid) FROM pg_class WHERE relname::text = 't'",
    );
    let scans: i64 = text(&results[0], 0, 0)
        .expect("numscans")
        .parse()
        .expect("integer");
    assert!(scans >= 1, "numscans = {scans}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_tuples_returned(oid) FROM pg_class WHERE relname::text = 't'",
    );
    let returned: i64 = text(&results[0], 0, 0)
        .expect("tuples_returned")
        .parse()
        .expect("integer");
    assert!(returned >= 2, "tuples_returned = {returned}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_lastscan(oid) FROM pg_class WHERE relname::text = 't'",
    );
    assert!(text(&results[0], 0, 0).is_some(), "lastscan is not NULL");

    // Unknown OID returns the zero/NULL defaults.
    let results = run(&mut client, "SELECT pg_stat_get_numscans(0::oid)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT pg_stat_get_lastscan(0::oid)");
    assert_eq!(text(&results[0], 0, 0), None);

    // Database counters for the connected database.
    let results = run(
        &mut client,
        "SELECT pg_stat_get_db_xact_commit(oid) FROM pg_database WHERE datname::text = 'postgres'",
    );
    let commits: i64 = text(&results[0], 0, 0)
        .expect("xact_commit")
        .parse()
        .expect("integer");
    assert!(commits >= 1, "xact_commit = {commits}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_db_sessions(oid) FROM pg_database WHERE datname::text = 'postgres'",
    );
    let sessions: i64 = text(&results[0], 0, 0)
        .expect("sessions")
        .parse()
        .expect("integer");
    assert!(sessions >= 1, "sessions = {sessions}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_db_numbackends(oid) FROM pg_database WHERE datname::text = 'postgres'",
    );
    let backends: i64 = text(&results[0], 0, 0)
        .expect("numbackends")
        .parse()
        .expect("integer");
    assert!(backends >= 1, "numbackends = {backends}");

    let results = run(
        &mut client,
        "SELECT pg_stat_get_db_stat_reset_time(oid) FROM pg_database WHERE datname::text = 'postgres'",
    );
    assert!(
        text(&results[0], 0, 0).is_some(),
        "db stat_reset_time is not NULL"
    );

    // Backend getters for this connection.
    let pid_results = run(&mut client, "SELECT pg_backend_pid()");
    let pid = text(&pid_results[0], 0, 0).expect("backend pid");
    let results = run(
        &mut client,
        &format!("SELECT pg_stat_get_backend_pid({pid})"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some(pid.as_str()));

    let results = run(
        &mut client,
        &format!("SELECT pg_stat_get_backend_dbid({pid})"),
    );
    assert!(
        text(&results[0], 0, 0).is_some(),
        "backend dbid is not NULL"
    );

    let results = run(
        &mut client,
        &format!("SELECT pg_stat_get_backend_activity({pid})"),
    );
    let activity = text(&results[0], 0, 0).expect("backend activity");
    assert!(
        activity.contains("pg_stat_get_backend_activity"),
        "activity = {activity}"
    );

    let results = run(
        &mut client,
        &format!("SELECT pg_stat_get_backend_client_port({pid})"),
    );
    let port: i64 = text(&results[0], 0, 0)
        .expect("client port")
        .parse()
        .expect("integer");
    assert!(port > 0, "client_port = {port}");

    let results = run(
        &mut client,
        &format!("SELECT pg_stat_get_backend_client_addr({pid})"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("127.0.0.1"));

    let results = run(&mut client, "SELECT pg_stat_get_backend_idset()");
    let idset = text(&results[0], 0, 0).expect("backend idset");
    assert!(idset.contains(&pid), "idset = {idset}");

    // Server-wide counters that are not tracked report zero/NULL.
    let results = run(&mut client, "SELECT pg_stat_get_buf_alloc()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(
        &mut client,
        "SELECT pg_stat_get_checkpointer_stat_reset_time()",
    );
    assert_eq!(text(&results[0], 0, 0), None);

    // Unknown backend pid returns NULL.
    let results = run(&mut client, "SELECT pg_stat_get_backend_pid(-1)");
    assert_eq!(text(&results[0], 0, 0), None);
}
