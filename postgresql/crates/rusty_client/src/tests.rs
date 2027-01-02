//! End-to-end tests against in-process mock servers.
//!
//! The server scripts are written with `rusty_pgwire`'s message builders, so
//! the client is checked against the same codec the Rusty PostgreSQL server
//! uses. Authentication scripts use this crate's SHA-256, HMAC and PBKDF2 to
//! play the server side of SCRAM.

use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusty_crypto::{base64_encode, der_sequence, der_tlv, ed25519_public_key, ed25519_sign};
use rusty_pgwire as pgwire;
use rusty_tls::{AnonymousIdentity, CertificateKey, ServerIdentity, TlsAcceptor, TlsStream};

use crate::client::{load_ca_bundle, load_client_identity};
use crate::crypto::{base64, hmac::hmac_sha256, md5, pbkdf2::pbkdf2_hmac_sha256, sha256};
use crate::protocol::{
    self, copy_data, copy_done, describe, execute, parse, sasl_initial_response,
};
use crate::{
    BinaryValue, Client, ClientError, ClientOptions, Column, FormatCode, FunctionCall, Lsn, Pool,
    QueryResult, ReplicationClient, ReplicationMessage, RetryPolicy, SslMode, StandbyStatusUpdate,
    StreamControl, TransactionStatus, Value, decode_binary_copy, encode_binary_copy,
};

fn spawn_server<F>(script: F) -> (u16, JoinHandle<()>)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        script(stream);
    });
    (port, handle)
}

struct MockPoolServer {
    port: u16,
    connections: Arc<AtomicUsize>,
    queries: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockPoolServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let queries = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_connections = Arc::clone(&connections);
        let thread_queries = Arc::clone(&queries);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread_connections.fetch_add(1, Ordering::Relaxed);
                        let queries = Arc::clone(&thread_queries);
                        thread::spawn(move || serve_pool_connection(stream, queries));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            connections,
            queries,
            stop,
            handle: Some(handle),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    fn queries(&self) -> usize {
        self.queries.load(Ordering::Relaxed)
    }
}

