//! The application: route table, handlers, middleware stack and server loop.

use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth::{PasswordVerifier, Pbkdf2Verifier, constant_time_eq};
use crate::cancel::QueryRegistry;
use crate::cipher::AeadCipher;
use crate::connector::{ConnectorConfig, DatabaseConnector, PgConnector};
use crate::error::{Error, Result};
use crate::http::{Method, Request, Response, read_request};
use crate::json::Value;
use crate::middleware::{Csrf, Middleware, RequestId, SecurityHeaders, SessionMiddleware};
use crate::profile_file::FileProfileStore;
use crate::profiles::{
    ConnectionProfile, InMemoryProfileStore, NewProfile, ProfileStore, SecretCipher,
};
use crate::ratelimit::{LoginAuditLog, LoginRateLimiter};
use crate::router::Router;
use crate::session::{Session, SessionStore};
use crate::ui::UiAssets;

/// Login credentials checked by `POST /api/session`.
#[derive(Clone)]
pub struct Credentials {
    /// Expected user name.
    pub username: String,
    /// Encoded password hash (`pbkdf2_sha256$...`).
    pub password_hash: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password_hash", &"<redacted>")
            .finish()
    }
}

impl Credentials {
    /// Creates credentials from a user name and an encoded password hash.
    pub fn new(username: impl Into<String>, password_hash: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password_hash: password_hash.into(),
        }
    }
}

/// Shared services used by handlers and middleware.
pub struct AppServices {
    /// Session storage.
    pub sessions: Arc<SessionStore>,
    /// Connection profile storage.
    pub profiles: Arc<dyn ProfileStore>,
    /// Database connector.
    pub connector: Arc<dyn DatabaseConnector>,
    /// Password verifier used during login.
    pub verifier: Arc<dyn PasswordVerifier>,
    /// Credentials to check, or `None` for the permissive login stub.
    pub credentials: Option<Credentials>,
    /// UI asset source (Angular build or embedded shell).
    pub ui: Arc<UiAssets>,
    /// Running queries that can be cancelled.
    pub queries: Arc<QueryRegistry>,
    /// Login attempt limiter.
    pub login_limiter: Arc<LoginRateLimiter>,
    /// Failed-login audit records.
    pub login_audit: Arc<LoginAuditLog>,
    /// Instant the process started, used for uptime reporting.
    pub started: Instant,
}

impl AppServices {
    /// Creates the default in-memory service set.
    pub fn new() -> Self {
        let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::from_env());
        let profiles: Arc<dyn ProfileStore> =
            Arc::new(InMemoryProfileStore::new(Arc::clone(&cipher)));
        Self::with_profiles(cipher, profiles)
    }

    /// Creates services backed by the file store selected by
    /// `PGADMIN_PROFILES` (or the default file).
    pub fn from_env() -> Result<Self> {
        let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::from_env());
        let profiles: Arc<dyn ProfileStore> =
            Arc::new(FileProfileStore::from_env(Arc::clone(&cipher))?);
        Ok(Self::with_profiles(cipher, profiles))
    }

    fn with_profiles(cipher: Arc<dyn SecretCipher>, profiles: Arc<dyn ProfileStore>) -> Self {
        Self {
            sessions: Arc::new(SessionStore::with_default_ttl()),
            profiles,
            connector: Arc::new(PgConnector::new(cipher, ConnectorConfig::default())),
            verifier: Arc::new(Pbkdf2Verifier::default()),
            credentials: None,
            ui: Arc::new(UiAssets::from_env()),
            queries: Arc::new(QueryRegistry::new()),
            login_limiter: Arc::new(LoginRateLimiter::default()),
            login_audit: Arc::new(LoginAuditLog::default()),
            started: Instant::now(),
        }
    }
}

impl Default for AppServices {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for AppServices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppServices")
            .field("credentials", &self.credentials)
            .field("started", &self.started)
            .finish_non_exhaustive()
    }
}

/// The HTTP application.
pub struct App {
    services: Arc<AppServices>,
    router: Router<AppServices>,
    middlewares: Vec<Box<dyn Middleware>>,
}

impl App {
    /// Builds the app with default services and the standard middleware stack.
    pub fn new() -> Self {
        Self::with_services(AppServices::new())
    }

