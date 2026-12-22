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
        let sequence = self.counter.fetch_add(1, Ordering::Relaxed);
        request.request_id = format!("{:016x}-{:016x}", self.prefix, sequence);
        Ok(None)
    }

    fn response(&self, request: &Request, response: &mut Response) {
        if !request.request_id.is_empty() {
            response.set_header("X-Request-Id", request.request_id.clone());
        }
    }
}

/// Adds the baseline security headers to every response.
///
/// - `Content-Security-Policy: default-src 'self'`
/// - `X-Content-Type-Options: nosniff`
/// - `Referrer-Policy: no-referrer`
/// - `X-Frame-Options: DENY`
///
/// No CORS headers are ever added.
#[derive(Debug, Default, Clone, Copy)]
pub struct SecurityHeaders;

impl Middleware for SecurityHeaders {
    fn response(&self, _request: &Request, response: &mut Response) {
        for (name, value) in security_headers() {
            if !response.has_header(name) {
                response.set_header(name, value);
            }
        }
    }
}

/// The security headers applied to every response.
pub fn security_headers() -> [(&'static str, &'static str); 4] {
    [
        ("Content-Security-Policy", "default-src 'self'"),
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
            request.session = services.sessions.get(&token);
        }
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