impl Drop for MockPoolServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_pool_connection(mut stream: TcpStream, queries: Arc<AtomicUsize>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    if pgwire::read_startup(&mut stream).is_err() {
        return;
    }
    finish_startup(&mut stream);
    loop {
        match pgwire::read_frontend_message(&mut stream) {
            Ok(pgwire::FrontendMessage::Query(sql)) => {
                if sql.trim().eq_ignore_ascii_case("SELECT 1") {
                    queries.fetch_add(1, Ordering::Relaxed);
                    select_one_response(&mut stream);
                } else {
                    let tag = sql.split_whitespace().next().unwrap_or("OK");
                    command_response(&mut stream, tag, pgwire::TransactionStatus::Idle);
                }
            }
            Ok(pgwire::FrontendMessage::Terminate) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn command_response(stream: &mut impl Write, tag: &str, status: pgwire::TransactionStatus) {
    write_message(stream, &pgwire::command_complete(tag));
    write_message(stream, &pgwire::ready_for_query(status));
}

fn write_message(stream: &mut impl Write, bytes: &[u8]) {
    stream.write_all(bytes).unwrap();
    stream.flush().unwrap();
}

fn read_startup(stream: &mut impl Read) -> Vec<(String, String)> {
    match pgwire::read_startup(stream).unwrap() {
        pgwire::StartupRequest::Startup { parameters, .. } => parameters,
        other => panic!("expected a startup packet, got {other:?}"),
    }
}

fn read_ssl_request(stream: &mut impl Read) {
    assert_eq!(
        pgwire::read_startup(stream).unwrap(),
        pgwire::StartupRequest::Ssl
    );
}

fn read_frontend(stream: &mut impl Read) -> pgwire::FrontendMessage {
    pgwire::read_frontend_message(stream).unwrap()
}

fn parameter<'a>(parameters: &'a [(String, String)], name: &str) -> &'a str {
    parameters
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .unwrap_or_else(|| panic!("missing startup parameter {name:?} in {parameters:?}"))
}

fn finish_startup(stream: &mut impl Write) {
    write_message(stream, &pgwire::authentication_ok());
    write_message(stream, &pgwire::parameter_status("server_version", "16.0"));
    write_message(stream, &pgwire::backend_key_data(42, 1234));
    write_message(
        stream,
        &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
    );
}

fn expect_terminate(stream: &mut impl Read) {
    assert_eq!(read_frontend(stream), pgwire::FrontendMessage::Terminate);
}

fn select_one_response(stream: &mut impl Write) {
    let mut field = pgwire::FieldDescription::new("?column?");
    field.type_oid = 23;
    field.type_size = 4;
    write_message(stream, &pgwire::row_description(&[field]));
    write_message(stream, &pgwire::data_row(&[Some(b"1")]));
    write_message(stream, &pgwire::command_complete("SELECT 1"));
    write_message(
        stream,
        &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
    );
}

fn notification_response(process_id: i32, channel: &str, payload: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&process_id.to_be_bytes());
    body.extend_from_slice(channel.as_bytes());
    body.push(0);
    body.extend_from_slice(payload.as_bytes());
    body.push(0);
    let mut out = vec![b'A'];
    out.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

#[test]
fn connects_and_runs_a_simple_query() {
    let (port, server) = spawn_server(|mut stream| {
        let parameters = read_startup(&mut stream);
        assert_eq!(parameter(&parameters, "user"), "alice");
        assert_eq!(parameter(&parameters, "database"), "app");
        assert_eq!(parameter(&parameters, "application_name"), "client-tests");
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let options = ClientOptions::new("alice")
        .with_database("app")
        .with_application_name("client-tests")
        .with_sslmode(SslMode::Disable);
    let mut client = Client::connect(ClientOptions { port, ..options }).unwrap();

    assert_eq!(client.parameter("server_version"), Some("16.0"));
    assert_eq!(client.transaction_status(), TransactionStatus::Idle);
    assert!(client.cancel_token().is_some());

    let results = client.simple_query("SELECT 1").unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "?column?");
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(results[0].columns[0].format, 0);
    assert_eq!(results[0].row_count(), 1);
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));

    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn ssl_prefer_falls_back_when_server_declines() {
    let (port, server) = spawn_server(|mut stream| {
        read_ssl_request(&mut stream);
        write_message(&mut stream, b"N");
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Prefer,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn ssl_require_fails_when_server_declines() {
    let (port, server) = spawn_server(|mut stream| {
        read_ssl_request(&mut stream);
        write_message(&mut stream, b"N");
    });

    let error = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Require,
        ..ClientOptions::new("alice")
    })
    .unwrap_err();
    assert!(
        matches!(error, ClientError::Unsupported(ref message) if message.contains("does not support SSL")),
        "unexpected error: {error:?}"
    );
    server.join().unwrap();
}

#[test]
fn cleartext_password_authentication() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        write_message(&mut stream, &pgwire::authentication_cleartext_password());
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::PasswordMessage(b"secret\0".to_vec())
        );
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice").with_password("secret")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn md5_password_authentication() {
    let salt = [9, 8, 7, 6];
    let (port, server) = spawn_server(move |mut stream| {
        let _ = read_startup(&mut stream);
        write_message(&mut stream, &pgwire::authentication_md5_password(salt));
        let expected_inner = md5::hex(&md5::digest(b"secretalice"));
        let mut outer = expected_inner.into_bytes();
        outer.extend_from_slice(&salt);
        let expected = format!("md5{}\0", md5::hex(&md5::digest(&outer)));
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::PasswordMessage(expected.into_bytes())
        );
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice").with_password("secret")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn scram_sha256_authentication_against_mock_server() {
    let salt = b"mock SCRAM salt";
    let iterations = 4096u32;
    let (port, server) = spawn_server(move |mut stream| {
        let _ = read_startup(&mut stream);
        write_message(
            &mut stream,
            &pgwire::authentication_sasl(&["SCRAM-SHA-256"]),
        );

        let initial = match read_frontend_with_mode(&mut stream, pgwire::PasswordMode::SaslInitial)
        {
            pgwire::FrontendMessage::SaslInitialResponse { mechanism, data } => {
                assert_eq!(mechanism, "SCRAM-SHA-256");
                String::from_utf8(data).unwrap()
            }
            other => panic!("expected SASL initial response, got {other:?}"),
        };
        let bare = initial.strip_prefix("n,,").expect("GS2 header");
        let client_nonce = bare.strip_prefix("n=,r=").expect("client nonce");
        let server_nonce = format!("{client_nonce}SERVER");
        let server_first = format!("r={server_nonce},s={},i={iterations}", base64::encode(salt));
        write_message(
            &mut stream,
            &pgwire::authentication_sasl_continue(server_first.as_bytes()),
        );

        let client_final =
            match read_frontend_with_mode(&mut stream, pgwire::PasswordMode::SaslResponse) {
                pgwire::FrontendMessage::SaslResponse(data) => String::from_utf8(data).unwrap(),
                other => panic!("expected SASL response, got {other:?}"),
            };
        let without_proof = client_final.rsplit_once(",p=").unwrap().0;
        let auth_message = format!("{bare},{server_first},{without_proof}");

        let salted = pbkdf2_hmac_sha256(b"secret", salt, iterations, 32);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256::digest(&client_key);
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let proof = base64::decode(client_final.rsplit_once(",p=").unwrap().1).unwrap();
        let mut recovered = [0u8; 32];
        for ((out, proof), signature) in recovered.iter_mut().zip(proof).zip(client_signature) {
            *out = proof ^ signature;
        }
        assert_eq!(recovered, client_key, "client proof must verify");

        let server_key = hmac_sha256(&salted, b"Server Key");
        let server_signature = hmac_sha256(&server_key, auth_message.as_bytes());
        let server_final = format!("v={}", base64::encode(&server_signature));
        write_message(
            &mut stream,
            &pgwire::authentication_sasl_final(server_final.as_bytes()),
        );
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice").with_password("secret")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

fn read_frontend_with_mode(
    stream: &mut impl Read,
    mode: pgwire::PasswordMode,
) -> pgwire::FrontendMessage {
    pgwire::read_frontend_message_with(stream, pgwire::DEFAULT_MAX_MESSAGE_LEN, mode).unwrap()
}

#[test]
fn server_error_preserves_sqlstate_and_connection_stays_usable() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT * FROM missing".to_owned())
        );
        let fields =
            pgwire::ErrorFields::new("ERROR", "42P01", "relation \"missing\" does not exist")
                .with_detail("there is no such table")
                .with_hint("check the spelling");
        write_message(&mut stream, &pgwire::error_response(&fields));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();

    let error = client.simple_query("SELECT * FROM missing").unwrap_err();
    match error {
        ClientError::Db {
            severity,
            code,
            message,
            detail,
            hint,
            ..
        } => {
            assert_eq!(severity, "ERROR");
            assert_eq!(code, "42P01");
            assert_eq!(message, "relation \"missing\" does not exist");
            assert_eq!(detail.as_deref(), Some("there is no such table"));
            assert_eq!(hint.as_deref(), Some("check the spelling"));
        }
        other => panic!("expected Db error, got {other:?}"),
    }

    let results = client.simple_query("SELECT 1").unwrap();
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn cancel_request_bytes_and_roundtrip() {
    assert_eq!(
        pgwire::encode_cancel_request(42, 1234),
        [0, 0, 0, 16, 4, 210, 22, 46, 0, 0, 0, 42, 0, 0, 4, 210]
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut main, _) = listener.accept().unwrap();
        main.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let _ = read_startup(&mut main);
        finish_startup(&mut main);

        let (mut cancel, _) = listener.accept().unwrap();
        assert_eq!(
            pgwire::read_startup(&mut cancel).unwrap(),
            pgwire::StartupRequest::Cancel {
                process_id: 42,
                secret_key: 1234,
            }
        );
        expect_terminate(&mut main);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    assert!(client.cancel_token().is_some());
    client.cancel().unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn notifications_are_queued() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("LISTEN chan".to_owned())
        );
        write_message(&mut stream, &notification_response(42, "chan", "hello"));
        write_message(&mut stream, &pgwire::command_complete("LISTEN"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.simple_query("LISTEN chan").unwrap();
    let notifications = client.notifications();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].process_id, 42);
    assert_eq!(notifications[0].channel, "chan");
    assert_eq!(notifications[0].payload, "hello");
    assert!(client.notifications().is_empty());
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_in_and_copy_out() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        // COPY FROM STDIN.
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t FROM STDIN".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_in_response(pgwire::CopyFormat::Text, &[0]),
        );
        let mut received = Vec::new();
        loop {
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::CopyData(data) => received.extend(data),
                pgwire::FrontendMessage::CopyDone => break,
                other => panic!("unexpected copy-in message {other:?}"),
            }
        }
        assert_eq!(received, b"1\n2\n");
        write_message(&mut stream, &pgwire::command_complete("COPY 2"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        // COPY TO STDOUT.
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t TO STDOUT".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Text, &[0]),
        );
        write_message(&mut stream, &copy_data(b"1\n"));
        write_message(&mut stream, &copy_data(b"2\n"));
        write_message(&mut stream, &copy_done());
        write_message(&mut stream, &pgwire::command_complete("COPY 2"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let copied = client.copy_in("COPY t FROM STDIN", b"1\n2\n").unwrap();
    assert_eq!(copied.command_tag.as_deref(), Some("COPY 2"));
    assert!(copied.data.is_empty());

    let copied = client.copy_out("COPY t TO STDOUT").unwrap();
    assert_eq!(copied.command_tag.as_deref(), Some("COPY 2"));
    assert_eq!(copied.data, b"1\n2\n");
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn prepared_statements_with_text_parameters() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Parse(pgwire::ParseMessage {
                name: "stmt".to_owned(),
                query: "SELECT $1::int4".to_owned(),
                parameter_types: vec![23],
            })
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Describe(pgwire::DescribeMessage {
                target: pgwire::StatementTarget::Statement,
                name: "stmt".to_owned(),
            })
        );
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(&mut stream, &pgwire::parse_complete());
        write_message(&mut stream, &pgwire::parameter_description(&[23]));
        let mut field = pgwire::FieldDescription::new("n");
        field.type_oid = 23;
        write_message(&mut stream, &pgwire::row_description(&[field]));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Bind(message) => {
                let portal = message.portal;
                let statement = message.statement;
                let parameters = message.parameters;
                let formats = message.parameter_formats;
                assert_eq!(portal, "");
                assert_eq!(statement, "stmt");
                assert_eq!(parameters, vec![Some(b"7".to_vec())]);
                assert!(formats.is_empty());
            }
            other => panic!("expected Bind, got {other:?}"),
        }
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Describe(pgwire::DescribeMessage {
                target: pgwire::StatementTarget::Portal,
                name: String::new(),
            })
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Execute(pgwire::ExecuteMessage {
                portal: String::new(),
                max_rows: 0,
            })
        );
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(&mut stream, &pgwire::bind_complete());
        let mut field = pgwire::FieldDescription::new("n");
        field.type_oid = 23;
        write_message(&mut stream, &pgwire::row_description(&[field]));
        write_message(&mut stream, &pgwire::data_row(&[Some(b"7")]));
        write_message(&mut stream, &pgwire::command_complete("SELECT 1"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Close(pgwire::CloseMessage {
                target: pgwire::StatementTarget::Statement,
                name: "stmt".to_owned(),
            })
        );
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(&mut stream, &pgwire::close_complete());
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let statement = client.prepare("stmt", "SELECT $1::int4", &[23]).unwrap();
    assert_eq!(statement.name, "stmt");
    assert_eq!(statement.parameter_oids, vec![23]);
    assert_eq!(statement.columns.len(), 1);

    let result = client.execute_prepared("stmt", &[Some("7")]).unwrap();
    assert_eq!(result.rows[0][0].as_deref(), Some(b"7".as_slice()));
    client.close_prepared("stmt").unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[allow(dead_code)]
struct ParsedBind {
    portal: String,
    statement: String,
    parameter_formats: Vec<i16>,
    parameters: Vec<Option<Vec<u8>>>,
    result_formats: Vec<i16>,
}

#[allow(dead_code)]
fn parse_bind(payload: &[u8]) -> (String, String, Vec<Option<Vec<u8>>>, Vec<i16>) {
    let parsed = parse_bind_full(payload);
    (
        parsed.portal,
        parsed.statement,
        parsed.parameters,
        parsed.result_formats,
    )
}

#[allow(dead_code)]
fn parse_bind_full(payload: &[u8]) -> ParsedBind {
    let mut cursor = payload;
    let portal = take_cstr(&mut cursor);
    let statement = take_cstr(&mut cursor);
    let format_count = take_i16(&mut cursor);
    let mut parameter_formats = Vec::new();
    for _ in 0..format_count {
        parameter_formats.push(take_i16(&mut cursor));
    }
    let parameter_count = take_i16(&mut cursor);
    let mut parameters = Vec::new();
    for _ in 0..parameter_count {
        let len = take_i32(&mut cursor);
        if len < 0 {
            parameters.push(None);
        } else {
            let (value, rest) = cursor.split_at(len as usize);
            parameters.push(Some(value.to_vec()));
            cursor = rest;
        }
    }
    let result_format_count = take_i16(&mut cursor);
    let mut result_formats = Vec::new();
    for _ in 0..result_format_count {
        result_formats.push(take_i16(&mut cursor));
    }
    assert!(cursor.is_empty());
    ParsedBind {
        portal,
        statement,
        parameter_formats,
        parameters,
        result_formats,
    }
}

#[allow(dead_code)]
fn take_cstr(cursor: &mut &[u8]) -> String {
    let end = cursor.iter().position(|&byte| byte == 0).unwrap();
    let value = String::from_utf8(cursor[..end].to_vec()).unwrap();
    *cursor = &cursor[end + 1..];
    value
}

fn take_i16(cursor: &mut &[u8]) -> i16 {
    let (bytes, rest) = cursor.split_at(2);
    *cursor = rest;
    i16::from_be_bytes([bytes[0], bytes[1]])
}

fn take_i32(cursor: &mut &[u8]) -> i32 {
    let (bytes, rest) = cursor.split_at(4);
    *cursor = rest;
    i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[test]
fn extended_query_helpers_encode_expected_messages() {
    assert_eq!(
        parse("", "SELECT 1", &[]).unwrap(),
        b"P\0\0\0\x10\0SELECT 1\0\0\0".to_vec()
    );
    assert_eq!(
        describe(protocol::StatementTarget::Portal, ""),
        b"D\0\0\0\x06P\0".to_vec()
    );
    assert_eq!(execute("", 0), b"E\0\0\0\x09\0\0\0\0\0".to_vec());
    assert_eq!(
        sasl_initial_response("SCRAM-SHA-256", b"n,,n=,r=x"),
        b"p\0\0\0\x1fSCRAM-SHA-256\0\0\0\0\x09n,,n=,r=x".to_vec()
    );
}

#[cfg(unix)]
#[test]
fn connects_over_a_unix_socket() {
    use std::os::unix::net::UnixListener;

    let path = std::env::temp_dir().join(format!(
        "rusty_client_test_{}_{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        host: path.to_string_lossy().into_owned(),
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// TLS helpers and tests
// ---------------------------------------------------------------------------

const TIME_2020: &str = "200101000000Z";
const TIME_2021: &str = "210101000000Z";
const TIME_2030: &str = "300101000000Z";

const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];

#[derive(Clone, Copy)]
struct TestKey {
    seed: [u8; 32],
}

impl TestKey {
    fn ed25519(seed: u8) -> Self {
        Self { seed: [seed; 32] }
    }

    fn public_key(&self) -> Vec<u8> {
        ed25519_public_key(&self.seed).unwrap().to_vec()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        ed25519_sign(&self.seed, message).unwrap().to_vec()
    }

    fn pkcs8_der(&self) -> Vec<u8> {
        let inner = der_tlv(0x04, &self.seed);
        der_sequence(&[
            &der_tlv(0x02, &[0]),
            &der_sequence(&[&der_tlv(0x06, OID_ED25519)]),
            &der_tlv(0x04, &inner),
        ])
    }
}

struct CertSpec<'a> {
    subject_cn: &'a str,
    issuer_cn: &'a str,
    not_before: &'a str,
    not_after: &'a str,
    san: Option<&'a [&'a str]>,
}

fn distinguished_name(common_name: &str) -> Vec<u8> {
    let attribute = der_sequence(&[
        &der_tlv(0x06, OID_CN),
        &der_tlv(0x0c, common_name.as_bytes()),
    ]);
    der_sequence(&[&der_tlv(0x31, &attribute)])
}

fn algorithm_identifier() -> Vec<u8> {
    der_sequence(&[&der_tlv(0x06, OID_ED25519)])
}

fn subject_public_key_info(key: TestKey) -> Vec<u8> {
    let mut bits = vec![0u8];
    bits.extend_from_slice(&key.public_key());
    der_sequence(&[&algorithm_identifier(), &der_tlv(0x03, &bits)])
}

fn extension(oid: &[u8], value: &[u8]) -> Vec<u8> {
    let mut body = der_tlv(0x06, oid);
    body.extend_from_slice(&der_tlv(0x04, value));
    der_tlv(0x30, &body)
}

fn subject_alt_name(names: &[&str]) -> Vec<u8> {
    let entries: Vec<Vec<u8>> = names
        .iter()
        .map(|name| der_tlv(0x82, name.as_bytes()))
        .collect();
    let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
    extension(OID_SAN, &der_sequence(&refs))
}

fn build_certificate(subject: TestKey, issuer: TestKey, spec: &CertSpec<'_>) -> Vec<u8> {
    let mut tbs_parts = vec![
        der_tlv(0xa0, &der_tlv(0x02, &[2])),
        der_tlv(0x02, &[1]),
        algorithm_identifier(),
        distinguished_name(spec.issuer_cn),
        der_sequence(&[
            &der_tlv(0x17, spec.not_before.as_bytes()),
            &der_tlv(0x17, spec.not_after.as_bytes()),
        ]),
        distinguished_name(spec.subject_cn),
        subject_public_key_info(subject),
    ];
    if let Some(names) = spec.san {
        tbs_parts.push(der_tlv(0xa3, &der_sequence(&[&subject_alt_name(names)])));
    }
    let tbs_refs: Vec<&[u8]> = tbs_parts.iter().map(Vec::as_slice).collect();
    let tbs = der_sequence(&tbs_refs);

    let signature = issuer.sign(&tbs);
    let mut signature_bits = vec![0u8];
    signature_bits.extend_from_slice(&signature);
    der_sequence(&[
        &tbs,
        &algorithm_identifier(),
        &der_tlv(0x03, &signature_bits),
    ])
}

fn build_ca(key: TestKey, common_name: &str) -> Vec<u8> {
    build_certificate(
        key,
        key,
        &CertSpec {
            subject_cn: common_name,
            issuer_cn: common_name,
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: None,
        },
    )
}

fn build_leaf(
    key: TestKey,
    issuer: TestKey,
    issuer_cn: &str,
    hostname: &str,
    not_before: &str,
    not_after: &str,
) -> Vec<u8> {
    let names = [hostname];
    build_certificate(
        key,
        issuer,
        &CertSpec {
            subject_cn: hostname,
            issuer_cn,
            not_before,
            not_after,
            san: Some(&names),
        },
    )
}

fn pem(label: &str, der: &[u8]) -> String {
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        base64_encode(der)
    )
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempPem {
    path: PathBuf,
}

impl TempPem {
    fn new(contents: &str, suffix: &str) -> Self {
        let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rusty_client_{}_{unique}_{suffix}.pem",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPem {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn spawn_tls_server<F>(identity: ServerIdentity, script: F) -> (u16, JoinHandle<bool>)
where
    F: FnOnce(&mut TlsStream<TcpStream>) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        read_ssl_request(&mut stream);
        write_message(&mut stream, b"S");
        match TlsAcceptor::accept(stream, &identity) {
            Ok(mut tls) => {
                script(&mut tls);
                true
            }
            Err(_) => false,
        }
    });
    (port, handle)
}

fn server_identity(leaf: &[u8], key: TestKey) -> ServerIdentity {
    ServerIdentity::Certificate(CertificateKey::new(vec![leaf.to_vec()], key.pkcs8_der()))
}

#[test]
fn sslmode_disable_never_sends_ssl_request() {
    let (port, server) = spawn_server(|mut stream| {
        // read_startup panics if the client sends SSLRequest instead.
        let parameters = read_startup(&mut stream);
        assert_eq!(parameter(&parameters, "user"), "alice");
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn tls_handshake_with_ed25519_certificate_and_query() {
    let ca = TestKey::ed25519(1);
    let leaf_key = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2030);
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &ca_der), "root");
    let identity = server_identity(&leaf_der, leaf_key);

    let (port, server) = spawn_tls_server(identity, |tls| {
        let parameters = read_startup(tls);
        assert_eq!(parameter(&parameters, "user"), "alice");
        finish_startup(tls);
        assert_eq!(
            read_frontend(tls),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(tls);
        expect_terminate(tls);
    });

    let mut client = Client::connect(
        ClientOptions::new("alice")
            .with_host("localhost")
            .with_port(port)
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(ca_pem.path()),
    )
    .unwrap();
    let results = client.simple_query("SELECT 1").unwrap();
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().unwrap();
    assert!(server.join().unwrap());
}

#[test]
fn tls_anonymous_fallback_without_ca() {
    let (port, server) = spawn_tls_server(ServerIdentity::Anonymous(AnonymousIdentity), |tls| {
        let _ = read_startup(tls);
        finish_startup(tls);
        expect_terminate(tls);
    });

    let client = Client::connect(ClientOptions {
        port,
        host: "localhost".to_owned(),
        sslmode: SslMode::Require,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.close().unwrap();
    assert!(server.join().unwrap());
}

#[test]
fn require_accepts_unverified_certificate_without_ca() {
    let ca = TestKey::ed25519(14);
    let leaf_key = TestKey::ed25519(15);
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2030);
    let identity = server_identity(&leaf_der, leaf_key);

    let (port, server) = spawn_tls_server(identity, |tls| {
        let _ = read_startup(tls);
        finish_startup(tls);
        expect_terminate(tls);
    });

    let client = Client::connect(ClientOptions {
        port,
        host: "localhost".to_owned(),
        sslmode: SslMode::Require,
        ..ClientOptions::new("alice")
    })
    .expect("sslmode=require encrypts without a CA bundle");
    client.close().unwrap();
    assert!(server.join().unwrap());
}

#[test]
fn allow_uses_plaintext_when_the_server_accepts_it() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });
    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Allow,
        ..ClientOptions::new("alice")
    })
    .expect("plaintext is acceptable when no HBA rule requires SSL");
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn allow_retries_with_tls_when_plaintext_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut plain, _) = listener.accept().unwrap();
        plain
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let parameters = read_startup(&mut plain);
        assert_eq!(parameter(&parameters, "user"), "alice");
        let fields = pgwire::ErrorFields::new(
            "FATAL",
            "28000",
            "no pg_hba.conf entry for host \"127.0.0.1\", user \"alice\", database \"alice\", no encryption",
        );
        write_message(&mut plain, &pgwire::error_response(&fields));
        drop(plain);

        let (mut secured, _) = listener.accept().unwrap();
        secured
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        read_ssl_request(&mut secured);
        write_message(&mut secured, b"S");
        let mut tls =
            TlsAcceptor::accept(secured, &ServerIdentity::Anonymous(AnonymousIdentity)).unwrap();
        let parameters = read_startup(&mut tls);
        assert_eq!(parameter(&parameters, "user"), "alice");
        finish_startup(&mut tls);
        expect_terminate(&mut tls);
    });

    let client = Client::connect(ClientOptions {
        port,
        host: "localhost".to_owned(),
        sslmode: SslMode::Allow,
        ..ClientOptions::new("alice")
    })
    .expect("sslmode=allow retries with TLS after the refusal");
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn scram_plus_is_used_when_the_server_offers_channel_binding() {
    let ca = TestKey::ed25519(20);
    let leaf_key = TestKey::ed25519(21);
    let ca_der = build_ca(ca, "Test CA");
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2030);
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &ca_der), "root");
    let identity = server_identity(&leaf_der, leaf_key);

    let (port, server) = spawn_tls_server(identity, |tls| {
        let _ = read_startup(tls);
        write_message(
            tls,
            &pgwire::authentication_sasl(&["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]),
        );
        match read_frontend_with_mode(tls, pgwire::PasswordMode::SaslInitial) {
            pgwire::FrontendMessage::SaslInitialResponse { mechanism, data } => {
                assert_eq!(mechanism, "SCRAM-SHA-256-PLUS");
                let first = String::from_utf8(data).expect("utf-8");
                assert!(
                    first.starts_with("p=tls-server-end-point,,n=,r="),
                    "unexpected client-first message {first:?}"
                );
            }
            other => panic!("expected SASL initial response, got {other:?}"),
        }
        let fields = pgwire::ErrorFields::new("FATAL", "28P01", "stop after inspecting first");
        write_message(tls, &pgwire::error_response(&fields));
    });

    let error = Client::connect(ClientOptions {
        port,
        host: "localhost".to_owned(),
        sslmode: SslMode::VerifyFull,
        sslrootcert: Some(ca_pem.path().to_path_buf()),
        ..ClientOptions::new("alice").with_password("secret")
    })
    .expect_err("the mock server ends the exchange");
    assert_eq!(error.sqlstate(), Some("28P01"));
    assert!(server.join().unwrap());
}

#[test]
fn allow_is_parsed_as_its_own_sslmode() {
    let options = ClientOptions::from_dsn("postgres://alice@localhost/app?sslmode=allow").unwrap();
    assert_eq!(options.sslmode, SslMode::Allow);
}

#[test]
fn verify_full_rejects_wrong_hostname() {
    let ca = TestKey::ed25519(3);
    let leaf_key = TestKey::ed25519(4);
    let ca_der = build_ca(ca, "Test CA");
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2030);
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &ca_der), "root");
    let (port, server) = spawn_tls_server(server_identity(&leaf_der, leaf_key), |_| {});

    let error = Client::connect(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(port)
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(ca_pem.path()),
    )
    .unwrap_err();
    assert!(matches!(error, ClientError::Tls(_)), "got {error:?}");
    let _ = server.join().unwrap();
}

