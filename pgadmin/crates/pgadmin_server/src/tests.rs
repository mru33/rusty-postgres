//! Behavioural tests for the HTTP shell, JSON codec, router, middleware and
//! session handling.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rusty_pgwire as pgwire;

use crate::app::{App, AppServices};
use crate::backup::{
    ArchiveFormat, BackupEngine, BackupLimits, BackupService, RestoreSettings, RestoreSummary,
    RustyDumpEngine,
};
use crate::cancel::CancelFlag;
use crate::cipher::AeadCipher;
use crate::connector::{ConnectorConfig, DatabaseConnector, PgConnector};
use crate::http::{Headers, Method, Query, Request, Response, Version, read_request};
use crate::jobs::JobManager;
use crate::json::{self, Value};
use crate::logging::RequestLog;
use crate::metrics::Metrics;
use crate::profiles::{InMemoryProfileStore, NewProfile, ProfileStore, SecretCipher};
use crate::ratelimit::LoginRateLimiter;
use crate::router::Router;
use crate::tls::TlsSettings;
use crate::ui::UiAssets;
use crate::users::{Argon2Config, Argon2Hasher, Role};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn parse_request(raw: &str) -> Request {
    read_request(&mut Cursor::new(raw.as_bytes()))
        .expect("request should parse")
        .expect("request should not be empty")
}

fn parse_error(raw: &[u8]) -> u16 {
    read_request(&mut Cursor::new(raw))
        .expect_err("request should be rejected")
        .status()
}

fn request(method: Method, path: &str) -> Request {
    Request {
        method,
        target: path.to_owned(),
        path: path.to_owned(),
        query: Query::default(),
        version: Version::Http11,
        headers: Headers::new(),
        body: Vec::new(),
        params: HashMap::new(),
        request_id: String::new(),
        session: None,
        peer_addr: None,
    }
}

fn send(app: &App, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Response {
    send_bytes(app, method, path, headers, body.as_bytes())
}

fn send_bytes(
    app: &App,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Response {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n").into_bytes();
    for (name, value) in headers {
        raw.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if !body.is_empty() {
        raw.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(body);
    app.handle_bytes(&raw)
        .expect("request should produce a response")
}

fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn body_json(response: &Response) -> Value {
    json::parse(std::str::from_utf8(&response.body).expect("body is UTF-8")).expect("body is JSON")
}

fn login(app: &App) -> (String, String) {
    let response = login_as(app, "admin", "secret");
    assert_eq!(response.status, 200, "login should succeed");
    session_parts(&response)
}

fn login_as(app: &App, username: &str, password: &str) -> Response {
    let body = Value::object([
        ("username", Value::from(username)),
        ("password", Value::from(password)),
    ])
    .to_json();
    send(
        app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        &body,
    )
}

fn session_parts(response: &Response) -> (String, String) {
    let cookie = header(response, "Set-Cookie")
        .expect("session cookie")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_owned();
    let csrf = body_json(response)
        .get("csrf_token")
        .and_then(Value::as_str)
        .expect("csrf token")
        .to_owned();
    (cookie, csrf)
}

fn create_server(
    app: &App,
    cookie: &str,
    csrf: &str,
    name: &str,
    password: Option<&str>,
) -> Response {
    create_server_at(app, cookie, csrf, name, 5432, password, true)
}

fn create_server_at(
    app: &App,
    cookie: &str,
    csrf: &str,
    name: &str,
    port: u16,
    password: Option<&str>,
    read_only: bool,
) -> Response {
    let mut body = format!(
        r#"{{"name":"{name}","host":"127.0.0.1","port":{port},"user":"postgres","database":"postgres","read_only":{read_only}"#
    );
    if let Some(password) = password {
        body.push_str(&format!(r#","password":"{password}""#));
    }
    body.push('}');
    send(
        app,
        "POST",
        "/api/servers",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        &body,
    )
}

fn profile_id(created: &Response) -> String {
    body_json(created)
        .get("id")
        .and_then(Value::as_u64)
        .expect("profile id")
        .to_string()
}

fn run_query(app: &App, cookie: &str, csrf: &str, profile: &str, sql: &str) -> Response {
    let body = format!(
        r#"{{"profile_id":"{profile}","sql":{}}}"#,
        Value::from(sql).to_json()
    );
    send(
        app,
        "POST",
        "/api/query",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        &body,
    )
}

fn app_with_connector(config: ConnectorConfig) -> App {
    let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::for_tests(b"test secret"));
    let mut services = AppServices::new();
    services.profiles = Arc::new(InMemoryProfileStore::new(Arc::clone(&cipher)));
    services.connector = Arc::new(PgConnector::new(cipher, config));
    App::with_services(services)
}

fn app_with_cipher() -> App {
    let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::for_tests(b"test secret"));
    let mut services = AppServices::new();
    services.profiles = Arc::new(InMemoryProfileStore::new(Arc::clone(&cipher)));
    services.connector = Arc::new(PgConnector::new(cipher, ConnectorConfig::default()));
    App::with_services(services)
}

fn embedded_app() -> App {
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::embedded());
    App::with_services(services)
}

fn app_with_tls() -> App {
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::embedded());
    services.metrics = Arc::new(Metrics::new());
    services.tls = TlsSettings {
        cert_file: None,
        key_file: None,
        enabled: true,
    };
    App::with_services(services)
}

fn app_with_metrics() -> (App, Arc<Metrics>) {
    let metrics = Arc::new(Metrics::new());
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::embedded());
    services.metrics = Arc::clone(&metrics);
    (App::with_services(services), metrics)
}

// ---------------------------------------------------------------------------
// Mock PostgreSQL server, scripted with rusty_pgwire like rusty_client's tests
// ---------------------------------------------------------------------------

fn spawn_pg_server<F>(script: F) -> (u16, JoinHandle<()>)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let port = listener.local_addr().expect("address").port();
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        script(stream);
    });
    (port, handle)
}

fn write_message(stream: &mut TcpStream, bytes: &[u8]) {
    stream.write_all(bytes).expect("write");
    stream.flush().expect("flush");
}

fn read_startup(stream: &mut TcpStream) -> Vec<(String, String)> {
    match pgwire::read_startup(stream).expect("startup") {
        pgwire::StartupRequest::Startup { parameters, .. } => parameters,
        other => panic!("expected startup packet, got {other:?}"),
    }
}

fn startup_parameter(parameters: &[(String, String)], name: &str) -> String {
    parameters
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| panic!("missing startup parameter {name:?} in {parameters:?}"))
}

fn finish_startup(stream: &mut TcpStream) {
    write_message(stream, &pgwire::authentication_ok());
    write_message(stream, &pgwire::parameter_status("server_version", "16.0"));
    write_message(stream, &pgwire::backend_key_data(42, 1234));
    write_message(
        stream,
        &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
    );
}

fn read_query(stream: &mut TcpStream) -> String {
    match pgwire::read_frontend_message(stream).expect("frontend message") {
        pgwire::FrontendMessage::Query(sql) => sql,
        other => panic!("expected simple query, got {other:?}"),
    }
}

fn send_rows(stream: &mut TcpStream, columns: &[(&str, i32)], rows: &[&[Option<&str>]], tag: &str) {
    let fields: Vec<pgwire::FieldDescription> = columns
        .iter()
        .map(|(name, type_oid)| {
            let mut field = pgwire::FieldDescription::new(*name);
            field.type_oid = *type_oid;
            field
        })
        .collect();
    write_message(stream, &pgwire::row_description(&fields));
    for row in rows {
        let cells: Vec<Option<&[u8]>> = row.iter().map(|cell| cell.map(str::as_bytes)).collect();
        write_message(stream, &pgwire::data_row(&cells));
    }
    write_message(stream, &pgwire::command_complete(tag));
    write_message(
        stream,
        &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
    );
}

fn send_server_error(stream: &mut TcpStream, code: &str, message: &str) {
    let fields = pgwire::ErrorFields::new("ERROR", code, message);
    write_message(stream, &pgwire::error_response(&fields));
    write_message(
        stream,
        &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
    );
}

fn send_command(stream: &mut TcpStream, tag: &str) {
    write_message(stream, &pgwire::command_complete(tag));
    write_message(
        stream,
        &pgwire::ready_for_query(pgwire::TransactionStatus::Idle),
    );
}

fn expect_terminate(stream: &mut TcpStream) {
    assert_eq!(
        pgwire::read_frontend_message(stream).expect("frontend message"),
        pgwire::FrontendMessage::Terminate
    );
}

fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    port
}