    /// Builds the app with file-backed profile storage selected by the
    /// environment.
    pub fn from_env() -> Result<Self> {
        Ok(Self::with_services(AppServices::from_env()?))
    }

    /// Builds the app with caller-provided services.
    pub fn with_services(services: AppServices) -> Self {
        let angular = services.ui.is_directory();
        let mut router = Router::new();
        router.add(Method::Get, "/", serve_ui);
        router.add(Method::Get, "/static/:name", serve_ui);
        router.add(Method::Get, "/api/health", |_request, services| {
            health(services)
        });
        router.add(Method::Get, "/api/status", |_request, services| {
            status(services)
        });
        router.add(Method::Post, "/api/session", |request, services| {
            login(request, services)
        });
        router.add(Method::Delete, "/api/session", |request, services| {
            logout(request, services)
        });
        router.add(Method::Get, "/api/servers", |_request, services| {
            list_servers(services)
        });
        router.add(Method::Post, "/api/servers", |request, services| {
            create_server(request, services)
        });
        router.add(Method::Put, "/api/servers/:id", |request, services| {
            update_server(request, services)
        });
        router.add(Method::Delete, "/api/servers/:id", |request, services| {
            delete_server(request, services)
        });
        router.add(Method::Post, "/api/servers/:id/test", test_server);
        router.add(Method::Post, "/api/query", |request, services| {
            run_query(request, services)
        });
        router.add(Method::Post, "/api/query/cancel", |request, services| {
            cancel_query(request, services)
        });

        Self {
            services: Arc::new(services),
            router,
            middlewares: vec![
                Box::new(RequestId::new()),
                Box::new(SecurityHeaders::new(angular)),
                Box::new(SessionMiddleware),
                Box::new(Csrf),
            ],
        }
    }

    /// Shared services backing this app.
    pub fn services(&self) -> &Arc<AppServices> {
        &self.services
    }

    /// Handles one parsed request, running middleware around routing.
    pub fn handle(&self, mut request: Request) -> Response {
        let mut short_circuit = None;
        for middleware in &self.middlewares {
            match middleware.request(&mut request, &self.services) {
                Ok(Some(response)) => {
                    short_circuit = Some(response);
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    short_circuit = Some(self.error_response(error));
                    break;
                }
            }
        }

        let mut response = match short_circuit {
            Some(response) => response,
            None => match self.router.dispatch(&mut request, &self.services) {
                Ok(response) => response,
                Err(error) => {
                    if error.status() == 404
                        && matches!(request.method, Method::Get | Method::Head)
                        && !request.path.starts_with("/api")
                        && let Some(asset) = self.services.ui.serve(&request.path)
                    {
                        Response::text(200, asset.content_type, asset.body)
                    } else {
                        self.error_response(error)
                    }
                }
            },
        };

        for middleware in self.middlewares.iter().rev() {
            middleware.response(&request, &mut response);
        }
        response
    }

    /// Handles one raw HTTP request. Returns `None` for an empty input.
    pub fn handle_bytes(&self, raw: &[u8]) -> Option<Response> {
        let mut cursor = std::io::Cursor::new(raw);
        match read_request(&mut cursor) {
            Ok(Some(request)) => Some(self.handle(request)),
            Ok(None) => None,
            Err(error) => Some(self.error_response(error)),
        }
    }

    /// Builds a JSON error response and applies the security headers.
    pub fn error_response(&self, error: Error) -> Response {
        let mut fields = vec![
            ("error".to_owned(), Value::from(error.message())),
            ("status".to_owned(), Value::from(u64::from(error.status()))),
        ];
        if let Some(code) = error.code() {
            fields.push(("sqlstate".to_owned(), Value::from(code)));
        }
        let mut response = Response::json(error.status(), &Value::object(fields));
        for (name, value) in error.headers() {
            response.set_header(name.clone(), value.clone());
        }
        for (name, value) in crate::middleware::security_headers(self.services.ui.is_directory()) {
            if !response.has_header(name) {
                response.set_header(name, value);
            }
        }
        response
    }