#[test]
fn verify_full_rejects_expired_certificate() {
    let ca = TestKey::ed25519(5);
    let leaf_key = TestKey::ed25519(6);
    let ca_der = build_ca(ca, "Test CA");
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2021);
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &ca_der), "root");
    let (port, server) = spawn_tls_server(server_identity(&leaf_der, leaf_key), |_| {});

    let error = Client::connect(
        ClientOptions::new("alice")
            .with_host("localhost")
            .with_port(port)
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(ca_pem.path()),
    )
    .unwrap_err();
    assert!(matches!(error, ClientError::Tls(_)), "got {error:?}");
    let _ = server.join().unwrap();
}

#[test]
fn verify_ca_rejects_untrusted_ca() {
    let trusted = TestKey::ed25519(7);
    let other = TestKey::ed25519(8);
    let leaf_key = TestKey::ed25519(9);
    let trusted_der = build_ca(trusted, "Trusted CA");
    let leaf_der = build_leaf(
        leaf_key,
        other,
        "Other CA",
        "localhost",
        TIME_2020,
        TIME_2030,
    );
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &trusted_der), "root");
    let (port, server) = spawn_tls_server(server_identity(&leaf_der, leaf_key), |_| {});

    let error = Client::connect(
        ClientOptions::new("alice")
            .with_host("localhost")
            .with_port(port)
            .with_sslmode(SslMode::VerifyCa)
            .with_sslrootcert(ca_pem.path()),
    )
    .unwrap_err();
    assert!(matches!(error, ClientError::Tls(_)), "got {error:?}");
    let _ = server.join().unwrap();
}