fn update_server(app: &App, cookie: &str, csrf: &str, id: &str, body: &str) -> Response {
    send(
        app,
        "PUT",
        &format!("/api/servers/{id}"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        body,
    )
}

fn delete_server(app: &App, cookie: &str, csrf: &str, id: &str) -> Response {
    send(
        app,
        "DELETE",
        &format!("/api/servers/{id}"),
        &[("Cookie", cookie), ("X-CSRF-Token", csrf)],
        "",
    )
}

fn test_server(app: &App, cookie: &str, csrf: &str, id: &str) -> Response {
    send(
        app,
        "POST",
        &format!("/api/servers/{id}/test"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        "{}",
    )
}

fn create_user_api(
    app: &App,
    cookie: &str,
    csrf: &str,
    name: &str,
    password: &str,
    role: &str,
    enabled: bool,
) -> Response {
    let body = Value::object([
        ("name", Value::from(name)),
        ("password", Value::from(password)),
        ("role", Value::from(role)),
        ("enabled", Value::from(enabled)),
    ])
    .to_json();
    send(
        app,
        "POST",
        "/api/users",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        &body,
    )
}

fn user_id(app: &App, name: &str) -> u64 {
    app.services()
        .users
        .find_by_name(name)
        .unwrap_or_else(|| panic!("user {name}"))
        .id()
}

fn change_role_api(app: &App, cookie: &str, csrf: &str, id: u64, role: &str) -> Response {
    let body = Value::object([("role", Value::from(role))]).to_json();
    send(
        app,
        "POST",
        &format!("/api/users/{id}/role"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        &body,
    )
}

fn set_enabled_api(app: &App, cookie: &str, csrf: &str, id: u64, enabled: bool) -> Response {
    let body = Value::object([("enabled", Value::from(enabled))]).to_json();
    send(
        app,
        "POST",
        &format!("/api/users/{id}/enabled"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        &body,
    )
}

fn change_password_api(app: &App, cookie: &str, csrf: &str, id: u64, password: &str) -> Response {
    let body = Value::object([("password", Value::from(password))]).to_json();
    send(
        app,
        "POST",
        &format!("/api/users/{id}/password"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        &body,
    )
}

fn array(value: &Value) -> &[Value] {
    match value {
        Value::Array(items) => items,
        other => panic!("expected array, got {other:?}"),
    }
}

fn connect_once() -> (TcpStream, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let app = Arc::new(App::new());
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        app.handle_connection(stream).expect("connection");
    });
    let stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    (stream, handle)
}

// ---------------------------------------------------------------------------
// HTTP parsing
// ---------------------------------------------------------------------------

#[test]
fn parses_minimal_request() {
    let request = parse_request("GET /api/health HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(request.method, Method::Get);
    assert_eq!(request.path, "/api/health");
    assert_eq!(request.version, Version::Http11);
    assert_eq!(request.body, Vec::<u8>::new());
    assert!(request.query.is_empty());
}

#[test]
fn parses_body_and_content_length() {
    let request =
        parse_request("POST /api/query HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello");
    assert_eq!(request.method, Method::Post);
    assert_eq!(request.body, b"hello");
}

#[test]
fn parses_query_and_percent_encoding() {
    let request = parse_request("GET /files/a%20b.txt?q=hello+world&x=%2F HTTP/1.1\r\n\r\n");
    assert_eq!(request.path, "/files/a b.txt");
    assert_eq!(request.query.get("q"), Some("hello world"));
    assert_eq!(request.query.get("x"), Some("/"));
}

#[test]
fn rejects_invalid_percent_escape() {
    assert_eq!(parse_error(b"GET /%zz HTTP/1.1\r\n\r\n"), 400);
    assert_eq!(parse_error(b"GET /%2 HTTP/1.1\r\n\r\n"), 400);
}

#[test]
fn rejects_oversized_request_line() {
    let raw = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(9000));
    assert_eq!(parse_error(raw.as_bytes()), 431);
}

#[test]
fn rejects_too_many_headers() {
    let mut raw = String::from("GET / HTTP/1.1\r\n");
    for index in 0..70 {
        raw.push_str(&format!("X-Test-{index}: value\r\n"));
    }
    raw.push_str("\r\n");
    assert_eq!(parse_error(raw.as_bytes()), 431);
}

#[test]
fn rejects_oversized_body() {
    let raw = "POST / HTTP/1.1\r\nContent-Length: 1048577\r\n\r\n";
    assert_eq!(parse_error(raw.as_bytes()), 413);
}

#[test]
fn rejects_chunked_transfer_encoding() {
    let raw = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
    assert_eq!(parse_error(raw.as_bytes()), 501);
}

#[test]
fn rejects_transfer_encoding_with_content_length() {
    let raw = "POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n";
    assert_eq!(parse_error(raw.as_bytes()), 400);
}

#[test]
fn rejects_conflicting_content_length() {
    let raw = "POST / HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\n";
    assert_eq!(parse_error(raw.as_bytes()), 400);
    let duplicated = "POST / HTTP/1.1\r\nContent-Length: 4, 5\r\n\r\n";
    assert_eq!(parse_error(duplicated.as_bytes()), 400);
}

#[test]
fn rejects_unsupported_method() {
    assert_eq!(parse_error(b"TRACE / HTTP/1.1\r\n\r\n"), 405);
}

#[test]
fn rejects_unsupported_http_version() {
    assert_eq!(parse_error(b"GET / HTTP/2.0\r\n\r\n"), 505);
}

#[test]
fn rejects_obs_fold_headers() {
    assert_eq!(
        parse_error(b"GET / HTTP/1.1\r\nX-Test: one\r\n continued\r\n\r\n"),
        400
    );
}

#[test]
fn rejects_parent_path_segments() {
    assert_eq!(parse_error(b"GET /static/../secret HTTP/1.1\r\n\r\n"), 400);
    assert_eq!(
        parse_error(b"GET /static/%2e%2e/secret HTTP/1.1\r\n\r\n"),
        400
    );
}

#[test]
fn rejects_oversized_header_line() {
    let raw = format!("GET / HTTP/1.1\r\nX-Big: {}\r\n\r\n", "a".repeat(70_000));
    assert_eq!(parse_error(raw.as_bytes()), 431);
}

#[test]
fn rejects_unterminated_request_line() {
    assert_eq!(parse_error(b"GET / HTTP/1.1"), 400);
}

#[test]
fn keep_alive_rules() {
    assert!(parse_request("GET / HTTP/1.1\r\n\r\n").keep_alive());
    assert!(!parse_request("GET / HTTP/1.1\r\nConnection: close\r\n\r\n").keep_alive());
    assert!(!parse_request("GET / HTTP/1.0\r\n\r\n").keep_alive());
    assert!(parse_request("GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n").keep_alive());
}

#[test]
fn head_response_keeps_content_length_but_omits_body() {
    let response = Response::text(200, "text/plain", "hello");
    let mut out = Vec::new();
    response.write_to(&mut out, true, false).expect("write");
    let text = String::from_utf8(out).expect("utf8");
    assert!(text.contains("Content-Length: 5"));
    assert!(!text.ends_with("hello"));
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

#[test]
fn json_roundtrip() {
    let input = r#"{"a":[1,2.5,true,null,"x\n"],"b":{"c":-3}}"#;
    let value = json::parse(input).expect("parse");
    let reparsed = json::parse(&value.to_json()).expect("reparse");
    assert_eq!(value, reparsed);
    assert_eq!(
        value.get("b").and_then(|b| b.get("c")),
        Some(&Value::Number(-3.0))
    );
}

#[test]
fn json_rejects_trailing_garbage() {
    assert!(json::parse("{}x").is_err());
    assert!(json::parse("[] []").is_err());
    assert!(json::parse("").is_err());
}

#[test]
fn json_enforces_nesting_cap() {
    let ok = format!("{}0{}", "[".repeat(64), "]".repeat(64));
    assert!(json::parse(&ok).is_ok());
    let too_deep = format!("{}0{}", "[".repeat(65), "]".repeat(65));
    assert!(json::parse(&too_deep).is_err());
    let deep_object = format!("{}0{}", "{\"a\":".repeat(65), "}".repeat(65));
    assert!(json::parse(&deep_object).is_err());
}

#[test]
fn json_decodes_escapes_and_surrogates() {
    let value = json::parse(r#""\"\\\/\b\f\n\r\t\u00e9\u20ac\ud83d\ude00""#).expect("parse");
    assert_eq!(
        value,
        Value::String("\"\\/\u{8}\u{c}\n\r\t\u{e9}\u{20ac}\u{1f600}".to_owned())
    );
}

#[test]
fn json_rejects_invalid_numbers_and_literals() {
    for input in ["01", "1.", "-", "1e", "+1", ".5", "tru", "nul"] {
        assert!(json::parse(input).is_err(), "{input} should be rejected");
    }
}

#[test]
fn json_escapes_control_characters_when_serializing() {
    let value = Value::String("a\n\u{1}b\"c".to_owned());
    let encoded = value.to_json();
    assert!(encoded.contains("\\n"));
    assert!(encoded.contains("\\u0001"));
    assert!(encoded.contains("\\\""));
    assert_eq!(json::parse(&encoded).expect("reparse"), value);
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

#[test]
fn router_matches_path_parameters() {
    let mut router: Router<()> = Router::new();
    router.add(Method::Get, "/api/servers/:id", |request, _| {
        let id = request.params.get("id").cloned().unwrap_or_default();
        Ok(Response::text(200, "text/plain", id))
    });
    let mut request = request(Method::Get, "/api/servers/42");
    let response = router.dispatch(&mut request, &()).expect("dispatch");
    assert_eq!(response.body, b"42");
    assert_eq!(request.params.get("id").map(String::as_str), Some("42"));
}

#[test]
fn router_returns_404_for_unknown_path() {
    let router: Router<()> = Router::new();
    let mut request = request(Method::Get, "/nope");
    let error = router.dispatch(&mut request, &()).expect_err("404");
    assert_eq!(error.status(), 404);
}

#[test]
fn router_returns_405_with_allow_header() {
    let mut router: Router<()> = Router::new();
    router.add(Method::Get, "/api/servers", |_, _| Ok(Response::empty(200)));
    router.add(Method::Delete, "/api/servers/:id", |_, _| {
        Ok(Response::empty(204))
    });
    let mut request = request(Method::Post, "/api/servers");
    let error = router.dispatch(&mut request, &()).expect_err("405");
    assert_eq!(error.status(), 405);
    assert_eq!(error.headers(), &[("Allow".to_owned(), "GET".to_owned())]);
}

#[test]
fn router_matches_head_to_get() {
    let mut router: Router<()> = Router::new();
    router.add(Method::Get, "/", |_, _| Ok(Response::html("ok")));
    let mut request = request(Method::Head, "/");
    let response = router.dispatch(&mut request, &()).expect("dispatch");
    assert_eq!(response.status, 200);
}

// ---------------------------------------------------------------------------
// Application, middleware and security
// ---------------------------------------------------------------------------

#[test]
fn security_headers_are_present_on_every_response() {
    let app = embedded_app();
    let response = send(&app, "GET", "/api/health", &[], "");
    assert_eq!(
        header(&response, "Content-Security-Policy"),
        Some("default-src 'self'")
    );
    assert_eq!(header(&response, "X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(header(&response, "Referrer-Policy"), Some("no-referrer"));
    assert_eq!(header(&response, "X-Frame-Options"), Some("DENY"));
    assert!(
        !response
            .headers
            .iter()
            .any(|(name, _)| name.to_ascii_lowercase().starts_with("access-control-")),
        "no CORS headers by default"
    );
}

#[test]
fn security_headers_are_present_on_errors() {
    let app = embedded_app();
    let response = send(&app, "GET", "/missing", &[], "");
    assert_eq!(response.status, 404);
    assert_eq!(
        header(&response, "Content-Security-Policy"),
        Some("default-src 'self'")
    );
    assert_eq!(header(&response, "X-Frame-Options"), Some("DENY"));
}

#[test]
fn static_assets_are_served() {
    let app = embedded_app();
    let index = send(&app, "GET", "/", &[], "");
    assert_eq!(index.status, 200);
    assert_eq!(
        header(&index, "Content-Type"),
        Some("text/html; charset=utf-8")
    );
    let html = String::from_utf8(index.body).expect("html");
    assert!(html.contains("SQL editor"));
    assert!(html.contains("/static/app.js"));

    let script = send(&app, "GET", "/static/app.js", &[], "");
    assert_eq!(script.status, 200);
    assert_eq!(
        header(&script, "Content-Type"),
        Some("text/javascript; charset=utf-8")
    );
    assert!(String::from_utf8(script.body).unwrap().contains("fetch"));

    let style = send(&app, "GET", "/static/style.css", &[], "");
    assert_eq!(style.status, 200);
    assert_eq!(
        header(&style, "Content-Type"),
        Some("text/css; charset=utf-8")
    );
    assert!(String::from_utf8(style.body).unwrap().contains("--brand"));

    let missing = send(&app, "GET", "/static/nope.js", &[], "");
    assert_eq!(missing.status, 404);
}

#[test]
fn health_endpoint_reports_ok() {
    let app = App::new();
    let response = send(&app, "GET", "/api/health", &[], "");
    assert_eq!(response.status, 200);
    let value = body_json(&response);
    assert_eq!(value.get("status").and_then(Value::as_str), Some("ok"));
    assert!(value.get("version").and_then(Value::as_str).is_some());
}

#[test]
fn status_endpoint_reports_counts() {
    let app = App::new();
    let response = send(&app, "GET", "/api/status", &[], "");
    assert_eq!(response.status, 200);
    let value = body_json(&response);
    assert_eq!(value.get("servers").and_then(Value::as_u64), Some(0));
    assert_eq!(value.get("database_connected"), Some(&Value::Bool(false)));
}

#[test]
fn request_id_header_is_echoed() {
    let app = App::new();
    let first = send(&app, "GET", "/api/health", &[], "");
    let second = send(&app, "GET", "/api/health", &[], "");
    let first_id = header(&first, "X-Request-Id").expect("request id");
    let second_id = header(&second, "X-Request-Id").expect("request id");
    assert!(!first_id.is_empty());
    assert_ne!(first_id, second_id);
}

#[test]
fn client_request_id_is_preserved_when_valid() {
    let app = App::new();
    let supplied = send(
        &app,
        "GET",
        "/api/health",
        &[("X-Request-Id", "client-123")],
        "",
    );
    assert_eq!(header(&supplied, "X-Request-Id"), Some("client-123"));
    let rejected = send(
        &app,
        "GET",
        "/api/health",
        &[("X-Request-Id", "bad id")],
        "",
    );
    let generated = header(&rejected, "X-Request-Id").expect("generated id");
    assert_ne!(generated, "bad id");
    assert!(!generated.is_empty());
}

#[test]
fn session_cookie_has_security_flags() {
    let app = App::new();
    let response = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"secret"}"#,
    );
    assert_eq!(response.status, 200);
    let cookie = header(&response, "Set-Cookie").expect("cookie");
    assert!(cookie.starts_with("pgadmin_session="));
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Strict"));
    assert!(cookie.contains("Path=/"));
    assert!(cookie.contains("Max-Age="));
    let token = cookie
        .strip_prefix("pgadmin_session=")
        .and_then(|rest| rest.split(';').next())
        .expect("token");
    assert_eq!(token.len(), 64, "32 random bytes as hex");
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));

    let csrf = body_json(&response)
        .get("csrf_token")
        .and_then(Value::as_str)
        .expect("csrf")
        .to_owned();
    assert_eq!(csrf.len(), 64);
}

#[test]
fn login_requires_non_empty_credentials() {
    let app = App::new();
    let response = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"","password":""}"#,
    );
    assert_eq!(response.status, 400);
}

#[test]
fn csrf_rejects_missing_token() {
    let app = App::new();
    let (cookie, _csrf) = login(&app);
    let response = send(
        &app,
        "POST",
        "/api/servers",
        &[("Content-Type", "application/json"), ("Cookie", &cookie)],
        r#"{"name":"a","host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(response.status, 403);
}

#[test]
fn csrf_rejects_wrong_token() {
    let app = App::new();
    let (cookie, _csrf) = login(&app);
    let response = send(
        &app,
        "POST",
        "/api/servers",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", "deadbeef"),
        ],
        r#"{"name":"a","host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(response.status, 403);
}

#[test]
fn mutation_without_session_is_unauthorized() {
    let app = App::new();
    let response = send(
        &app,
        "POST",
        "/api/servers",
        &[("Content-Type", "application/json"), ("X-CSRF-Token", "x")],
        r#"{"name":"a","host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(response.status, 401);
}

#[test]
fn csrf_accepts_matching_token() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let response = create_server(&app, &cookie, &csrf, "Local", None);
    assert_eq!(response.status, 201);
    assert_eq!(
        body_json(&response).get("name").and_then(Value::as_str),
        Some("Local")
    );
}

#[test]
fn password_is_never_serialized() {
    let app = app_with_cipher();
    let (cookie, csrf) = login(&app);
    let secret = "hunter2-super-secret";
    let created = create_server(&app, &cookie, &csrf, "Secret", Some(secret));
    assert_eq!(created.status, 201);
    let created_text = String::from_utf8(created.body.clone()).expect("utf8");
    assert!(!created_text.contains(secret));
    assert!(!created_text.contains("\"password\""));
    assert_eq!(
        body_json(&created).get("has_password"),
        Some(&Value::Bool(true))
    );

    let listed = send(&app, "GET", "/api/servers", &[("Cookie", &cookie)], "");
    assert_eq!(listed.status, 200);
    let text = String::from_utf8(listed.body.clone()).expect("utf8");
    assert!(!text.contains(secret), "password must never be returned");
    assert!(!text.contains("\"password\""), "no password field at all");
    let servers = body_json(&listed);
    let first = servers
        .get("servers")
        .and_then(|servers| match servers {
            Value::Array(items) => items.first(),
            _ => None,
        })
        .expect("one server");
    assert_eq!(first.get("has_password"), Some(&Value::Bool(true)));

    let id = first.get("id").and_then(Value::as_u64).expect("id");
    let stored = app.services().profiles.get(id).expect("stored profile");
    let debug = format!("{stored:?}");
    assert!(!debug.contains(secret), "Debug must redact the password");
    assert!(debug.contains("has_password: true"));
}

#[test]
fn profile_validation_rejects_bad_input() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let bad_port = send(
        &app,
        "POST",
        "/api/servers",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"name":"a","host":"h","port":70000,"user":"u","database":"d"}"#,
    );
    assert_eq!(bad_port.status, 400);
    let missing_name = send(
        &app,
        "POST",
        "/api/servers",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(missing_name.status, 400);
}

#[test]
fn query_happy_path_against_mock_server() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let parameters = read_startup(&mut stream);
        assert_eq!(startup_parameter(&parameters, "user"), "postgres");
        assert_eq!(startup_parameter(&parameters, "database"), "postgres");
        finish_startup(&mut stream);
        assert_eq!(read_query(&mut stream), "SELECT id FROM t");
        send_rows(
            &mut stream,
            &[("id", 23)],
            &[&[Some("1")], &[None]],
            "SELECT 2",
        );
        // The connector closes the connection after the query.
        let _ = pgwire::read_frontend_message(&mut stream);
    });

    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Mock", port, None, true);
    assert_eq!(created.status, 201);
    let response = run_query(
        &app,
        &cookie,
        &csrf,
        &profile_id(&created),
        "SELECT id FROM t",
    );
    assert_eq!(response.status, 200, "{:?}", body_json(&response));
    let value = body_json(&response);
    let columns = array(value.get("columns").expect("columns"));
    assert_eq!(columns[0].get("name").and_then(Value::as_str), Some("id"));
    assert_eq!(columns[0].get("type_oid").and_then(Value::as_u64), Some(23));
    let rows = array(value.get("rows").expect("rows"));
    assert_eq!(rows.len(), 2);
    assert_eq!(array(&rows[0])[0].as_str(), Some("1"));
    assert_eq!(array(&rows[1])[0], Value::Null);
    assert_eq!(
        value.get("command").and_then(Value::as_str),
        Some("SELECT 2")
    );
    assert!(value.get("elapsed_ms").and_then(Value::as_u64).is_some());

    server.join().expect("server thread");
}

