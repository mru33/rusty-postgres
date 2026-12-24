//! Integration tests: start a real server on an ephemeral port and talk to it
//! with `rusty_pgwire`'s client-side encoders.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusty_pgwire::{
    PROTOCOL_VERSION_3_0, PROTOCOL_VERSION_3_2, encode_query, encode_ssl_request, encode_startup,
    encode_sync, encode_terminate,
};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn test_config() -> Config {
    let mut config = Config::new();
    config.set("port", "0").unwrap();
    config.set("unix_socket_directories", "").unwrap();
    config.set("log_connections", "off").unwrap();
    config.set("log_statement", "none").unwrap();
    config
}

fn start_server() -> ServerHandle {
    Server::start(test_config()).expect("server should start")
}

fn connect(handle: &ServerHandle) -> TcpStream {
    let address = handle.local_addr().expect("TCP address");
    let stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
}

/// Reads one backend message: tag byte, length, payload.
fn read_message<R: Read>(stream: &mut R) -> (u8, Vec<u8>) {
    let mut tag = [0u8; 1];
    stream.read_exact(&mut tag).expect("message tag");
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).expect("message length");
    let length = i32::from_be_bytes(length);
    assert!(length >= 4, "invalid message length {length}");
    let mut payload = vec![0u8; (length - 4) as usize];
    stream.read_exact(&mut payload).expect("message payload");
    (tag[0], payload)
}

/// Reads messages until `ReadyForQuery`.
fn read_until_ready<R: Read>(stream: &mut R) -> Vec<(u8, Vec<u8>)> {
    let mut messages = Vec::new();
    loop {
        let message = read_message(stream);
        let tag = message.0;
        messages.push(message);
        if tag == b'Z' {
            return messages;
        }
    }
}

fn tags(messages: &[(u8, Vec<u8>)]) -> Vec<u8> {
    messages.iter().map(|message| message.0).collect()
}

fn startup<Stream: Read + Write>(stream: &mut Stream) {
    stream
        .write_all(&encode_startup(&[
            ("user", "tester"),
            ("database", "testdb"),
        ]))
        .unwrap();
    let messages = read_until_ready(stream);
    assert_eq!(messages[0].0, b'R', "first message is AuthenticationOk");
    assert_eq!(messages[0].1, [0, 0, 0, 0], "trust authentication");
}

fn parameter_status(messages: &[(u8, Vec<u8>)], name: &str) -> Option<String> {
    for (tag, payload) in messages {
        if *tag != b'S' {
            continue;
        }
        let parts: Vec<&[u8]> = payload.split(|byte| *byte == 0).collect();
        if parts.first().copied() == Some(name.as_bytes()) {
            return parts
                .get(1)
                .map(|value| String::from_utf8_lossy(value).into_owned());
        }
    }
    None
}

fn error_field(payload: &[u8], wanted: u8) -> Option<String> {
    let mut index = 0;
    while index < payload.len() {
        let field = payload[index];
        index += 1;
        if field == 0 {
            break;
        }
        let end = payload[index..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| index + offset)?;
        if field == wanted {
            return Some(String::from_utf8_lossy(&payload[index..end]).into_owned());
        }
        index = end + 1;
    }
    None
}

fn error_code(payload: &[u8]) -> String {
    error_field(payload, b'C').unwrap_or_default()
}

fn first_data_value(payload: &[u8]) -> Option<String> {
    let count = i16::from_be_bytes([payload[0], payload[1]]);
    if count < 1 {
        return None;
    }
    let length = i32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    if length < 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&payload[6..6 + length as usize]).into_owned())
}

fn column_names(payload: &[u8]) -> Vec<String> {
    let count = i16::from_be_bytes([payload[0], payload[1]]);
    let mut names = Vec::new();
    let mut index = 2;
    for _ in 0..count {
        let end = payload[index..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| index + offset)
            .expect("column name");
        names.push(String::from_utf8_lossy(&payload[index..end]).into_owned());
        // Skip name terminator, table oid, attribute, type oid, type size,
        // type modifier and format code.
        index = end + 1 + 4 + 2 + 4 + 2 + 4 + 2;
    }
    names
}

// -- hand-encoded extended-protocol messages --------------------------------

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&(i32::try_from(payload.len()).unwrap() + 4).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn parse_message(name: &str, query: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);
    payload.extend_from_slice(query.as_bytes());
    payload.push(0);
    payload.extend_from_slice(&0i16.to_be_bytes());
    frame(b'P', &payload)
}

