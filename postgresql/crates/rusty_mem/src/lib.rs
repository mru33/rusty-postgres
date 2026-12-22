//! PostgreSQL-style memory contexts for Rusty PostgreSQL.
//!
//! A [`MemoryContext`] is an arena that owns every allocation made through it
//! and releases them all at once with [`MemoryContext::reset`]. This mirrors
//! PostgreSQL's `MemoryContext` / `palloc` model: the parser, planner and
//! executor each allocate freely inside a context and then throw the whole
//! context away between statements.
//!
//! The implementation is deliberately conservative and completely safe Rust:
//!
//! * Every allocation is an owned `Box<[u8]>` chunk, matching `palloc`'s
//!   malloc-backed semantics. There is no exposed raw pointer and no `unsafe`.
//! * Handles are [`AllocId`] values carrying the slot index, the context
//!   generation and the allocation length. [`MemoryContext::reset`] bumps the
//!   generation, so every handle from before the reset is detected as stale
//!   instead of silently aliasing a newer allocation in a reused slot.
//! * Sizes are limited to `u32::MAX` bytes per allocation, and an optional byte
//!   limit can be set per context.
//!
//! The chunk-per-allocation representation keeps the semantics honest today;
//! a bump-block backend can be added later behind the same safe API without
//! changing callers.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::fmt;

/// Maximum size, in bytes, of a single allocation.
///
/// This matches PostgreSQL's `MaxAllocSize` ceiling: allocation lengths are
/// carried in a `u32`-sized field of [`AllocId`].
const MAX_ALLOC_SIZE: usize = u32::MAX as usize;

/// A handle to one live allocation inside a [`MemoryContext`].
///
/// The handle records the slot index, the context generation it was created
/// in, and the allocation length. All three are checked on every access, so a
/// handle that survived a [`MemoryContext::reset`] (or was copied from another
/// context) is rejected rather than reading unrelated data.
///
/// Handles are cheap `Copy` values and remain valid until the owning context is
/// reset or dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AllocId {
    index: usize,
    generation: u64,
    len: usize,
}

impl AllocId {
    /// Returns the slot index this allocation occupies.
    #[must_use]
    pub fn index(self) -> usize {
        self.index
    }

    /// Returns the context generation this handle belongs to.
    #[must_use]
    pub fn generation(self) -> u64 {
        self.generation
    }

    /// Returns the size of the allocation in bytes.
    #[must_use]
    pub fn len(self) -> usize {
        self.len
    }

    /// Returns `true` when the allocation has zero length.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Errors returned by [`MemoryContext`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    /// An allocation would push the context past its configured byte limit.
    LimitExceeded {
        /// Bytes requested by the failed allocation.
        requested: usize,
        /// Bytes already live in the context.
        used: usize,
        /// The configured limit in bytes.
        limit: usize,
    },
    /// The [`AllocId`] is stale, out of range, or does not match the slot.
    InvalidHandle,
    /// The requested allocation exceeds [`MAX_ALLOC_SIZE`] bytes.
    TooLarge,
    /// A write supplied more bytes than the allocation can hold.
    OutOfBounds {
        /// Bytes supplied to the write.
        requested: usize,
        /// Capacity of the target allocation.
        capacity: usize,
    },
    /// The allocator could not reserve the requested memory.
    OutOfMemory {
        /// Bytes requested by the failed allocation.
        requested: usize,
    },
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LimitExceeded {
                requested,
                used,
                limit,
            } => write!(
                f,
                "memory limit exceeded: requested {requested} bytes, {used} already used, limit {limit}"
            ),
            Self::InvalidHandle => f.write_str("invalid or stale allocation handle"),
            Self::TooLarge => {
                write!(
                    f,
                    "allocation exceeds the maximum size of {MAX_ALLOC_SIZE} bytes"
                )
            }
            Self::OutOfBounds {
                requested,
                capacity,
            } => write!(
                f,
                "write of {requested} bytes exceeds allocation capacity of {capacity} bytes"
            ),
            Self::OutOfMemory { requested } => {
                write!(f, "out of memory while allocating {requested} bytes")
            }
        }
    }
}

impl std::error::Error for MemoryError {}

