//! Login rate limiting and failed-login auditing.
//!
//! Limits use a fixed window keyed by client IP and submitted user name. The
//! audit log is in memory, bounded, and never stores passwords.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Result};

/// Default failed-login budget per window.
pub const DEFAULT_LOGIN_LIMIT: u32 = 5;
/// Default rate-limit window.
pub const DEFAULT_LOGIN_WINDOW: Duration = Duration::from_secs(60);
/// Default number of audit records retained.
pub const DEFAULT_AUDIT_CAPACITY: usize = 1024;
/// Default maximum number of rate-limit keys tracked.
pub const DEFAULT_LIMIT_KEYS: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Window {
    started: Instant,
    count: u32,
}

/// Fixed-window login limiter keyed by `(ip, username)`.
#[derive(Debug)]
pub struct LoginRateLimiter {
    limit: u32,
    window: Duration,
    capacity: usize,
    entries: Mutex<HashMap<(String, String), Window>>,
}

impl LoginRateLimiter {
    /// Creates a limiter allowing `limit` attempts per `window` per key.
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit: limit.max(1),
            window: window.max(Duration::from_millis(1)),
            capacity: DEFAULT_LIMIT_KEYS,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Sets the maximum number of tracked keys, clamped to at least one.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(1);
        self
    }

    /// Attempt limit per window.
    pub fn limit(&self) -> u32 {
        self.limit
    }

    /// Window length.
    pub fn window(&self) -> Duration {
        self.window
    }

    /// Counts one attempt and rejects it when the window is exhausted.
    ///
    /// The error is `429 Too Many Requests` with a `Retry-After` header.
    pub fn check(&self, ip: &str, username: &str) -> Result<()> {
        self.check_at(Instant::now(), ip, username)
    }

    /// Counts one attempt against both the client IP and the user name.
    pub fn check_login(&self, ip: &str, username: &str) -> Result<()> {
        let now = Instant::now();
        self.check_one(now, "ip", ip)?;
        self.check_one(now, "user", &username.to_ascii_lowercase())
    }

    /// Clears the windows for a successful login.
    pub fn record_login_success(&self, ip: &str, username: &str) {
        let mut guard = self.lock();
        guard.remove(&("ip".to_owned(), ip.to_owned()));
        guard.remove(&("user".to_owned(), username.to_ascii_lowercase()));
        guard.remove(&(ip.to_owned(), username.to_owned()));
    }

    /// Clears the window for a key after a successful login.
    pub fn record_success(&self, ip: &str, username: &str) {
        self.record_login_success(ip, username);
    }

    /// Number of tracked keys.
    pub fn tracked(&self) -> usize {
        self.lock().len()
    }

    fn check_at(&self, now: Instant, ip: &str, username: &str) -> Result<()> {
        self.check_one(now, ip, username)
    }

    fn check_one(&self, now: Instant, kind: &str, value: &str) -> Result<()> {
        let key = (kind.to_owned(), value.to_owned());
        let mut guard = self.lock();
        if !guard.contains_key(&key) && guard.len() >= self.capacity {
            let window = self.window;
            guard.retain(|_, entry| now.duration_since(entry.started) < window);
            if guard.len() >= self.capacity
                && let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.started)
                    .map(|(key, _)| key.clone())
            {
                guard.remove(&oldest);
            }
        }
        let entry = guard.entry(key).or_insert(Window {
            started: now,
            count: 0,
        });
        if now.duration_since(entry.started) >= self.window {
            entry.started = now;
            entry.count = 0;
        }
        if entry.count >= self.limit {
            let elapsed = now.duration_since(entry.started);
            let retry = self.window.saturating_sub(elapsed).as_secs().max(1);
            return Err(Error::new(429, "too many login attempts")
                .with_header("Retry-After", retry.to_string()));
        }
        entry.count += 1;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), Window>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for LoginRateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_LOGIN_LIMIT, DEFAULT_LOGIN_WINDOW)
    }
}