fn bind_message(portal: &str, statement: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(portal.as_bytes());
    payload.push(0);
    payload.extend_from_slice(statement.as_bytes());
    payload.push(0);
    payload.extend_from_slice(&0i16.to_be_bytes()); // parameter formats
    payload.extend_from_slice(&0i16.to_be_bytes()); // parameters
    payload.extend_from_slice(&0i16.to_be_bytes()); // result formats
    frame(b'B', &payload)
}

fn describe_message(target: u8, name: &str) -> Vec<u8> {
    let mut payload = vec![target];
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);
    frame(b'D', &payload)
}

fn execute_message(portal: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(portal.as_bytes());
    payload.push(0);
    payload.extend_from_slice(&0i32.to_be_bytes());
    frame(b'E', &payload)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn startup_sends_authentication_parameters_and_key_data() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    // Re-run the handshake to inspect it.
    let mut stream = connect(&handle);
    stream
        .write_all(&encode_startup(&[
            ("user", "tester"),
            ("database", "testdb"),
            ("application_name", "integration"),
            ("client_encoding", "UTF8"),
        ]))
        .unwrap();
    let messages = read_until_ready(&mut stream);

    assert_eq!(tags(&messages)[0], b'R');
    assert!(messages.iter().any(|message| message.0 == b'K'));
    assert_eq!(
        parameter_status(&messages, "server_version"),
        Some("18.0".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "client_encoding"),
        Some("UTF8".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "application_name"),
        Some("integration".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "DateStyle"),
        Some("ISO, MDY".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "standard_conforming_strings"),
        Some("on".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "in_hot_standby"),
        Some("off".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "search_path"),
        Some("\"$user\", public".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "default_transaction_read_only"),
        Some("off".to_owned())
    );
    assert_eq!(
        parameter_status(&messages, "scram_iterations"),
        Some("4096".to_owned())
    );

    handle.shutdown();
    handle.wait();
}

#[test]
fn ssl_request_is_answered_with_n() {
    let handle = start_server();
    let mut stream = connect(&handle);
    stream.write_all(&encode_ssl_request()).unwrap();
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"N");

    // A plain startup still works afterwards.
    startup(&mut stream);

    handle.shutdown();
    handle.wait();
}

#[test]
fn select_one_returns_a_row() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream.write_all(&encode_query("SELECT 1")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);

    assert_eq!(column_names(&messages[0].1), vec!["?column?"]);
    assert_eq!(first_data_value(&messages[1].1), Some("1".to_owned()));
    assert_eq!(messages[2].1, b"SELECT 1\0");

    handle.shutdown();
    handle.wait();
}

#[test]
fn select_version_returns_text() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream.write_all(&encode_query("SELECT version()")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);
    assert_eq!(column_names(&messages[0].1), vec!["version"]);
    let version = first_data_value(&messages[1].1).unwrap();
    assert!(version.starts_with("PostgreSQL 18.0"), "{version}");

    handle.shutdown();
    handle.wait();
}

#[test]
fn current_database_matches_the_startup_packet() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream
        .write_all(&encode_query("SELECT current_database()"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);
    assert_eq!(first_data_value(&messages[1].1), Some("testdb".to_owned()));

    handle.shutdown();
    handle.wait();
}

#[test]
fn transaction_status_letters_change() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream.write_all(&encode_query("BEGIN")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'C', b'Z']);
    assert_eq!(messages[0].1, b"BEGIN\0");
    assert_eq!(messages[1].1, b"T");

    stream.write_all(&encode_query("COMMIT")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'C', b'Z']);
    assert_eq!(messages[0].1, b"COMMIT\0");
    assert_eq!(messages[1].1, b"I");

    // A failed statement inside a transaction moves it to the failed state,
    // which ROLLBACK clears.
    stream.write_all(&encode_query("BEGIN")).unwrap();
    let _ = read_until_ready(&mut stream);
    stream.write_all(&encode_query("SELECT 1/0")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'E', b'Z']);
    assert_eq!(error_code(&messages[0].1), "22012");
    assert_eq!(messages[1].1, b"E");

    stream.write_all(&encode_query("ROLLBACK")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(messages[1].1, b"I");

    handle.shutdown();
    handle.wait();
}

#[test]
fn empty_query_reports_empty_query_response() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream.write_all(&encode_query("")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'I', b'Z']);

    handle.shutdown();
    handle.wait();
}

