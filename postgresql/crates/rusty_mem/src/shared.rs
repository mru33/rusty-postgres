//! A thread-safe memory context for shared server state.
//!
//! [`SharedMemoryContext`] wraps one arena in an [`Arc`] and guards its mutable
//! state with an [`RwLock`]. Handles keep the same `AllocId` shape as the
//! single-threaded context, so a handle from before a [`reset`] is rejected by
//! its generation instead of aliasing newer data.
//!
//! # Locking
//!
//! The context state lock is the outermost lock. Context statistics may be
//! updated while it is held, and a [`MemoryBudget`] is always acquired either
//! before the state lock or after it has been released, never while it is
//! held. Budget callbacks therefore never run under the state lock. The
//! per-thread block cache is touched only by its owning thread.
//!
//! # Contention
//!
//! Reads take a shared lock and return an owned copy, so many readers proceed
//! together. Allocation, mutation and reset take the exclusive lock because
//! the bump cursor and slot table are shared. The thread-local cache avoids
//! repeatedly scanning or growing the shared block list, but the exclusive
//! lock is still required to carve bytes and record the slot.

use std::cell::RefCell;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use crate::registry::ContextShared;
use crate::{
    ALIGN, AllocId, BumpBlock, ContextKind, DEFAULT_BLOCK_SIZE, FreeListAllocator, Location,
    MAX_ALLOC_SIZE, MemoryBudget, MemoryError, MemoryRegistry, Profiler, Reservation, Slot,
    SlotKind, align_up, zeroize_bytes,
};

// Cached block indices owned by the current thread.
thread_local! {
    static BLOCK_CACHE: RefCell<Vec<ThreadCache>> = const { RefCell::new(Vec::new()) };
}

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

/// One thread's checkout of bump blocks from one shared arena.
struct ThreadCache {
    key: usize,
    inner: Weak<SharedInner>,
    blocks: Vec<usize>,
}

impl Drop for ThreadCache {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            let mut state = write_lock(&inner.state);
            state.free_blocks.append(&mut self.blocks);
        }
    }
}

fn pop_cached_block(inner: &Arc<SharedInner>) -> Option<usize> {
    let key = Arc::as_ptr(inner) as usize;
    BLOCK_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        entries
            .iter_mut()
            .find(|entry| entry.key == key)
            .and_then(|entry| entry.blocks.pop())
    })
}

fn push_cached_block(inner: &Arc<SharedInner>, block: usize) {
    let key = Arc::as_ptr(inner) as usize;
    BLOCK_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        match entries.iter_mut().find(|entry| entry.key == key) {
            Some(entry) => entry.blocks.push(block),
            None => entries.push(ThreadCache {
                key,
                inner: Arc::downgrade(inner),
                blocks: vec![block],
            }),
        }
    });
}

/// Mutable arena state guarded by the shared context's lock.
struct SharedState {
    slots: Vec<Slot>,
    slot_len: usize,
    blocks: Vec<BumpBlock>,
    free_blocks: Vec<usize>,
    full_blocks: Vec<usize>,
    chunks: Vec<Option<Box<[u8]>>>,
    free_list: FreeListAllocator,
    generation: u64,
    total_bytes: usize,
    peak_bytes: usize,
    allocation_count: usize,
}