#[test]
fn query_propagates_sqlstate() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(read_query(&mut stream), "SELECT * FROM missing");
        send_server_error(&mut stream, "42P01", "relation \"missing\" does not exist");
    });

    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Mock", port, None, true);
    let response = run_query(
        &app,
        &cookie,
        &csrf,
        &profile_id(&created),
        "SELECT * FROM missing",
    );
    assert_eq!(response.status, 400);
    let value = body_json(&response);
    assert_eq!(value.get("sqlstate").and_then(Value::as_str), Some("42P01"));
    assert!(
        value
            .get("error")
            .and_then(Value::as_str)
            .expect("message")
            .contains("does not exist")
    );
    server.join().expect("server thread");
}

#[test]
fn query_timeout_returns_gateway_timeout() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        let _ = read_query(&mut stream);
        std::thread::sleep(Duration::from_millis(250));
    });

    let app = app_with_connector(ConnectorConfig {
        query_timeout: Duration::from_millis(50),
        ..ConnectorConfig::default()
    });
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Slow", port, None, true);
    let response = run_query(
        &app,
        &cookie,
        &csrf,
        &profile_id(&created),
        "SELECT pg_sleep(10)",
    );
    assert_eq!(response.status, 504);
    assert!(
        body_json(&response)
            .get("error")
            .and_then(Value::as_str)
            .expect("message")
            .contains("deadline")
    );
    server.join().expect("server thread");
}

#[test]
fn query_row_cap_is_enforced() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        let _ = read_query(&mut stream);
        send_rows(
            &mut stream,
            &[("n", 23)],
            &[&[Some("1")], &[Some("2")], &[Some("3")]],
            "SELECT 3",
        );
    });

    let app = app_with_connector(ConnectorConfig {
        max_rows: 2,
        ..ConnectorConfig::default()
    });
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Capped", port, None, true);
    let response = run_query(
        &app,
        &cookie,
        &csrf,
        &profile_id(&created),
        "SELECT n FROM t",
    );
    assert_eq!(response.status, 502);
    assert!(
        body_json(&response)
            .get("error")
            .and_then(Value::as_str)
            .expect("message")
            .contains("row cap")
    );
    server.join().expect("server thread");
}

#[test]
fn query_byte_cap_is_enforced() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        let _ = read_query(&mut stream);
        send_rows(
            &mut stream,
            &[("n", 25)],
            &[&[Some("this value is far too large")]],
            "SELECT 1",
        );
    });

    let app = app_with_connector(ConnectorConfig {
        max_bytes: 8,
        ..ConnectorConfig::default()
    });
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Capped", port, None, true);
    let response = run_query(
        &app,
        &cookie,
        &csrf,
        &profile_id(&created),
        "SELECT n FROM t",
    );
    assert_eq!(response.status, 502);
    assert!(
        body_json(&response)
            .get("error")
            .and_then(Value::as_str)
            .expect("message")
            .contains("byte cap")
    );
    server.join().expect("server thread");
}

#[test]
fn read_only_profiles_reject_non_read_statements() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "ReadOnly", None);
    assert_eq!(created.status, 201);
    assert_eq!(
        body_json(&created).get("read_only"),
        Some(&Value::Bool(true))
    );
    let response = run_query(&app, &cookie, &csrf, &profile_id(&created), "DELETE FROM t");
    assert_eq!(response.status, 400);
    assert!(
        body_json(&response)
            .get("error")
            .and_then(Value::as_str)
            .expect("message")
            .contains("read-only")
    );
}

#[test]
fn read_only_can_be_disabled_per_profile() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        assert_eq!(read_query(&mut stream), "DELETE FROM t");
        send_rows(&mut stream, &[], &[], "DELETE 1");
    });

    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Writable", port, None, false);
    assert_eq!(
        body_json(&created).get("read_only"),
        Some(&Value::Bool(false))
    );
    let response = run_query(&app, &cookie, &csrf, &profile_id(&created), "DELETE FROM t");
    assert_eq!(response.status, 200, "{:?}", body_json(&response));
    assert_eq!(
        body_json(&response).get("command").and_then(Value::as_str),
        Some("DELETE 1")
    );
    server.join().expect("server thread");
}

