//! Portal memory accounting on top of [`rusty_mem`].

use std::collections::HashMap;

use rusty_mem::{AllocId, ContextKind, MemoryContext, MemoryError};

use crate::error::SpiBridgeError;

/// The default budget for materialized portal rows: 64 MiB.
pub(crate) const DEFAULT_PORTAL_LIMIT: usize = 64 * 1024 * 1024;

/// Tracks the memory held by materialized portals.
pub(crate) struct PortalMemory {
    context: MemoryContext,
    allocations: HashMap<String, AllocId>,
}

impl PortalMemory {
    /// Creates an accounting context with an optional byte limit.
    pub(crate) fn new(limit: Option<usize>) -> Self {
        let context = match limit {
            Some(limit) => {
                MemoryContext::with_kind_and_limit("SPI portals", ContextKind::Session, limit)
            }
            None => MemoryContext::with_kind("SPI portals", ContextKind::Session),
        };
        Self {
            context,
            allocations: HashMap::new(),
        }
    }

    /// Returns the number of bytes currently accounted.
    pub(crate) fn used(&self) -> usize {
        self.context.total_bytes()
    }

    /// Returns the configured limit, if any.
    pub(crate) fn limit(&self) -> Option<usize> {
        self.context.limit()
    }

    /// Accounts `bytes` for the portal named `name`, replacing any previous
    /// allocation.
    ///
    /// # Errors
    ///
    /// Returns [`SpiBridgeError::OutOfMemory`] when the budget is exhausted.
    pub(crate) fn reserve(&mut self, name: &str, bytes: usize) -> Result<(), SpiBridgeError> {
        if let Some(previous) = self.allocations.remove(name) {
            let _ = self.context.free(previous);
        }
        let allocation = self.context.alloc(bytes.max(1)).map_err(memory_error)?;
        self.allocations.insert(name.to_owned(), allocation);
        Ok(())
    }

    /// Releases the accounting of one portal.
    pub(crate) fn release(&mut self, name: &str) {
        if let Some(allocation) = self.allocations.remove(name) {
            let _ = self.context.free(allocation);
        }
    }

    /// Releases every allocation.
    pub(crate) fn clear(&mut self) {
        self.context.reset();
        self.allocations.clear();
    }

    /// Replaces every allocation with `sizes`.
    ///
    /// # Errors
    ///
    /// Returns [`SpiBridgeError::OutOfMemory`] when the total exceeds the
    /// budget. The context is left empty in that case.
    pub(crate) fn rebuild(
        &mut self,
        sizes: impl IntoIterator<Item = (String, usize)>,
    ) -> Result<(), SpiBridgeError> {
        self.clear();
        for (name, bytes) in sizes {
            self.reserve(&name, bytes)?;
        }
        Ok(())
    }
}

/// Converts a memory error into a bridge error.
pub(crate) fn memory_error(error: MemoryError) -> SpiBridgeError {
    match error {
        MemoryError::LimitExceeded {
            requested, limit, ..
        } => SpiBridgeError::OutOfMemory {
            requested,
            limit: Some(limit),
        },
        MemoryError::OutOfMemory { requested } => SpiBridgeError::OutOfMemory {
            requested,
            limit: None,
        },
        MemoryError::TooLarge => SpiBridgeError::OutOfMemory {
            requested: usize::MAX,
            limit: None,
        },
        other => SpiBridgeError::Internal(format!("portal memory accounting failed: {other}")),
    }
}
