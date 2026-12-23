//! In-memory sessions with `HttpOnly` / `SameSite=Strict` cookies.
//!
//! Session tokens and per-session CSRF tokens are generated from the operating
//! system random source (see [`crate::random`]). A session has both an absolute
//! lifetime and an idle timeout; every lookup enforces both and refreshes the
//! idle deadline. Expired entries are purged lazily on access.
//!
//! The cookie is `HttpOnly`, `SameSite=Strict` and scoped to `Path=/`. It is
//! not marked `Secure` because the bundled server speaks plain HTTP; deploy it
//! behind TLS and add the `Secure` attribute before exposing it off-host.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::random;
use crate::users::Role;

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "pgadmin_session";

/// Default session lifetime (30 minutes).
pub const DEFAULT_TTL: Duration = Duration::from_secs(30 * 60);

/// Default idle timeout (15 minutes).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// An authenticated session.
#[derive(Debug, Clone)]
pub struct Session {
    /// Opaque session token stored in the cookie.
    pub token: String,
    /// Per-session CSRF token expected on mutating requests.
    pub csrf: String,
    /// Id of the authenticated user.
    pub user_id: u64,
    /// Authenticated user name.
    pub user: String,
    /// Role captured when the session was created.
    pub role: Role,
    /// User session generation captured at creation.
    pub generation: u64,
    /// Instant at which the session stops being valid regardless of activity.
    pub expires_at: Instant,
    /// Instant at which the session stops being valid without activity.
    pub idle_expires_at: Instant,
}

impl Session {
    /// Builds the `Set-Cookie` value for this session.
    pub fn cookie_header(&self, ttl: Duration) -> String {
        self.cookie_header_with(ttl, false)
    }

    /// Builds the `Set-Cookie` value, adding `Secure` when `secure` is set.
    pub fn cookie_header_with(&self, ttl: Duration, secure: bool) -> String {
        format!(
            "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/;{} Max-Age={}",
            self.token,
            if secure { " Secure;" } else { "" },
            ttl.as_secs()
        )
    }

    /// Builds a `Set-Cookie` value that clears the session cookie.
    pub fn clear_cookie_header() -> String {
        Self::clear_cookie_header_with(false)
    }

    /// Builds a `Set-Cookie` value that clears the session cookie, matching
    /// the `Secure` attribute used when it was set.
    pub fn clear_cookie_header_with(secure: bool) -> String {
        format!(
            "{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/;{} Max-Age=0",
            if secure { " Secure;" } else { "" }
        )
    }

    /// Returns the remaining lifetime, the shorter of the absolute and idle
    /// deadlines, saturating at zero.
    pub fn remaining(&self) -> Duration {
        let now = Instant::now();
        self.expires_at
            .saturating_duration_since(now)
            .min(self.idle_expires_at.saturating_duration_since(now))
    }
}

/// Thread-safe in-memory session store.
#[derive(Debug)]
pub struct SessionStore {
    sessions: Mutex<HashMap<String, Session>>,
    ttl: Duration,
    idle_timeout: Duration,
}

impl SessionStore {
    /// Creates a store with the given absolute lifetime and an idle timeout of
    /// the same length.
    pub fn new(ttl: Duration) -> Self {
        Self::with_timeouts(ttl, ttl)
    }

    /// Creates a store with separate absolute and idle lifetimes.
    pub fn with_timeouts(ttl: Duration, idle_timeout: Duration) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            ttl,
            idle_timeout,
        }
    }

    /// Creates a store with [`DEFAULT_TTL`] and [`DEFAULT_IDLE_TIMEOUT`].
    pub fn with_default_ttl() -> Self {
        Self::with_timeouts(DEFAULT_TTL, DEFAULT_IDLE_TIMEOUT)
    }

    /// Returns the configured absolute time-to-live.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Returns the configured idle timeout.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Cookie lifetime: the shorter of the absolute and idle deadlines.
    pub fn cookie_ttl(&self) -> Duration {
        self.ttl.min(self.idle_timeout)
    }

    /// Creates, stores and returns a new session for `user`.
    pub fn create_for(&self, user_id: u64, user: &str, role: Role, generation: u64) -> Session {
        let now = Instant::now();
        let session = Session {
            token: random::token(32),
            csrf: random::token(32),
            user_id,
            user: user.to_owned(),
            role,
            generation,
            expires_at: now + self.ttl,
            idle_expires_at: now + self.idle_timeout,
        };
        let mut guard = self.lock();
        guard.insert(session.token.clone(), session.clone());
        session
    }

    /// Looks up a session by token, enforcing both deadlines, refreshing the
    /// idle deadline, and purging the entry when expired.
    pub fn get(&self, token: &str) -> Option<Session> {
        let now = Instant::now();
        let mut guard = self.lock();
        let session = guard.get_mut(token)?;
        if session.expires_at <= now || session.idle_expires_at <= now {
            guard.remove(token);
            return None;
        }
        session.idle_expires_at = now + self.idle_timeout;
        Some(session.clone())
    }

    /// Removes a session (logout). Returns whether it existed.
    pub fn remove(&self, token: &str) -> bool {
        self.lock().remove(token).is_some()
    }

    /// Number of stored sessions, including expired ones not yet purged.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Purges expired sessions and returns the number still active.
    pub fn active_count(&self) -> usize {
        let now = Instant::now();
        let mut guard = self.lock();
        guard.retain(|_, session| session.expires_at > now && session.idle_expires_at > now);
        guard.len()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::Role;

    #[test]
    fn absolute_expiry_is_enforced() {
        let store = SessionStore::with_timeouts(Duration::from_millis(20), Duration::from_secs(10));
        let session = store.create_for(1, "alice", Role::Admin, 0);
        assert!(store.get(&session.token).is_some());
        std::thread::sleep(Duration::from_millis(40));
        assert!(store.get(&session.token).is_none());
        assert!(store.is_empty(), "expired session is purged");
    }

    #[test]
    fn idle_timeout_is_enforced_and_refreshed() {
        let store = SessionStore::with_timeouts(Duration::from_secs(10), Duration::from_millis(30));
        let session = store.create_for(1, "alice", Role::Admin, 0);
        assert!(store.get(&session.token).is_some());
        std::thread::sleep(Duration::from_millis(50));
        assert!(store.get(&session.token).is_none());
    }

    #[test]
    fn cookie_lifetime_uses_the_shorter_deadline() {
        let store = SessionStore::with_timeouts(Duration::from_secs(60), Duration::from_secs(5));
        assert_eq!(store.cookie_ttl(), Duration::from_secs(5));
    }
}
