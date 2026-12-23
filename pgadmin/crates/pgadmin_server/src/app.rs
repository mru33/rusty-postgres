//! The application: route table, handlers, middleware stack and server loop.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusty_tls::TlsAcceptor;

use crate::audit::AuditLog;
use crate::authorization::Authorization;
use crate::backup::{
    ArchiveFormat, BackupLimits, BackupService, DumpRequest, RestoreSettings, RustyDumpEngine,
    create_temp_file, detect_format,
};
use crate::cancel::QueryRegistry;
use crate::cipher::AeadCipher;
use crate::connector::{ConnectorConfig, DatabaseConnector, PgConnector};
use crate::error::{Error, Result};
use crate::http::{
    MAX_UPLOAD_BODY, Method, Request, Response, read_request, read_request_with_limit,
};
use crate::jobs::{JobKind, JobManager};
use crate::json::Value;
use crate::logging::RequestLog;
use crate::metrics::Metrics;
use crate::middleware::{Csrf, Middleware, RequestId, SecurityHeaders, SessionMiddleware};
use crate::profile_file::FileProfileStore;
use crate::profiles::{
    ConnectionProfile, InMemoryProfileStore, NewProfile, ProfileStore, SecretCipher,
};
use crate::ratelimit::{LoginAuditLog, LoginRateLimiter};
use crate::router::Router;
use crate::session::{Session, SessionStore};
use crate::tls::TlsSettings;
use crate::ui::UiAssets;
use crate::users::{
    ADMIN_PASSWORD_ENV, ADMIN_USER_ENV, Argon2Config, Argon2Hasher, NewUser, Role, User, UserStore,
};

/// Shared services used by handlers and middleware.
pub struct AppServices {
    /// Session storage.
    pub sessions: Arc<SessionStore>,
    /// Connection profile storage.
    pub profiles: Arc<dyn ProfileStore>,
    /// Database connector.
    pub connector: Arc<dyn DatabaseConnector>,
    /// User accounts and Argon2id hashing.
    pub users: Arc<UserStore>,
    /// General audit trail.
    pub audit: Arc<AuditLog>,
    /// UI asset source (Angular build or embedded shell).
    pub ui: Arc<UiAssets>,
    /// Running queries that can be cancelled.
    pub queries: Arc<QueryRegistry>,
    /// Background backup and restore jobs.
    pub jobs: Arc<JobManager>,
    /// Backup and restore engine.
    pub backup: Arc<BackupService>,
    /// Login attempt limiter.
    pub login_limiter: Arc<LoginRateLimiter>,
    /// Failed-login audit records.
    pub login_audit: Arc<LoginAuditLog>,
    /// Process-wide metrics registry.
    pub metrics: Arc<Metrics>,
    /// Structured per-request log.
    pub request_log: Arc<RequestLog>,
    /// HTTPS listener settings.
    pub tls: TlsSettings,
    /// Instant the process started, used for uptime reporting.
    pub started: Instant,
}

