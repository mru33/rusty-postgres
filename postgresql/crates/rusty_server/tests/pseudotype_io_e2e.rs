//! End-to-end tests for pseudotype/internal type I/O and in_range().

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
            "rusty_server_pseudotype_{}_{}",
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

fn err_msg(client: &mut Client, sql: &str) -> String {
    client.simple_query(sql).expect_err("query fails").to_string()
}

#[test]
fn pseudotype_and_catalog_io_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // cstring/unknown/void
    let r = run(&mut client, "SELECT cstring_in('hello') IS NOT NULL");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT cstring_out('hello')");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("hello"));
    let r = run(&mut client, "SELECT cstring_recv('\\x6869'::bytea) IS NOT NULL");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT octet_length(cstring_send('hi'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("2"));

    let r = run(&mut client, "SELECT void_in('')");
    assert_eq!(text(&r[0], 0, 0), None);
    let r = run(&mut client, "SELECT void_out(void_in(''))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some(""));
    let r = run(&mut client, "SELECT void_recv(''::bytea)");
    assert_eq!(text(&r[0], 0, 0), None);
    let r = run(&mut client, "SELECT octet_length(void_send(void_in('')))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("0"));

    let r = run(&mut client, "SELECT unknownin('abc') IS NOT NULL");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT unknownout('abc')");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("abc"));
    let r = run(&mut client, "SELECT unknownrecv('\\x6162'::bytea) IS NOT NULL");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT octet_length(unknownsend('ab'))");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("2"));

    // handler/internal pseudotypes reject direct SQL I/O
    for name in [
        "internal_in", "trigger_in", "event_trigger_in", "fdw_handler_in",
        "index_am_handler_in", "table_am_handler_in", "language_handler_in", "tsm_handler_in", "shell_in",
    ] {
        let msg = err_msg(&mut client, &format!("SELECT {name}('')"));
        assert!(!msg.is_empty(), "{name} should error");
    }
    // output functions for handler/internal pseudotypes also reject direct display
    for name in [
        "internal_out", "trigger_out", "event_trigger_out", "fdw_handler_out",
        "index_am_handler_out", "table_am_handler_out", "language_handler_out", "tsm_handler_out", "shell_out",
    ] {
        // These are strict, so NULL returns NULL; non-NULL would error but is hard to construct.
        let r = run(&mut client, &format!("SELECT {name}(NULL) IS NULL"));
        assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"), "{name} null");
    }

    // catalog/internal pseudo-type I/O (pass-through)
    let cases = [
        ("pg_ddl_command_in", "pg_ddl_command_out", "pg_ddl_command_recv", "pg_ddl_command_send"),
        ("pg_dependencies_in", "pg_dependencies_out", "pg_dependencies_recv", "pg_dependencies_send"),
        ("pg_ndistinct_in", "pg_ndistinct_out", "pg_ndistinct_recv", "pg_ndistinct_send"),
        ("pg_mcv_list_in", "pg_mcv_list_out", "pg_mcv_list_recv", "pg_mcv_list_send"),
        ("pg_node_tree_in", "pg_node_tree_out", "pg_node_tree_recv", "pg_node_tree_send"),
        ("pg_snapshot_in", "pg_snapshot_out", "pg_snapshot_recv", "pg_snapshot_send"),
        ("txid_snapshot_in", "txid_snapshot_out", "txid_snapshot_recv", "txid_snapshot_send"),
    ];
    for (iin, oout, recv, send) in cases {
        let r = run(&mut client, &format!("SELECT {oout}({iin}('1 2:3'))"));
        assert_eq!(text(&r[0], 0, 0).as_deref(), Some("1 2:3"), "{iin}/{oout}");
        let r = run(&mut client, &format!("SELECT {oout}({recv}('\\x313233'::bytea))"));
        assert_eq!(text(&r[0], 0, 0).as_deref(), Some("123"), "{recv}");
        let r = run(&mut client, &format!("SELECT octet_length({send}({iin}('abc')))"));
        assert_eq!(text(&r[0], 0, 0).as_deref(), Some("3"), "{send}");
    }
}

#[test]
fn in_range_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let r = run(&mut client, "SELECT in_range(5::int4, 3::int4, 2::int4, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(6::int4, 3::int4, 2::int4, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("f"));
    let r = run(&mut client, "SELECT in_range(1::int4, 3::int4, 2::int4, true, false)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));

    let r = run(&mut client, "SELECT in_range(5::int8, 3::int8, 2::int8, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(5::int2, 3::int2, 2::int2, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(5::int4, 3::int4, 2::int8, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(5::int4, 3::int4, 2::int2, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(5::int2, 3::int2, 2::int4, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(5::int2, 3::int2, 2::int8, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));

    let r = run(&mut client, "SELECT in_range(1.5::float8, 1.0::float8, 0.5::float8, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(1.5::float4, 1.0::float4, 0.5::float8, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(1.5::numeric, 1.0::numeric, 0.5::numeric, false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));

    let r = run(&mut client, "SELECT in_range('2024-01-05'::date, '2024-01-01'::date, interval '4 days', false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range('2024-01-01 01:00:00'::timestamp, '2024-01-01 00:00:00'::timestamp, interval '1 hour', false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range('2024-01-01 01:00:00+00'::timestamptz, '2024-01-01 00:00:00+00'::timestamptz, interval '1 hour', false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range(interval '2 hours', interval '1 hour', interval '1 hour', false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range('01:00:00'::time, '00:30:00'::time, interval '30 minutes', false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));
    let r = run(&mut client, "SELECT in_range('01:00:00+00'::timetz, '00:30:00+00'::timetz, interval '30 minutes', false, true)");
    assert_eq!(text(&r[0], 0, 0).as_deref(), Some("t"));

    // negative offset error
    let msg = err_msg(&mut client, "SELECT in_range(1::int4, 2::int4, -1::int4, false, true)");
    assert!(msg.to_lowercase().contains("invalid preceding or following size"), "{msg}");
}