impl SharedState {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            slot_len: 0,
            blocks: Vec::new(),
            free_blocks: Vec::new(),
            full_blocks: Vec::new(),
            chunks: Vec::new(),
            free_list: FreeListAllocator::new(),
            generation: 0,
            total_bytes: 0,
            peak_bytes: 0,
            allocation_count: 0,
        }
    }

    fn block_count(&self) -> usize {
        self.blocks.len()
            + self.chunks.iter().flatten().count()
            + self
                .free_list
                .blocks
                .iter()
                .filter(|block| block.len > 0)
                .count()
    }

    fn allocated_bytes(&self) -> usize {
        let mut total = self.free_list.arena.len();
        for block in &self.blocks {
            total += block.data.len();
        }
        for chunk in self.chunks.iter().flatten() {
            total += chunk.len();
        }
        total
    }

    fn grow_block(&mut self, size: usize, requested: usize) -> Result<usize, MemoryError> {
        self.blocks
            .try_reserve(1)
            .map_err(|_| MemoryError::OutOfMemory { requested })?;
        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| MemoryError::OutOfMemory { requested })?;
        data.resize(size, 0);
        let index = self.blocks.len();
        self.blocks.push(BumpBlock {
            data,
            bump: 0,
            generation: self.generation,
        });
        Ok(index)
    }

    fn alloc_chunk(&mut self, len: usize) -> Result<usize, MemoryError> {
        self.chunks
            .try_reserve(1)
            .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(len)
            .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
        buf.resize(len, 0);
        let index = self.chunks.len();
        self.chunks.push(Some(buf.into_boxed_slice()));
        Ok(index)
    }

    fn alloc_bump(
        &mut self,
        len: usize,
        aligned: usize,
        zeroed: bool,
        cached: Option<usize>,
        block_size: usize,
    ) -> Result<(SlotKind, usize), MemoryError> {
        let mut candidate = cached;
        loop {
            let index = match candidate.take() {
                Some(index) if index < self.blocks.len() => index,
                _ => match self.free_blocks.pop() {
                    Some(index) => index,
                    None => self.grow_block(block_size, len)?,
                },
            };
            let block = &mut self.blocks[index];
            if block.generation != self.generation {
                block.bump = 0;
                block.generation = self.generation;
            }
            let fits = block
                .bump
                .checked_add(aligned)
                .is_some_and(|end| end <= block.data.len());
            if fits {
                let offset = block.bump;
                block.bump += aligned;
                if zeroed {
                    block.data[offset..offset + len].fill(0);
                }
                return Ok((
                    SlotKind::Bump {
                        block: index,
                        offset,
                    },
                    index,
                ));
            }
            self.full_blocks.push(index);
        }
    }

    fn push_slot(&mut self, slot: Slot) -> usize {
        let index = self.slot_len;
        if index < self.slots.len() {
            self.slots[index] = slot;
        } else {
            self.slots.push(slot);
        }
        self.slot_len += 1;
        index
    }

    fn live_slot(&self, id: AllocId) -> Result<Slot, MemoryError> {
        if id.generation != self.generation || id.index >= self.slot_len {
            return Err(MemoryError::InvalidHandle);
        }
        let slot = *self.slots.get(id.index).ok_or(MemoryError::InvalidHandle)?;
        if slot.len != id.len {
            return Err(MemoryError::InvalidHandle);
        }
        Ok(slot)
    }

    fn zeroize_all(&mut self) {
        for index in 0..self.slot_len {
            let slot = self.slots[index];
            match slot.kind {
                SlotKind::ZeroLen | SlotKind::Freed => {}
                SlotKind::Bump { block, offset } => {
                    if let Some(block) = self.blocks.get_mut(block) {
                        zeroize_bytes(&mut block.data[offset..offset + slot.len]);
                    }
                }
                SlotKind::Chunk { chunk } => {
                    if let Some(Some(buf)) = self.chunks.get_mut(chunk) {
                        zeroize_bytes(&mut buf[..slot.len]);
                    }
                }
                SlotKind::FreeList { block } => {
                    if let Some(block) = self.free_list.blocks.get(block) {
                        let offset = block.offset;
                        zeroize_bytes(&mut self.free_list.arena[offset..offset + slot.len]);
                    }
                }
            }
        }
    }
}

fn slice(state: &SharedState, kind: SlotKind, len: usize) -> &[u8] {
    match kind {
        SlotKind::ZeroLen | SlotKind::Freed => &[],
        SlotKind::Bump { block, offset } => state
            .blocks
            .get(block)
            .and_then(|block| block.data.get(offset..offset + len))
            .unwrap_or(&[]),
        SlotKind::Chunk { chunk } => state
            .chunks
            .get(chunk)
            .and_then(Option::as_deref)
            .and_then(|buf| buf.get(..len))
            .unwrap_or(&[]),
        SlotKind::FreeList { block } => state
            .free_list
            .blocks
            .get(block)
            .and_then(|block| state.free_list.arena.get(block.offset..block.offset + len))
            .unwrap_or(&[]),
    }
}