impl AppServices {
    /// Creates the default in-memory service set with a development
    /// administrator (`admin` / `secret` unless the environment overrides it).
    pub fn new() -> Self {
        let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::from_env());
        let profiles: Arc<dyn ProfileStore> =
            Arc::new(InMemoryProfileStore::new(Arc::clone(&cipher)));
        let users = Arc::new(UserStore::in_memory(Argon2Hasher::new(hasher_config())));
        let name = if cfg!(test) {
            "admin".to_owned()
        } else {
            std::env::var(ADMIN_USER_ENV).unwrap_or_else(|_| "admin".to_owned())
        };
        let password = if cfg!(test) {
            "secret".to_owned()
        } else {
            std::env::var(ADMIN_PASSWORD_ENV).unwrap_or_else(|_| "secret".to_owned())
        };
        users
            .bootstrap_admin(&name, &password)
            .expect("bootstrap administrator");
        Self::assemble(cipher, profiles, users)
    }

    /// Creates services backed by the file stores selected by
    /// `PGADMIN_PROFILES` and `PGADMIN_USERS`, TLS settings from the
    /// environment, and an administrator bootstrapped from
    /// `PGADMIN_ADMIN_USER`/`PGADMIN_ADMIN_PASSWORD` when the user store is
    /// empty.
    pub fn from_env() -> Result<Self> {
        let cipher: Arc<dyn SecretCipher> = Arc::new(AeadCipher::from_env());
        let profiles: Arc<dyn ProfileStore> =
            Arc::new(FileProfileStore::from_env(Arc::clone(&cipher))?);
        let users = Arc::new(UserStore::from_env(Argon2Hasher::new(hasher_config()))?);
        let mut services = Self::assemble(cipher, profiles, users);
        services.tls = TlsSettings::from_env();
        Ok(services)
    }

    fn assemble(
        cipher: Arc<dyn SecretCipher>,
        profiles: Arc<dyn ProfileStore>,
        users: Arc<UserStore>,
    ) -> Self {
        let metrics = crate::metrics::global_arc();
        let limits = BackupLimits::default();
        let backup = Arc::new(BackupService::new(
            Arc::new(RustyDumpEngine::new(
                Arc::clone(&cipher),
                Duration::from_secs(5),
            )),
            limits,
        ));
        let jobs = Arc::new(JobManager::new(limits.jobs_per_user));
        Self {
            sessions: Arc::new(SessionStore::with_default_ttl()),
            profiles,
            connector: Arc::new(PgConnector::new_with_metrics(
                cipher,
                ConnectorConfig::default(),
                Arc::clone(&metrics),
            )),
            users,
            audit: Arc::new(AuditLog::default()),
            ui: Arc::new(UiAssets::from_env()),
            queries: Arc::new(QueryRegistry::new()),
            jobs,
            backup,
            login_limiter: Arc::new(LoginRateLimiter::default()),
            login_audit: Arc::new(LoginAuditLog::default()),
            metrics,
            request_log: Arc::new(if cfg!(test) {
                RequestLog::disabled()
            } else {
                RequestLog::stderr()
            }),
            tls: TlsSettings::disabled(),
            started: Instant::now(),
        }
    }
}