#[test]
fn verify_ca_accepts_trusted_chain() {
    let ca = TestKey::ed25519(10);
    let leaf_key = TestKey::ed25519(11);
    let ca_der = build_ca(ca, "Test CA");
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2030);
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &ca_der), "root");
    let (port, server) = spawn_tls_server(server_identity(&leaf_der, leaf_key), |tls| {
        let _ = read_startup(tls);
        finish_startup(tls);
        expect_terminate(tls);
    });

    let client = Client::connect(
        ClientOptions::new("alice")
            .with_host("localhost")
            .with_port(port)
            .with_sslmode(SslMode::VerifyCa)
            .with_sslrootcert(ca_pem.path()),
    )
    .unwrap();
    client.close().unwrap();
    assert!(server.join().unwrap());
}

#[test]
fn verify_modes_require_a_ca_bundle() {
    for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
        let (port, server) = spawn_server(|mut stream| {
            read_ssl_request(&mut stream);
            write_message(&mut stream, b"S");
        });
        let error = Client::connect(ClientOptions {
            port,
            host: "localhost".to_owned(),
            sslmode: mode,
            ..ClientOptions::new("alice")
        })
        .unwrap_err();
        assert!(
            matches!(error, ClientError::Tls(ref message) if message.contains("requires sslrootcert")),
            "unexpected error for {mode:?}: {error:?}"
        );
        server.join().unwrap();
    }
}

#[test]
fn certificate_files_loaded_from_temp_pems() {
    let ca = TestKey::ed25519(12);
    let leaf_key = TestKey::ed25519(13);
    let ca_der = build_ca(ca, "Test CA");
    let leaf_der = build_leaf(leaf_key, ca, "Test CA", "localhost", TIME_2020, TIME_2030);
    let ca_pem = TempPem::new(&pem("CERTIFICATE", &ca_der), "root");
    let cert_pem = TempPem::new(&pem("CERTIFICATE", &leaf_der), "cert");
    let key_pem = TempPem::new(&pem("PRIVATE KEY", &leaf_key.pkcs8_der()), "key");

    let options = ClientOptions::new("alice")
        .with_sslrootcert(ca_pem.path())
        .with_sslcert(cert_pem.path())
        .with_sslkey(key_pem.path());

    let ca = load_ca_bundle(&options).unwrap().expect("CA bundle");
    assert!(ca.starts_with(b"-----BEGIN CERTIFICATE-----"));

    let identity = load_client_identity(&options).unwrap().expect("identity");
    assert_eq!(identity.certificate_chain.len(), 1);
    assert!(!identity.private_key.is_empty());
}

#[test]
fn sslcert_without_sslkey_is_rejected() {
    let options = ClientOptions::new("alice").with_sslcert("/nonexistent/client.pem");
    let error = load_client_identity(&options).unwrap_err();
    assert!(
        matches!(error, ClientError::Tls(ref message) if message.contains("must be set together")),
        "got {error:?}"
    );
}

#[test]
fn missing_sslrootcert_file_is_reported() {
    let options = ClientOptions::new("alice").with_sslrootcert("/nonexistent/root.pem");
    let error = load_ca_bundle(&options).unwrap_err();
    assert!(
        matches!(error, ClientError::Tls(ref message) if message.contains("sslrootcert")),
        "got {error:?}"
    );
}

