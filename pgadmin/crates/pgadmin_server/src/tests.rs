//! Behavioural tests for the HTTP shell, JSON codec, router, middleware and
//! session handling.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rusty_pgwire as pgwire;

use crate::app::{App, AppServices, Credentials};
use crate::auth::Pbkdf2Verifier;
use crate::cancel::CancelFlag;
use crate::cipher::AeadCipher;
use crate::connector::{ConnectorConfig, DatabaseConnector, PgConnector};
use crate::http::{Headers, Method, Query, Request, Response, Version, read_request};
use crate::json::{self, Value};
use crate::profiles::{InMemoryProfileStore, NewProfile, ProfileStore, SecretCipher};
use crate::ratelimit::LoginRateLimiter;
use crate::router::Router;
use crate::ui::UiAssets;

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
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("\r\n");
    raw.push_str(body);
    app.handle_bytes(raw.as_bytes())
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
    let response = send(
        app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"secret"}"#,
    );
    assert_eq!(response.status, 200, "login should succeed");
    let cookie = header(&response, "Set-Cookie")
        .expect("session cookie")
        .split(';')
        .next()
        .expect("cookie pair")
        .to_owned();
    let csrf = body_json(&response)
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
        pgwire::StartupRequest::Startup { parameters } => parameters,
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
fn login_with_configured_credentials_checks_the_hash() {
    use crate::app::Credentials;
    use crate::auth::{PasswordVerifier, Pbkdf2Verifier};

    let verifier = Pbkdf2Verifier::new(1_000);
    let hash = verifier.hash("s3cret", b"salty-salt");
    let mut services = AppServices::new();
    services.verifier = Arc::new(verifier.clone());
    services.credentials = Some(Credentials::new("admin", hash));
    let app = App::with_services(services);

    let good = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"s3cret"}"#,
    );
    assert_eq!(good.status, 200);
    let bad = send(
        &app,
        "POST",
        "/api/session",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"wrong"}"#,
    );
    assert_eq!(bad.status, 401);

    // The verifier is still exercised directly for the constant-time compare.
    let encoded = verifier.hash("pw", b"salt");
    assert!(PasswordVerifier::verify(&verifier, "pw", &encoded));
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
    let verifier = Pbkdf2Verifier::new(100);
    services.credentials = Some(Credentials::new("admin", verifier.hash("right", b"salt")));
    services.verifier = Arc::new(verifier);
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
