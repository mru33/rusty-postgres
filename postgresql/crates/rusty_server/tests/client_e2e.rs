//! End-to-end tests: the client library in this workspace talks to the server
//! library over a real TCP socket.

use rusty_client::{Client, ClientOptions, SslMode};
use rusty_server::{Config, Server, ServerHandle};

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    listener.local_addr().expect("local address").port()
}

fn start_server() -> ServerHandle {
    let mut config = Config::new();
    let port = free_port();
    config.set("port", &port.to_string()).expect("valid port");
    config
        .set("listen_addresses", "127.0.0.1")
        .expect("valid listen address");
    config
        .set("unix_socket_directories", "")
        .expect("valid socket directory");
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

#[test]
fn client_runs_queries_against_server() {
    let handle = start_server();
    let mut client = connect(&handle);

    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));

    let results = client
        .simple_query("SELECT version()")
        .expect("version runs");
    let version = String::from_utf8(results[0].rows[0][0].clone().expect("not null"))
        .expect("utf-8 version string");
    assert!(
        version.contains("Rusty PostgreSQL"),
        "unexpected version: {version}"
    );

    let results = client
        .simple_query("SHOW server_version")
        .expect("show runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"18.0"[..]));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn client_sees_multiple_statement_results() {
    let handle = start_server();
    let mut client = connect(&handle);

    let results = client
        .simple_query("SELECT 1; SELECT 2")
        .expect("multi statement query runs");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    assert_eq!(results[1].rows[0][0].as_deref(), Some(&b"2"[..]));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn client_reports_server_error_sqlstate() {
    let handle = start_server();
    let mut client = connect(&handle);

    let error = client
        .simple_query("SELECT * FROM missing_relation")
        .expect_err("unsupported statement fails");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let error = client
        .simple_query("SELECT FROM")
        .expect_err("syntax error fails");
    assert_eq!(error.sqlstate(), Some("42601"));

    // The connection stays usable after an error.
    let results = client.simple_query("SELECT 1").expect("query still runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn client_uses_extended_protocol() {
    let handle = start_server();
    let mut client = connect(&handle);

    let statement = client
        .prepare("rusty_e2e", "SELECT 1", &[])
        .expect("statement prepares");
    assert_eq!(statement.name, "rusty_e2e");
    let result = client
        .execute_prepared("rusty_e2e", &[])
        .expect("prepared statement executes");
    assert_eq!(result.rows[0][0].as_deref(), Some(&b"1"[..]));
    client
        .close_prepared("rusty_e2e")
        .expect("statement closes");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