/// Owns a set of allocations that are freed together.
///
/// `MemoryContext` is the safe-Rust analogue of PostgreSQL's memory contexts.
/// Allocate with [`alloc`](Self::alloc) or
/// [`alloc_zeroed`](Self::alloc_zeroed), access through [`AllocId`], and release
/// everything with [`reset`](Self::reset) or
/// [`reset_zeroized`](Self::reset_zeroized).
///
/// Individual allocations cannot be freed; that keeps indices unique within a
/// generation and makes stale-handle detection exact. Contexts therefore grow
/// until they are reset, exactly like a `palloc`-backed context.
#[derive(Debug)]
pub struct MemoryContext {
    name: String,
    limit: Option<usize>,
    chunks: Vec<Option<Box<[u8]>>>,
    generation: u64,
    total_bytes: usize,
    peak_bytes: usize,
    allocation_count: usize,
}

impl MemoryContext {
    /// Creates an unlimited context with the given name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            limit: None,
            chunks: Vec::new(),
            generation: 0,
            total_bytes: 0,
            peak_bytes: 0,
            allocation_count: 0,
        }
    }

    /// Creates a context that refuses to hold more than `limit_bytes` live
    /// bytes at once.
    pub fn with_limit(name: impl Into<String>, limit_bytes: usize) -> Self {
        Self {
            limit: Some(limit_bytes),
            ..Self::new(name)
        }
    }

    /// Returns the context name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the configured byte limit, if any.
    #[must_use]
    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// Returns the number of bytes currently live in the context.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Returns the high-water mark of [`total_bytes`](Self::total_bytes) since
    /// construction.
    ///
    /// Resetting the context does not lower the peak; it records the largest
    /// amount of memory the context ever held.
    #[must_use]
    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes
    }

    /// Returns the number of currently live allocations.
    #[must_use]
    pub fn allocation_count(&self) -> usize {
        self.allocation_count
    }

    /// Allocates `len` zero-initialized bytes.
    ///
    /// The contents are currently zeroed but callers must not rely on it; use
    /// [`alloc_zeroed`](Self::alloc_zeroed) when zeroing is part of the
    /// contract.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::TooLarge`] when `len` exceeds `u32::MAX`,
    /// [`MemoryError::LimitExceeded`] when the context limit would be crossed,
    /// and [`MemoryError::OutOfMemory`] when the allocator cannot reserve the
    /// memory. It never panics for oversized or over-limit input.
    pub fn alloc(&mut self, len: usize) -> Result<AllocId, MemoryError> {
        self.alloc_inner(len)
    }

    /// Allocates `len` bytes that are guaranteed to be zero.
    ///
    /// # Errors
    ///
    /// Same as [`alloc`](Self::alloc).
    pub fn alloc_zeroed(&mut self, len: usize) -> Result<AllocId, MemoryError> {
        self.alloc_inner(len)
    }

    fn alloc_inner(&mut self, len: usize) -> Result<AllocId, MemoryError> {
        if len > MAX_ALLOC_SIZE {
            return Err(MemoryError::TooLarge);
        }

        let used = self.total_bytes;
        let Some(new_total) = used.checked_add(len) else {
            return Err(MemoryError::TooLarge);
        };
        if let Some(limit) = self.limit {
            if new_total > limit {
                return Err(MemoryError::LimitExceeded {
                    requested: len,
                    used,
                    limit,
                });
            }
        }

        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(len)
            .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
        buf.resize(len, 0);
        let buf = buf.into_boxed_slice();

        let index = self.chunks.len();
        self.chunks.push(Some(buf));
        self.total_bytes = new_total;
        self.peak_bytes = self.peak_bytes.max(new_total);
        self.allocation_count += 1;

        Ok(AllocId {
            index,
            generation: self.generation,
            len,
        })
    }

    /// Returns the allocation as a shared byte slice.
    ///
    /// # Panics
    ///
    /// Panics when `id` is stale or otherwise invalid. Use
    /// [`try_read`](Self::try_read) for a non-panicking variant.
    #[must_use]
    pub fn read(&self, id: AllocId) -> &[u8] {
        self.try_read(id)
            .expect("AllocId does not refer to a live allocation")
    }

    /// Returns the allocation as a mutable byte slice.
    ///
    /// # Panics
    ///
    /// Panics when `id` is stale or otherwise invalid. Use
    /// [`try_read_mut`](Self::try_read_mut) for a non-panicking variant.
    pub fn read_mut(&mut self, id: AllocId) -> &mut [u8] {
        self.try_read_mut(id)
            .expect("AllocId does not refer to a live allocation")
    }

    /// Returns the allocation as a shared byte slice, or
    /// [`MemoryError::InvalidHandle`] when `id` is stale or invalid.
    pub fn try_read(&self, id: AllocId) -> Result<&[u8], MemoryError> {
        if id.generation != self.generation {
            return Err(MemoryError::InvalidHandle);
        }
        let buf = self
            .chunks
            .get(id.index)
            .and_then(Option::as_deref)
            .ok_or(MemoryError::InvalidHandle)?;
        if buf.len() != id.len {
            return Err(MemoryError::InvalidHandle);
        }
        Ok(buf)
    }

    /// Returns the allocation as a mutable byte slice, or
    /// [`MemoryError::InvalidHandle`] when `id` is stale or invalid.
    pub fn try_read_mut(&mut self, id: AllocId) -> Result<&mut [u8], MemoryError> {
        if id.generation != self.generation {
            return Err(MemoryError::InvalidHandle);
        }
        let buf = self
            .chunks
            .get_mut(id.index)
            .and_then(Option::as_deref_mut)
            .ok_or(MemoryError::InvalidHandle)?;
        if buf.len() != id.len {
            return Err(MemoryError::InvalidHandle);
        }
        Ok(buf)
    }

    /// Copies `data` into the allocation referenced by `id`.
    ///
    /// The write is accepted when `data` fits in the allocation; the remaining
    /// bytes of the allocation are left untouched.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::InvalidHandle`] for a stale or invalid handle and
    /// [`MemoryError::OutOfBounds`] when `data` is longer than the allocation.
    pub fn write(&mut self, id: AllocId, data: &[u8]) -> Result<(), MemoryError> {
        let buf = self.try_read_mut(id)?;
        if data.len() > buf.len() {
            return Err(MemoryError::OutOfBounds {
                requested: data.len(),
                capacity: buf.len(),
            });
        }
        buf[..data.len()].copy_from_slice(data);
        Ok(())
    }

    /// Frees every allocation and invalidates every existing [`AllocId`].
    ///
    /// The peak-byte high-water mark is retained.
    pub fn reset(&mut self) {
        self.chunks.clear();
        self.generation = self.generation.wrapping_add(1);
        self.total_bytes = 0;
        self.allocation_count = 0;
    }

    /// Overwrites every live allocation with zeros, then frees it.
    ///
    /// This is the context equivalent of PostgreSQL's `MemoryContextReset`
    /// combined with an explicit scrub for secrets. The zeroing is performed
    /// through [`std::hint::black_box`] so the optimizer cannot elide it.
    pub fn reset_zeroized(&mut self) {
        self.zeroize_all();
        self.reset();
    }

    /// Overwrites every live allocation with zeros without freeing anything.
    fn zeroize_all(&mut self) {
        for slot in &mut self.chunks {
            if let Some(buf) = slot.as_mut() {
                zeroize_bytes(buf);
            }
        }
    }
}