fn slice_mut(state: &mut SharedState, kind: SlotKind, len: usize) -> &mut [u8] {
    match kind {
        SlotKind::ZeroLen | SlotKind::Freed => &mut [],
        SlotKind::Bump { block, offset } => state
            .blocks
            .get_mut(block)
            .and_then(|block| block.data.get_mut(offset..offset + len))
            .unwrap_or(&mut []),
        SlotKind::Chunk { chunk } => state
            .chunks
            .get_mut(chunk)
            .and_then(Option::as_mut)
            .and_then(|buf| buf.get_mut(..len))
            .unwrap_or(&mut []),
        SlotKind::FreeList { block } => {
            let offset = state
                .free_list
                .blocks
                .get(block)
                .map(|block| block.offset)
                .unwrap_or(0);
            state
                .free_list
                .arena
                .get_mut(offset..offset + len)
                .unwrap_or(&mut [])
        }
    }
}

/// Inner state shared by every clone of a [`SharedMemoryContext`].
struct SharedInner {
    name: String,
    kind: ContextKind,
    bump_block_size: usize,
    budget: Option<Arc<MemoryBudget>>,
    profile_enabled: AtomicBool,
    shared: Arc<ContextShared>,
    state: RwLock<SharedState>,
}

impl SharedInner {
    fn reserve_budget(&self, len: usize) -> Result<Option<Reservation>, MemoryError> {
        match &self.budget {
            Some(budget) => budget.reserve(len).map(Some),
            None => Ok(None),
        }
    }

    fn release_budget(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Some(budget) = &self.budget {
            budget.release(bytes);
        }
    }

    fn publish(&self, total: usize, peak: usize, blocks: usize) {
        self.shared.update(total, peak, blocks);
    }
}

impl Drop for SharedInner {
    fn drop(&mut self) {
        let used = self
            .state
            .get_mut()
            .map(|state| state.total_bytes)
            .unwrap_or_else(|poisoned| poisoned.into_inner().total_bytes);
        self.release_budget(used);
    }
}

/// A clonable memory context safe for allocation from many threads.
///
/// Clones share the same arena and handle space. See the module documentation
/// for the locking and contention model.
#[derive(Clone)]
pub struct SharedMemoryContext {
    inner: Arc<SharedInner>,
}

impl fmt::Debug for SharedMemoryContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedMemoryContext")
            .field("name", &self.inner.name)
            .field("kind", &self.inner.kind)
            .finish_non_exhaustive()
    }
}