#[test]
fn prefer_falls_back_and_runs_query() {
    let (port, server) = spawn_server(|mut stream| {
        read_ssl_request(&mut stream);
        write_message(&mut stream, b"N");
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Prefer,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let results = client.simple_query("SELECT 1").unwrap();
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn binary_parameter_and_result_formats() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Parse(pgwire::ParseMessage {
                name: String::new(),
                query: "SELECT $1::int4".to_owned(),
                parameter_types: vec![23],
            })
        );
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Bind(message) => {
                assert_eq!(message.parameter_formats, vec![1]);
                assert_eq!(message.parameters, vec![Some(42i32.to_be_bytes().to_vec())]);
                assert_eq!(message.result_formats, vec![1]);
            }
            other => panic!("expected Bind, got {other:?}"),
        }
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Describe(pgwire::DescribeMessage {
                target: pgwire::StatementTarget::Portal,
                name: String::new(),
            })
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Execute(pgwire::ExecuteMessage {
                portal: String::new(),
                max_rows: 0,
            })
        );
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);

        write_message(&mut stream, &pgwire::bind_complete());
        let mut field = pgwire::FieldDescription::new("n");
        field.type_oid = 23;
        field.type_size = 4;
        field.format_code = 1;
        write_message(&mut stream, &pgwire::row_description(&[field]));
        let bytes = 42i32.to_be_bytes();
        write_message(&mut stream, &pgwire::data_row(&[Some(&bytes)]));
        write_message(&mut stream, &pgwire::command_complete("SELECT 1"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let result = client
        .execute_typed(
            "SELECT $1::int4",
            &[Value::Binary(BinaryValue::Int4(42))],
            &[FormatCode::Binary],
        )
        .unwrap();
    assert_eq!(result.columns[0].format, 1);
    assert_eq!(
        result.typed_rows().unwrap(),
        vec![vec![Value::Binary(BinaryValue::Int4(42))]]
    );
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_binary_roundtrip_with_mock_server() {
    let rows = vec![
        vec![Some(vec![0, 0, 0, 1]), None],
        vec![Some(b"x".to_vec())],
    ];
    let expected = rows.clone();
    let server_rows = rows.clone();
    let server_payload = encode_binary_copy(&server_rows);
    let (port, server) = spawn_server(move |mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t FROM STDIN WITH (FORMAT binary)".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_in_response(pgwire::CopyFormat::Binary, &[1]),
        );
        let mut received = Vec::new();
        loop {
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::CopyData(data) => received.extend(data),
                pgwire::FrontendMessage::CopyDone => break,
                other => panic!("unexpected copy-in message {other:?}"),
            }
        }
        assert_eq!(decode_binary_copy(&received).unwrap(), expected);
        write_message(&mut stream, &pgwire::command_complete("COPY 2"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t TO STDOUT WITH (FORMAT binary)".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Binary, &[1]),
        );
        write_message(&mut stream, &copy_data(&server_payload));
        write_message(&mut stream, &copy_done());
        write_message(&mut stream, &pgwire::command_complete("COPY 2"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let copied = client
        .copy_in_binary("COPY t FROM STDIN WITH (FORMAT binary)", &rows)
        .unwrap();
    assert_eq!(copied.command_tag.as_deref(), Some("COPY 2"));
    let copied = client
        .copy_out_binary("COPY t TO STDOUT WITH (FORMAT binary)")
        .unwrap();
    assert_eq!(copied.command_tag.as_deref(), Some("COPY 2"));
    assert_eq!(copied.rows, rows);
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn pipeline_executes_multiple_batches() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        for _ in 0..2 {
            assert_eq!(
                read_frontend(&mut stream),
                pgwire::FrontendMessage::Parse(pgwire::ParseMessage {
                    name: String::new(),
                    query: "SELECT 1".to_owned(),
                    parameter_types: Vec::new(),
                })
            );
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Bind(message) => {
                    assert!(message.parameter_formats.is_empty());
                    assert!(message.parameters.is_empty());
                    assert!(message.result_formats.is_empty());
                }
                other => panic!("expected Bind, got {other:?}"),
            }
            assert_eq!(
                read_frontend(&mut stream),
                pgwire::FrontendMessage::Describe(pgwire::DescribeMessage {
                    target: pgwire::StatementTarget::Portal,
                    name: String::new(),
                })
            );
            assert_eq!(
                read_frontend(&mut stream),
                pgwire::FrontendMessage::Execute(pgwire::ExecuteMessage {
                    portal: String::new(),
                    max_rows: 0,
                })
            );
        }
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);

        for _ in 0..2 {
            write_message(&mut stream, &pgwire::bind_complete());
            let mut field = pgwire::FieldDescription::new("?column?");
            field.type_oid = 23;
            field.type_size = 4;
            write_message(&mut stream, &pgwire::row_description(&[field]));
            write_message(&mut stream, &pgwire::data_row(&[Some(b"1")]));
            write_message(&mut stream, &pgwire::command_complete("SELECT 1"));
        }
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.enter_pipeline().unwrap();
    client.send("SELECT 1", &[]).unwrap();
    client.send("SELECT 1", &[]).unwrap();
    client.sync().unwrap();
    let results = client.read_results().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    assert_eq!(results[1].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.exit_pipeline().unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn poll_notifications_receives_async_notification() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        write_message(&mut stream, &notification_response(42, "chan", "later"));
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let notifications = client.poll_notifications(Duration::from_secs(2)).unwrap();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].channel, "chan");
    assert_eq!(notifications[0].payload, "later");
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn poll_notifications_times_out_without_data() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let start = Instant::now();
    let notifications = client
        .poll_notifications(Duration::from_millis(100))
        .unwrap();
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
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn notice_handler_receives_notices() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        let fields =
            pgwire::ErrorFields::new("NOTICE", "01000", "heads up").with_detail("some detail");
        write_message(&mut stream, &pgwire::notice_response(&fields));
        write_message(&mut stream, &pgwire::command_complete("SELECT 1"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client.set_notice_handler(move |notice| {
        handler_seen.lock().unwrap().push(notice.message.clone());
    });
    client.simple_query("SELECT 1").unwrap();
    assert_eq!(*seen.lock().unwrap(), vec!["heads up".to_owned()]);
    let notices = client.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].code, "01000");
    assert_eq!(notices[0].detail.as_deref(), Some("some detail"));
    client.close().unwrap();
    server.join().unwrap();
}

fn replication_result(columns: &[&str], row: &[Option<&[u8]>], command_tag: &str) -> Vec<u8> {
    let fields: Vec<pgwire::FieldDescription> = columns
        .iter()
        .map(|name| pgwire::FieldDescription::new(*name))
        .collect();
    let mut out = pgwire::row_description(&fields);
    out.extend_from_slice(&pgwire::data_row(row));
    out.extend_from_slice(&pgwire::command_complete(command_tag));
    out.extend_from_slice(&pgwire::ready_for_query(pgwire::TransactionStatus::Idle));
    out
}

#[test]
fn replication_identify_system_and_create_slot() {
    let (port, server) = spawn_server(|mut stream| {
        let parameters = read_startup(&mut stream);
        assert_eq!(parameter(&parameters, "replication"), "database");
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("IDENTIFY_SYSTEM".to_owned())
        );
        write_message(
            &mut stream,
            &replication_result(
                &["systemid", "timeline", "xlogpos", "dbname"],
                &[
                    Some(b"7123456789"),
                    Some(b"1"),
                    Some(b"0/16B6C50"),
                    Some(b"app"),
                ],
                "IDENTIFY_SYSTEM",
            ),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("CREATE_REPLICATION_SLOT \"slot1\" PHYSICAL".to_owned())
        );
        write_message(
            &mut stream,
            &replication_result(
                &[
                    "slot_name",
                    "consistent_point",
                    "snapshot_name",
                    "output_plugin",
                ],
                &[Some(b"slot1"), Some(b"0/16B6C50"), None, None],
                "CREATE_REPLICATION_SLOT",
            ),
        );
        expect_terminate(&mut stream);
    });

    let mut client = ReplicationClient::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let system = client.identify_system().unwrap();
    assert_eq!(system.system_id, "7123456789");
    assert_eq!(system.timeline, 1);
    assert_eq!(system.xlogpos, Lsn::new(0x16B6C50));
    assert_eq!(system.database.as_deref(), Some("app"));

    let slot = client.create_physical_slot("slot1", false, false).unwrap();
    assert_eq!(slot.slot_name, "slot1");
    assert_eq!(slot.consistent_point, Lsn::new(0x16B6C50));
    assert_eq!(slot.snapshot_name, None);
    assert_eq!(slot.output_plugin, None);

    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn replication_streams_and_sends_status_updates() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query(
                "START_REPLICATION SLOT \"slot1\" PHYSICAL 0/16B6C50".to_owned()
            )
        );
        write_message(
            &mut stream,
            &pgwire::copy_both_response(pgwire::CopyFormat::Text, &[]),
        );

        let mut xlog = vec![b'w'];
        xlog.extend_from_slice(&0x16B6C50u64.to_be_bytes());
        xlog.extend_from_slice(&0x16B6D00u64.to_be_bytes());
        xlog.extend_from_slice(&1234i64.to_be_bytes());
        xlog.extend_from_slice(b"wal-bytes");
        write_message(&mut stream, &copy_data(&xlog));

        let mut keepalive = vec![b'k'];
        keepalive.extend_from_slice(&0x16B6D00u64.to_be_bytes());
        keepalive.extend_from_slice(&5678i64.to_be_bytes());
        keepalive.push(1);
        write_message(&mut stream, &copy_data(&keepalive));

        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::CopyData(payload) => {
                assert_eq!(payload[0], b'r');
                assert_eq!(payload.len(), 1 + 8 + 8 + 8 + 8 + 1);
                assert_eq!(&payload[1..9], &0x16B6C50u64.to_be_bytes());
                assert_eq!(payload[33], 1);
            }
            other => panic!("expected a status update, got {other:?}"),
        }

        write_message(&mut stream, &copy_done());
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = ReplicationClient::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    client
        .start_replication_physical(Some("slot1"), Lsn::new(0x16B6C50), None)
        .unwrap();

    let mut seen = Vec::new();
    client
        .stream_until(None, |message| {
            seen.push(message.clone());
            match message {
                ReplicationMessage::KeepAlive {
                    reply_requested: true,
                    ..
                } => StreamControl::SendStatus(
                    StandbyStatusUpdate::new(
                        Lsn::new(0x16B6C50),
                        Lsn::new(0x16B6C50),
                        Lsn::new(0x16B6C50),
                    )
                    .with_reply_requested(true),
                ),
                _ => StreamControl::Continue,
            }
        })
        .unwrap();
    assert!(matches!(
        seen[0],
        ReplicationMessage::XLogData { ref data, .. } if data == b"wal-bytes"
    ));
    assert!(matches!(
        seen[1],
        ReplicationMessage::KeepAlive {
            reply_requested: true,
            ..
        }
    ));

    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn replication_timeline_history() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("TIMELINE_HISTORY 2".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Text, &[]),
        );
        write_message(&mut stream, &copy_data(b"1\t0/10\n"));
        write_message(&mut stream, &copy_data(b"2\t0/20\n"));
        write_message(&mut stream, &copy_done());
        write_message(&mut stream, &pgwire::command_complete("TIMELINE_HISTORY"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = ReplicationClient::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let history = client.timeline_history(2).unwrap();
    assert_eq!(history.timeline, 2);
    assert_eq!(history.contents, "1\t0/10\n2\t0/20\n");
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn function_call_over_the_wire() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::FunctionCall(call) => {
                assert_eq!(call.function_oid, 42);
                assert_eq!(call.argument_formats, vec![0, 1]);
                assert_eq!(call.arguments, vec![Some(b"abc".to_vec()), None]);
                assert_eq!(call.result_format, 1);
            }
            other => panic!("expected FunctionCall, got {other:?}"),
        }
        write_message(&mut stream, &pgwire::function_call_response(Some(b"42")));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let call = FunctionCall::new(42)
        .with_argument(Some(b"abc".to_vec()), 0)
        .with_argument(None, 1)
        .with_result_format(1);
    assert_eq!(client.function_call(&call).unwrap(), Some(b"42".to_vec()));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn binary_copy_in_rejects_text_response() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t FROM STDIN WITH (FORMAT binary)".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_in_response(pgwire::CopyFormat::Text, &[0]),
        );
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::CopyFail(reason) => {
                assert!(reason.contains("format"), "{reason}");
            }
            other => panic!("expected CopyFail, got {other:?}"),
        }
        let fields = pgwire::ErrorFields::new("ERROR", "57014", "COPY from stdin failed");
        write_message(&mut stream, &pgwire::error_response(&fields));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let error = client
        .copy_in_binary(
            "COPY t FROM STDIN WITH (FORMAT binary)",
            &[vec![Some(vec![0, 0, 0, 1])]],
        )
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Unsupported(ref message) if message.contains("expected")),
        "unexpected error: {error:?}"
    );
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn binary_copy_out_rejects_text_response() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t TO STDOUT WITH (FORMAT binary)".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Text, &[0]),
        );
        write_message(&mut stream, &copy_data(b"1\n"));
        write_message(&mut stream, &copy_done());
        write_message(&mut stream, &pgwire::command_complete("COPY 1"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap();
    let error = client
        .copy_out_binary("COPY t TO STDOUT WITH (FORMAT binary)")
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Unsupported(ref message) if message.contains("expected")),
        "unexpected error: {error:?}"
    );
    client.close().unwrap();
    server.join().unwrap();
}

fn connect_plain(port: u16) -> Client {
    Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
    })
    .unwrap()
}

fn select_one_with_status(stream: &mut impl Write, status: pgwire::TransactionStatus) {
    let mut field = pgwire::FieldDescription::new("?column?");
    field.type_oid = 23;
    field.type_size = 4;
    write_message(stream, &pgwire::row_description(&[field]));
    write_message(stream, &pgwire::data_row(&[Some(b"1")]));
    write_message(stream, &pgwire::command_complete("SELECT 1"));
    write_message(stream, &pgwire::ready_for_query(status));
}

#[test]
fn pool_reuses_connections_and_reports_stats() {
    let server = MockPoolServer::start();
    let pool = Pool::new(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("db")
            .with_sslmode(SslMode::Disable),
        2,
    );

    assert_eq!(pool.stats(), crate::PoolStats::default());
    let first = pool.get().unwrap();
    assert_eq!(server.connections(), 1);
    assert_eq!(
        pool.stats(),
        crate::PoolStats {
            open: 1,
            idle: 0,
            in_use: 1,
            waiting: 0,
        }
    );
    drop(first);
    assert_eq!(
        pool.stats(),
        crate::PoolStats {
            open: 1,
            idle: 1,
            in_use: 0,
            waiting: 0,
        }
    );

    let second = pool.get().unwrap();
    assert_eq!(server.connections(), 1, "idle connection is reused");
    drop(second);
    pool.close();
    assert_eq!(pool.stats().open, 0);
}

#[test]
fn pool_enforces_max_size_and_wait_timeout() {
    let server = MockPoolServer::start();
    let pool = Pool::new(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("db")
            .with_sslmode(SslMode::Disable),
        1,
    );

    let held = pool.get().unwrap();
    let start = Instant::now();
    let error = pool
        .get_timeout(Duration::from_millis(100))
        .err()
        .expect("second checkout times out");
    assert!(matches!(error, ClientError::Timeout));
    assert!(start.elapsed() >= Duration::from_millis(90));
    drop(held);

    let next = pool.get_timeout(Duration::from_secs(1)).unwrap();
    drop(next);
    pool.close();
}