#[test]
fn multiple_statements_run_in_order() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream
        .write_all(&encode_query("SELECT 1; SELECT 'two'"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(
        tags(&messages),
        vec![b'T', b'D', b'C', b'T', b'D', b'C', b'Z']
    );
    assert_eq!(first_data_value(&messages[1].1), Some("1".to_owned()));
    assert_eq!(first_data_value(&messages[4].1), Some("two".to_owned()));

    handle.shutdown();
    handle.wait();
}

#[test]
fn syntax_error_carries_sqlstate_and_position() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream.write_all(&encode_query("SELECT FROM")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'E', b'Z']);
    assert_eq!(error_code(&messages[0].1), "42601");
    let position = error_field(&messages[0].1, b'P').expect("position field");
    assert!(position.parse::<i32>().unwrap() >= 1);

    handle.shutdown();
    handle.wait();
}

#[test]
fn unsupported_statement_uses_0a000() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream
        .write_all(&encode_query("CREATE TABLE t (id int)"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'E', b'Z']);
    assert_eq!(error_code(&messages[0].1), "0A000");

    handle.shutdown();
    handle.wait();
}

#[test]
fn show_and_set_work_over_the_wire() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream
        .write_all(&encode_query("SET application_name = 'wire'"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'C', b'Z']);
    assert_eq!(messages[0].1, b"SET\0");

    stream
        .write_all(&encode_query("SHOW application_name"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);
    assert_eq!(first_data_value(&messages[1].1), Some("wire".to_owned()));

    handle.shutdown();
    handle.wait();
}

#[test]
fn extended_protocol_select_one() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    let mut batch = Vec::new();
    batch.extend(parse_message("", "SELECT 1"));
    batch.extend(describe_message(b'S', ""));
    batch.extend(bind_message("", ""));
    batch.extend(execute_message(""));
    batch.extend(encode_sync());
    stream.write_all(&batch).unwrap();

    let messages = read_until_ready(&mut stream);
    assert_eq!(
        tags(&messages),
        vec![b'1', b't', b'T', b'2', b'D', b'C', b'Z']
    );
    assert_eq!(first_data_value(&messages[4].1), Some("1".to_owned()));

    handle.shutdown();
    handle.wait();
}

#[test]
fn extended_protocol_describe_portal() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    let mut batch = Vec::new();
    batch.extend(parse_message("stmt", "SELECT 'x'"));
    batch.extend(bind_message("portal", "stmt"));
    batch.extend(describe_message(b'P', "portal"));
    batch.extend(execute_message("portal"));
    batch.extend(encode_sync());
    stream.write_all(&batch).unwrap();

    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'1', b'2', b'T', b'D', b'C', b'Z']);
    assert_eq!(first_data_value(&messages[3].1), Some("x".to_owned()));

    handle.shutdown();
    handle.wait();
}

#[test]
fn extended_protocol_error_skips_to_sync() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    let mut batch = Vec::new();
    batch.extend(parse_message("", "SELECT FROM"));
    batch.extend(bind_message("", ""));
    batch.extend(execute_message(""));
    batch.extend(encode_sync());
    stream.write_all(&batch).unwrap();

    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'E', b'Z']);
    assert_eq!(error_code(&messages[0].1), "42601");

    // The connection is still usable after Sync.
    stream.write_all(&encode_query("SELECT 1")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);

    handle.shutdown();
    handle.wait();
}

#[test]
fn terminate_closes_the_connection() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    stream.write_all(&encode_terminate()).unwrap();
    let mut buffer = [0u8; 1];
    let read = stream.read(&mut buffer).unwrap();
    assert_eq!(read, 0, "server should close the socket");

    handle.shutdown();
    handle.wait();
}

#[test]
fn malformed_extended_bind_is_a_protocol_error() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    let mut batch = Vec::new();
    batch.extend(parse_message("", "SELECT 1"));
    // Bind whose payload claims a string that is not terminated.
    batch.extend(frame(b'B', b"portal"));
    batch.extend(encode_sync());
    stream.write_all(&batch).unwrap();

    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'1', b'E', b'Z']);
    assert_eq!(error_code(&messages[1].1), "08P01");

    handle.shutdown();
    handle.wait();
}