fn hasher_config() -> Argon2Config {
    if cfg!(test) {
        Argon2Config::fast_for_tests()
    } else {
        Argon2Config::default()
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
            .field("users", &self.users)
            .field("tls", &self.tls)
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
        let hsts = services.tls.enabled;
        let mut router = Router::new();
        router.add(Method::Get, "/", serve_ui);
        router.add(Method::Get, "/static/:name", serve_ui);
        router.add(Method::Get, "/api/health", |_request, services| {
            health(services)
        });
        router.add(Method::Get, "/api/ready", ready);
        router.add(Method::Get, "/api/status", |_request, services| {
            status(services)
        });
        router.add(Method::Get, "/metrics", metrics_endpoint);
        router.add(Method::Post, "/api/session", |request, services| {
            login(request, services)
        });
        router.add(Method::Delete, "/api/session", |request, services| {
            logout(request, services)
        });
        router.add(Method::Get, "/api/servers", |request, services| {
            list_servers(request, services)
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
        router.add(Method::Post, "/api/servers/:id/backup", backup_server);
        router.add(Method::Post, "/api/servers/:id/restore", restore_server);
        router.add(
            Method::Post,
            "/api/servers/:id/restore/preview",
            preview_restore,
        );
        router.add(Method::Get, "/api/jobs", list_jobs);
        router.add(Method::Get, "/api/jobs/:id", get_job);
        router.add(Method::Post, "/api/jobs/:id/cancel", cancel_job);
        router.add(Method::Get, "/api/users", |_request, services| {
            list_users(services)
        });
        router.add(Method::Post, "/api/users", |request, services| {
            create_user(request, services)
        });
        router.add(Method::Put, "/api/users/:id", |request, services| {
            update_user(request, services)
        });
        router.add(Method::Delete, "/api/users/:id", |request, services| {
            delete_user(request, services)
        });
        router.add(Method::Post, "/api/users/:id/password", change_password);
        router.add(Method::Post, "/api/users/:id/role", change_role);
        router.add(Method::Post, "/api/users/:id/enabled", set_user_enabled);
        router.add(Method::Get, "/api/audit", audit_entries);

        Self {
            services: Arc::new(services),
            router,
            middlewares: vec![
                Box::new(RequestId::new()),
                Box::new(SecurityHeaders::new(angular).with_hsts(hsts)),
                Box::new(SessionMiddleware),
                Box::new(Authorization),
                Box::new(Csrf),
            ],
        }
    }

    /// Shared services backing this app.
    pub fn services(&self) -> &Arc<AppServices> {
        &self.services
    }

    /// Handles one parsed request, running middleware around routing.
    ///
    /// Handler panics are isolated with [`std::panic::catch_unwind`] and
    /// turned into a sanitized `500`; this requires the `panic = "unwind"`
    /// setting.
    pub fn handle(&self, mut request: Request) -> Response {
        let started = Instant::now();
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
            None => {
                let dispatched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.router.dispatch(&mut request, &self.services)
                }));
                match dispatched {
                    Ok(Ok(response)) => response,
                    Ok(Err(error)) => {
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
                    Err(_) => self.error_response(Error::internal("internal server error")),
                }
            }
        };

        for middleware in self.middlewares.iter().rev() {
            middleware.response(&request, &mut response);
        }
        let duration = started.elapsed();
        self.services
            .metrics
            .record_request(request.method, response.status, duration);
        self.services
            .request_log
            .record(&request, response.status, duration);
        response
    }

    /// Registers an extra route in tests.
    #[cfg(test)]
    pub(crate) fn add_route_for_test<F>(&mut self, method: Method, pattern: &str, handler: F)
    where
        F: Fn(&Request, &AppServices) -> Result<Response> + Send + Sync + 'static,
    {
        self.router.add(method, pattern, handler);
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
        if self.services.tls.enabled && !response.has_header("Strict-Transport-Security") {
            response.set_header("Strict-Transport-Security", crate::middleware::HSTS);
        }
        response
    }

    /// Serves connections until the listener errors.
    ///
    /// Uses HTTPS when [`AppServices::tls`] is enabled, otherwise plain HTTP.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        if self.services.tls.enabled {
            self.serve_tls(listener)
        } else {
            self.serve_plain(listener)
        }
    }

    fn serve_plain(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        for stream in listener.incoming() {
            let stream = stream?;
            let app = Arc::clone(self);
            std::thread::spawn(move || {
                let _ = app.handle_connection(stream);
            });
        }
        Ok(())
    }

    fn serve_tls(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        let identity = self
            .services
            .tls
            .identity()
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("TLS is enabled without an identity"))?;
        for stream in listener.incoming() {
            let stream = stream?;
            let app = Arc::clone(self);
            let identity = identity.clone();
            std::thread::spawn(move || {
                let peer = stream.peer_addr().ok();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                let _ = stream.set_nodelay(true);
                if let Ok(tls) = TlsAcceptor::accept(stream, &identity) {
                    let _ = app.handle_stream(tls, peer);
                }
            });
        }
        Ok(())
    }

    /// Serves requests on one plain TCP connection, honouring keep-alive.
    pub fn handle_connection(&self, stream: TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let _ = stream.set_nodelay(true);
        let peer = stream.peer_addr().ok();
        self.handle_stream(stream, peer)
    }

    /// Serves requests on any readable/writable stream.
    pub(crate) fn handle_stream<S: Read + Write>(
        &self,
        stream: S,
        peer_addr: Option<SocketAddr>,
    ) -> io::Result<()> {
        let mut reader = std::io::BufReader::new(stream);
        loop {
            match read_request_with_limit(&mut reader, MAX_UPLOAD_BODY) {
                Ok(None) => break,
                Ok(Some(mut request)) => {
                    request.peer_addr = peer_addr;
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

fn ready(request: &Request, services: &AppServices) -> Result<Response> {
    let profiles = services.profiles.list();
    let mut database = "not_checked";
    let mut server_version = Value::Null;
    if let Some(raw_id) = request.query.get("profile_id") {
        let id: u64 = raw_id
            .parse()
            .map_err(|_| Error::bad_request("invalid profile_id"))?;
        let profile = services
            .profiles
            .get(id)
            .ok_or_else(|| Error::not_found("server profile not found"))?;
        match services.connector.test_connection(&profile) {
            Ok(version) => {
                database = "ok";
                server_version = Value::from(version);
            }
            Err(error) => {
                let mut fields = vec![
                    ("ready".to_owned(), Value::from(false)),
                    ("error".to_owned(), Value::from(error.message())),
                ];
                if let Some(code) = error.code() {
                    fields.push(("sqlstate".to_owned(), Value::from(code)));
                }
                return Ok(Response::json(503, &Value::object(fields)));
            }
        }
    }
    Ok(Response::json(
        200,
        &Value::object([
            ("ready", Value::from(true)),
            ("profiles", Value::from(profiles.len())),
            ("database", Value::from(database)),
            ("server_version", server_version),
        ]),
    ))
}

fn metrics_endpoint(request: &Request, services: &AppServices) -> Result<Response> {
    if request.session.is_none() {
        return Err(Error::unauthorized("authentication required"));
    }
    Ok(Response::text(
        200,
        "text/plain; version=0.0.4; charset=utf-8",
        services.metrics.render_prometheus(),
    ))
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
    if let Err(limit) = services.login_limiter.check_login(&ip, username) {
        services.metrics.record_login_failure();
        return Err(limit);
    }

    let found = services.users.find_by_name(username);
    let actor = found
        .as_ref()
        .map(|user| (user.id(), user.name().to_owned()));
    // Unknown users verify against a dummy hash so the failure path costs the
    // same as a real account.
    let encoded = found
        .as_ref()
        .map(|user| user.password_hash().to_owned())
        .unwrap_or_else(|| services.users.dummy_hash().to_owned());
    let password_matches = services.users.verify_password(password, &encoded);
    let disabled = found.as_ref().is_some_and(|user| !user.enabled());
    let Some(user) = found.filter(|user| user.enabled() && password_matches) else {
        let reason = if disabled {
            "disabled account"
        } else {
            "invalid credentials"
        };
        services.login_audit.record(&ip, username, reason);
        services.metrics.record_login_failure();
        services.audit.record(
            actor.as_ref().map(|(id, _)| *id),
            actor.as_ref().map(|(_, name)| name.as_str()),
            "login",
            Some(username),
            "failure",
            Some(reason),
        );
        return Err(Error::unauthorized("invalid credentials"));
    };

    if services.users.needs_rehash(&encoded)
        && let Ok(hash) = services.users.hasher().hash_password(password)
    {
        let _ = services.users.set_password_hash(user.id(), &hash, false);
    }

    services.login_limiter.record_login_success(&ip, username);
    let generation = services.users.session_generation(user.id());
    let session = services
        .sessions
        .create_for(user.id(), user.name(), user.role(), generation);
    services.audit.record(
        Some(user.id()),
        Some(user.name()),
        "login",
        Some(user.name()),
        "success",
        None,
    );
    let cookie = session.cookie_header_with(services.sessions.cookie_ttl(), services.tls.enabled);
    let value = Value::object([
        ("authenticated", Value::from(true)),
        ("csrf_token", Value::from(session.csrf.as_str())),
        ("expires_in", Value::from(session.remaining().as_secs())),
        ("user", user.to_json()),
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
        services.audit.record(
            Some(session.user_id),
            Some(&session.user),
            "logout",
            Some(&session.user),
            "success",
            None,
        );
        services.sessions.remove(&session.token);
    }
    Ok(Response::empty(204).header(
        "Set-Cookie",
        Session::clear_cookie_header_with(services.tls.enabled),
    ))
}

fn list_servers(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let servers = Value::array(
        services
            .profiles
            .list()
            .into_iter()
            .filter(|profile| session.role == Role::Admin || profile.owner_id() == session.user_id)
            .map(|profile| profile.to_json()),
    );
    Ok(Response::json(200, &Value::object([("servers", servers)])))
}

fn create_server(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let body = parse_json_body(request)?;
    let profile = profile_from_body(&body, session.user_id)?;
    let stored = services.profiles.create(profile)?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "profile.create",
        Some(&stored.id().to_string()),
        "success",
        Some(stored.name()),
    );
    Ok(Response::json(201, &stored.to_json()))
}

fn update_server(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    let existing = accessible_profile(request, services, id)?;
    let session = require_session(request)?;
    let body = parse_json_body(request)?;
    let mut profile = profile_from_body(&body, existing.owner_id())?;
    profile.owner_id = existing.owner_id();
    let stored = services.profiles.update(id, profile)?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "profile.update",
        Some(&stored.id().to_string()),
        "success",
        Some(stored.name()),
    );
    Ok(Response::json(200, &stored.to_json()))
}

fn delete_server(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    let existing = accessible_profile(request, services, id)?;
    let session = require_session(request)?;
    if services.profiles.delete(id)? {
        services.audit.record(
            Some(session.user_id),
            Some(&session.user),
            "profile.delete",
            Some(&id.to_string()),
            "success",
            Some(existing.name()),
        );
        Ok(Response::empty(204))
    } else {
        Err(Error::not_found("server profile not found"))
    }
}

fn test_server(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    let profile = accessible_profile(request, services, id)?;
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
    let profile = accessible_profile(request, services, profile_id)?;
    let session = require_session(request)?;
    let user = session.user.clone();
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "query.submit",
        Some(&profile_id.to_string()),
        "success",
        Some(&format!(
            "request_id={}; read_only={}",
            request.request_id,
            profile.read_only()
        )),
    );
    let cancel = services.queries.register(&request.request_id, &user);
    let _registration = QueryRegistration {
        registry: services.queries.as_ref(),
        request_id: request.request_id.clone(),
        user: user.clone(),
    };
    let result = services.connector.execute(&profile, sql, &cancel)?;
    Ok(Response::json(200, &result.to_json()))
}

struct QueryRegistration<'a> {
    registry: &'a QueryRegistry,
    request_id: String,
    user: String,
}

impl Drop for QueryRegistration<'_> {
    fn drop(&mut self) {
        self.registry.finish(&self.request_id, &self.user);
    }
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

fn backup_server(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let id = param_id(request)?;
    let profile = accessible_profile(request, services, id)?;
    let body = parse_json_body(request)?;
    let dump = DumpRequest::from_json(&body)?;

    let job = services.jobs.create(JobKind::Backup, session.user_id, id)?;
    job.start();
    let (path, mut file) = create_temp_file("backup")?;
    let progress = |bytes| job.set_progress(bytes, None);
    let outcome = services
        .backup
        .dump(&profile, &dump, &mut file, &progress, job.cancel_flag());
    drop(file);
    match outcome {
        Ok(summary) => {
            job.set_progress(summary.bytes, Some(summary.bytes));
            job.succeed();
        }
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            if job.is_cancelled() {
                job.finish_cancelled();
            } else {
                job.fail(error.message(), error.code());
            }
            return Err(error);
        }
    }

    let filename = backup_filename(&profile, &job, dump.format);
    Ok(
        Response::stream(200, dump.format.content_type(), &path).header(
            "Content-Disposition",
            format!("attachment; filename=\"{filename}\""),
        ),
    )
}