#[test]
fn pool_waiters_are_counted_and_served() {
    let server = MockPoolServer::start();
    let pool = Pool::new(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("db")
            .with_sslmode(SslMode::Disable),
        1,
    );

    let held = pool.get().unwrap();
    let waiter_pool = pool.clone();
    let waiter = thread::spawn(move || {
        let client = waiter_pool.get_timeout(Duration::from_secs(2)).unwrap();
        drop(client);
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while pool.stats().waiting == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(pool.stats().waiting, 1);

    drop(held);
    waiter.join().unwrap();
    assert_eq!(pool.stats().waiting, 0);
    assert_eq!(pool.stats().idle, 1);
    pool.close();
}

#[test]
fn pool_idle_timeout_discards_connection() {
    let server = MockPoolServer::start();
    let pool = Pool::new(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("db")
            .with_sslmode(SslMode::Disable),
        1,
    );
    pool.set_idle_timeout(Some(Duration::from_millis(50)));

    let client = pool.get().unwrap();
    drop(client);
    thread::sleep(Duration::from_millis(100));
    let client = pool.get().unwrap();
    assert_eq!(server.connections(), 2, "expired connection is replaced");
    drop(client);
    pool.close();
}

#[test]
fn pool_health_check_runs_select_1() {
    let server = MockPoolServer::start();
    let pool = Pool::new(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("db")
            .with_sslmode(SslMode::Disable),
        1,
    );
    pool.set_health_check_after(Duration::ZERO);

    let client = pool.get().unwrap();
    assert_eq!(server.queries(), 0);
    drop(client);
    let client = pool.get().unwrap();
    assert_eq!(server.queries(), 1, "stale checkout runs SELECT 1");
    drop(client);
    pool.close();
}

#[test]
fn pool_marked_broken_is_discarded() {
    let server = MockPoolServer::start();
    let pool = Pool::new(
        ClientOptions::new("alice")
            .with_host("127.0.0.1")
            .with_port(server.port())
            .with_database("db")
            .with_sslmode(SslMode::Disable),
        1,
    );

    let mut client = pool.get().unwrap();
    client.mark_broken();
    drop(client);
    assert_eq!(pool.stats().open, 0);

    let client = pool.get().unwrap();
    assert_eq!(server.connections(), 2);
    drop(client);
    pool.close();
}

#[test]
fn transaction_commits() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("BEGIN".to_owned())
        );
        command_response(
            &mut stream,
            "BEGIN",
            pgwire::TransactionStatus::InTransaction,
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_with_status(&mut stream, pgwire::TransactionStatus::InTransaction);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COMMIT".to_owned())
        );
        command_response(&mut stream, "COMMIT", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    {
        let mut transaction = client.transaction().unwrap();
        transaction.simple_query("SELECT 1").unwrap();
        transaction.commit().unwrap();
    }
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn transaction_rolls_back_on_drop() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("BEGIN".to_owned())
        );
        command_response(
            &mut stream,
            "BEGIN",
            pgwire::TransactionStatus::InTransaction,
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_with_status(&mut stream, pgwire::TransactionStatus::InTransaction);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("ROLLBACK".to_owned())
        );
        command_response(&mut stream, "ROLLBACK", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    {
        let mut transaction = client.transaction().unwrap();
        transaction.simple_query("SELECT 1").unwrap();
    }
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn transaction_savepoints() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("BEGIN".to_owned())
        );
        command_response(
            &mut stream,
            "BEGIN",
            pgwire::TransactionStatus::InTransaction,
        );
        for (sql, tag) in [
            ("SAVEPOINT \"sp\"", "SAVEPOINT"),
            ("ROLLBACK TO SAVEPOINT \"sp\"", "ROLLBACK"),
            ("RELEASE SAVEPOINT \"sp\"", "RELEASE"),
        ] {
            assert_eq!(
                read_frontend(&mut stream),
                pgwire::FrontendMessage::Query(sql.to_owned())
            );
            command_response(&mut stream, tag, pgwire::TransactionStatus::InTransaction);
        }
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("ROLLBACK".to_owned())
        );
        command_response(&mut stream, "ROLLBACK", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    {
        let mut transaction = client.transaction().unwrap();
        transaction.savepoint("sp").unwrap();
        transaction.rollback_to("sp").unwrap();
        transaction.release("sp").unwrap();
    }
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn with_transaction_commits_on_success() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("BEGIN".to_owned())
        );
        command_response(
            &mut stream,
            "BEGIN",
            pgwire::TransactionStatus::InTransaction,
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_with_status(&mut stream, pgwire::TransactionStatus::InTransaction);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COMMIT".to_owned())
        );
        command_response(&mut stream, "COMMIT", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let value = client
        .with_transaction(|transaction| {
            transaction.simple_query("SELECT 1")?;
            Ok(7)
        })
        .unwrap();
    assert_eq!(value, 7);
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn with_transaction_rolls_back_on_error() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("BEGIN".to_owned())
        );
        command_response(
            &mut stream,
            "BEGIN",
            pgwire::TransactionStatus::InTransaction,
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_with_status(&mut stream, pgwire::TransactionStatus::InTransaction);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("ROLLBACK".to_owned())
        );
        command_response(&mut stream, "ROLLBACK", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let error = client
        .with_transaction(|transaction| {
            transaction.simple_query("SELECT 1")?;
            Err::<(), _>(ClientError::Protocol("body failed".to_owned()))
        })
        .unwrap_err();
    assert!(matches!(error, ClientError::Protocol(ref message) if message == "body failed"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_in_stream_sends_bounded_chunks() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t FROM STDIN".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_in_response(pgwire::CopyFormat::Text, &[0]),
        );
        let mut sizes = Vec::new();
        let mut total = 0usize;
        loop {
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::CopyData(data) => {
                    sizes.push(data.len());
                    total += data.len();
                }
                pgwire::FrontendMessage::CopyDone => break,
                other => panic!("unexpected copy message {other:?}"),
            }
        }
        assert_eq!(total, 200_000);
        assert!(sizes.len() > 1, "large producer chunk is split");
        assert!(sizes.iter().all(|size| *size <= 64 * 1024));
        command_response(&mut stream, "COPY 1", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let mut produced = false;
    let result = client
        .copy_in_stream("COPY t FROM STDIN", || {
            if produced {
                Ok(None)
            } else {
                produced = true;
                Ok(Some(vec![b'x'; 200_000]))
            }
        })
        .unwrap();
    assert_eq!(result.command_tag.as_deref(), Some("COPY 1"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_in_stream_callback_error_sends_copy_fail() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t FROM STDIN".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_in_response(pgwire::CopyFormat::Text, &[0]),
        );
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::CopyFail(reason) => {
                assert!(reason.contains("callback"), "{reason}");
            }
            other => panic!("expected CopyFail, got {other:?}"),
        }
        let fields = pgwire::ErrorFields::new("ERROR", "57014", "COPY from stdin failed");
        write_message(&mut stream, &pgwire::error_response(&fields));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let error = client
        .copy_in_stream("COPY t FROM STDIN", || {
            Err(ClientError::Protocol("producer failed".to_owned()))
        })
        .unwrap_err();
    assert!(matches!(error, ClientError::Protocol(ref message) if message == "producer failed"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_out_stream_consumes_chunks() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t TO STDOUT".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Text, &[0]),
        );
        write_message(&mut stream, &copy_data(b"abc"));
        write_message(&mut stream, &copy_data(b"def"));
        write_message(&mut stream, &copy_done());
        command_response(&mut stream, "COPY 2", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let mut collected = Vec::new();
    let result = client
        .copy_out_stream("COPY t TO STDOUT", |chunk| {
            collected.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
    assert_eq!(collected, b"abcdef");
    assert!(result.data.is_empty());
    assert_eq!(result.command_tag.as_deref(), Some("COPY 2"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_out_stream_callback_error_drains() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t TO STDOUT".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Text, &[0]),
        );
        write_message(&mut stream, &copy_data(b"abc"));
        write_message(&mut stream, &copy_data(b"def"));
        write_message(&mut stream, &copy_done());
        command_response(&mut stream, "COPY 2", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let error = client
        .copy_out_stream("COPY t TO STDOUT", |_| {
            Err(ClientError::Protocol("consumer failed".to_owned()))
        })
        .unwrap_err();
    assert!(matches!(error, ClientError::Protocol(ref message) if message == "consumer failed"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn read_timeout_is_reported_as_timeout() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        thread::sleep(Duration::from_millis(200));
    });

    let mut client = connect_plain(port);
    client
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let error = client.simple_query("SELECT 1").unwrap_err();
    assert!(matches!(error, ClientError::Timeout), "got {error:?}");
    server.join().unwrap();
}

#[test]
fn socket_timeouts_can_be_set_and_cleared() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client.set_read_timeout(None).unwrap();
    client.set_write_timeout(None).unwrap();
    let results = client.simple_query("SELECT 1").unwrap();
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().unwrap();
    server.join().unwrap();
}

fn startup_value<'a>(parameters: &'a [(String, String)], name: &str) -> Option<&'a str> {
    parameters
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

#[test]
fn startup_parameter_precedence() {
    let options = ClientOptions::new("alice")
        .with_application_name("explicit-app")
        .with_client_encoding("LATIN1")
        .with_options("-c statement_timeout=5s");
    let environment = |name: &str| match name {
        "PGAPPNAME" => Some("env-app".to_owned()),
        "PGCLIENTENCODING" => Some("UTF8".to_owned()),
        "PGOPTIONS" => Some("-c search_path=env".to_owned()),
        _ => None,
    };
    let parameters = options.startup_parameters_with_env(&environment).unwrap();
    assert_eq!(
        startup_value(&parameters, "application_name"),
        Some("explicit-app")
    );
    assert_eq!(
        startup_value(&parameters, "client_encoding"),
        Some("LATIN1")
    );
    assert_eq!(
        startup_value(&parameters, "options"),
        Some("-c statement_timeout=5s")
    );
    assert_eq!(startup_value(&parameters, "user"), Some("alice"));
}

#[test]
fn startup_parameter_environment_and_fallback() {
    let options = ClientOptions::new("alice").with_fallback_application_name("fallback-app");
    let environment = |name: &str| match name {
        "PGCLIENTENCODING" => Some("UTF8".to_owned()),
        "PGOPTIONS" => Some("-c search_path=env".to_owned()),
        _ => None,
    };
    let parameters = options.startup_parameters_with_env(&environment).unwrap();
    assert_eq!(
        startup_value(&parameters, "application_name"),
        Some("fallback-app")
    );
    assert_eq!(startup_value(&parameters, "client_encoding"), Some("UTF8"));
    assert_eq!(
        startup_value(&parameters, "options"),
        Some("-c search_path=env")
    );
}

#[test]
fn startup_parameters_reject_nul() {
    let options = ClientOptions::new("alice").with_application_name("bad\0name");
    let error = options.startup_parameters_with_env(&|_| None).unwrap_err();
    assert!(
        matches!(error, ClientError::Protocol(ref message) if message.contains("NUL")),
        "got {error:?}"
    );
}

#[test]
fn startup_parameters_reach_server() {
    let (port, server) = spawn_server(|mut stream| {
        let parameters = read_startup(&mut stream);
        assert_eq!(parameter(&parameters, "application_name"), "wire-app");
        assert_eq!(parameter(&parameters, "client_encoding"), "UTF8");
        assert_eq!(parameter(&parameters, "options"), "-c statement_timeout=5s");
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = Client::connect(ClientOptions {
        port,
        sslmode: SslMode::Disable,
        ..ClientOptions::new("alice")
            .with_application_name("wire-app")
            .with_client_encoding("UTF8")
            .with_options("-c statement_timeout=5s")
    })
    .unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn startup_tolerates_negotiate_protocol_version() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);

        // A v3.2 server negotiates down and reports unrecognized options.
        let mut payload = Vec::new();
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.extend_from_slice(&2i32.to_be_bytes());
        payload.extend_from_slice(b"_pq_.unsupported\0");
        payload.extend_from_slice(b"another_option\0");
        let mut msg = vec![b'v'];
        msg.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
        msg.extend_from_slice(&payload);
        write_message(&mut stream, &msg);

        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });

    let client = connect_plain(port);
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn parameter_status_updates_and_handler() {
    let changes = Arc::new(Mutex::new(Vec::new()));
    let handler_changes = Arc::clone(&changes);
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        write_message(&mut stream, &pgwire::authentication_ok());
        write_message(
            &mut stream,
            &pgwire::parameter_status("server_version", "16.0"),
        );
        write_message(&mut stream, &pgwire::backend_key_data(1, 2));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::parameter_status("server_version", "17.0"),
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    assert_eq!(client.parameter("server_version"), Some("16.0"));
    client.set_parameter_handler(move |name, value| {
        handler_changes
            .lock()
            .unwrap()
            .push((name.to_owned(), value.to_owned()));
    });
    client.simple_query("SELECT 1").unwrap();
    assert_eq!(client.parameter("server_version"), Some("17.0"));
    assert_eq!(
        *changes.lock().unwrap(),
        vec![("server_version".to_owned(), "17.0".to_owned())]
    );
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn parameter_snapshot_is_a_copy() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::parameter_status("server_version", "17.0"),
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let snapshot = client.parameter_snapshot();
    assert_eq!(
        snapshot.get("server_version").map(String::as_str),
        Some("16.0")
    );
    client.simple_query("SELECT 1").unwrap();
    assert_eq!(client.parameter("server_version"), Some("17.0"));
    assert_eq!(
        snapshot.get("server_version").map(String::as_str),
        Some("16.0")
    );
    assert_eq!(
        client
            .parameters()
            .get("server_version")
            .map(String::as_str),
        Some("17.0")
    );
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn reset_discards_local_state() {
    let noticed = Arc::new(Mutex::new(Vec::new()));
    let handler_noticed = Arc::clone(&noticed);
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        write_message(&mut stream, &pgwire::authentication_ok());
        write_message(
            &mut stream,
            &pgwire::parameter_status("server_version", "16.0"),
        );
        write_message(&mut stream, &pgwire::backend_key_data(1, 2));
        write_message(&mut stream, &notification_response(1, "chan", "queued"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Parse(_) => {}
            other => panic!("expected Parse, got {other:?}"),
        }
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Describe(_) => {}
            other => panic!("expected Describe, got {other:?}"),
        }
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(&mut stream, &pgwire::parse_complete());
        write_message(&mut stream, &pgwire::parameter_description(&[]));
        write_message(&mut stream, &pgwire::no_data());
        let fields = pgwire::ErrorFields::new("NOTICE", "01000", "during prepare");
        write_message(&mut stream, &pgwire::notice_response(&fields));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("DISCARD ALL".to_owned())
        );
        command_response(&mut stream, "DISCARD ALL", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    assert_eq!(client.parameter("server_version"), Some("16.0"));
    client.set_notice_handler(move |notice| {
        handler_noticed.lock().unwrap().push(notice.message.clone());
    });
    client.prepare("stmt", "SELECT 1", &[]).unwrap();
    assert_eq!(client.prepared_statements(), vec!["stmt".to_owned()]);
    assert_eq!(*noticed.lock().unwrap(), vec!["during prepare".to_owned()]);

    client.reset().unwrap();
    assert_eq!(client.parameter("server_version"), None);
    assert!(client.parameter_snapshot().is_empty());
    assert!(client.prepared_statements().is_empty());
    assert!(client.notices().is_empty());
    assert!(client.notifications().is_empty());
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn ping_runs_select_1() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    client.ping().unwrap();
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn ping_timeout_reports_timeout() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        thread::sleep(Duration::from_millis(200));
    });

    let mut client = connect_plain(port);
    let error = client.ping_timeout(Duration::from_millis(50)).unwrap_err();
    assert!(matches!(error, ClientError::Timeout), "got {error:?}");
    server.join().unwrap();
}

#[test]
fn copy_both_roundtrip() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY BOTH test".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_both_response(pgwire::CopyFormat::Text, &[]),
        );
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::CopyData(b"ping".to_vec())
        );
        write_message(&mut stream, &copy_data(b"pong"));
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::CopyDone
        );
        write_message(&mut stream, &copy_done());
        command_response(&mut stream, "COPY 1", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let mut sent = false;
    let mut received = Vec::new();
    let result = client
        .copy_both(
            "COPY BOTH test",
            || {
                if sent {
                    Ok(None)
                } else {
                    sent = true;
                    Ok(Some(b"ping".to_vec()))
                }
            },
            |chunk| {
                received.extend_from_slice(chunk);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(received, b"pong");
    assert_eq!(result.command_tag.as_deref(), Some("COPY 1"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_both_producer_error_sends_copy_fail() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY BOTH test".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_both_response(pgwire::CopyFormat::Text, &[]),
        );
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::CopyFail(reason) => {
                assert!(reason.contains("callback"), "{reason}");
            }
            other => panic!("expected CopyFail, got {other:?}"),
        }
        let fields = pgwire::ErrorFields::new("ERROR", "57014", "COPY aborted");
        write_message(&mut stream, &pgwire::error_response(&fields));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let error = client
        .copy_both(
            "COPY BOTH test",
            || Err(ClientError::Protocol("producer failed".to_owned())),
            |_| Ok(()),
        )
        .unwrap_err();
    assert!(matches!(error, ClientError::Protocol(ref message) if message == "producer failed"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn async_notices_and_notifications_are_polled_between_queries() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        let fields = pgwire::ErrorFields::new("NOTICE", "01000", "between queries");
        write_message(&mut stream, &pgwire::notice_response(&fields));
        write_message(&mut stream, &notification_response(7, "chan", "async"));
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    client.set_notice_handler(move |notice| {
        handler_seen.lock().unwrap().push(notice.message.clone());
    });
    client.simple_query("SELECT 1").unwrap();

    let notifications = client
        .poll_notifications(Duration::from_millis(100))
        .unwrap();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].channel, "chan");
    assert_eq!(notifications[0].payload, "async");
    assert_eq!(*seen.lock().unwrap(), vec!["between queries".to_owned()]);
    let notices = client.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].message, "between queries");
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn batch_returns_results_in_order() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        for value in ["1", "2"] {
            let name = match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Parse(message) => {
                    assert!(message.name.starts_with("__rusty_batch_"));
                    assert!(message.parameter_types.is_empty());
                    message.name
                }
                other => panic!("expected Parse, got {other:?}"),
            };
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Bind(message) => {
                    assert_eq!(message.statement, name);
                    assert!(message.parameters.is_empty());
                }
                other => panic!("expected Bind, got {other:?}"),
            }
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Describe(message) => {
                    assert_eq!(message.target, pgwire::StatementTarget::Portal);
                    assert!(message.name.is_empty());
                }
                other => panic!("expected Describe, got {other:?}"),
            }
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Execute(message) => {
                    assert!(message.portal.is_empty());
                }
                other => panic!("expected Execute, got {other:?}"),
            }
            write_message(&mut stream, &pgwire::bind_complete());
            let mut field = pgwire::FieldDescription::new("?column?");
            field.type_oid = 23;
            field.type_size = 4;
            write_message(&mut stream, &pgwire::row_description(&[field]));
            write_message(&mut stream, &pgwire::data_row(&[Some(value.as_bytes())]));
            write_message(&mut stream, &pgwire::command_complete("SELECT 1"));
        }
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let results = client
        .batch(&[("SELECT 1", &[]), ("SELECT 2", &[])])
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    assert_eq!(results[1].rows[0][0].as_deref(), Some(b"2".as_slice()));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn batch_uses_cached_statement() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Parse(message) => {
                assert_eq!(message.name, "cached");
                assert_eq!(message.query, "SELECT 1");
            }
            other => panic!("expected Parse, got {other:?}"),
        }
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Describe(message) => {
                assert_eq!(message.target, pgwire::StatementTarget::Statement);
            }
            other => panic!("expected Describe, got {other:?}"),
        }
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(&mut stream, &pgwire::parse_complete());
        write_message(&mut stream, &pgwire::parameter_description(&[23]));
        let mut field = pgwire::FieldDescription::new("n");
        field.type_oid = 23;
        write_message(&mut stream, &pgwire::row_description(&[field]));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Bind(message) => {
                assert_eq!(message.statement, "cached");
                assert!(message.parameters.is_empty());
            }
            other => panic!("expected Bind, got {other:?}"),
        }
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Describe(message) => {
                assert_eq!(message.target, pgwire::StatementTarget::Portal);
            }
            other => panic!("expected Describe, got {other:?}"),
        }
        match read_frontend(&mut stream) {
            pgwire::FrontendMessage::Execute(message) => {
                assert!(message.portal.is_empty());
            }
            other => panic!("expected Execute, got {other:?}"),
        }
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
        write_message(&mut stream, &pgwire::bind_complete());
        let mut field = pgwire::FieldDescription::new("n");
        field.type_oid = 23;
        write_message(&mut stream, &pgwire::row_description(&[field]));
        write_message(&mut stream, &pgwire::data_row(&[Some(b"7")]));
        write_message(&mut stream, &pgwire::command_complete("SELECT 1"));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    client.prepare_cached("cached", "SELECT 1").unwrap();
    assert_eq!(client.statement_cache_len(), 1);
    let results = client.batch(&[("SELECT 1", &[])]).unwrap();
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"7".as_slice()));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn batch_stops_on_error_and_drains() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);

        for _ in 0..2 {
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Parse(_) => {}
                other => panic!("expected Parse, got {other:?}"),
            }
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Bind(_) => {}
                other => panic!("expected Bind, got {other:?}"),
            }
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Describe(_) => {}
                other => panic!("expected Describe, got {other:?}"),
            }
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Execute(_) => {}
                other => panic!("expected Execute, got {other:?}"),
            }
        }
        assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);

        write_message(&mut stream, &pgwire::bind_complete());
        let mut field = pgwire::FieldDescription::new("n");
        field.type_oid = 23;
        write_message(&mut stream, &pgwire::row_description(&[field]));
        write_message(&mut stream, &pgwire::data_row(&[Some(b"1")]));
        write_message(&mut stream, &pgwire::command_complete("SELECT 1"));

        let fields = pgwire::ErrorFields::new("ERROR", "42P01", "missing relation");
        write_message(&mut stream, &pgwire::error_response(&fields));
        write_message(
            &mut stream,
            &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
        );

        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut stream);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let error = client
        .batch(&[("SELECT 1", &[]), ("SELECT * FROM missing", &[])])
        .unwrap_err();
    assert_eq!(error.sqlstate(), Some("42P01"));
    let results = client.simple_query("SELECT 1").unwrap();
    assert_eq!(results[0].rows[0][0].as_deref(), Some(b"1".as_slice()));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn prepare_cached_lru_eviction() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        for _ in 0..3 {
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Parse(_) => {}
                other => panic!("expected Parse, got {other:?}"),
            }
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::Describe(_) => {}
                other => panic!("expected Describe, got {other:?}"),
            }
            assert_eq!(read_frontend(&mut stream), pgwire::FrontendMessage::Sync);
            write_message(&mut stream, &pgwire::parse_complete());
            write_message(&mut stream, &pgwire::parameter_description(&[]));
            write_message(&mut stream, &pgwire::no_data());
            write_message(
                &mut stream,
                &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
            );
        }
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    client.set_statement_cache_capacity(2);
    client.prepare_cached("s1", "SELECT 1").unwrap();
    client.prepare_cached("s2", "SELECT 2").unwrap();
    client.prepare_cached("s1", "SELECT 1").unwrap();
    client.prepare_cached("s3", "SELECT 3").unwrap();
    assert_eq!(client.statement_cache_len(), 2);
    assert!(client.statement_cache_contains("SELECT 1"));
    assert!(!client.statement_cache_contains("SELECT 2"));
    assert!(client.statement_cache_contains("SELECT 3"));
    client.close().unwrap();
    server.join().unwrap();
}