#[test]
fn startup_options_set_parameters() {
    let handle = start_server();
    let mut stream = connect(&handle);
    stream
        .write_all(&encode_startup(&[
            ("user", "tester"),
            ("database", "testdb"),
            (
                "options",
                "-c enable_seqscan=off -c application_name='from options'",
            ),
        ]))
        .unwrap();
    let _ = read_until_ready(&mut stream);

    stream
        .write_all(&encode_query("SHOW enable_seqscan"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(first_data_value(&messages[1].1), Some("off".to_owned()));
    stream
        .write_all(&encode_query("SHOW application_name"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(
        first_data_value(&messages[1].1),
        Some("from options".to_owned())
    );

    handle.shutdown();
    handle.wait();
}

#[test]
fn invalid_message_length_is_a_protocol_error() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    // A Query frame whose length is smaller than the length field itself.
    stream.write_all(&[b'Q', 0, 0, 0, 3]).unwrap();
    stream.write_all(&encode_sync()).unwrap();

    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'E', b'Z']);
    assert_eq!(error_code(&messages[0].1), "08P01");

    // The session survives and still answers a normal query.
    stream.write_all(&encode_query("SELECT 1")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);

    handle.shutdown();
    handle.wait();
}

#[test]
fn oversized_message_is_rejected_without_panicking() {
    let handle = start_server();
    let mut stream = connect(&handle);
    startup(&mut stream);

    // 20 MB exceeds the 16 MB default message limit.
    let oversized: i32 = 20 * 1024 * 1024;
    stream.write_all(b"Q").unwrap();
    stream.write_all(&oversized.to_be_bytes()).unwrap();

    let (tag, payload) = read_message(&mut stream);
    assert_eq!(tag, b'E');
    assert_eq!(error_code(&payload), "53400");

    let mut buffer = [0u8; 1];
    let read = stream.read(&mut buffer).unwrap();
    assert_eq!(read, 0, "the server closes the connection");

    handle.shutdown();
    handle.wait();
}

#[cfg(unix)]
#[test]
fn unix_socket_accepts_a_session() {
    use std::os::unix::net::UnixStream;

    let directory = std::env::temp_dir().join(format!("rusty_server_socket_{}", unique_suffix()));
    let mut config = test_config();
    config
        .set("unix_socket_directories", directory.to_str().unwrap())
        .unwrap();
    let handle = Server::start(config).expect("server should start");
    let path = handle.socket_path().expect("unix socket").to_path_buf();

    let mut stream = UnixStream::connect(path).expect("connect to unix socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    startup(&mut stream);
    stream.write_all(&encode_query("SELECT 1")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(tags(&messages), vec![b'T', b'D', b'C', b'Z']);

    handle.shutdown();
    handle.wait();
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
#[ignore = "requires Docker and RUSTY_PSQL_DOCKER=1"]
fn stock_psql_via_docker_can_select_one() {
    if std::env::var("RUSTY_PSQL_DOCKER").is_err() {
        eprintln!("RUSTY_PSQL_DOCKER is not set; skipping");
        return;
    }
    let handle = start_server();
    let port = handle.port().expect("TCP port");
    let output = std::process::Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "host",
            "postgres:18",
            "psql",
            "-h",
            "127.0.0.1",
            "-p",
            &port.to_string(),
            "-U",
            "tester",
            "-d",
            "testdb",
            "-c",
            "SELECT 1",
        ])
        .output()
        .expect("docker should be available");
    handle.shutdown();
    handle.wait();
    assert!(
        output.status.success(),
        "psql failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains('1'));
}

fn encode_startup_with_version(protocol_version: i32, parameters: &[(&str, &str)]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&protocol_version.to_be_bytes());
    for (key, value) in parameters {
        payload.extend_from_slice(key.as_bytes());
        payload.push(0);
        payload.extend_from_slice(value.as_bytes());
        payload.push(0);
    }
    payload.push(0);
    let len = i32::try_from(payload.len() + 4).unwrap();
    let mut out = Vec::with_capacity(len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

fn decode_negotiate_protocol_version(payload: &[u8]) -> (i32, Vec<String>) {
    assert!(payload.len() >= 8, "NegotiateProtocolVersion payload too short");
    let version = i32::from_be_bytes(payload[0..4].try_into().unwrap());
    let count = i32::from_be_bytes(payload[4..8].try_into().unwrap());
    let mut options = Vec::new();
    let mut rest = &payload[8..];
    for _ in 0..count {
        let end = rest
            .iter()
            .position(|b| *b == 0)
            .expect("unterminated option");
        options.push(String::from_utf8(rest[..end].to_vec()).unwrap());
        rest = &rest[end + 1..];
    }
    assert!(rest.is_empty(), "trailing bytes in NegotiateProtocolVersion");
    (version, options)
}

#[test]
fn v32_startup_negotiates_unrecognized_protocol_options() {
    let handle = start_server();
    let mut stream = connect(&handle);

    stream
        .write_all(&encode_startup_with_version(
            PROTOCOL_VERSION_3_2,
            &[
                ("user", "tester"),
                ("database", "testdb"),
                ("_pq_.foo", "bar"),
                ("_pq_.baz", "qux"),
            ],
        ))
        .unwrap();

    let (tag, payload) = read_message(&mut stream);
    assert_eq!(tag, b'v', "expected NegotiateProtocolVersion");
    let (version, options) = decode_negotiate_protocol_version(&payload);
    assert_eq!(version, PROTOCOL_VERSION_3_0);
    assert_eq!(options, vec!["_pq_.foo".to_owned(), "_pq_.baz".to_owned()]);

    let mut messages = vec![(tag, payload)];
    messages.extend(read_until_ready(&mut stream));
    assert_eq!(messages[1].0, b'R', "AuthenticationOk follows negotiation");
    assert!(messages.iter().any(|(t, _)| *t == b'Z'));

    stream.write_all(&encode_terminate()).unwrap();
    drop(stream);
    handle.shutdown();
    handle.wait();
}

#[test]
fn v30_startup_does_not_negotiate_protocol_version() {
    let handle = start_server();
    let mut stream = connect(&handle);

    stream
        .write_all(&encode_startup(&[
            ("user", "tester"),
            ("database", "testdb"),
            ("_pq_.foo", "bar"),
        ]))
        .unwrap();

    let messages = read_until_ready(&mut stream);
    assert_eq!(messages[0].0, b'R', "v3.0 startup should not negotiate");
    assert!(messages.iter().all(|(t, _)| *t != b'v'));

    stream.write_all(&encode_terminate()).unwrap();
    drop(stream);
    handle.shutdown();
    handle.wait();
}

fn backend_key_data(messages: &[(u8, Vec<u8>)]) -> Option<(i32, i32)> {
    for (tag, payload) in messages {
        if *tag == b'K' && payload.len() == 8 {
            let pid = i32::from_be_bytes(payload[0..4].try_into().ok()?);
            let secret = i32::from_be_bytes(payload[4..8].try_into().ok()?);
            return Some((pid, secret));
        }
    }
    None
}

#[test]
fn cancel_request_cancels_idle_session_next_query() {
    let handle = start_server();
    let mut stream = connect(&handle);
    stream
        .write_all(&encode_startup(&[
            ("user", "tester"),
            ("database", "testdb"),
        ]))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    let (pid, secret) = backend_key_data(&messages).expect("BackendKeyData");

    let mut cancel = connect(&handle);
    cancel
        .write_all(&rusty_pgwire::encode_cancel_request(pid, secret))
        .unwrap();
    // The server closes the cancel connection after processing.
    cancel.shutdown(std::net::Shutdown::Write).ok();
    let mut buf = [0u8; 1];
    let _ = cancel.read(&mut buf);

    stream.write_all(&encode_query("SELECT 1;")).unwrap();
    let messages = read_until_ready(&mut stream);
    let err = messages
        .iter()
        .find(|(tag, _)| *tag == b'E')
        .expect("query canceled error");
    assert_eq!(error_code(&err.1), "57014");
    assert!(
        error_field(&err.1, b'M')
            .unwrap_or_default()
            .contains("canceling statement due to user request")
    );
    assert_eq!(*tags(&messages).last().unwrap(), b'Z');

    // The cancel flag is consumed; the next query should succeed.
    stream.write_all(&encode_query("SELECT 1;")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert!(messages.iter().any(|(tag, _)| *tag == b'T'));
    assert!(!messages.iter().any(|(tag, _)| *tag == b'E'));

    stream.write_all(&encode_terminate()).unwrap();
    drop(stream);
    handle.shutdown();
    handle.wait();
}

#[test]
fn cancel_request_with_wrong_secret_is_ignored() {
    let handle = start_server();
    let mut stream = connect(&handle);
    stream
        .write_all(&encode_startup(&[
            ("user", "tester"),
            ("database", "testdb"),
        ]))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    let (pid, secret) = backend_key_data(&messages).expect("BackendKeyData");

    let mut cancel = connect(&handle);
    cancel
        .write_all(&rusty_pgwire::encode_cancel_request(pid, secret.wrapping_add(1)))
        .unwrap();
    cancel.shutdown(std::net::Shutdown::Write).ok();
    let mut buf = [0u8; 1];
    let _ = cancel.read(&mut buf);

    // Wrong secret must not cancel the session.
    stream.write_all(&encode_query("SELECT 1;")).unwrap();
    let messages = read_until_ready(&mut stream);
    assert!(messages.iter().any(|(tag, _)| *tag == b'T'));
    assert!(!messages.iter().any(|(tag, _)| *tag == b'E'));

    stream.write_all(&encode_terminate()).unwrap();
    drop(stream);
    handle.shutdown();
    handle.wait();
}