fn backup_filename(
    profile: &ConnectionProfile,
    job: &crate::jobs::Job,
    format: ArchiveFormat,
) -> String {
    let name: String = profile
        .name()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .take(48)
        .collect();
    format!("backup-{name}-{}.{}", job.id(), format.extension())
}

fn preview_restore(request: &Request, services: &AppServices) -> Result<Response> {
    let id = param_id(request)?;
    let profile = accessible_profile(request, services, id)?;
    let limit = services.backup.limits().max_upload_bytes;
    if request.body.len() > limit {
        return Err(Error::new(413, "archive is larger than the upload limit"));
    }
    let format = detect_format(&request.body)
        .ok_or_else(|| Error::bad_request("unrecognized archive format"))?;
    let (path, mut file) = create_temp_file("restore-preview")?;
    if file.write_all(&request.body).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(Error::internal("could not store the uploaded archive"));
    }
    drop(file);
    let listing = services.backup.preview(&profile, &path, format);
    let _ = std::fs::remove_file(&path);
    let objects = listing?;
    let objects = Value::array(objects.iter().map(|line| Value::from(line.as_str())));
    Ok(Response::json(
        200,
        &Value::object([
            ("format", Value::from(format.as_str())),
            ("objects", objects),
        ]),
    ))
}

fn restore_server(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let id = param_id(request)?;
    let profile = accessible_profile(request, services, id)?;
    let limit = services.backup.limits().max_upload_bytes;
    if request.body.is_empty() {
        return Err(Error::bad_request("archive body is required"));
    }
    if request.body.len() > limit {
        return Err(Error::new(413, "archive is larger than the upload limit"));
    }
    let format = detect_format(&request.body)
        .ok_or_else(|| Error::bad_request("unrecognized archive format"))?;
    let settings = RestoreSettings {
        single_transaction: query_flag(request, "single_transaction"),
    };

    let (path, mut file) = create_temp_file("restore")?;
    if file.write_all(&request.body).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(Error::internal("could not store the uploaded archive"));
    }
    drop(file);

    let job = services
        .jobs
        .create(JobKind::Restore, session.user_id, id)?;
    let backup = Arc::clone(&services.backup);
    let worker_job = Arc::clone(&job);
    let worker_profile = profile.clone();
    let worker_path = path.clone();
    std::thread::spawn(move || {
        worker_job.start();
        let progress = |done, total| worker_job.set_progress(done, Some(total));
        let outcome = backup.restore(
            &worker_profile,
            &worker_path,
            format,
            &settings,
            &progress,
            worker_job.cancel_flag(),
        );
        match outcome {
            Ok(_) => worker_job.succeed(),
            Err(error) => {
                if worker_job.is_cancelled() {
                    worker_job.finish_cancelled();
                } else {
                    worker_job.fail(error.message(), error.code());
                }
            }
        }
        let _ = std::fs::remove_file(&worker_path);
    });
    Ok(Response::json(
        202,
        &Value::object([("job", job.to_json())]),
    ))
}

