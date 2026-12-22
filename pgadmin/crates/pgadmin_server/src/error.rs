//! Error type shared by the HTTP layer, router, middleware and API handlers.

use std::fmt;

/// A request-scoped error that maps to an HTTP status code.
///
/// Errors carry an optional list of extra response headers (used for the
/// `Allow` header on `405 Method Not Allowed`) and an optional PostgreSQL
/// SQLSTATE code, which is surfaced to API clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    status: u16,
    message: String,
    headers: Vec<(String, String)>,
    code: Option<String>,
}

impl Error {
    /// Creates an error with an explicit HTTP status code.
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            headers: Vec::new(),
            code: None,
        }
    }

    /// Creates a `400 Bad Request` error.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }

    /// Creates a `401 Unauthorized` error.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(401, message)
    }

    /// Creates a `403 Forbidden` error.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, message)
    }

    /// Creates a `404 Not Found` error.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, message)
    }

    /// Creates a `405 Method Not Allowed` error with an `Allow` header.
    pub fn method_not_allowed(allowed: &[&str]) -> Self {
        Self::new(405, "method not allowed").with_header("Allow", allowed.join(", "))
    }

    /// Creates a `500 Internal Server Error`.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(500, message)
    }

    /// Creates a `502 Bad Gateway` error, used for upstream database failures.
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(502, message)
    }

    /// Creates a `504 Gateway Timeout` error.
    pub fn gateway_timeout(message: impl Into<String>) -> Self {
        Self::new(504, message)
    }

    /// Returns the HTTP status code for this error.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Returns the human-readable error message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns extra headers that must be attached to the error response.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// Returns the PostgreSQL SQLSTATE code, when the database supplied one.
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// Adds an extra response header to this error.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Attaches a PostgreSQL SQLSTATE code.
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.status, self.message)
    }
}

impl std::error::Error for Error {}

/// Convenience alias for results returned by this crate.
pub type Result<T> = std::result::Result<T, Error>;