    /// Serves connections until the listener errors.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        for stream in listener.incoming() {
            let stream = stream?;
            let app = Arc::clone(self);
            std::thread::spawn(move || {
                let _ = app.handle_connection(stream);
            });
        }
        Ok(())
    }

    /// Serves requests on one connection, honouring keep-alive.
    pub fn handle_connection(&self, stream: TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let _ = stream.set_nodelay(true);
        let mut reader = std::io::BufReader::new(stream);
        loop {
            match read_request(&mut reader) {
                Ok(None) => break,
                Ok(Some(request)) => {
                    let keep_alive = request.keep_alive();
                    let head = request.method == Method::Head;
                    let response = self.handle(request);
                    response.write_to(reader.get_mut(), head, keep_alive)?;
                    if !keep_alive {
                        break;
                    }
                }
                Err(error) => {
                    let response = self.error_response(error);
                    response.write_to(reader.get_mut(), false, false)?;
                    break;
                }
            }
        }
        Ok(())
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("App")
            .field("routes", &self.router.len())
            .field("middlewares", &self.middlewares.len())
            .finish_non_exhaustive()
    }
}

fn health(services: &AppServices) -> Result<Response> {
    let value = Value::object([
        ("status", Value::from("ok")),
        ("version", Value::from(env!("CARGO_PKG_VERSION"))),
        (
            "uptime_seconds",
            Value::from(services.started.elapsed().as_secs()),
        ),
    ]);
    Ok(Response::json(200, &value))
}

fn status(services: &AppServices) -> Result<Response> {
    let servers = services.profiles.list().len();
    let value = Value::object([
        ("status", Value::from("ok")),
        ("version", Value::from(env!("CARGO_PKG_VERSION"))),
        (
            "uptime_seconds",
            Value::from(services.started.elapsed().as_secs()),
        ),
        ("servers", Value::from(servers)),
        ("database_connected", Value::from(false)),
    ]);
    Ok(Response::json(200, &value))
}

fn login(request: &Request, services: &AppServices) -> Result<Response> {
    let body = parse_json_body(request)?;
    let username = body.get("username").and_then(Value::as_str).unwrap_or("");
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if username.is_empty() || password.is_empty() {
        return Err(Error::bad_request("username and password are required"));
    }
    let ip = client_ip(request);
    services.login_limiter.check(&ip, username)?;

    if let Some(credentials) = &services.credentials {
        let user_matches = constant_time_eq(username.as_bytes(), credentials.username.as_bytes());
        let password_matches = services
            .verifier
            .verify(password, &credentials.password_hash);
        if !(user_matches && password_matches) {
            services
                .login_audit
                .record(&ip, username, "invalid credentials");
            return Err(Error::unauthorized("invalid credentials"));
        }
    }
    services.login_limiter.record_success(&ip, username);

    let session = services.sessions.create(username);
    let cookie = session.cookie_header(services.sessions.cookie_ttl());
    let value = Value::object([
        ("authenticated", Value::from(true)),
        ("csrf_token", Value::from(session.csrf.as_str())),
        ("expires_in", Value::from(session.remaining().as_secs())),
    ]);
    Ok(Response::json(200, &value).header("Set-Cookie", cookie))
}