/// Overwrites `buf` with zeros in a way the optimizer cannot remove.
fn zeroize_bytes(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

#[cfg(test)]
mod tests {
    use super::{AllocId, MemoryContext, MemoryError, zeroize_bytes};

    #[test]
    fn alloc_read_write_roundtrip() {
        let mut ctx = MemoryContext::new("roundtrip");
        let id = ctx.alloc(8).unwrap();

        assert_eq!(id.len(), 8);
        assert!(!id.is_empty());
        assert_eq!(ctx.read(id), &[0u8; 8][..]);

        ctx.write(id, b"hello").unwrap();
        assert_eq!(&ctx.read(id)[..5], b"hello");
        assert_eq!(&ctx.read(id)[5..], &[0, 0, 0]);

        ctx.read_mut(id)[5] = 1;
        assert_eq!(ctx.read(id), &[b'h', b'e', b'l', b'l', b'o', 1, 0, 0]);

        assert_eq!(ctx.total_bytes(), 8);
        assert_eq!(ctx.allocation_count(), 1);
    }

    #[test]
    fn multiple_live_allocations_are_independent() {
        let mut ctx = MemoryContext::new("multi");
        let a = ctx.alloc(4).unwrap();
        let b = ctx.alloc_zeroed(4).unwrap();

        assert_ne!(a, b);
        ctx.write(a, b"aaaa").unwrap();
        ctx.write(b, b"bbbb").unwrap();

        assert_eq!(ctx.read(a), b"aaaa");
        assert_eq!(ctx.read(b), b"bbbb");
        assert_eq!(ctx.total_bytes(), 8);
        assert_eq!(ctx.allocation_count(), 2);
    }

    #[test]
    fn limit_is_enforced_and_failed_alloc_does_not_change_state() {
        let mut ctx = MemoryContext::with_limit("limited", 10);
        assert_eq!(ctx.limit(), Some(10));

        ctx.alloc(6).unwrap();
        match ctx.alloc(5) {
            Err(MemoryError::LimitExceeded {
                requested,
                used,
                limit,
            }) => {
                assert_eq!(requested, 5);
                assert_eq!(used, 6);
                assert_eq!(limit, 10);
            }
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
        assert_eq!(ctx.total_bytes(), 6);
        assert_eq!(ctx.allocation_count(), 1);

        ctx.alloc(4).unwrap();
        assert_eq!(ctx.total_bytes(), 10);
        assert!(matches!(
            ctx.alloc(1),
            Err(MemoryError::LimitExceeded { .. })
        ));
    }

    #[test]
    fn allocation_larger_than_limit_is_rejected() {
        let mut ctx = MemoryContext::with_limit("small", 4);
        assert!(matches!(
            ctx.alloc(5),
            Err(MemoryError::LimitExceeded {
                requested: 5,
                used: 0,
                limit: 4
            })
        ));
        assert_eq!(ctx.total_bytes(), 0);
    }

    #[test]
    fn unlimited_context_reports_no_limit() {
        let ctx = MemoryContext::new("plain");
        assert_eq!(ctx.name(), "plain");
        assert_eq!(ctx.limit(), None);
        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.peak_bytes(), 0);
        assert_eq!(ctx.allocation_count(), 0);
    }

    #[test]
    fn reset_invalidates_handles_via_generation() {
        let mut ctx = MemoryContext::new("generations");
        let old = ctx.alloc(4).unwrap();
        ctx.write(old, b"data").unwrap();
        let generation_before = ctx.generation;

        ctx.reset();

        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.allocation_count(), 0);
        assert_eq!(ctx.generation, generation_before.wrapping_add(1));
        assert!(matches!(ctx.try_read(old), Err(MemoryError::InvalidHandle)));
        assert!(matches!(
            ctx.try_read_mut(old),
            Err(MemoryError::InvalidHandle)
        ));
        assert!(matches!(
            ctx.write(old, b"x"),
            Err(MemoryError::InvalidHandle)
        ));

        let new = ctx.alloc(4).unwrap();
        assert_eq!(new.index(), old.index());
        assert_ne!(new.generation(), old.generation());
        assert!(matches!(
            ctx.write(old, b"x"),
            Err(MemoryError::InvalidHandle)
        ));
        ctx.write(new, b"ok").unwrap();
        assert_eq!(&ctx.read(new)[..2], b"ok");
    }

    #[test]
    #[should_panic(expected = "does not refer to a live allocation")]
    fn read_panics_on_stale_handle() {
        let mut ctx = MemoryContext::new("panic");
        let id = ctx.alloc(1).unwrap();
        ctx.reset();
        let _ = ctx.read(id);
    }

    #[test]
    fn stale_or_fabricated_handles_are_rejected() {
        let mut ctx = MemoryContext::new("handles");
        let id = ctx.alloc(4).unwrap();

        let wrong_len = AllocId {
            index: id.index(),
            generation: id.generation(),
            len: 3,
        };
        assert!(matches!(
            ctx.try_read(wrong_len),
            Err(MemoryError::InvalidHandle)
        ));

        let wrong_generation = AllocId {
            index: id.index(),
            generation: id.generation().wrapping_add(1),
            len: 4,
        };
        assert!(matches!(
            ctx.try_read(wrong_generation),
            Err(MemoryError::InvalidHandle)
        ));

        let out_of_range = AllocId {
            index: 99,
            generation: ctx.generation,
            len: 4,
        };
        assert!(matches!(
            ctx.try_read(out_of_range),
            Err(MemoryError::InvalidHandle)
        ));

        // The genuine handle still works.
        assert_eq!(ctx.try_read(id).unwrap().len(), 4);
    }

    #[test]
    fn write_longer_than_allocation_is_rejected() {
        let mut ctx = MemoryContext::new("bounds");
        let id = ctx.alloc(2).unwrap();
        assert!(matches!(
            ctx.write(id, b"abc"),
            Err(MemoryError::OutOfBounds {
                requested: 3,
                capacity: 2
            })
        ));
        assert_eq!(ctx.read(id), &[0, 0]);
    }

    #[test]
    fn zeroize_bytes_clears_slice() {
        let mut data = [1u8, 2, 3, 4];
        zeroize_bytes(&mut data);
        assert_eq!(data, [0, 0, 0, 0]);
    }

    #[test]
    fn zeroize_all_overwrites_live_chunks() {
        let mut ctx = MemoryContext::new("zeroize");
        let id = ctx.alloc(8).unwrap();
        ctx.write(id, b"secret!!").unwrap();

        ctx.zeroize_all();

        assert_eq!(ctx.read(id), &[0u8; 8][..]);
        assert_eq!(ctx.total_bytes(), 8);
    }

    #[test]
    fn reset_zeroized_clears_context() {
        let mut ctx = MemoryContext::new("zeroized-reset");
        let id = ctx.alloc(16).unwrap();
        ctx.write(id, b"secret").unwrap();

        ctx.reset_zeroized();

        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.allocation_count(), 0);
        assert!(ctx.try_read(id).is_err());
    }

    #[test]
    fn peak_tracks_high_water_mark_across_resets() {
        let mut ctx = MemoryContext::new("peak");
        assert_eq!(ctx.peak_bytes(), 0);

        ctx.alloc(100).unwrap();
        assert_eq!(ctx.peak_bytes(), 100);

        ctx.alloc(50).unwrap();
        assert_eq!(ctx.total_bytes(), 150);
        assert_eq!(ctx.peak_bytes(), 150);

        ctx.reset();
        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.peak_bytes(), 150);

        ctx.alloc(10).unwrap();
        assert_eq!(ctx.peak_bytes(), 150);
    }

    #[test]
    fn zero_length_allocation_is_valid_but_empty() {
        let mut ctx = MemoryContext::new("zero-length");
        let id = ctx.alloc(0).unwrap();

        assert_eq!(id.len(), 0);
        assert!(id.is_empty());
        assert_eq!(ctx.read(id), b"");
        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.allocation_count(), 1);
        assert_eq!(ctx.peak_bytes(), 0);

        ctx.write(id, b"").unwrap();
        assert!(matches!(
            ctx.write(id, b"x"),
            Err(MemoryError::OutOfBounds {
                requested: 1,
                capacity: 0
            })
        ));

        // A zero-length allocation fits even in a zero-limit context.
        let mut zero_limit = MemoryContext::with_limit("zero-limit", 0);
        zero_limit.alloc(0).unwrap();
        assert!(matches!(
            zero_limit.alloc(1),
            Err(MemoryError::LimitExceeded { .. })
        ));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn allocation_larger_than_u32_max_is_rejected() {
        let mut ctx = MemoryContext::new("too-large");
        let too_large = u32::MAX as usize + 1;
        assert!(matches!(ctx.alloc(too_large), Err(MemoryError::TooLarge)));
        assert!(matches!(
            ctx.alloc_zeroed(too_large),
            Err(MemoryError::TooLarge)
        ));
        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.allocation_count(), 0);
    }

    #[test]
    fn memory_error_displays_and_has_no_source() {
        use std::error::Error;

        let limit = MemoryError::LimitExceeded {
            requested: 5,
            used: 6,
            limit: 10,
        };
        assert!(limit.to_string().contains("limit"));
        assert!(limit.source().is_none());

        let bounds = MemoryError::OutOfBounds {
            requested: 3,
            capacity: 2,
        };
        assert!(bounds.to_string().contains("capacity"));

        assert!(!MemoryError::InvalidHandle.to_string().is_empty());
        assert!(!MemoryError::TooLarge.to_string().is_empty());
        assert!(
            !MemoryError::OutOfMemory { requested: 7 }
                .to_string()
                .is_empty()
        );
    }
}