impl SharedMemoryContext {
    /// Creates a shared scoped context with the given name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self::with_kind(name, ContextKind::Query)
    }

    /// Creates a shared context of the given kind.
    #[must_use]
    pub fn with_kind(name: impl Into<String>, kind: ContextKind) -> Self {
        Self::build(name, kind, None)
    }

    /// Creates a shared context whose allocations count against `budget`.
    #[must_use]
    pub fn with_budget(name: impl Into<String>, budget: Arc<MemoryBudget>) -> Self {
        Self::build(name, ContextKind::Query, Some(budget))
    }

    /// Creates a shared context of the given kind and budget.
    #[must_use]
    pub fn with_kind_and_budget(
        name: impl Into<String>,
        kind: ContextKind,
        budget: Arc<MemoryBudget>,
    ) -> Self {
        Self::build(name, kind, Some(budget))
    }

    fn build(
        name: impl Into<String>,
        kind: ContextKind,
        budget: Option<Arc<MemoryBudget>>,
    ) -> Self {
        let name = name.into();
        let shared = Arc::new(ContextShared::new(name.clone(), kind));
        Self {
            inner: Arc::new(SharedInner {
                name,
                kind,
                bump_block_size: DEFAULT_BLOCK_SIZE,
                budget,
                profile_enabled: AtomicBool::new(false),
                shared,
                state: RwLock::new(SharedState::new()),
            }),
        }
    }

    /// Returns the context name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Returns the context kind.
    #[must_use]
    pub fn kind(&self) -> ContextKind {
        self.inner.kind
    }

    /// Returns the shared budget, if one is attached.
    #[must_use]
    pub fn budget(&self) -> Option<Arc<MemoryBudget>> {
        self.inner.budget.clone()
    }

    /// Enables or disables allocation profiling for this context.
    ///
    /// The flag is atomic, so it may be toggled from any thread. Successful
    /// allocations are recorded in [`Profiler::global`] under the caller's
    /// source location.
    pub fn profile(&self, enabled: bool) {
        self.inner.profile_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Returns whether allocation profiling is enabled.
    #[must_use]
    pub fn is_profiling(&self) -> bool {
        self.inner.profile_enabled.load(Ordering::Relaxed)
    }

    /// Registers this context with `registry`.
    pub fn register(&self, registry: &MemoryRegistry) {
        registry.register_shared_handle(&self.inner.shared);
    }

    /// Allocates `len` bytes and returns a handle to them.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::TooLarge`] for oversized requests,
    /// [`MemoryError::LimitExceeded`] when the attached budget cannot cover the
    /// request, and [`MemoryError::OutOfMemory`] when storage cannot be grown.
    #[track_caller]
    pub fn alloc(&self, len: usize) -> Result<AllocId, MemoryError> {
        self.alloc_inner(len, false)
    }

    /// Allocates `len` zeroed bytes and returns a handle to them.
    ///
    /// # Errors
    ///
    /// Same as [`alloc`](Self::alloc).
    #[track_caller]
    pub fn alloc_zeroed(&self, len: usize) -> Result<AllocId, MemoryError> {
        self.alloc_inner(len, true)
    }

    #[track_caller]
    fn alloc_inner(&self, len: usize, zeroed: bool) -> Result<AllocId, MemoryError> {
        if len > MAX_ALLOC_SIZE {
            return Err(MemoryError::TooLarge);
        }
        let reservation = self.inner.reserve_budget(len)?;
        let bump_path = self.inner.kind.is_scoped()
            && len > 0
            && align_up(len, ALIGN).is_some_and(|aligned| aligned <= self.inner.bump_block_size);
        let cached = if bump_path {
            pop_cached_block(&self.inner)
        } else {
            None
        };

        let (id, checkout, totals) = {
            let mut state = write_lock(&self.inner.state);
            state
                .slots
                .try_reserve(1)
                .map_err(|_| MemoryError::OutOfMemory { requested: len })?;

            let mut checkout = None;
            let kind = if len == 0 {
                SlotKind::ZeroLen
            } else if self.inner.kind.is_scoped() {
                let aligned = align_up(len, ALIGN).ok_or(MemoryError::TooLarge)?;
                if aligned > self.inner.bump_block_size {
                    SlotKind::Chunk {
                        chunk: state.alloc_chunk(len)?,
                    }
                } else {
                    let (kind, block) = state.alloc_bump(
                        len,
                        aligned,
                        zeroed,
                        cached,
                        self.inner.bump_block_size,
                    )?;
                    checkout = Some(block);
                    kind
                }
            } else {
                SlotKind::FreeList {
                    block: state.free_list.alloc(len, zeroed)?,
                }
            };

            let index = state.push_slot(Slot { kind, len });
            state.total_bytes += len;
            state.peak_bytes = state.peak_bytes.max(state.total_bytes);
            state.allocation_count += 1;
            let id = AllocId {
                index,
                generation: state.generation,
                len,
            };
            (
                id,
                checkout,
                (state.total_bytes, state.peak_bytes, state.block_count()),
            )
        };

        if let Some(block) = checkout {
            push_cached_block(&self.inner, block);
        }
        if let Some(reservation) = reservation {
            reservation.commit();
        }
        self.inner.publish(totals.0, totals.1, totals.2);
        if self.inner.profile_enabled.load(Ordering::Relaxed) {
            Profiler::global().record(Location::from(std::panic::Location::caller()), len);
        }
        Ok(id)
    }

    /// Returns an owned copy of the allocation referenced by `id`.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::InvalidHandle`] for a stale or invalid handle.
    pub fn read(&self, id: AllocId) -> Result<Vec<u8>, MemoryError> {
        let state = read_lock(&self.inner.state);
        let slot = state.live_slot(id)?;
        Ok(slice(&state, slot.kind, slot.len).to_vec())
    }

    /// Returns a guard that gives mutable access to the allocation.
    ///
    /// The guard holds the exclusive lock; the lock is released when the guard
    /// is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::InvalidHandle`] for a stale or invalid handle.
    pub fn read_mut(&self, id: AllocId) -> Result<SharedReadMutGuard<'_>, MemoryError> {
        let state = write_lock(&self.inner.state);
        let slot = state.live_slot(id)?;
        Ok(SharedReadMutGuard {
            state,
            kind: slot.kind,
            len: slot.len,
        })
    }

    /// Copies `data` into the allocation referenced by `id`.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::InvalidHandle`] for a stale handle and
    /// [`MemoryError::OutOfBounds`] when `data` is longer than the allocation.
    pub fn write(&self, id: AllocId, data: &[u8]) -> Result<(), MemoryError> {
        let mut state = write_lock(&self.inner.state);
        let slot = state.live_slot(id)?;
        let target = slice_mut(&mut state, slot.kind, slot.len);
        if data.len() > target.len() {
            return Err(MemoryError::OutOfBounds {
                requested: data.len(),
                capacity: target.len(),
            });
        }
        target[..data.len()].copy_from_slice(data);
        Ok(())
    }

    /// Clears every allocation and invalidates all existing handles.
    pub fn reset(&self) {
        self.reset_inner(false);
    }

    /// Zeroes every live allocation, then clears the context.
    pub fn reset_zeroized(&self) {
        self.reset_inner(true);
    }

    fn reset_inner(&self, zeroize: bool) {
        let (used, totals) = {
            let mut state = write_lock(&self.inner.state);
            if zeroize {
                state.zeroize_all();
            }
            let used = state.total_bytes;
            if self.inner.kind.is_scoped() {
                let mut full = std::mem::take(&mut state.full_blocks);
                state.free_blocks.append(&mut full);
            } else {
                state.free_list = FreeListAllocator::new();
                state.chunks.clear();
            }
            state.slot_len = 0;
            state.generation = state.generation.wrapping_add(1);
            state.total_bytes = 0;
            state.allocation_count = 0;
            (
                used,
                (state.total_bytes, state.peak_bytes, state.block_count()),
            )
        };
        self.inner.release_budget(used);
        self.inner.publish(totals.0, totals.1, totals.2);
    }

    /// Returns a snapshot of the context's counters.
    #[must_use]
    pub fn stats(&self) -> SharedContextStats {
        let state = read_lock(&self.inner.state);
        let allocated = state.allocated_bytes();
        SharedContextStats {
            total_bytes: state.total_bytes,
            peak_bytes: state.peak_bytes,
            allocation_count: state.allocation_count,
            generation: state.generation,
            block_count: state.block_count(),
            allocated_bytes: allocated,
            free_bytes: allocated.saturating_sub(state.total_bytes),
        }
    }
}