#[test]
fn query_connection_failure_maps_to_bad_gateway() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("address").port()
    };
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Down", port, None, true);
    let response = run_query(&app, &cookie, &csrf, &profile_id(&created), "SELECT 1");
    assert_eq!(response.status, 502);
}

#[test]
fn query_endpoint_validates_input() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let missing_sql = send(
        &app,
        "POST",
        "/api/query",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"profile_id":"1"}"#,
    );
    assert_eq!(missing_sql.status, 400);
    let bad_id = send(
        &app,
        "POST",
        "/api/query",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"profile_id":"nope","sql":"SELECT 1"}"#,
    );
    assert_eq!(bad_id.status, 400);
    let unknown_server = send(
        &app,
        "POST",
        "/api/query",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"profile_id":"999","sql":"SELECT 1"}"#,
    );
    assert_eq!(unknown_server.status, 404);
}

#[test]
fn logout_invalidates_the_session() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let logout = send(
        &app,
        "DELETE",
        "/api/session",
        &[("Cookie", &cookie), ("X-CSRF-Token", &csrf)],
        "",
    );
    assert_eq!(logout.status, 204);
    let cookie_header = header(&logout, "Set-Cookie").expect("clear cookie");
    assert!(cookie_header.contains("Max-Age=0"));

    let after = create_server(&app, &cookie, &csrf, "After", None);
    assert_eq!(after.status, 401);
}

#[test]
fn argon2id_login_success_and_wrong_password() {
    let app = App::new();
    let good = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"secret"}"#,
    );
    assert_eq!(good.status, 200);
    let value = body_json(&good);
    let user = value.get("user").expect("user");
    assert_eq!(user.get("name").and_then(Value::as_str), Some("admin"));
    assert_eq!(user.get("role").and_then(Value::as_str), Some("admin"));
    assert!(user.get("password_hash").is_none());
    let bad = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"wrong"}"#,
    );
    assert_eq!(bad.status, 401);
}

#[test]
fn unsupported_media_type_is_rejected() {
    let app = App::new();
    let response = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "text/plain")],
        "hello",
    );
    assert_eq!(response.status, 415);
}

#[test]
fn method_not_allowed_is_reported_by_the_app() {
    let app = App::new();
    let response = send(&app, "OPTIONS", "/api/health", &[], "");
    assert_eq!(response.status, 405);
    assert!(header(&response, "Allow").is_some());
}

#[test]
fn internal_errors_map_to_500_with_security_headers() {
    let app = App::new();
    let response = app.error_response(crate::error::Error::internal("boom"));
    assert_eq!(response.status, 500);
    assert_eq!(
        header(&response, "Content-Security-Policy"),
        Some("default-src 'self'")
    );
    let value = body_json(&response);
    assert_eq!(value.get("status").and_then(Value::as_u64), Some(500));
}

// ---------------------------------------------------------------------------
// Connection-level behaviour
// ---------------------------------------------------------------------------

#[test]
fn keep_alive_serves_two_requests_on_one_connection() {
    let (mut stream, handle) = connect_once();
    stream
        .write_all(
            b"GET /api/health HTTP/1.1\r\nHost: x\r\n\r\n\
              GET /api/status HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read");
    handle.join().expect("server thread");
    assert_eq!(response.matches("HTTP/1.1 200 OK").count(), 2, "{response}");
    assert!(response.contains("\"status\":\"ok\""));
}

#[test]
fn transfer_encoding_smuggling_is_rejected_and_closes() {
    let (mut stream, handle) = connect_once();
    stream
        .write_all(
            b"POST /api/health HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\
              Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n\
              GET /api/health HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .expect("write");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    handle.join().expect("server thread");
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert_eq!(
        response.matches("HTTP/1.1").count(),
        1,
        "smuggled request must not be answered: {response}"
    );
}

// ---------------------------------------------------------------------------
// Angular build serving and CSP
// ---------------------------------------------------------------------------

fn temp_ui_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pgadmin-app-ui-{}", crate::random::token(8)));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn angular_build_is_served_with_spa_fallback() {
    let dir = temp_ui_dir();
    std::fs::write(dir.join("index.html"), b"ANGULAR INDEX").expect("index");
    std::fs::write(dir.join("main.js"), b"console.log(1)").expect("script");
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::from_directory(&dir));
    let app = App::with_services(services);

    let root = send(&app, "GET", "/", &[], "");
    assert_eq!(root.status, 200);
    assert_eq!(root.body, b"ANGULAR INDEX");

    let route = send(&app, "GET", "/dashboard/settings", &[], "");
    assert_eq!(route.status, 200);
    assert_eq!(route.body, b"ANGULAR INDEX");

    let script = send(&app, "GET", "/main.js", &[], "");
    assert_eq!(script.status, 200);
    assert_eq!(
        header(&script, "Content-Type"),
        Some("text/javascript; charset=utf-8")
    );

    let missing = send(&app, "GET", "/missing.js", &[], "");
    assert_eq!(missing.status, 404);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn angular_build_uses_the_tightened_csp() {
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::from_directory(std::env::temp_dir()));
    let app = App::with_services(services);
    let response = send(&app, "GET", "/api/health", &[], "");
    let csp = header(&response, "Content-Security-Policy").expect("csp");
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("style-src 'self' 'unsafe-inline'"));
    assert!(csp.contains("img-src 'self' data:"));
    assert!(csp.contains("font-src 'self'"));
    assert!(csp.contains("connect-src 'self'"));
    assert!(csp.contains("object-src 'none'"));
    assert!(csp.contains("base-uri 'self'"));
    assert!(csp.contains("form-action 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("unsafe-eval"));
    assert_eq!(header(&response, "X-Frame-Options"), Some("DENY"));
}

// ---------------------------------------------------------------------------
// Profile update/delete, connection tests and cancellation
// ---------------------------------------------------------------------------

#[test]
fn update_and_delete_server_lifecycle() {
    let app = app_with_cipher();
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "One", Some("first-secret"));
    assert_eq!(created.status, 201);
    let id = profile_id(&created);

    let updated = update_server(
        &app,
        &cookie,
        &csrf,
        &id,
        r#"{"name":"Two","host":"db.example","port":6543,"user":"alice","database":"app","password":"second-secret","read_only":false}"#,
    );
    assert_eq!(updated.status, 200, "{:?}", body_json(&updated));
    let value = body_json(&updated);
    assert_eq!(value.get("name").and_then(Value::as_str), Some("Two"));
    assert_eq!(value.get("read_only"), Some(&Value::Bool(false)));
    assert_eq!(value.get("has_password"), Some(&Value::Bool(true)));
    let text = String::from_utf8(updated.body.clone()).expect("utf8");
    assert!(!text.contains("second-secret"));
    assert!(!text.contains("\"password\""));

    let listed = send(&app, "GET", "/api/servers", &[("Cookie", &cookie)], "");
    let listed_text = String::from_utf8(listed.body.clone()).expect("utf8");
    assert!(!listed_text.contains("first-secret"));
    assert!(!listed_text.contains("second-secret"));
    let servers = body_json(&listed);
    let entries = array(servers.get("servers").expect("servers"));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("name").and_then(Value::as_str), Some("Two"));

    let unknown = update_server(
        &app,
        &cookie,
        &csrf,
        "999",
        r#"{"name":"X","host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(unknown.status, 404);
    assert_eq!(delete_server(&app, &cookie, &csrf, "999").status, 404);

    let deleted = delete_server(&app, &cookie, &csrf, &id);
    assert_eq!(deleted.status, 204);
    assert!(deleted.body.is_empty());
    let listed = send(&app, "GET", "/api/servers", &[("Cookie", &cookie)], "");
    assert!(array(body_json(&listed).get("servers").expect("servers")).is_empty());
}

#[test]
fn server_update_validation_errors() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let first = create_server(&app, &cookie, &csrf, "Prod", None);
    let second = create_server(&app, &cookie, &csrf, "Stage", None);
    let second_id = profile_id(&second);
    assert_eq!(first.status, 201);

    let duplicate = update_server(
        &app,
        &cookie,
        &csrf,
        &second_id,
        r#"{"name":"prod","host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(duplicate.status, 409);

    let bad_port = update_server(
        &app,
        &cookie,
        &csrf,
        &second_id,
        r#"{"name":"Stage","host":"h","port":70000,"user":"u","database":"d"}"#,
    );
    assert_eq!(bad_port.status, 400);

    let empty_host = update_server(
        &app,
        &cookie,
        &csrf,
        &second_id,
        r#"{"name":"Stage","host":"","user":"u","database":"d"}"#,
    );
    assert_eq!(empty_host.status, 400);

    let bad_id = update_server(
        &app,
        &cookie,
        &csrf,
        "not-a-number",
        r#"{"name":"Stage","host":"h","user":"u","database":"d"}"#,
    );
    assert_eq!(bad_id.status, 400);
}

#[test]
fn update_delete_and_test_require_csrf() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "One", None);
    let id = profile_id(&created);
    let body = r#"{"name":"One","host":"h","user":"u","database":"d"}"#;

    let put = send(
        &app,
        "PUT",
        &format!("/api/servers/{id}"),
        &[("Content-Type", "application/json"), ("Cookie", &cookie)],
        body,
    );
    assert_eq!(put.status, 403);
    let delete = send(
        &app,
        "DELETE",
        &format!("/api/servers/{id}"),
        &[("Cookie", &cookie)],
        "",
    );
    assert_eq!(delete.status, 403);
    let test = send(
        &app,
        "POST",
        &format!("/api/servers/{id}/test"),
        &[("Content-Type", "application/json"), ("Cookie", &cookie)],
        "{}",
    );
    assert_eq!(test.status, 403);
}

#[test]
fn connection_test_reports_server_version() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        expect_terminate(&mut stream);
    });
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Mock", port, None, true);
    let response = test_server(&app, &cookie, &csrf, &profile_id(&created));
    assert_eq!(response.status, 200, "{:?}", body_json(&response));
    let value = body_json(&response);
    assert_eq!(value.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(
        value.get("server_version").and_then(Value::as_str),
        Some("16.0")
    );
    server.join().expect("server thread");
}

#[test]
fn connection_test_error_is_sanitized() {
    let port = closed_port();
    let app = app_with_cipher();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Down", port, Some("db-secret"), true);
    let response = test_server(&app, &cookie, &csrf, &profile_id(&created));
    assert_eq!(response.status, 502);
    let text = String::from_utf8(response.body.clone()).expect("utf8");
    assert!(!text.contains("db-secret"), "{text}");
    assert!(!text.contains("127.0.0.1"), "{text}");
    assert!(!text.contains("home"), "{text}");
    let value = body_json(&response);
    assert_eq!(value.get("ok"), Some(&Value::Bool(false)));
    assert!(
        value
            .get("error")
            .and_then(Value::as_str)
            .expect("error")
            .contains("could not connect")
    );
}

