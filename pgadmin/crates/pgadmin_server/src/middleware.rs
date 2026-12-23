//! Middleware chain: request ids, security headers, sessions and CSRF.
//!
//! Each middleware may inspect or mutate the request before routing and may
//! also post-process the response. Returning a response from `request` short
//! circuits the chain.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::app::AppServices;
use crate::auth::constant_time_eq;
use crate::error::{Error, Result};
use crate::http::{Method, Request, Response};
use crate::session::SESSION_COOKIE;

/// One stage in the middleware chain.
pub trait Middleware: Send + Sync {
    /// Runs before routing. Returning `Some(response)` stops processing.
    fn request(&self, _request: &mut Request, _services: &AppServices) -> Result<Option<Response>> {
        Ok(None)
    }

    /// Runs after a response has been produced, in reverse chain order.
    fn response(&self, _request: &Request, _response: &mut Response) {}
}

/// Assigns a correlation id to each request and echoes it as `X-Request-Id`.
pub struct RequestId {
    prefix: u64,
    counter: AtomicU64,
}

impl RequestId {
    /// Creates a middleware with a random per-process prefix.
    pub fn new() -> Self {
        let mut raw = [0u8; 8];
        crate::random::fill(&mut raw);
        Self {
            prefix: u64::from_le_bytes(raw),
            counter: AtomicU64::new(0),
        }
    }
}

impl Default for RequestId {
    fn default() -> Self {
        Self::new()
    }
}

impl Middleware for RequestId {
    fn request(&self, request: &mut Request, _services: &AppServices) -> Result<Option<Response>> {
        let supplied = request
            .headers
            .get("x-request-id")
            .filter(|value| valid_request_id(value));
        request.request_id = match supplied {
            Some(value) => value.to_owned(),
            None => {
                let sequence = self.counter.fetch_add(1, Ordering::Relaxed);
                format!("{:016x}-{:016x}", self.prefix, sequence)
            }
        };
        Ok(None)
    }

    fn response(&self, request: &Request, response: &mut Response) {
        if !request.request_id.is_empty() {
            response.set_header("X-Request-Id", request.request_id.clone());
        }
    }
}

fn valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Adds the baseline security headers to every response.
///
/// - `Content-Security-Policy`
/// - `X-Content-Type-Options: nosniff`
/// - `Referrer-Policy: no-referrer`
/// - `X-Frame-Options: DENY`
///
/// No CORS headers are ever added.
#[derive(Debug, Clone, Copy)]
pub struct SecurityHeaders {
    angular: bool,
    hsts: bool,
}

impl SecurityHeaders {
    /// Creates the middleware for either the embedded shell or the Angular
    /// build.
    pub fn new(angular: bool) -> Self {
        Self {
            angular,
            hsts: false,
        }
    }

    /// Adds `Strict-Transport-Security` when serving over HTTPS.
    pub fn with_hsts(mut self, hsts: bool) -> Self {
        self.hsts = hsts;
        self
    }

    /// Whether the tightened Angular policy is used.
    pub fn angular(&self) -> bool {
        self.angular
    }
}

impl Default for SecurityHeaders {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Middleware for SecurityHeaders {
    fn response(&self, _request: &Request, response: &mut Response) {
        for (name, value) in security_headers(self.angular) {
            if !response.has_header(name) {
                response.set_header(name, value);
            }
        }
        if self.hsts && !response.has_header("Strict-Transport-Security") {
            response.set_header("Strict-Transport-Security", HSTS);
        }
    }
}

/// HTTP Strict Transport Security value used when TLS is enabled.
pub const HSTS: &str = "max-age=31536000; includeSubDomains";

/// Content Security Policy for the embedded shell.
pub const CSP_EMBEDDED: &str = "default-src 'self'";

/// Content Security Policy for the Angular build.
///
/// Every directive is deliberate:
///
/// - `default-src 'self'`: fallback for unlisted directives, same origin only.
/// - `script-src 'self'`: same-origin scripts only; no inline scripts, no
///   `eval` and no `unsafe-eval`.
/// - `style-src 'self' 'unsafe-inline'`: same-origin stylesheets plus the
///   inline styles Angular injects for component views. Inline styles cannot
///   execute script.
/// - `img-src 'self' data:`: same-origin images plus small inline `data:` URIs.
/// - `font-src 'self'`: icon and font files from the UI build.
/// - `connect-src 'self'`: `fetch`/XHR only to this server's API.
/// - `object-src 'none'`: no plugins or embedded objects.
/// - `base-uri 'self'`: a injected `<base>` cannot retarget relative URLs.
/// - `form-action 'self'`: forms may only submit back to this origin.
/// - `frame-ancestors 'none'`: the UI cannot be framed, complementing
///   `X-Frame-Options: DENY`.
pub const CSP_ANGULAR: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

/// The security headers applied to every response.
pub fn security_headers(angular: bool) -> [(&'static str, &'static str); 4] {
    [
        (
            "Content-Security-Policy",
            if angular { CSP_ANGULAR } else { CSP_EMBEDDED },
        ),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        ("X-Frame-Options", "DENY"),
    ]
}

/// Attaches the session referenced by the session cookie, if valid.
#[derive(Debug, Default, Clone, Copy)]
pub struct SessionMiddleware;

impl Middleware for SessionMiddleware {
    fn request(&self, request: &mut Request, services: &AppServices) -> Result<Option<Response>> {
        if let Some(token) = request.headers.cookie(SESSION_COOKIE) {
            if let Some(session) = services.sessions.get(&token) {
                // A session is valid only while the user exists, is enabled and
                // has not changed password, role or enabled state since login.
                let valid = services.users.get(session.user_id).is_some_and(|user| {
                    user.enabled()
                        && services.users.session_generation(user.id()) == session.generation
                });
                if valid {
                    request.session = Some(session);
                } else {
                    services.sessions.remove(&token);
                }
            }
        }
        services.metrics.set_active_sessions(
            u64::try_from(services.sessions.active_count()).unwrap_or(u64::MAX),
        );
        Ok(None)
    }
}

/// Rejects mutating requests without a valid CSRF token.
///
/// Login (`POST /api/session`) is exempt because no session exists yet. Every
/// other mutation requires an authenticated session and a matching
/// `X-CSRF-Token` header.
#[derive(Debug, Default, Clone, Copy)]
pub struct Csrf;

impl Middleware for Csrf {
    fn request(&self, request: &mut Request, _services: &AppServices) -> Result<Option<Response>> {
        if !request.method.is_mutation() {
            return Ok(None);
        }
        if request.method == Method::Post && request.path == "/api/session" {
            return Ok(None);
        }
        let session = request
            .session
            .as_ref()
            .ok_or_else(|| Error::unauthorized("authentication required"))?;
        let token = request
            .headers
            .get("x-csrf-token")
            .ok_or_else(|| Error::forbidden("missing CSRF token"))?;
        if !constant_time_eq(token.as_bytes(), session.csrf.as_bytes()) {
            return Err(Error::forbidden("invalid CSRF token"));
        }
        Ok(None)
    }
}