fn list_jobs(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let jobs = services
        .jobs
        .list(session.user_id, session.role == Role::Admin);
    let jobs = Value::array(jobs.iter().map(|job| job.to_json()));
    Ok(Response::json(200, &Value::object([("jobs", jobs)])))
}

fn get_job(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let id = request
        .params
        .get("id")
        .map(String::as_str)
        .unwrap_or_default();
    let job = services
        .jobs
        .get(id, session.user_id, session.role == Role::Admin)
        .ok_or_else(|| Error::not_found("job not found"))?;
    Ok(Response::json(200, &job.to_json()))
}

fn cancel_job(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let id = request
        .params
        .get("id")
        .map(String::as_str)
        .unwrap_or_default();
    let job = services
        .jobs
        .cancel(id, session.user_id, session.role == Role::Admin)
        .ok_or_else(|| Error::not_found("job not found"))?;
    Ok(Response::json(200, &job.to_json()))
}

fn query_flag(request: &Request, name: &str) -> bool {
    request
        .query
        .get(name)
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn profile_from_body(body: &Value, owner_id: u64) -> Result<NewProfile> {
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
        owner_id,
    })
}

fn require_session(request: &Request) -> Result<&Session> {
    request
        .session
        .as_ref()
        .ok_or_else(|| Error::unauthorized("authentication required"))
}