#[test]
fn cancel_endpoint_only_cancels_owned_queries() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let owned = app.services().queries.register("request-owned", "admin");
    let foreign = app.services().queries.register("request-foreign", "bob");

    let response = send(
        &app,
        "POST",
        "/api/query/cancel",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"request_id":"request-owned"}"#,
    );
    assert_eq!(response.status, 200);
    assert!(owned.is_cancelled());
    assert_eq!(
        body_json(&response).get("cancelled"),
        Some(&Value::Bool(true))
    );

    let response = send(
        &app,
        "POST",
        "/api/query/cancel",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"request_id":"request-foreign"}"#,
    );
    assert_eq!(response.status, 404);
    assert!(!foreign.is_cancelled());

    app.services().queries.finish("request-owned", "admin");
    app.services().queries.finish("request-foreign", "bob");
}

#[test]
fn cancelled_query_returns_sqlstate_57014() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        let _ = read_query(&mut stream);
        send_rows(&mut stream, &[("n", 23)], &[&[Some("1")]], "SELECT 1");
    });
    let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::for_tests(b"test secret"));
    let store = InMemoryProfileStore::new(Arc::clone(&cipher));
    let profile = store
        .create(NewProfile {
            name: "mock".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            user: "postgres".to_owned(),
            database: "postgres".to_owned(),
            password: None,
            read_only: true,
            owner_id: 0,
        })
        .expect("profile");
    let connector = PgConnector::new(cipher, ConnectorConfig::default());
    let flag = CancelFlag::new();
    flag.cancel();
    let error = connector
        .execute(&profile, "SELECT 1", &flag)
        .expect_err("cancelled");
    assert_eq!(error.code(), Some("57014"));
    assert_eq!(error.status(), 400);
    server.join().expect("server thread");
}

#[test]
fn login_rate_limit_and_audit() {
    let mut services = AppServices::new();
    services.login_limiter = Arc::new(LoginRateLimiter::new(2, Duration::from_secs(60)));
    let app = App::with_services(services);

    for _ in 0..2 {
        let response = send(
            &app,
            "POST",
            "/api/session",
            &[("Content-Type", "application/json")],
            r#"{"username":"admin","password":"wrong"}"#,
        );
        assert_eq!(response.status, 401);
    }
    let limited = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"wrong"}"#,
    );
    assert_eq!(limited.status, 429);
    assert!(header(&limited, "Retry-After").is_some());

    let audit = app.services().login_audit.entries();
    assert_eq!(audit.len(), 2);
    assert!(audit.iter().all(|entry| entry.username == "admin"));
    assert!(
        audit
            .iter()
            .all(|entry| entry.reason == "invalid credentials")
    );
    assert!(!format!("{audit:?}").contains("wrong"));
}

// ---------------------------------------------------------------------------
// TLS headers, metrics, readiness and panic isolation
// ---------------------------------------------------------------------------

#[test]
fn tls_mode_sets_hsts_and_secure_cookie() {
    let app = app_with_tls();
    let health = send(&app, "GET", "/api/health", &[], "");
    assert_eq!(
        header(&health, "Strict-Transport-Security"),
        Some(crate::middleware::HSTS)
    );
    let login = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"secret"}"#,
    );
    assert_eq!(login.status, 200);
    let cookie = header(&login, "Set-Cookie").expect("cookie");
    assert!(cookie.contains("Secure"), "{cookie}");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
}

#[test]
fn tls_headers_are_absent_in_plain_http() {
    let app = embedded_app();
    let health = send(&app, "GET", "/api/health", &[], "");
    assert!(header(&health, "Strict-Transport-Security").is_none());
    let login = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"secret"}"#,
    );
    let cookie = header(&login, "Set-Cookie").expect("cookie");
    assert!(!cookie.contains("Secure"), "{cookie}");
}

#[test]
fn metrics_endpoint_is_session_protected_and_prometheus_formatted() {
    let (app, metrics) = app_with_metrics();
    let unauthenticated = send(&app, "GET", "/metrics", &[], "");
    assert_eq!(unauthenticated.status, 401);

    let (cookie, _csrf) = login(&app);
    metrics.record_query_error(Some("42P01"));
    let response = send(&app, "GET", "/metrics", &[("Cookie", &cookie)], "");
    assert_eq!(response.status, 200);
    assert!(
        header(&response, "Content-Type")
            .expect("content type")
            .starts_with("text/plain")
    );
    let text = String::from_utf8(response.body).expect("utf8");
    assert!(text.contains("pgadmin_http_requests_total"));
    assert!(text.contains("pgadmin_http_request_duration_seconds_bucket"));
    assert!(text.contains("pgadmin_sessions_active 1"));
    assert!(text.contains("pgadmin_query_errors_total{sqlstate_class=\"42\"} 1"));
}

#[test]
fn readiness_endpoint_reports_store_status() {
    let app = App::new();
    let response = send(&app, "GET", "/api/ready", &[], "");
    assert_eq!(response.status, 200);
    let value = body_json(&response);
    assert_eq!(value.get("ready"), Some(&Value::Bool(true)));
    assert_eq!(
        value.get("database").and_then(Value::as_str),
        Some("not_checked")
    );
    assert_eq!(value.get("profiles").and_then(Value::as_u64), Some(0));
}

#[test]
fn readiness_failure_path_returns_503() {
    let port = closed_port();
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_server_at(&app, &cookie, &csrf, "Down", port, None, true);
    let id = profile_id(&created);
    let response = send(&app, "GET", &format!("/api/ready?profile_id={id}"), &[], "");
    assert_eq!(response.status, 503);
    let value = body_json(&response);
    assert_eq!(value.get("ready"), Some(&Value::Bool(false)));
    assert!(
        value
            .get("error")
            .and_then(Value::as_str)
            .expect("error")
            .contains("could not connect")
    );
}

#[test]
fn readiness_unknown_profile_is_404() {
    let app = App::new();
    let response = send(&app, "GET", "/api/ready?profile_id=999", &[], "");
    assert_eq!(response.status, 404);
    let invalid = send(&app, "GET", "/api/ready?profile_id=nope", &[], "");
    assert_eq!(invalid.status, 400);
}

#[test]
fn panic_in_handler_returns_500_and_app_keeps_serving() {
    let mut app = App::new();
    app.add_route_for_test(Method::Get, "/panic", |_, _| panic!("boom with secret"));
    let response = send(&app, "GET", "/panic", &[], "");
    assert_eq!(response.status, 500);
    let text = String::from_utf8(response.body).expect("utf8");
    assert!(!text.contains("boom"), "{text}");
    assert!(text.contains("internal server error"), "{text}");
    let health = send(&app, "GET", "/api/health", &[], "");
    assert_eq!(health.status, 200);
}

#[test]
fn app_writes_structured_request_log() {
    let (log, buffer) = RequestLog::buffer();
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::embedded());
    services.request_log = Arc::new(log);
    let app = App::with_services(services);

    let response = send(&app, "GET", "/api/health?token=query-secret", &[], "");
    assert_eq!(response.status, 200);
    let text = String::from_utf8(buffer.lock().expect("buffer").clone()).expect("utf8");
    assert!(text.contains("\"path\":\"/api/health\""), "{text}");
    assert!(!text.contains("query-secret"), "{text}");
    assert!(text.contains("\"status\":200"), "{text}");
    assert!(text.contains("\"request_id\":\""), "{text}");
    assert!(text.ends_with('\n'));
}

#[test]
fn login_failure_increments_the_metric() {
    let metrics = Arc::new(Metrics::new());
    let mut services = AppServices::new();
    services.ui = Arc::new(UiAssets::embedded());
    services.metrics = Arc::clone(&metrics);
    services.login_limiter = Arc::new(LoginRateLimiter::new(10, Duration::from_secs(60)));
    let app = App::with_services(services);

    let response = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"wrong"}"#,
    );
    assert_eq!(response.status, 401);
    assert!(
        metrics
            .render_prometheus()
            .contains("pgadmin_login_failures_total 1")
    );
}

// ---------------------------------------------------------------------------
// Multi-user administration
// ---------------------------------------------------------------------------

#[test]
fn bootstrap_admin_exists_and_never_exposes_its_hash() {
    let app = App::new();
    let users = app.services().users.list();
    assert_eq!(users.len(), 1);
    let admin = &users[0];
    assert_eq!(admin.name(), "admin");
    assert_eq!(admin.role(), Role::Admin);
    assert!(admin.enabled());
    assert!(admin.created_at() > 0);
    assert!(admin.password_hash().starts_with("$argon2id$"));
    let json = admin.to_json().to_json();
    assert!(!json.contains("password_hash"));
    assert!(!json.contains("$argon2id$"));
}

#[test]
fn disabled_user_cannot_login() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_user_api(&app, &cookie, &csrf, "viewer", "pw", "viewer", false);
    assert_eq!(created.status, 201, "{:?}", body_json(&created));
    assert_eq!(login_as(&app, "viewer", "pw").status, 401);

    let id = user_id(&app, "viewer");
    let enabled = set_enabled_api(&app, &cookie, &csrf, id, true);
    assert_eq!(enabled.status, 200);
    assert_eq!(login_as(&app, "viewer", "pw").status, 200);
}

#[test]
fn role_authorization_matrix() {
    let app = App::new();
    let (admin_cookie, admin_csrf) = login(&app);
    assert_eq!(
        create_user_api(
            &app,
            &admin_cookie,
            &admin_csrf,
            "operator",
            "pw",
            "operator",
            true
        )
        .status,
        201
    );
    assert_eq!(
        create_user_api(
            &app,
            &admin_cookie,
            &admin_csrf,
            "viewer",
            "pw",
            "viewer",
            true
        )
        .status,
        201
    );
    let (operator_cookie, operator_csrf) = session_parts(&login_as(&app, "operator", "pw"));
    let (viewer_cookie, viewer_csrf) = session_parts(&login_as(&app, "viewer", "pw"));

    // Viewer: read-only.
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/servers",
            &[("Cookie", &viewer_cookie)],
            ""
        )
        .status,
        200
    );
    assert_eq!(
        send(&app, "GET", "/metrics", &[("Cookie", &viewer_cookie)], "").status,
        200
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/query",
            &[
                ("Content-Type", "application/json"),
                ("Cookie", &viewer_cookie),
                ("X-CSRF-Token", &viewer_csrf)
            ],
            r#"{"profile_id":"1","sql":"SELECT 1"}"#
        )
        .status,
        403
    );
    assert_eq!(
        create_server(&app, &viewer_cookie, &viewer_csrf, "viewer-profile", None).status,
        403
    );
    assert_eq!(
        send(&app, "GET", "/api/users", &[("Cookie", &viewer_cookie)], "").status,
        403
    );
    assert_eq!(
        send(&app, "GET", "/api/audit", &[("Cookie", &viewer_cookie)], "").status,
        403
    );

    // Operator: queries and profiles, but no user administration.
    let unknown = send(
        &app,
        "POST",
        "/api/query",
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &operator_cookie),
            ("X-CSRF-Token", &operator_csrf),
        ],
        r#"{"profile_id":"999","sql":"SELECT 1"}"#,
    );
    assert_eq!(unknown.status, 404, "authorization passed, lookup failed");
    assert_eq!(
        create_server(&app, &operator_cookie, &operator_csrf, "op-profile", None).status,
        201
    );
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/users",
            &[("Cookie", &operator_cookie)],
            ""
        )
        .status,
        403
    );

    // Admin: everything.
    assert_eq!(
        send(&app, "GET", "/api/users", &[("Cookie", &admin_cookie)], "").status,
        200
    );
    assert_eq!(
        send(&app, "GET", "/api/audit", &[("Cookie", &admin_cookie)], "").status,
        200
    );

    // Unauthenticated.
    assert_eq!(send(&app, "GET", "/api/servers", &[], "").status, 401);
    assert_eq!(send(&app, "GET", "/api/health", &[], "").status, 200);
}

