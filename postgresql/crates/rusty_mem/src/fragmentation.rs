//! Fragmentation accounting for a single memory context.

use crate::MemoryContext;

/// A snapshot of how efficiently a [`MemoryContext`] uses its backing storage.
///
/// The figures are best effort. Bump blocks are measured by their capacity and
/// current cursor, and free-list space is reported from the size-class
/// metadata. Chunks are counted at their exact capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentationStats {
    /// Total bytes owned by the context's backing storage.
    pub allocated_bytes: usize,
    /// Bytes currently referenced by live allocations.
    pub used_bytes: usize,
    /// Number of backing storage blocks.
    pub block_count: usize,
    /// Largest contiguous free region known to the allocator.
    pub largest_free_block: usize,
}

impl FragmentationStats {
    /// Returns the fraction of allocated storage that is not in use.
    ///
    /// The result is in `0.0..=1.0`; an empty context reports `0.0`.
    #[must_use]
    pub fn fragmentation_ratio(&self) -> f64 {
        if self.allocated_bytes == 0 {
            return 0.0;
        }
        let used = self.used_bytes.min(self.allocated_bytes);
        let free = self.allocated_bytes - used;
        (free as f64 / self.allocated_bytes as f64).clamp(0.0, 1.0)
    }

    /// Returns the number of allocated bytes that are not in use.
    #[must_use]
    pub fn free_bytes(&self) -> usize {
        self.allocated_bytes.saturating_sub(self.used_bytes)
    }
}

impl MemoryContext {
    /// Returns fragmentation statistics for this context alone.
    ///
    /// Children are not included; use their own statistics for that.
    #[must_use]
    pub fn fragmentation(&self) -> FragmentationStats {
        let mut allocated_bytes = self.free_list.arena.len();
        let mut block_count = 0;
        let mut largest_free_block = 0;

        for block in &self.blocks {
            allocated_bytes += block.data.len();
            block_count += 1;
            let free = if block.generation == self.generation {
                block.data.len().saturating_sub(block.bump)
            } else {
                block.data.len()
            };
            largest_free_block = largest_free_block.max(free);
        }

        for chunk in self.chunks.iter().flatten() {
            allocated_bytes += chunk.len();
            block_count += 1;
        }

        for block in &self.free_list.blocks {
            if block.len == 0 {
                continue;
            }
            block_count += 1;
            if block.free {
                largest_free_block = largest_free_block.max(block.len);
            }
        }

        FragmentationStats {
            allocated_bytes,
            used_bytes: self.total_bytes,
            block_count,
            largest_free_block,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FragmentationStats;
    use crate::{ContextKind, MemoryContext};

    #[test]
    fn empty_context_has_zero_ratio() {
        let context = MemoryContext::new("empty");
        let stats = context.fragmentation();
        assert_eq!(stats.allocated_bytes, 0);
        assert_eq!(stats.used_bytes, 0);
        assert_eq!(stats.block_count, 0);
        assert_eq!(stats.fragmentation_ratio(), 0.0);
    }

    #[test]
    fn fragmentation_ratio_reports_free_fraction() {
        let stats = FragmentationStats {
            allocated_bytes: 100,
            used_bytes: 60,
            block_count: 2,
            largest_free_block: 40,
        };
        assert!((stats.fragmentation_ratio() - 0.4).abs() < f64::EPSILON);
        assert_eq!(stats.free_bytes(), 40);

        let full = FragmentationStats {
            allocated_bytes: 100,
            used_bytes: 100,
            block_count: 1,
            largest_free_block: 0,
        };
        assert_eq!(full.fragmentation_ratio(), 0.0);

        let clamped = FragmentationStats {
            allocated_bytes: 10,
            used_bytes: 20,
            block_count: 1,
            largest_free_block: 0,
        };
        assert_eq!(clamped.fragmentation_ratio(), 0.0);
        assert_eq!(clamped.free_bytes(), 0);
    }

    #[test]
    fn bump_context_reports_block_and_free_space() {
        let mut context = MemoryContext::new("bump");
        context.alloc(32).unwrap();
        let stats = context.fragmentation();
        assert_eq!(stats.block_count, 1);
        assert_eq!(stats.used_bytes, 32);
        assert!(stats.allocated_bytes >= 64 * 1024);
        assert!(stats.largest_free_block > 0);
        assert!(stats.fragmentation_ratio() > 0.0);
        assert!(stats.fragmentation_ratio() < 1.0);
    }

    #[test]
    fn free_list_context_tracks_largest_free_block() {
        let mut context = MemoryContext::with_kind("session", ContextKind::Session);
        let first = context.alloc(16).unwrap();
        let second = context.alloc(16).unwrap();
        context.free(first).unwrap();
        let stats = context.fragmentation();
        assert_eq!(stats.used_bytes, 16);
        assert_eq!(stats.largest_free_block, 16);
        assert_eq!(stats.block_count, 2);
        assert!(context.try_read(second).is_ok());
    }
}