/// A snapshot of a [`SharedMemoryContext`]'s counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedContextStats {
    /// Bytes currently live in the context.
    pub total_bytes: usize,
    /// High-water mark of live bytes.
    pub peak_bytes: usize,
    /// Number of live allocations.
    pub allocation_count: usize,
    /// Current reset generation.
    pub generation: u64,
    /// Backing storage blocks in use.
    pub block_count: usize,
    /// Total capacity of the backing storage.
    pub allocated_bytes: usize,
    /// Capacity not referenced by live allocations.
    pub free_bytes: usize,
}

impl SharedContextStats {
    /// Returns the fraction of backing storage that is not in use.
    #[must_use]
    pub fn fragmentation_ratio(&self) -> f64 {
        if self.allocated_bytes == 0 {
            return 0.0;
        }
        (self.free_bytes as f64 / self.allocated_bytes as f64).clamp(0.0, 1.0)
    }
}

/// Mutable access to one allocation in a [`SharedMemoryContext`].
///
/// The guard holds the context's exclusive lock until it is dropped.
pub struct SharedReadMutGuard<'a> {
    state: RwLockWriteGuard<'a, SharedState>,
    kind: SlotKind,
    len: usize,
}

impl fmt::Debug for SharedReadMutGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedReadMutGuard")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl Deref for SharedReadMutGuard<'_> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        slice(&self.state, self.kind, self.len)
    }
}