fn accessible_profile(
    request: &Request,
    services: &AppServices,
    id: u64,
) -> Result<ConnectionProfile> {
    let session = require_session(request)?;
    let profile = services
        .profiles
        .get(id)
        .ok_or_else(|| Error::not_found("server profile not found"))?;
    if session.role == Role::Admin || profile.owner_id() == session.user_id {
        Ok(profile)
    } else {
        Err(Error::forbidden("you do not have access to this profile"))
    }
}

fn param_id(request: &Request) -> Result<u64> {
    id_param(request, "profile")
}

fn id_param(request: &Request, label: &str) -> Result<u64> {
    request
        .params
        .get("id")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| Error::bad_request(format!("invalid {label} id")))
}

fn list_users(services: &AppServices) -> Result<Response> {
    let users = Value::array(services.users.list().iter().map(User::to_json));
    Ok(Response::json(200, &Value::object([("users", users)])))
}

fn create_user(request: &Request, services: &AppServices) -> Result<Response> {
    let session = require_session(request)?;
    let body = parse_json_body(request)?;
    let name = required_str(&body, "name")?;
    let password = required_str(&body, "password")?;
    let role = match body.get("role").and_then(Value::as_str) {
        Some(text) => Role::parse(text)
            .ok_or_else(|| Error::bad_request("role must be admin, operator or viewer"))?,
        None => Role::Viewer,
    };
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let user = services.users.create(NewUser {
        name: name.to_owned(),
        password: password.to_owned(),
        role,
        enabled,
    })?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "user.create",
        Some(user.name()),
        "success",
        Some(role.as_str()),
    );
    Ok(Response::json(201, &user.to_json()))
}