fn text_column(name: &str, type_oid: i32) -> Column {
    Column {
        name: name.to_owned(),
        type_oid,
        format: 0,
    }
}

#[test]
fn typed_accessors_read_values() {
    let result = QueryResult {
        command_tag: Some("SELECT 1".to_owned()),
        columns: vec![
            text_column("i", 23),
            text_column("big", 20),
            text_column("flag", 16),
            text_column("data", 17),
            text_column("name", 25),
        ],
        rows: vec![vec![
            Some(b"42".to_vec()),
            Some(b"9000000000".to_vec()),
            Some(b"t".to_vec()),
            Some(b"\\x0102".to_vec()),
            Some(b"hello".to_vec()),
        ]],
    };
    assert_eq!(result.value(0, 0), Some("42"));
    assert_eq!(result.get_i32(0, 0).unwrap(), 42);
    assert_eq!(result.get_i64(0, 1).unwrap(), 9_000_000_000);
    assert!(result.get_bool(0, 2).unwrap());
    assert_eq!(result.get_bytes(0, 3).unwrap(), vec![1, 2]);
    assert_eq!(result.value(0, 4), Some("hello"));
}

#[test]
fn bytea_text_accessor_decodes_and_rejects_malformed_values() {
    let result = QueryResult {
        command_tag: None,
        columns: vec![text_column("data", 17)],
        rows: vec![
            vec![Some(b"\\x00 ff".to_vec())],
            vec![Some(br" \000\377\\ ".to_vec())],
            vec![Some(Vec::new())],
            vec![Some(br"\q".to_vec())],
            vec![Some(br"\12".to_vec())],
            vec![Some(br"\400".to_vec())],
            vec![Some(br"\x0 0".to_vec())],
            vec![None],
            vec![Some(vec![0xff])],
        ],
    };
    assert_eq!(result.get_bytes(0, 0).unwrap(), vec![0, 255]);
    assert_eq!(
        result.get_bytes(1, 0).unwrap(),
        vec![b' ', 0, 255, b'\\', b' ']
    );
    assert_eq!(result.get_bytes(2, 0).unwrap(), Vec::<u8>::new());
    for row in 3..result.rows.len() {
        assert!(matches!(
            result.get_bytes(row, 0),
            Err(ClientError::Protocol(_))
        ));
    }
}