impl DerefMut for SharedReadMutGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        slice_mut(&mut self.state, self.kind, self.len)
    }
}

impl MemoryRegistry {
    /// Registers a shared context so its statistics appear in snapshots.
    pub fn register_shared(&self, context: &SharedMemoryContext) {
        self.register_shared_handle(&context.inner.shared);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arc_with_non_send_sync)]

    use super::{SharedContextStats, SharedMemoryContext};
    use crate::{ContextKind, MemoryBudget, MemoryError, MemoryRegistry, Profiler};
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn alloc_read_write_roundtrip() {
        let context = SharedMemoryContext::new("roundtrip");
        let id = context.alloc(8).unwrap();
        assert_eq!(context.read(id).unwrap(), vec![0u8; 8]);

        context.write(id, b"hello").unwrap();
        let mut bytes = context.read(id).unwrap();
        assert_eq!(&bytes[..5], b"hello");
        bytes[5] = 1;
        context.write(id, &bytes).unwrap();
        assert_eq!(
            context.read(id).unwrap(),
            vec![b'h', b'e', b'l', b'l', b'o', 1, 0, 0]
        );

        {
            let mut guard = context.read_mut(id).unwrap();
            guard[0] = b'H';
        }
        assert_eq!(&context.read(id).unwrap()[..1], b"H");
    }

    #[test]
    fn alloc_zeroed_is_zero() {
        let context = SharedMemoryContext::new("zeroed");
        let id = context.alloc_zeroed(16).unwrap();
        assert_eq!(context.read(id).unwrap(), vec![0u8; 16]);
        context.write(id, b"dirty").unwrap();
        let fresh = context.alloc_zeroed(16).unwrap();
        assert_eq!(context.read(fresh).unwrap(), vec![0u8; 16]);
    }

    #[test]
    fn stale_handle_rejected_after_reset() {
        let context = SharedMemoryContext::new("stale");
        let id = context.alloc(4).unwrap();
        context.write(id, b"data").unwrap();
        context.reset();
        assert!(matches!(context.read(id), Err(MemoryError::InvalidHandle)));
        assert!(matches!(
            context.write(id, b"x"),
            Err(MemoryError::InvalidHandle)
        ));
        assert!(context.read_mut(id).is_err());

        let fresh = context.alloc(4).unwrap();
        assert_eq!(fresh.index(), id.index());
        assert_ne!(fresh.generation(), id.generation());
        context.write(fresh, b"live").unwrap();
        assert_eq!(context.read(fresh).unwrap(), b"live");
    }

    #[test]
    fn write_bounds_are_checked() {
        let context = SharedMemoryContext::new("bounds");
        let id = context.alloc(2).unwrap();
        assert!(matches!(
            context.write(id, b"abc"),
            Err(MemoryError::OutOfBounds {
                requested: 3,
                capacity: 2
            })
        ));
    }

    #[test]
    fn multi_threaded_allocate_read_write_unique_handles() {
        let context = SharedMemoryContext::new("threads");
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for thread_index in 0..8u8 {
            let context = context.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let mut ids = Vec::new();
                for step in 0..50usize {
                    let id = context.alloc(8).unwrap();
                    let payload = [thread_index, step as u8, 0, 0, 0, 0, 0, 0];
                    context.write(id, &payload).unwrap();
                    ids.push((id, payload));
                }
                for (id, payload) in ids {
                    assert_eq!(context.read(id).unwrap(), payload);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let stats = context.stats();
        assert_eq!(stats.allocation_count, 400);
        assert_eq!(stats.total_bytes, 3200);
    }

    #[test]
    fn handles_are_unique_across_threads() {
        let context = SharedMemoryContext::new("unique");
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let context = context.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                (0..25)
                    .map(|_| {
                        let id = context.alloc(1).unwrap();
                        (id.index(), id.generation())
                    })
                    .collect::<Vec<_>>()
            }));
        }
        let mut seen = std::collections::HashSet::new();
        for handle in handles {
            for key in handle.join().unwrap() {
                assert!(seen.insert(key));
            }
        }
        assert_eq!(seen.len(), 100);
    }

    #[test]
    fn budget_never_overshoots_under_eight_threads() {
        let budget = Arc::new(MemoryBudget::new(512));
        let context = SharedMemoryContext::with_budget("budget", Arc::clone(&budget));
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let context = context.clone();
            let budget = Arc::clone(&budget);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let mut held = Vec::new();
                for _ in 0..64 {
                    if let Ok(id) = context.alloc(16) {
                        held.push(id);
                    }
                    assert!(budget.used() <= budget.limit());
                }
                held
            }));
        }
        let mut held = Vec::new();
        for handle in handles {
            held.extend(handle.join().unwrap());
        }
        assert_eq!(budget.used(), held.len() * 16);
        assert!(budget.used() <= 512);
        assert_eq!(held.len(), 32);
        drop(context);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn registry_snapshot_aggregates_shared_context() {
        let registry = MemoryRegistry::new();
        let context = SharedMemoryContext::with_kind("shared-root", ContextKind::Session);
        context.alloc(12).unwrap();
        context.alloc(8).unwrap();
        registry.register_shared(&context);

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].name, "shared-root");
        assert_eq!(snapshot[0].kind, ContextKind::Session);
        assert_eq!(snapshot[0].total, 20);
        assert_eq!(snapshot[0].peak, 20);
        assert!(snapshot[0].children.is_empty());

        drop(context);
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn registry_snapshot_from_many_threads() {
        let registry = MemoryRegistry::new();
        let context = SharedMemoryContext::new("shared-threads");
        registry.register_shared(&context);
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let context = context.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..25 {
                    context.alloc(4).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].total, 400);
    }

    #[test]
    fn per_thread_cache_reuses_blocks() {
        let context = SharedMemoryContext::new("cache");
        let first = context.alloc(1).unwrap();
        let blocks_after_first = context.stats().block_count;
        for _ in 0..512 {
            context.alloc(1).unwrap();
        }
        // One 64 KiB block holds far more than 512 one-byte allocations.
        assert_eq!(context.stats().block_count, blocks_after_first);
        assert_eq!(context.stats().block_count, 1);
        assert!(context.read(first).is_ok());
    }

    #[test]
    fn reset_while_idle_reclaims_and_reuses_blocks() {
        let context = SharedMemoryContext::new("reset-idle");
        for _ in 0..64 {
            context.alloc(8).unwrap();
        }
        let blocks = context.stats().block_count;
        assert_eq!(blocks, 1);
        context.reset();
        assert_eq!(context.stats().total_bytes, 0);
        assert_eq!(context.stats().allocation_count, 0);
        for _ in 0..64 {
            context.alloc(8).unwrap();
        }
        assert_eq!(context.stats().block_count, blocks);
        assert_eq!(context.stats().total_bytes, 512);
    }

    #[test]
    fn contention_stress_is_bounded_and_consistent() {
        let context = SharedMemoryContext::new("stress");
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let context = context.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..100 {
                    let id = context.alloc(16).unwrap();
                    context.write(id, b"0123456789abcdef").unwrap();
                    assert_eq!(context.read(id).unwrap(), b"0123456789abcdef");
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let stats = context.stats();
        assert_eq!(stats.allocation_count, 800);
        assert_eq!(stats.total_bytes, 12_800);
        assert!(stats.peak_bytes >= stats.total_bytes);
    }

    #[test]
    fn zeroize_on_reset_clears_live_allocations() {
        let context = SharedMemoryContext::new("zeroize");
        let id = context.alloc(8).unwrap();
        context.write(id, b"secret!!").unwrap();
        context.reset_zeroized();
        assert_eq!(context.read(id), Err(MemoryError::InvalidHandle));
        // Reallocating the same bump region must not expose the old bytes.
        let fresh = context.alloc(8).unwrap();
        assert_eq!(context.read(fresh).unwrap(), vec![0u8; 8]);
    }

    #[test]
    fn stats_report_fragmentation() {
        let context = SharedMemoryContext::new("stats");
        assert_eq!(context.stats().fragmentation_ratio(), 0.0);
        context.alloc(32).unwrap();
        let stats = context.stats();
        assert_eq!(stats.total_bytes, 32);
        assert!(stats.allocated_bytes >= 64 * 1024);
        assert!(stats.block_count >= 1);
        assert!(stats.fragmentation_ratio() > 0.0);
        assert!(stats.fragmentation_ratio() < 1.0);
    }

    #[test]
    fn long_lived_context_uses_free_list() {
        let context = SharedMemoryContext::with_kind("session", ContextKind::Session);
        let id = context.alloc(16).unwrap();
        context.write(id, b"persistent").unwrap();
        context.reset();
        assert!(context.read(id).is_err());
        let fresh = context.alloc(16).unwrap();
        context.write(fresh, b"reused").unwrap();
        assert_eq!(context.read(fresh).unwrap(), b"reused\0\0\0\0\0\0\0\0\0\0");
    }

    #[test]
    fn empty_and_oversized_allocations_match_single_threaded_rules() {
        let context = SharedMemoryContext::new("edges");
        let empty = context.alloc(0).unwrap();
        assert!(empty.is_empty());
        assert_eq!(context.read(empty).unwrap(), Vec::<u8>::new());
        #[cfg(target_pointer_width = "64")]
        {
            let too_large = u32::MAX as usize + 1;
            assert!(matches!(
                context.alloc(too_large),
                Err(MemoryError::TooLarge)
            ));
        }
    }

    #[test]
    fn clone_shares_arena() {
        let context = SharedMemoryContext::new("clone");
        let clone = context.clone();
        let id = clone.alloc(4).unwrap();
        clone.write(id, b"data").unwrap();
        assert_eq!(context.read(id).unwrap(), b"data");
        assert_eq!(context.stats().total_bytes, 4);
        let stats: SharedContextStats = context.stats();
        assert_eq!(stats.allocation_count, 1);
    }

    #[test]
    fn shared_context_profiles_from_eight_threads() {
        let _guard = crate::profiler::profile_test_guard();
        let profiler = Profiler::global();
        profiler.reset();
        profiler.set_enabled(true);

        let context = SharedMemoryContext::new("profiled-shared");
        context.profile(true);
        assert!(context.is_profiling());
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let context = context.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..25 {
                    context.alloc(4).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].allocations, 200);
        assert_eq!(stats[0].bytes, 800);
        assert_eq!(stats[0].peak_bytes, 4);
    }

    #[test]
    fn shared_profile_disabled_records_nothing() {
        let _guard = crate::profiler::profile_test_guard();
        let profiler = Profiler::global();
        profiler.reset();
        profiler.set_enabled(true);

        let context = SharedMemoryContext::new("unprofiled-shared");
        context.alloc(8).unwrap();
        assert!(!context.is_profiling());
        assert!(profiler.snapshot().is_empty());

        context.profile(true);
        context.alloc(8).unwrap();
        assert_eq!(profiler.snapshot().len(), 1);
        context.profile(false);
        context.alloc(8).unwrap();
        assert_eq!(profiler.snapshot()[0].allocations, 1);
    }
}
