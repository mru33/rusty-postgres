//! Resumption sessions and the cache used by clients and servers.

use std::collections::HashMap;
use std::sync::Mutex;

/// A resumable TLS session.
///
/// Clients store sessions under the server name; servers store them under the
/// opaque ticket. The PSK is derived from the resumption master secret and
/// the ticket nonce, so both sides compute the same value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// The opaque ticket sent to the client.
    pub ticket: Vec<u8>,
    /// The pre-shared key for this ticket, sized to the suite's hash.
    pub psk: Vec<u8>,
    /// The cipher suite of the original connection.
    pub cipher_suite: u16,
    /// The ALPN protocol of the original connection.
    pub alpn_protocol: Option<String>,
    /// Ticket lifetime in seconds.
    pub ticket_lifetime: u32,
    /// Maximum amount of 0-RTT data, zero when early data is not allowed.
    pub max_early_data: u32,
}

/// Storage for resumption sessions.
///
/// Implementations must be usable from both handshake threads, hence
/// `Send + Sync`. Keys are opaque byte strings chosen by the caller.
pub trait SessionCache: Send + Sync {
    /// Look up a session by key.
    fn get(&self, key: &[u8]) -> Option<Session>;

    /// Store a session, replacing any previous value for the same key.
    fn put(&self, key: &[u8], session: Session);
}

/// A thread-safe in-memory [`SessionCache`].
#[derive(Default)]
pub struct MemorySessionCache {
    entries: Mutex<HashMap<Vec<u8>, Session>>,
}

impl MemorySessionCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Vec<u8>, Session>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Number of stored sessions.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Remove every stored session.
    pub fn clear(&self) {
        self.lock().clear();
    }
}

impl SessionCache for MemorySessionCache {
    fn get(&self, key: &[u8]) -> Option<Session> {
        self.lock().get(key).cloned()
    }

    fn put(&self, key: &[u8], session: Session) {
        self.lock().insert(key.to_vec(), session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(ticket: u8) -> Session {
        Session {
            ticket: vec![ticket; 32],
            psk: vec![ticket; 32],
            cipher_suite: crate::handshake::CHACHA20_POLY1305_SHA256,
            alpn_protocol: Some("postgresql".into()),
            ticket_lifetime: 86_400,
            max_early_data: 0,
        }
    }

    #[test]
    fn memory_cache_stores_and_replaces() {
        let cache = MemorySessionCache::new();
        assert!(cache.is_empty());
        cache.put(b"key", session(1));
        assert_eq!(cache.get(b"key"), Some(session(1)));
        cache.put(b"key", session(2));
        assert_eq!(cache.get(b"key"), Some(session(2)));
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.get(b"key").is_none());
    }

    #[test]
    fn memory_cache_misses_unknown_keys() {
        let cache = MemorySessionCache::new();
        assert!(cache.get(b"absent").is_none());
    }
}