fn client_ip(request: &Request) -> String {
    request
        .peer_addr
        .map(|address| address.ip().to_string())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn logout(request: &Request, services: &AppServices) -> Result<Response> {
    if let Some(session) = &request.session {
        services.sessions.remove(&session.token);
    }
    Ok(Response::empty(204).header("Set-Cookie", Session::clear_cookie_header()))
}

fn list_servers(services: &AppServices) -> Result<Response> {
    let servers = Value::array(
        services
            .profiles
            .list()
            .iter()
            .map(ConnectionProfile::to_json),
    );
    Ok(Response::json(200, &Value::object([("servers", servers)])))
}

fn create_server(request: &Request, services: &AppServices) -> Result<Response> {
    let body = parse_json_body(request)?;
    let profile = profile_from_body(&body)?;
    let stored = services.profiles.create(profile)?;
    Ok(Response::json(201, &stored.to_json()))
}

fn update_server(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    let body = parse_json_body(request)?;
    let profile = profile_from_body(&body)?;
    let stored = services.profiles.update(id, profile)?;
    Ok(Response::json(200, &stored.to_json()))
}

fn delete_server(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    if services.profiles.delete(id)? {
        Ok(Response::empty(204))
    } else {
        Err(Error::not_found("server profile not found"))
    }
}

fn test_server(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    let profile = services
        .profiles
        .get(id)
        .ok_or_else(|| Error::not_found("server profile not found"))?;
    match services.connector.test_connection(&profile) {
        Ok(version) => Ok(Response::json(
            200,
            &Value::object([
                ("ok", Value::from(true)),
                ("server_version", Value::from(version)),
            ]),
        )),
        Err(error) => {
            let mut fields = vec![
                ("ok".to_owned(), Value::from(false)),
                ("error".to_owned(), Value::from(error.message())),
            ];
            if let Some(code) = error.code() {
                fields.push(("sqlstate".to_owned(), Value::from(code)));
            }
            Ok(Response::json(error.status(), &Value::object(fields)))
        }
    }
}

fn run_query(request: &Request, services: &AppServices) -> Result<Response> {
    let body = parse_json_body(request)?;
    let profile_id = body
        .get("profile_id")
        .and_then(profile_id)
        .ok_or_else(|| Error::bad_request("profile_id is required"))?;
    let sql = body
        .get("sql")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::bad_request("sql is required"))?;
    if sql.trim().is_empty() {
        return Err(Error::bad_request("sql must not be empty"));
    }
    let profile = services
        .profiles
        .get(profile_id)
        .ok_or_else(|| Error::not_found("server profile not found"))?;
    let user = request
        .session
        .as_ref()
        .map(|session| session.user.clone())
        .unwrap_or_default();
    let cancel = services.queries.register(&request.request_id, &user);
    let outcome = services.connector.execute(&profile, sql, &cancel);
    services.queries.finish(&request.request_id, &user);
    let result = outcome?;
    Ok(Response::json(200, &result.to_json()))
}

fn cancel_query(request: &Request, services: &AppServices) -> Result<Response> {
    let body = parse_json_body(request)?;
    let request_id = body
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::bad_request("request_id is required"))?;
    let user = request
        .session
        .as_ref()
        .map(|session| session.user.as_str())
        .unwrap_or("");
    if services.queries.cancel(request_id, user) {
        Ok(Response::json(
            200,
            &Value::object([("cancelled", Value::from(true))]),
        ))
    } else {
        Err(Error::not_found("query not found"))
    }
}

fn profile_from_body(body: &Value) -> Result<NewProfile> {
    let port = match body.get("port").and_then(Value::as_u64) {
        Some(port) if (1..=65535).contains(&port) => port as u16,
        Some(_) => return Err(Error::bad_request("port must be between 1 and 65535")),
        None => 5432,
    };
    Ok(NewProfile {
        name: required_str(body, "name")?.to_owned(),
        host: required_str(body, "host")?.to_owned(),
        port,
        user: required_str(body, "user")?.to_owned(),
        database: required_str(body, "database")?.to_owned(),
        password: body
            .get("password")
            .and_then(Value::as_str)
            .map(str::to_owned),
        read_only: body
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    })
}

fn param_id(request: &Request) -> Result<u64> {
    request
        .params
        .get("id")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| Error::bad_request("invalid profile id"))
}

fn profile_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn serve_ui(request: &Request, services: &AppServices) -> Result<Response> {
    let asset = services
        .ui
        .serve(&request.path)
        .ok_or_else(|| Error::not_found("asset not found"))?;
    Ok(Response::text(200, asset.content_type, asset.body))
}

fn parse_json_body(request: &Request) -> Result<Value> {
    match request.content_type() {
        Some(content_type)
            if content_type
                .to_ascii_lowercase()
                .starts_with("application/json") => {}
        Some(_) => return Err(Error::new(415, "expected application/json")),
        None if !request.body.is_empty() => {
            return Err(Error::new(415, "expected application/json"));
        }
        None => {}
    }
    let text = std::str::from_utf8(&request.body)
        .map_err(|_| Error::bad_request("request body is not valid UTF-8"))?;
    if text.is_empty() {
        return Err(Error::bad_request("request body is required"));
    }
    crate::json::parse(text).map_err(|error| Error::bad_request(format!("invalid JSON: {error}")))
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| Error::bad_request(format!("{key} is required")))
}