/// One failed-login record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginAuditRecord {
    /// When the attempt happened.
    pub at: SystemTime,
    /// Client IP, or `unknown` when the peer address is unavailable.
    pub ip: String,
    /// Submitted user name.
    pub username: String,
    /// Short reason, never a password.
    pub reason: String,
}

/// Bounded in-memory log of failed logins.
#[derive(Debug)]
pub struct LoginAuditLog {
    entries: Mutex<VecDeque<LoginAuditRecord>>,
    capacity: usize,
}

impl LoginAuditLog {
    /// Creates a log holding at most `capacity` records.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
        }
    }

    /// Appends a failed-login record, dropping the oldest when full.
    pub fn record(&self, ip: &str, username: &str, reason: &str) {
        let record = LoginAuditRecord {
            at: SystemTime::now(),
            ip: ip.to_owned(),
            username: username.to_owned(),
            reason: reason.to_owned(),
        };
        let mut guard = self.lock();
        if guard.len() == self.capacity {
            guard.pop_front();
        }
        guard.push_back(record);
    }

    /// Snapshot of the retained records, oldest first.
    pub fn entries(&self) -> Vec<LoginAuditRecord> {
        self.lock().iter().cloned().collect()
    }

    /// Number of retained records.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no records are retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<LoginAuditRecord>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for LoginAuditLog {
    fn default() -> Self {
        Self::new(DEFAULT_AUDIT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_window_limits_and_resets() {
        let limiter = LoginRateLimiter::new(2, Duration::from_secs(10));
        let now = Instant::now();
        assert!(limiter.check_at(now, "1.2.3.4", "alice").is_ok());
        assert!(limiter.check_at(now, "1.2.3.4", "alice").is_ok());
        let error = limiter
            .check_at(now, "1.2.3.4", "alice")
            .expect_err("third attempt is limited");
        assert_eq!(error.status(), 429);
        assert!(
            error
                .headers()
                .iter()
                .any(|(name, _)| name == "Retry-After")
        );
        // A different user or IP has its own window.
        assert!(limiter.check_at(now, "1.2.3.4", "bob").is_ok());
        assert!(limiter.check_at(now, "5.6.7.8", "alice").is_ok());
        // The window rolls over.
        assert!(
            limiter
                .check_at(now + Duration::from_secs(11), "1.2.3.4", "alice")
                .is_ok()
        );
    }

    #[test]
    fn success_clears_the_window() {
        let limiter = LoginRateLimiter::new(1, Duration::from_secs(10));
        assert!(limiter.check("ip", "user").is_ok());
        assert!(limiter.check("ip", "user").is_err());
        limiter.record_success("ip", "user");
        assert!(limiter.check("ip", "user").is_ok());
    }

    #[test]
    fn login_limits_apply_per_ip_and_per_user() {
        let limiter = LoginRateLimiter::new(2, Duration::from_secs(60));
        assert!(limiter.check_login("ip1", "alice").is_ok());
        assert!(limiter.check_login("ip2", "alice").is_ok());
        assert!(limiter.check_login("ip3", "alice").is_err(), "user limit");

        let limiter = LoginRateLimiter::new(2, Duration::from_secs(60));
        assert!(limiter.check_login("ip", "a").is_ok());
        assert!(limiter.check_login("ip", "b").is_ok());
        assert!(limiter.check_login("ip", "c").is_err(), "ip limit");
    }

    #[test]
    fn tracked_keys_are_bounded() {
        let limiter = LoginRateLimiter::new(1, Duration::from_secs(10)).with_capacity(2);
        for index in 0..5 {
            let _ = limiter.check(&format!("ip-{index}"), "user");
        }
        assert!(limiter.tracked() <= 2, "tracked {}", limiter.tracked());
    }

    #[test]
    fn audit_log_is_bounded_and_has_no_passwords() {
        let log = LoginAuditLog::new(2);
        log.record("ip", "alice", "invalid credentials");
        log.record("ip", "bob", "invalid credentials");
        log.record("ip", "carol", "invalid credentials");
        let entries = log.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].username, "bob");
        assert_eq!(entries[1].username, "carol");
        assert!(!format!("{entries:?}").contains("password"));
    }
}
