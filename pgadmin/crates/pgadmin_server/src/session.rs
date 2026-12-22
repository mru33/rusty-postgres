//! In-memory sessions with `HttpOnly` / `SameSite=Strict` cookies.
//!
//! Session tokens and per-session CSRF tokens are generated from the operating
//! system random source (see [`crate::random`]). Sessions expire after a fixed
//! time-to-live and expired entries are purged lazily on access.
//!
//! The cookie is `HttpOnly`, `SameSite=Strict` and scoped to `Path=/`. It is
//! not marked `Secure` because the bundled server speaks plain HTTP; deploy it
//! behind TLS and add the `Secure` attribute before exposing it off-host.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::random;

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "pgadmin_session";

/// Default session lifetime (30 minutes).
pub const DEFAULT_TTL: Duration = Duration::from_secs(30 * 60);

/// An authenticated session.
#[derive(Debug, Clone)]
pub struct Session {
    /// Opaque session token stored in the cookie.
    pub token: String,
    /// Per-session CSRF token expected on mutating requests.
    pub csrf: String,
    /// Authenticated user name.
    pub user: String,
    /// Instant at which the session stops being valid.
    pub expires_at: Instant,
}

impl Session {
    /// Builds the `Set-Cookie` value for this session.
    pub fn cookie_header(&self, ttl: Duration) -> String {
        format!(
            "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
            self.token,
            ttl.as_secs()
        )
    }

    /// Builds a `Set-Cookie` value that clears the session cookie.
    pub fn clear_cookie_header() -> String {
        format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    }

    /// Returns the remaining lifetime, saturating at zero.
    pub fn remaining(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }
}

/// Thread-safe in-memory session store.
#[derive(Debug)]
pub struct SessionStore {
    sessions: Mutex<HashMap<String, Session>>,
    ttl: Duration,
}

impl SessionStore {
    /// Creates a store with the given session time-to-live.
    pub fn new(ttl: Duration) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    /// Creates a store with [`DEFAULT_TTL`].
    pub fn with_default_ttl() -> Self {
        Self::new(DEFAULT_TTL)
    }

    /// Returns the configured time-to-live.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Creates, stores and returns a new session for `user`.
    pub fn create(&self, user: &str) -> Session {
        let session = Session {
            token: random::token(32),
            csrf: random::token(32),
            user: user.to_owned(),
            expires_at: Instant::now() + self.ttl,
        };
        let mut guard = self.lock();
        guard.insert(session.token.clone(), session.clone());
        session
    }

    /// Looks up a session by token, purging it when expired.
    pub fn get(&self, token: &str) -> Option<Session> {
        let now = Instant::now();
        let mut guard = self.lock();
        match guard.get(token) {
            Some(session) if session.expires_at > now => Some(session.clone()),
            Some(_) => {
                guard.remove(token);
                None
            }
            None => None,
        }
    }

    /// Removes a session (logout). Returns whether it existed.
    pub fn remove(&self, token: &str) -> bool {
        self.lock().remove(token).is_some()
    }

    /// Number of stored sessions, including expired ones not yet purged.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        // A poisoned lock means a handler panicked while holding it. The data
        // is a plain map, so recovering the guard is safe and keeps the server
        // serving instead of cascading the panic.
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