fn update_user(request: &Request, services: &AppServices) -> Result<Response> {
    let id = id_param(request, "user")?;
    let session = require_session(request)?;
    let body = parse_json_body(request)?;
    let name = required_str(&body, "name")?;
    let user = services.users.rename(id, name)?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "user.rename",
        Some(user.name()),
        "success",
        None,
    );
    Ok(Response::json(200, &user.to_json()))
}

fn delete_user(request: &Request, services: &AppServices) -> Result<Response> {
    let id = id_param(request, "user")?;
    let session = require_session(request)?;
    if id == session.user_id {
        return Err(Error::bad_request("you cannot delete your own account"));
    }
    let target = services
        .users
        .get(id)
        .ok_or_else(|| Error::not_found("user not found"))?;
    if target.enabled() && target.role() == Role::Admin && services.users.enabled_admin_count() <= 1
    {
        return Err(Error::new(409, "cannot remove the last administrator"));
    }
    if !services.users.delete(id)? {
        return Err(Error::not_found("user not found"));
    }
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "user.delete",
        Some(target.name()),
        "success",
        None,
    );
    Ok(Response::empty(204))
}

fn change_password(request: &Request, services: &AppServices) -> Result<Response> {
    let id = id_param(request, "user")?;
    let session = require_session(request)?;
    if session.role != Role::Admin && id != session.user_id {
        return Err(Error::forbidden("you may only change your own password"));
    }
    let body = parse_json_body(request)?;
    let password = required_str(&body, "password")?;
    let user = services.users.set_password(id, password)?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "user.password",
        Some(user.name()),
        "success",
        None,
    );
    Ok(Response::empty(204))
}

fn change_role(request: &Request, services: &AppServices) -> Result<Response> {
    let id = id_param(request, "user")?;
    let session = require_session(request)?;
    let body = parse_json_body(request)?;
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .and_then(Role::parse)
        .ok_or_else(|| Error::bad_request("role must be admin, operator or viewer"))?;
    let target = services
        .users
        .get(id)
        .ok_or_else(|| Error::not_found("user not found"))?;
    if target.enabled()
        && target.role() == Role::Admin
        && role != Role::Admin
        && services.users.enabled_admin_count() <= 1
    {
        return Err(Error::new(409, "cannot demote the last administrator"));
    }
    let user = services.users.set_role(id, role)?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "user.role",
        Some(user.name()),
        "success",
        Some(role.as_str()),
    );
    Ok(Response::json(200, &user.to_json()))
}

fn set_user_enabled(request: &Request, services: &AppServices) -> Result<Response> {
    let id = id_param(request, "user")?;
    let session = require_session(request)?;
    let body = parse_json_body(request)?;
    let enabled = body
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| Error::bad_request("enabled must be a boolean"))?;
    let target = services
        .users
        .get(id)
        .ok_or_else(|| Error::not_found("user not found"))?;
    if !enabled
        && target.enabled()
        && target.role() == Role::Admin
        && services.users.enabled_admin_count() <= 1
    {
        return Err(Error::new(409, "cannot disable the last administrator"));
    }
    let user = services.users.set_enabled(id, enabled)?;
    services.audit.record(
        Some(session.user_id),
        Some(&session.user),
        "user.enabled",
        Some(user.name()),
        "success",
        Some(if enabled { "enabled" } else { "disabled" }),
    );
    Ok(Response::json(200, &user.to_json()))
}

fn audit_entries(request: &Request, services: &AppServices) -> Result<Response> {
    let offset = match request.query.get("offset") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| Error::bad_request("invalid offset"))?,
        None => 0,
    };
    let limit = match request.query.get("limit") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| Error::bad_request("invalid limit"))?
            .clamp(1, 200),
        None => 50,
    };
    let (entries, total) = services.audit.page(offset, limit);
    let entries = Value::array(entries.iter().map(crate::audit::AuditEntry::to_json));
    Ok(Response::json(
        200,
        &Value::object([
            ("entries", entries),
            ("total", Value::from(total)),
            ("offset", Value::from(offset)),
            ("limit", Value::from(limit)),
        ]),
    ))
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
    if request.body.len() > crate::http::MAX_BODY {
        return Err(Error::new(413, "request body too large"));
    }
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
