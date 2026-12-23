//! Bounded, paginated audit trail.
//!
//! Entries record authentication, user administration, profile changes and
//! query submissions with metadata only: no SQL text, passwords or cookie
//! values.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::Value;

/// Default number of retained entries.
pub const DEFAULT_CAPACITY: usize = 4096;

/// One audit record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Monotonic record id.
    pub id: u64,
    /// Unix timestamp in seconds.
    pub at: u64,
    /// Acting user id, when known.
    pub actor_id: Option<u64>,
    /// Acting user name, when known.
    pub actor_name: Option<String>,
    /// Short action name such as `login` or `profile.update`.
    pub action: String,
    /// Affected object, such as a user name or profile id.
    pub target: Option<String>,
    /// `success` or `failure`.
    pub outcome: String,
    /// Optional non-sensitive metadata.
    pub detail: Option<String>,
}

impl AuditEntry {
    /// JSON representation for the admin API.
    pub fn to_json(&self) -> Value {
        Value::object([
            ("id", Value::from(self.id)),
            ("at", Value::from(self.at)),
            (
                "actor_id",
                match self.actor_id {
                    Some(id) => Value::from(id),
                    None => Value::Null,
                },
            ),
            (
                "actor_name",
                match &self.actor_name {
                    Some(name) => Value::from(name.as_str()),
                    None => Value::Null,
                },
            ),
            ("action", Value::from(self.action.as_str())),
            (
                "target",
                match &self.target {
                    Some(target) => Value::from(target.as_str()),
                    None => Value::Null,
                },
            ),
            ("outcome", Value::from(self.outcome.as_str())),
            (
                "detail",
                match &self.detail {
                    Some(detail) => Value::from(detail.as_str()),
                    None => Value::Null,
                },
            ),
        ])
    }
}

/// Thread-safe bounded audit log.
#[derive(Debug)]
pub struct AuditLog {
    entries: Mutex<VecDeque<AuditEntry>>,
    capacity: usize,
    next_id: AtomicU64,
}

impl AuditLog {
    /// Creates a log retaining at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
            next_id: AtomicU64::new(1),
        }
    }

    /// Appends an entry, dropping the oldest when full.
    pub fn record(
        &self,
        actor_id: Option<u64>,
        actor_name: Option<&str>,
        action: &str,
        target: Option<&str>,
        outcome: &str,
        detail: Option<&str>,
    ) {
        let entry = AuditEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_secs())
                .unwrap_or(0),
            actor_id,
            actor_name: actor_name.map(str::to_owned),
            action: action.to_owned(),
            target: target.map(str::to_owned),
            outcome: outcome.to_owned(),
            detail: detail.map(str::to_owned),
        };
        let mut guard = self.lock();
        if guard.len() == self.capacity {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    /// Returns a page newest-first plus the total number of retained entries.
    pub fn page(&self, offset: usize, limit: usize) -> (Vec<AuditEntry>, usize) {
        let guard = self.lock();
        let total = guard.len();
        let entries = guard
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect();
        (entries, total)
    }

    /// Number of retained entries.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether the log is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<AuditEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_bounded_and_paginated_newest_first() {
        let log = AuditLog::new(3);
        for index in 0..5 {
            log.record(
                Some(1),
                Some("admin"),
                "user.create",
                Some(&format!("user-{index}")),
                "success",
                None,
            );
        }
        assert_eq!(log.len(), 3);
        let (page, total) = log.page(0, 2);
        assert_eq!(total, 3);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].target.as_deref(), Some("user-4"));
        assert_eq!(page[1].target.as_deref(), Some("user-3"));
        let (page, _) = log.page(2, 2);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].target.as_deref(), Some("user-2"));
    }
}