#[test]
fn typed_accessors_reject_wrong_oid() {
    let result = QueryResult {
        command_tag: None,
        columns: vec![text_column("name", 25)],
        rows: vec![vec![Some(b"42".to_vec())]],
    };
    let error = result.get_i32(0, 0).unwrap_err();
    assert!(
        matches!(error, ClientError::Protocol(ref message) if message.contains("expected 23")),
        "got {error:?}"
    );
}

#[test]
fn typed_accessors_reject_null_and_bad_text() {
    let result = QueryResult {
        command_tag: None,
        columns: vec![text_column("i", 23), text_column("flag", 16)],
        rows: vec![vec![None, Some(b"maybe".to_vec())]],
    };
    let error = result.get_i32(0, 0).unwrap_err();
    assert!(
        matches!(error, ClientError::Protocol(ref message) if message.contains("NULL")),
        "got {error:?}"
    );
    let error = result.get_bool(0, 1).unwrap_err();
    assert!(
        matches!(error, ClientError::Protocol(ref message) if message.contains("boolean")),
        "got {error:?}"
    );
    assert!(result.get_i32(0, 99).is_err());
    assert!(result.get_i32(99, 0).is_err());
}

#[test]
fn typed_accessors_decode_binary_values() {
    let result = QueryResult {
        command_tag: None,
        columns: vec![
            Column {
                name: "i".to_owned(),
                type_oid: 23,
                format: 1,
            },
            Column {
                name: "flag".to_owned(),
                type_oid: 16,
                format: 1,
            },
            Column {
                name: "data".to_owned(),
                type_oid: 17,
                format: 1,
            },
        ],
        rows: vec![vec![
            Some(42i32.to_be_bytes().to_vec()),
            Some(vec![1]),
            Some(vec![0, 1]),
        ]],
    };
    assert_eq!(result.get_i32(0, 0).unwrap(), 42);
    assert!(result.get_bool(0, 1).unwrap());
    assert_eq!(result.get_bytes(0, 2).unwrap(), vec![0, 1]);
    assert_eq!(result.value(0, 0), None);
}

#[test]
fn copy_out_to_writer() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t TO STDOUT".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_out_response(pgwire::CopyFormat::Text, &[0]),
        );
        write_message(&mut stream, &copy_data(b"abc"));
        write_message(&mut stream, &copy_data(b"def"));
        write_message(&mut stream, &copy_done());
        command_response(&mut stream, "COPY 2", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let mut output = Vec::new();
    let result = client.copy_out_to("COPY t TO STDOUT", &mut output).unwrap();
    assert_eq!(output, b"abcdef");
    assert_eq!(result.command_tag.as_deref(), Some("COPY 2"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn copy_in_from_reader() {
    let (port, server) = spawn_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(
            read_frontend(&mut stream),
            pgwire::FrontendMessage::Query("COPY t FROM STDIN".to_owned())
        );
        write_message(
            &mut stream,
            &pgwire::copy_in_response(pgwire::CopyFormat::Text, &[0]),
        );
        let mut received = Vec::new();
        loop {
            match read_frontend(&mut stream) {
                pgwire::FrontendMessage::CopyData(data) => received.extend(data),
                pgwire::FrontendMessage::CopyDone => break,
                other => panic!("unexpected copy message {other:?}"),
            }
        }
        assert_eq!(received, b"1\n2\n");
        command_response(&mut stream, "COPY 2", pgwire::TransactionStatus::Idle);
        expect_terminate(&mut stream);
    });

    let mut client = connect_plain(port);
    let result = client
        .copy_in_from("COPY t FROM STDIN", Cursor::new(b"1\n2\n".to_vec()))
        .unwrap();
    assert_eq!(result.command_tag.as_deref(), Some("COPY 2"));
    client.close().unwrap();
    server.join().unwrap();
}

#[test]
fn reconnect_replaces_connection() {
    let server = MockPoolServer::start();
    let mut client = connect_plain(server.port());
    client.simple_query("SELECT 1").unwrap();
    client.reconnect().unwrap();
    client.simple_query("SELECT 1").unwrap();
    assert!(server.connections() >= 2);
    client.close().unwrap();
}

#[test]
fn reconnect_retries_with_backoff() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        first
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let _ = read_startup(&mut first);
        finish_startup(&mut first);

        let (second, _) = listener.accept().unwrap();
        drop(second);

        let (mut third, _) = listener.accept().unwrap();
        third
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let _ = read_startup(&mut third);
        finish_startup(&mut third);
        assert_eq!(
            read_frontend(&mut third),
            pgwire::FrontendMessage::Query("SELECT 1".to_owned())
        );
        select_one_response(&mut third);
        expect_terminate(&mut third);
        drop(first);
    });

    let options = ClientOptions {
        port,
        sslmode: SslMode::Disable,
        retry: RetryPolicy::new(3, Duration::from_millis(20)),
        ..ClientOptions::new("alice")
    };
    let mut client = Client::connect(options).unwrap();
    let start = Instant::now();
    client.reconnect().unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(20),
        "retry did not back off: {:?}",
        start.elapsed()
    );
    client.simple_query("SELECT 1").unwrap();
    client.close().unwrap();
    server.join().unwrap();
}