#[test]
fn last_admin_cannot_be_demoted_or_disabled() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let id = user_id(&app, "admin");
    assert_eq!(
        change_role_api(&app, &cookie, &csrf, id, "viewer").status,
        409
    );
    assert_eq!(set_enabled_api(&app, &cookie, &csrf, id, false).status, 409);
    assert_eq!(app.services().users.enabled_admin_count(), 1);
}

#[test]
fn self_deletion_is_rejected() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let id = user_id(&app, "admin");
    let response = send(
        &app,
        "DELETE",
        &format!("/api/users/{id}"),
        &[("Cookie", &cookie), ("X-CSRF-Token", &csrf)],
        "",
    );
    assert_eq!(response.status, 400);
    assert!(app.services().users.get(id).is_some());
}

#[test]
fn sessions_invalidate_on_password_role_and_disable() {
    let app = App::new();
    let (admin_cookie, admin_csrf) = login(&app);
    for name in ["one", "two", "three"] {
        assert_eq!(
            create_user_api(
                &app,
                &admin_cookie,
                &admin_csrf,
                name,
                "pw",
                "operator",
                true
            )
            .status,
            201
        );
    }
    let (one_cookie, _) = session_parts(&login_as(&app, "one", "pw"));
    let (two_cookie, _) = session_parts(&login_as(&app, "two", "pw"));
    let (three_cookie, _) = session_parts(&login_as(&app, "three", "pw"));

    let one = user_id(&app, "one");
    let two = user_id(&app, "two");
    let three = user_id(&app, "three");
    assert_eq!(
        change_password_api(&app, &admin_cookie, &admin_csrf, one, "new").status,
        204
    );
    assert_eq!(
        change_role_api(&app, &admin_cookie, &admin_csrf, two, "viewer").status,
        200
    );
    assert_eq!(
        set_enabled_api(&app, &admin_cookie, &admin_csrf, three, false).status,
        200
    );

    for cookie in [&one_cookie, &two_cookie, &three_cookie] {
        assert_eq!(
            send(&app, "GET", "/api/servers", &[("Cookie", cookie)], "").status,
            401
        );
    }
    assert_eq!(
        set_enabled_api(&app, &admin_cookie, &admin_csrf, three, true).status,
        200
    );
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/servers",
            &[("Cookie", &three_cookie)],
            ""
        )
        .status,
        401,
        "re-enabling does not revive old sessions"
    );
}

#[test]
fn profile_ownership_isolation() {
    let app = App::new();
    let (admin_cookie, admin_csrf) = login(&app);
    for name in ["op1", "op2"] {
        assert_eq!(
            create_user_api(
                &app,
                &admin_cookie,
                &admin_csrf,
                name,
                "pw",
                "operator",
                true
            )
            .status,
            201
        );
    }
    assert_eq!(
        create_user_api(
            &app,
            &admin_cookie,
            &admin_csrf,
            "viewer",
            "pw",
            "viewer",
            true
        )
        .status,
        201
    );
    let (op1_cookie, op1_csrf) = session_parts(&login_as(&app, "op1", "pw"));
    let (op2_cookie, op2_csrf) = session_parts(&login_as(&app, "op2", "pw"));
    let (viewer_cookie, _) = session_parts(&login_as(&app, "viewer", "pw"));

    let created = create_server(&app, &op1_cookie, &op1_csrf, "private", None);
    assert_eq!(created.status, 201);
    let id = profile_id(&created);

    let op2_list = send(&app, "GET", "/api/servers", &[("Cookie", &op2_cookie)], "");
    assert!(array(body_json(&op2_list).get("servers").expect("servers")).is_empty());
    let viewer_list = send(
        &app,
        "GET",
        "/api/servers",
        &[("Cookie", &viewer_cookie)],
        "",
    );
    assert_eq!(viewer_list.status, 200);
    assert!(array(body_json(&viewer_list).get("servers").expect("servers")).is_empty());

    assert_eq!(
        update_server(
            &app,
            &op2_cookie,
            &op2_csrf,
            &id,
            r#"{"name":"stolen","host":"h","user":"u","database":"d"}"#
        )
        .status,
        403
    );
    assert_eq!(delete_server(&app, &op2_cookie, &op2_csrf, &id).status, 403);
    assert_eq!(test_server(&app, &op2_cookie, &op2_csrf, &id).status, 403);
    assert_eq!(
        run_query(&app, &op2_cookie, &op2_csrf, &id, "SELECT 1").status,
        403
    );

    let op1_list = send(&app, "GET", "/api/servers", &[("Cookie", &op1_cookie)], "");
    assert_eq!(
        array(body_json(&op1_list).get("servers").expect("servers")).len(),
        1
    );
    let admin_list = send(
        &app,
        "GET",
        "/api/servers",
        &[("Cookie", &admin_cookie)],
        "",
    );
    assert_eq!(
        array(body_json(&admin_list).get("servers").expect("servers")).len(),
        1
    );
}

#[test]
fn audit_log_records_actions_and_paginates() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    assert_eq!(login_as(&app, "admin", "wrong").status, 401);
    assert_eq!(
        create_user_api(&app, &cookie, &csrf, "operator", "pw", "operator", true).status,
        201
    );
    let created = create_server_at(&app, &cookie, &csrf, "audited", closed_port(), None, true);
    let id = profile_id(&created);
    let _ = run_query(&app, &cookie, &csrf, &id, "SELECT 'audit-secret'");

    let actions: Vec<String> = app
        .services()
        .audit
        .page(0, 100)
        .0
        .iter()
        .map(|e| e.action.clone())
        .collect();
    for expected in ["login", "user.create", "profile.create", "query.submit"] {
        assert!(
            actions.iter().any(|action| action == expected),
            "{actions:?}"
        );
    }
    let audit_text = format!("{:?}", app.services().audit.page(0, 100).0);
    assert!(!audit_text.contains("audit-secret"));
    assert_eq!(app.services().login_audit.len(), 1);

    let response = send(
        &app,
        "GET",
        "/api/audit?limit=2",
        &[("Cookie", &cookie)],
        "",
    );
    assert_eq!(response.status, 200);
    let value = body_json(&response);
    assert_eq!(array(value.get("entries").expect("entries")).len(), 2);
    assert!(value.get("total").and_then(Value::as_u64).expect("total") >= 5);
    assert_eq!(value.get("limit").and_then(Value::as_u64), Some(2));
}

#[test]
fn password_hash_upgrades_on_login() {
    let app = App::new();
    let id = user_id(&app, "admin");
    let old = Argon2Hasher::new(Argon2Config {
        memory_kib: 32,
        iterations: 1,
        parallelism: 1,
        output_len: 32,
    });
    let old_hash = old.hash_password("secret").expect("old hash");
    assert!(app.services().users.needs_rehash(&old_hash));
    app.services()
        .users
        .set_password_hash(id, &old_hash, false)
        .expect("store old hash");

    assert_eq!(login_as(&app, "admin", "secret").status, 200);
    let current = app.services().users.get(id).expect("user");
    assert_ne!(current.password_hash(), old_hash);
    assert!(!app.services().users.needs_rehash(current.password_hash()));
}

#[test]
fn self_password_change_invalidates_only_that_session() {
    let app = App::new();
    let (admin_cookie, admin_csrf) = login(&app);
    assert_eq!(
        create_user_api(
            &app,
            &admin_cookie,
            &admin_csrf,
            "viewer",
            "old",
            "viewer",
            true
        )
        .status,
        201
    );
    let (viewer_cookie, viewer_csrf) = session_parts(&login_as(&app, "viewer", "old"));
    let viewer = user_id(&app, "viewer");
    let admin = user_id(&app, "admin");

    assert_eq!(
        change_password_api(&app, &viewer_cookie, &viewer_csrf, admin, "x").status,
        403
    );
    assert_eq!(
        change_password_api(&app, &viewer_cookie, &viewer_csrf, viewer, "new").status,
        204
    );
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/servers",
            &[("Cookie", &viewer_cookie)],
            ""
        )
        .status,
        401
    );
    assert_eq!(login_as(&app, "viewer", "new").status, 200);
}

#[test]
fn user_crud_lifecycle() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    let created = create_user_api(&app, &cookie, &csrf, "temp", "pw", "operator", true);
    assert_eq!(created.status, 201);
    let text = String::from_utf8(created.body.clone()).expect("utf8");
    assert!(!text.contains("password_hash"));
    let id = user_id(&app, "temp");

    let renamed = send(
        &app,
        "PUT",
        &format!("/api/users/{id}"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", &cookie),
            ("X-CSRF-Token", &csrf),
        ],
        r#"{"name":"renamed"}"#,
    );
    assert_eq!(renamed.status, 200);
    assert_eq!(
        body_json(&renamed).get("name").and_then(Value::as_str),
        Some("renamed")
    );

    assert_eq!(
        change_role_api(&app, &cookie, &csrf, id, "viewer").status,
        200
    );
    assert_eq!(set_enabled_api(&app, &cookie, &csrf, id, false).status, 200);
    assert_eq!(
        change_password_api(&app, &cookie, &csrf, id, "new").status,
        204
    );

    let deleted = send(
        &app,
        "DELETE",
        &format!("/api/users/{id}"),
        &[("Cookie", &cookie), ("X-CSRF-Token", &csrf)],
        "",
    );
    assert_eq!(deleted.status, 204);
    assert!(app.services().users.get(id).is_none());
}

#[test]
fn duplicate_user_names_are_rejected() {
    let app = App::new();
    let (cookie, csrf) = login(&app);
    assert_eq!(
        create_user_api(&app, &cookie, &csrf, "dup", "pw", "viewer", true).status,
        201
    );
    assert_eq!(
        create_user_api(&app, &cookie, &csrf, "DUP", "pw", "viewer", true).status,
        409
    );
}

// ---------------------------------------------------------------------------
// Backup, restore and jobs
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum FakeRestore {
    Success(u64),
    SqlState(&'static str),
    WaitForCancel,
}

struct FakeEngine {
    dump_bytes: Vec<u8>,
    preview_lines: Vec<String>,
    restore_mode: FakeRestore,
    seen: Mutex<Vec<(ArchiveFormat, RestoreSettings)>>,
}

impl FakeEngine {
    fn new(dump_bytes: &[u8]) -> Self {
        Self {
            dump_bytes: dump_bytes.to_vec(),
            preview_lines: Vec::new(),
            restore_mode: FakeRestore::Success(1),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn with_preview(mut self, lines: &[&str]) -> Self {
        self.preview_lines = lines.iter().map(|line| (*line).to_owned()).collect();
        self
    }

    fn with_restore(mut self, mode: FakeRestore) -> Self {
        self.restore_mode = mode;
        self
    }

    fn seen(&self) -> Vec<(ArchiveFormat, RestoreSettings)> {
        self.seen.lock().expect("seen").clone()
    }
}

impl BackupEngine for FakeEngine {
    fn dump(
        &self,
        _profile: &crate::profiles::ConnectionProfile,
        _request: &crate::backup::DumpRequest,
        out: &mut dyn Write,
        cancel: &CancelFlag,
    ) -> crate::error::Result<()> {
        if cancel.is_cancelled() {
            return Err(crate::error::Error::new(400, "query cancelled").with_code("57014"));
        }
        out.write_all(&self.dump_bytes)
            .map_err(|_| crate::error::Error::internal("fake dump write failed"))?;
        Ok(())
    }

    fn preview(
        &self,
        _profile: &crate::profiles::ConnectionProfile,
        _archive_path: &std::path::Path,
        _format: ArchiveFormat,
    ) -> crate::error::Result<Vec<String>> {
        Ok(self.preview_lines.clone())
    }

    fn restore(
        &self,
        _profile: &crate::profiles::ConnectionProfile,
        _archive_path: &std::path::Path,
        format: ArchiveFormat,
        settings: &RestoreSettings,
        progress: &dyn Fn(u64, u64),
        cancel: &CancelFlag,
    ) -> crate::error::Result<RestoreSummary> {
        self.seen.lock().expect("seen").push((format, *settings));
        match self.restore_mode {
            FakeRestore::Success(statements) => {
                progress(statements, statements);
                Ok(RestoreSummary { statements })
            }
            FakeRestore::SqlState(code) => {
                progress(1, 2);
                Err(crate::error::Error::new(400, "restore failed").with_code(code))
            }
            FakeRestore::WaitForCancel => {
                for _ in 0..400 {
                    if cancel.is_cancelled() {
                        return Err(
                            crate::error::Error::new(400, "query cancelled").with_code("57014")
                        );
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(crate::error::Error::internal(
                    "fake restore was not cancelled",
                ))
            }
        }
    }
}

fn fake_app(engine: Arc<FakeEngine>, limits: BackupLimits) -> App {
    let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::for_tests(b"test secret"));
    let mut services = AppServices::new();
    services.profiles = Arc::new(InMemoryProfileStore::new(Arc::clone(&cipher)));
    services.connector = Arc::new(PgConnector::new(cipher, ConnectorConfig::default()));
    services.backup = Arc::new(BackupService::new(engine, limits));
    services.jobs = Arc::new(JobManager::new(limits.jobs_per_user));
    services.ui = Arc::new(UiAssets::embedded());
    App::with_services(services)
}

fn backup_request(app: &App, cookie: &str, csrf: &str, id: &str, body: &str) -> Response {
    send(
        app,
        "POST",
        &format!("/api/servers/{id}/backup"),
        &[
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        body,
    )
}

fn preview_request(app: &App, cookie: &str, csrf: &str, id: &str, body: &[u8]) -> Response {
    send_bytes(
        app,
        "POST",
        &format!("/api/servers/{id}/restore/preview"),
        &[
            ("Content-Type", "application/octet-stream"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        body,
    )
}

fn restore_request(
    app: &App,
    cookie: &str,
    csrf: &str,
    id: &str,
    body: &[u8],
    single_transaction: bool,
) -> Response {
    let path = if single_transaction {
        format!("/api/servers/{id}/restore?single_transaction=1")
    } else {
        format!("/api/servers/{id}/restore")
    };
    send_bytes(
        app,
        "POST",
        &path,
        &[
            ("Content-Type", "application/octet-stream"),
            ("Cookie", cookie),
            ("X-CSRF-Token", csrf),
        ],
        body,
    )
}

fn streamed_body(response: &Response) -> Vec<u8> {
    let mut raw = Vec::new();
    response
        .write_to(&mut raw, false, false)
        .expect("write streamed response");
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header end")
        + 4;
    let headers = String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
    assert!(headers.contains("transfer-encoding: chunked"), "{headers}");
    let mut position = header_end;
    let mut body = Vec::new();
    loop {
        let line_end = raw[position..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk line")
            + position;
        let size = usize::from_str_radix(
            std::str::from_utf8(&raw[position..line_end])
                .expect("chunk size")
                .trim(),
            16,
        )
        .expect("chunk size");
        position = line_end + 2;
        if size == 0 {
            break;
        }
        body.extend_from_slice(&raw[position..position + size]);
        position += size + 2;
    }
    body
}

fn job_id(response: &Response) -> String {
    body_json(response)
        .get("job")
        .and_then(|job| job.get("id"))
        .and_then(Value::as_str)
        .expect("job id")
        .to_owned()
}

fn wait_for_job(app: &App, cookie: &str, id: &str, expected: &[&str]) -> Value {
    for _ in 0..300 {
        let response = send(
            app,
            "GET",
            &format!("/api/jobs/{id}"),
            &[("Cookie", cookie)],
            "",
        );
        assert_eq!(response.status, 200);
        let value = body_json(&response);
        if let Some(status) = value.get("status").and_then(Value::as_str)
            && expected.contains(&status)
        {
            return value;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("job {id} did not reach {expected:?}");
}

fn backup_case(format: &str, content_type: &str, extension: &str) {
    let engine = Arc::new(FakeEngine::new(b"FAKE-DUMP-BYTES"));
    let app = fake_app(Arc::clone(&engine), BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "Owned", None);
    let id = profile_id(&created);
    let response = backup_request(
        &app,
        &cookie,
        &csrf,
        &id,
        &format!(r#"{{"format":"{format}"}}"#),
    );
    assert_eq!(response.status, 200, "{:?}", body_json(&response));
    assert_eq!(header(&response, "Content-Type"), Some(content_type));
    let disposition = header(&response, "Content-Disposition").expect("disposition");
    assert!(disposition.contains("attachment;"), "{disposition}");
    assert!(disposition.contains(extension), "{disposition}");
    assert_eq!(streamed_body(&response), b"FAKE-DUMP-BYTES");

    let jobs = send(&app, "GET", "/api/jobs", &[("Cookie", &cookie)], "");
    let jobs = body_json(&jobs);
    let entries = array(jobs.get("jobs").expect("jobs"));
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].get("status").and_then(Value::as_str),
        Some("done")
    );
    assert_eq!(entries[0].get("percent").and_then(Value::as_u64), Some(100));
}

#[test]
fn backup_plain_download() {
    backup_case("plain", "application/sql", ".sql");
}

#[test]
fn backup_custom_download() {
    backup_case("custom", "application/octet-stream", ".dump");
}

#[test]
fn backup_tar_download() {
    backup_case("tar", "application/x-tar", ".tar");
}

#[test]
fn backup_directory_download() {
    backup_case("directory", "application/x-tar", ".tar");
}

#[test]
fn restore_preview_lists_objects() {
    let engine = Arc::new(FakeEngine::new(b"x").with_preview(&["TABLE public.t", "DATA public.t"]));
    let app = fake_app(engine, BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "Owned", None);
    let id = profile_id(&created);
    let response = preview_request(&app, &cookie, &csrf, &id, b"SELECT 1;");
    assert_eq!(response.status, 200, "{:?}", body_json(&response));
    let value = body_json(&response);
    assert_eq!(value.get("format").and_then(Value::as_str), Some("plain"));
    let objects = array(value.get("objects").expect("objects"));
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0].as_str(), Some("TABLE public.t"));
}

#[test]
fn restore_apply_success_records_single_transaction() {
    let engine = Arc::new(FakeEngine::new(b"x").with_restore(FakeRestore::Success(3)));
    let app = fake_app(Arc::clone(&engine), BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "Owned", None);
    let id = profile_id(&created);
    let response = restore_request(&app, &cookie, &csrf, &id, b"SELECT 1;", true);
    assert_eq!(response.status, 202, "{:?}", body_json(&response));
    let job = job_id(&response);
    let value = wait_for_job(&app, &cookie, &job, &["done"]);
    assert_eq!(value.get("percent").and_then(Value::as_u64), Some(100));
    assert_eq!(
        engine.seen(),
        vec![(
            ArchiveFormat::Plain,
            RestoreSettings {
                single_transaction: true
            }
        )]
    );
}

#[test]
fn restore_sqlstate_failure_is_reported() {
    let engine = Arc::new(FakeEngine::new(b"x").with_restore(FakeRestore::SqlState("42P01")));
    let app = fake_app(engine, BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "Owned", None);
    let id = profile_id(&created);
    let response = restore_request(&app, &cookie, &csrf, &id, b"SELECT 1;", false);
    assert_eq!(response.status, 202);
    let job = job_id(&response);
    let value = wait_for_job(&app, &cookie, &job, &["failed"]);
    assert_eq!(value.get("sqlstate").and_then(Value::as_str), Some("42P01"));
    assert!(value.get("error").and_then(Value::as_str).is_some());
}

#[test]
fn job_lifecycle_and_cancel() {
    let engine = Arc::new(FakeEngine::new(b"x").with_restore(FakeRestore::WaitForCancel));
    let app = fake_app(engine, BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let created = create_server(&app, &cookie, &csrf, "Owned", None);
    let id = profile_id(&created);
    let response = restore_request(&app, &cookie, &csrf, &id, b"SELECT 1;", false);
    assert_eq!(response.status, 202);
    let job = job_id(&response);
    wait_for_job(&app, &cookie, &job, &["running"]);

    let cancelled = send(
        &app,
        "POST",
        &format!("/api/jobs/{job}/cancel"),
        &[("Cookie", &cookie), ("X-CSRF-Token", &csrf)],
        "",
    );
    assert_eq!(cancelled.status, 200);
    let value = wait_for_job(&app, &cookie, &job, &["cancelled"]);
    assert_eq!(
        value.get("status").and_then(Value::as_str),
        Some("cancelled")
    );
}

#[test]
fn backup_restore_authorization_matrix() {
    let engine = Arc::new(FakeEngine::new(b"DUMP"));
    let app = fake_app(engine, BackupLimits::default());
    let (admin_cookie, admin_csrf) = login(&app);
    for (name, role) in [("operator", "operator"), ("viewer", "viewer")] {
        assert_eq!(
            create_user_api(&app, &admin_cookie, &admin_csrf, name, "pw", role, true).status,
            201
        );
    }
    let (operator_cookie, operator_csrf) = session_parts(&login_as(&app, "operator", "pw"));
    let (viewer_cookie, viewer_csrf) = session_parts(&login_as(&app, "viewer", "pw"));
    let admin_profile = profile_id(&create_server(
        &app,
        &admin_cookie,
        &admin_csrf,
        "admin",
        None,
    ));
    let operator_profile = profile_id(&create_server(
        &app,
        &operator_cookie,
        &operator_csrf,
        "operator",
        None,
    ));

    assert_eq!(
        backup_request(&app, &viewer_cookie, &viewer_csrf, &admin_profile, "{}").status,
        403
    );
    assert_eq!(
        backup_request(&app, &operator_cookie, &operator_csrf, &admin_profile, "{}").status,
        403,
        "operator cannot use another user's profile"
    );
    assert_eq!(
        backup_request(
            &app,
            &operator_cookie,
            &operator_csrf,
            &operator_profile,
            "{}"
        )
        .status,
        200
    );
    assert_eq!(
        restore_request(
            &app,
            &operator_cookie,
            &operator_csrf,
            &operator_profile,
            b"SELECT 1;",
            false
        )
        .status,
        403,
        "restore is admin-only"
    );
    assert_eq!(
        restore_request(
            &app,
            &admin_cookie,
            &admin_csrf,
            &operator_profile,
            b"SELECT 1;",
            false
        )
        .status,
        202,
        "admin can restore another user's profile"
    );
}

#[test]
fn restore_upload_size_cap() {
    let app = fake_app(
        Arc::new(FakeEngine::new(b"x")),
        BackupLimits {
            max_upload_bytes: 8,
            ..BackupLimits::default()
        },
    );
    let (cookie, csrf) = login(&app);
    let id = profile_id(&create_server(&app, &cookie, &csrf, "Owned", None));
    let response = restore_request(&app, &cookie, &csrf, &id, b"SELECT 1;", false);
    assert_eq!(response.status, 413);
}

#[test]
fn backup_dump_size_cap() {
    let app = fake_app(
        Arc::new(FakeEngine::new(b"12345678")),
        BackupLimits {
            max_dump_bytes: 4,
            ..BackupLimits::default()
        },
    );
    let (cookie, csrf) = login(&app);
    let id = profile_id(&create_server(&app, &cookie, &csrf, "Owned", None));
    let response = backup_request(&app, &cookie, &csrf, &id, "{}");
    assert_eq!(response.status, 502);
    assert!(
        body_json(&response)
            .get("error")
            .and_then(Value::as_str)
            .expect("error")
            .contains("size limit")
    );
}

#[test]
fn invalid_archive_is_rejected() {
    let app = fake_app(Arc::new(FakeEngine::new(b"x")), BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let id = profile_id(&create_server(&app, &cookie, &csrf, "Owned", None));
    let response = restore_request(&app, &cookie, &csrf, &id, &[0xff, 0xfe, 0x00], false);
    assert_eq!(response.status, 400);
    assert!(
        body_json(&response)
            .get("error")
            .and_then(Value::as_str)
            .expect("error")
            .contains("archive format")
    );
}

#[test]
fn jobs_are_isolated_per_user() {
    let app = fake_app(Arc::new(FakeEngine::new(b"DUMP")), BackupLimits::default());
    let (admin_cookie, admin_csrf) = login(&app);
    for name in ["one", "two"] {
        assert_eq!(
            create_user_api(
                &app,
                &admin_cookie,
                &admin_csrf,
                name,
                "pw",
                "operator",
                true
            )
            .status,
            201
        );
    }
    let (one_cookie, one_csrf) = session_parts(&login_as(&app, "one", "pw"));
    let (two_cookie, two_csrf) = session_parts(&login_as(&app, "two", "pw"));
    let one_profile = profile_id(&create_server(&app, &one_cookie, &one_csrf, "one", None));
    let two_profile = profile_id(&create_server(&app, &two_cookie, &two_csrf, "two", None));
    assert_eq!(
        backup_request(&app, &one_cookie, &one_csrf, &one_profile, "{}").status,
        200
    );
    assert_eq!(
        backup_request(&app, &two_cookie, &two_csrf, &two_profile, "{}").status,
        200
    );

    let one_jobs = body_json(&send(
        &app,
        "GET",
        "/api/jobs",
        &[("Cookie", &one_cookie)],
        "",
    ));
    let two_jobs = body_json(&send(
        &app,
        "GET",
        "/api/jobs",
        &[("Cookie", &two_cookie)],
        "",
    ));
    let admin_jobs = body_json(&send(
        &app,
        "GET",
        "/api/jobs",
        &[("Cookie", &admin_cookie)],
        "",
    ));
    assert_eq!(array(one_jobs.get("jobs").expect("jobs")).len(), 1);
    assert_eq!(array(two_jobs.get("jobs").expect("jobs")).len(), 1);
    assert_eq!(array(admin_jobs.get("jobs").expect("jobs")).len(), 2);
    let one_id = array(one_jobs.get("jobs").unwrap())[0]
        .get("id")
        .and_then(Value::as_str)
        .expect("id");
    let two_id = array(two_jobs.get("jobs").unwrap())[0]
        .get("id")
        .and_then(Value::as_str)
        .expect("id");
    assert_ne!(one_id, two_id);
}

#[test]
fn backup_and_jobs_never_expose_the_password() {
    let app = fake_app(Arc::new(FakeEngine::new(b"DUMP")), BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let created = create_server_at(
        &app,
        &cookie,
        &csrf,
        "Secret",
        5432,
        Some("job-secret-password"),
        true,
    );
    let id = profile_id(&created);
    let response = backup_request(&app, &cookie, &csrf, &id, "{}");
    assert_eq!(response.status, 200);
    let dump = streamed_body(&response);
    assert!(!String::from_utf8_lossy(&dump).contains("job-secret-password"));
    let jobs = send(&app, "GET", "/api/jobs", &[("Cookie", &cookie)], "");
    let text = String::from_utf8_lossy(&jobs.body);
    assert!(!text.contains("job-secret-password"), "{text}");
    assert!(!text.contains("password"), "{text}");
}

#[test]
fn backup_requires_csrf() {
    let app = fake_app(Arc::new(FakeEngine::new(b"DUMP")), BackupLimits::default());
    let (cookie, _csrf) = login(&app);
    let id = profile_id(&create_server(&app, &cookie, &_csrf, "Owned", None));
    let response = send(
        &app,
        "POST",
        &format!("/api/servers/{id}/backup"),
        &[("Content-Type", "application/json"), ("Cookie", &cookie)],
        "{}",
    );
    assert_eq!(response.status, 403);
}

#[test]
fn restore_unknown_profile_is_404() {
    let app = fake_app(Arc::new(FakeEngine::new(b"x")), BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let response = restore_request(&app, &cookie, &csrf, "999", b"SELECT 1;", false);
    assert_eq!(response.status, 404);
}

#[test]
fn cancel_unknown_job_is_404() {
    let app = fake_app(Arc::new(FakeEngine::new(b"x")), BackupLimits::default());
    let (cookie, csrf) = login(&app);
    let response = send(
        &app,
        "POST",
        "/api/jobs/nope/cancel",
        &[("Cookie", &cookie), ("X-CSRF-Token", &csrf)],
        "",
    );
    assert_eq!(response.status, 404);
}

#[test]
fn single_transaction_restore_rolls_back_on_sqlstate_error() {
    let (port, server) = spawn_pg_server(|mut stream| {
        let _ = read_startup(&mut stream);
        finish_startup(&mut stream);
        for expected in [
            "SET standard_conforming_strings = on",
            "SET check_function_bodies = false",
            "SET search_path = ''",
            "BEGIN",
            "SELECT 1;",
        ] {
            assert_eq!(read_query(&mut stream), expected);
            send_command(&mut stream, "SET");
        }
        assert_eq!(read_query(&mut stream), "SELECT * FROM missing;");
        send_server_error(&mut stream, "42P01", "relation \"missing\" does not exist");
        assert_eq!(read_query(&mut stream), "ROLLBACK");
        send_command(&mut stream, "ROLLBACK");
    });

    let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::for_tests(b"test secret"));
    let store = InMemoryProfileStore::new(Arc::clone(&cipher));
    let profile = store
        .create(NewProfile {
            name: "mock".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            user: "postgres".to_owned(),
            database: "postgres".to_owned(),
            password: None,
            read_only: false,
            owner_id: 0,
        })
        .expect("profile");
    let (path, mut file) = crate::backup::create_temp_file("restore-sql").expect("temp");
    file.write_all(b"SELECT 1;\nSELECT * FROM missing;\n")
        .expect("write");
    drop(file);

    let engine = RustyDumpEngine::new(cipher, Duration::from_secs(5));
    let error = engine
        .restore(
            &profile,
            &path,
            ArchiveFormat::Plain,
            &RestoreSettings {
                single_transaction: true,
            },
            &|_, _| {},
            &CancelFlag::new(),
        )
        .expect_err("restore fails");
    let _ = std::fs::remove_file(&path);
    assert_eq!(error.code(), Some("42P01"));
    server.join().expect("server thread");
}

// ---------------------------------------------------------------------------
// Optional integration test against a reference PostgreSQL server
// ---------------------------------------------------------------------------

fn parse_reference_dsn(dsn: &str) -> Option<(String, u16, String, String, Option<String>)> {
    let dsn = dsn.trim();
    if let Some(rest) = dsn
        .strip_prefix("postgres://")
        .or_else(|| dsn.strip_prefix("postgresql://"))
    {
        let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "5432"));
        let database = tail
            .split('?')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("postgres");
        Some((
            host.to_owned(),
            port.parse().ok()?,
            if user.is_empty() {
                "postgres".to_owned()
            } else {
                user.to_owned()
            },
            database.to_owned(),
            (!password.is_empty()).then(|| password.to_owned()),
        ))
    } else {
        let (host, port) = dsn.rsplit_once(':').unwrap_or((dsn, "5432"));
        Some((
            host.to_owned(),
            port.parse().ok()?,
            "postgres".to_owned(),
            "postgres".to_owned(),
            None,
        ))
    }
}

#[test]
#[ignore = "requires RUSTY_REF_DSN pointing at a PostgreSQL reference server"]
fn queries_a_reference_postgres() {
    let Ok(dsn) = std::env::var("RUSTY_REF_DSN") else {
        return;
    };
    let (host, port, user, database, password) =
        parse_reference_dsn(&dsn).expect("RUSTY_REF_DSN must be a valid DSN");
    let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::for_tests(b"test secret"));
    let store = InMemoryProfileStore::new(Arc::clone(&cipher));
    let profile = store
        .create(NewProfile {
            name: "reference".to_owned(),
            host,
            port,
            user,
            database,
            password,
            read_only: true,
            owner_id: 0,
        })
        .expect("profile");
    let connector = PgConnector::new(cipher, ConnectorConfig::default());
    let result = connector
        .execute(
            &profile,
            "SELECT 1 AS one, NULL::text AS nothing",
            &CancelFlag::new(),
        )
        .expect("query");
    assert_eq!(result.columns[0].name, "one");
    assert_eq!(result.columns[0].type_oid, 23);
    assert_eq!(result.rows[0][0].as_deref(), Some("1"));
    assert_eq!(result.rows[0][1], None);
    assert!(result.command.starts_with("SELECT"));
}
