//! PostgreSQL-style memory contexts for Rusty PostgreSQL.
//!
//! A [`MemoryContext`] is an arena that owns every allocation made through it
//! and releases them together with [`MemoryContext::reset`]. This mirrors
//! PostgreSQL's `MemoryContext` / `palloc` model: the parser, planner and
//! executor each allocate freely inside a context and then throw the whole
//! context away between statements.
//!
//! The implementation is safe Rust throughout:
//!
//! * Scoped contexts ([`ContextKind::Query`]) use a bump-block backend. Small
//!   allocations are carved as aligned sub-slices from 64-256 KiB blocks, and
//!   blocks are reused across resets because a reset only rewinds the bump
//!   cursor and advances the generation. Allocations larger than the block size
//!   fall back to individually owned chunks.
//! * Long-lived contexts ([`ContextKind::Session`] and
//!   [`ContextKind::CatalogCache`]) use power-of-two size-class free lists with
//!   an intrusive free list per class and a large-object fallback. Adjacent
//!   free blocks are coalesced.
//! * Handles are [`AllocId`] values carrying the slot index, the context
//!   generation and the allocation length. [`MemoryContext::reset`] bumps the
//!   generation, so every handle from before the reset is detected as stale
//!   instead of silently aliasing a newer allocation in a reused slot.
//! * Sizes are limited to `u32::MAX` bytes per allocation, and an optional byte
//!   limit can be set per context. A context tree shares one accounting cell so
//!   child usage counts against the parent's limit.
//! * All storage growth is fallible and reports [`MemoryError::OutOfMemory`]
//!   rather than aborting. Sensitive contexts can zero their live allocations
//!   on drop.
//!
//! [`InlineVec`] provides a small inline-capacity vector with a heap spill, and
//! [`ScratchArena`] provides a fixed-size stack scratch arena.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

mod budget;
mod fragmentation;
mod profiler;
mod registry;
mod shared;

pub use budget::{CallbackId, MemoryBudget, MemoryPressure, Reservation};
pub use fragmentation::FragmentationStats;
pub use profiler::{CallsiteStats, Location, OVERFLOW_LOCATION, Profiler};
pub use registry::{ContextStats, MemoryRegistry};
pub use shared::{SharedContextStats, SharedMemoryContext, SharedReadMutGuard};

use registry::ContextShared;

/// Maximum size, in bytes, of a single allocation.
///
/// This matches PostgreSQL's `MaxAllocSize` ceiling: allocation lengths are
/// carried in a `u32`-sized field of [`AllocId`].
const MAX_ALLOC_SIZE: usize = u32::MAX as usize;

/// Alignment, in bytes, of every sub-allocation.
const ALIGN: usize = 8;

/// Default size of a bump block.
const DEFAULT_BLOCK_SIZE: usize = 64 * 1024;

/// Smallest configurable bump block size.
const MIN_BLOCK_SIZE: usize = 64 * 1024;

/// Largest configurable bump block size.
const MAX_BLOCK_SIZE: usize = 256 * 1024;

/// Smallest size class.
const SMALL_MIN: usize = 8;

/// Largest power-of-two size class.
const SMALL_MAX: usize = 2048;

/// Index of the large-object fallback class.
const LARGE_CLASS: usize = 9;

/// Number of free-list classes: nine small classes plus the large fallback.
const NUM_CLASSES: usize = LARGE_CLASS + 1;

/// Rounds `value` up to the next multiple of `align`.
fn align_up(value: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

/// Returns the size-class index for an allocation of `len` bytes.
fn class_for(len: usize) -> usize {
    if len > SMALL_MAX {
        return LARGE_CLASS;
    }
    let mut size = SMALL_MIN;
    let mut class = 0;
    while size < len {
        size <<= 1;
        class += 1;
    }
    class
}

/// Returns the block size served by a small size class.
fn class_size(class: usize) -> usize {
    SMALL_MIN << class
}

/// The lifetime style of a [`MemoryContext`].
///
/// Scoped contexts are reset between statements. Long-lived contexts persist
/// across statements and use size-class free lists so repeated allocate/free
/// cycles reuse memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextKind {
    /// A per-statement context that is reset after each statement.
    Query,
    /// A session-lifetime context.
    Session,
    /// A catalog-cache context.
    CatalogCache,
}

impl ContextKind {
    /// Returns `true` for kinds that are reset per statement.
    #[must_use]
    pub fn is_scoped(self) -> bool {
        matches!(self, Self::Query)
    }

    /// Returns `true` for kinds that live beyond a single statement.
    #[must_use]
    pub fn is_long_lived(self) -> bool {
        !self.is_scoped()
    }
}

/// A handle to one live allocation inside a [`MemoryContext`].
///
/// The handle records the slot index, the context generation it was created
/// in, and the allocation length. All three are checked on every access, so a
/// handle that survived a [`MemoryContext::reset`] (or was copied from another
/// context) is rejected rather than reading unrelated data.
///
/// Handles are cheap `Copy` values and remain valid until the owning context is
/// reset, the allocation is freed, or the context is dropped.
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
        /// Bytes already live in the context tree.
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

/// Accounting shared by every context in one tree.
#[derive(Debug)]
struct TreeAccount {
    used: usize,
    limit: Option<usize>,
    budget: Option<Arc<MemoryBudget>>,
}

/// Where one live allocation lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    /// A zero-length allocation.
    ZeroLen,
    /// A sub-slice of a bump block.
    Bump { block: usize, offset: usize },
    /// An individually owned chunk.
    Chunk { chunk: usize },
    /// A region served by the size-class allocator.
    FreeList { block: usize },
    /// The slot was freed and cannot be reused within this generation.
    Freed,
}

/// One entry in the per-context side table.
#[derive(Debug, Clone, Copy)]
struct Slot {
    kind: SlotKind,
    len: usize,
}

/// One bump block.
#[derive(Debug)]
struct BumpBlock {
    data: Vec<u8>,
    bump: usize,
    generation: u64,
}

/// One metadata record in a [`FreeListAllocator`].
#[derive(Debug)]
struct FreeBlock {
    offset: usize,
    len: usize,
    free: bool,
    class: usize,
    next: Option<usize>,
    prev: Option<usize>,
}

/// A size-class allocator over one growing byte arena.
///
/// Free blocks are linked intrusively through `next`/`prev` indices in their
/// metadata records. Adjacent free records are merged when an allocation is
/// freed.
#[derive(Debug)]
struct FreeListAllocator {
    arena: Vec<u8>,
    blocks: Vec<FreeBlock>,
    heads: [Option<usize>; NUM_CLASSES],
}

impl FreeListAllocator {
    fn new() -> Self {
        Self {
            arena: Vec::new(),
            blocks: Vec::new(),
            heads: [None; NUM_CLASSES],
        }
    }

    fn insert_free(&mut self, index: usize) {
        let class = self.blocks[index].class;
        let head = self.heads[class];
        self.blocks[index].free = true;
        self.blocks[index].prev = None;
        self.blocks[index].next = head;
        if let Some(head) = head {
            self.blocks[head].prev = Some(index);
        }
        self.heads[class] = Some(index);
    }

    fn remove_free(&mut self, index: usize) {
        let class = self.blocks[index].class;
        let prev = self.blocks[index].prev;
        let next = self.blocks[index].next;
        if let Some(prev) = prev {
            self.blocks[prev].next = next;
        } else {
            self.heads[class] = next;
        }
        if let Some(next) = next {
            self.blocks[next].prev = prev;
        }
        self.blocks[index].prev = None;
        self.blocks[index].next = None;
        self.blocks[index].free = false;
    }

    fn grow(&mut self, size: usize) -> Result<usize, MemoryError> {
        self.blocks
            .try_reserve(1)
            .map_err(|_| MemoryError::OutOfMemory { requested: size })?;
        let offset = self.arena.len();
        self.arena
            .try_reserve(size)
            .map_err(|_| MemoryError::OutOfMemory { requested: size })?;
        self.arena.resize(offset + size, 0);
        let index = self.blocks.len();
        self.blocks.push(FreeBlock {
            offset,
            len: size,
            free: true,
            class: class_for(size),
            next: None,
            prev: None,
        });
        self.insert_free(index);
        Ok(index)
    }

    fn find_first_fit(&self, needed: usize) -> Option<usize> {
        let mut current = self.heads[LARGE_CLASS];
        while let Some(index) = current {
            if self.blocks[index].len >= needed {
                return Some(index);
            }
            current = self.blocks[index].next;
        }
        None
    }

    fn alloc(&mut self, len: usize, zeroed: bool) -> Result<usize, MemoryError> {
        let class = class_for(len);
        let needed = align_up(len, ALIGN).ok_or(MemoryError::TooLarge)?;
        let index = if class < LARGE_CLASS {
            match self.heads[class] {
                Some(index) => index,
                None => {
                    let size = class_size(class);
                    self.grow(size)?
                }
            }
        } else {
            match self.find_first_fit(needed) {
                Some(index) => index,
                None => self.grow(needed)?,
            }
        };

        let split = class == LARGE_CLASS && self.blocks[index].len > needed;
        if split {
            self.blocks
                .try_reserve(1)
                .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
        }

        self.remove_free(index);
        if split {
            let block = &self.blocks[index];
            let remainder_offset = block.offset + needed;
            let remainder_len = block.len - needed;
            self.blocks[index].len = needed;
            let remainder = self.blocks.len();
            self.blocks.push(FreeBlock {
                offset: remainder_offset,
                len: remainder_len,
                free: true,
                class: class_for(remainder_len),
                next: None,
                prev: None,
            });
            self.insert_free(remainder);
        }

        if zeroed {
            let block = &self.blocks[index];
            self.arena[block.offset..block.offset + len].fill(0);
        }
        Ok(index)
    }

    fn find_at(&self, offset: usize) -> Option<usize> {
        self.blocks
            .iter()
            .position(|block| block.len > 0 && block.offset == offset)
    }

    fn find_ending_at(&self, offset: usize) -> Option<usize> {
        if offset == 0 {
            return None;
        }
        self.blocks.iter().position(|block| {
            block.len > 0
                && block
                    .offset
                    .checked_add(block.len)
                    .is_some_and(|end| end == offset)
        })
    }

    fn free(&mut self, index: usize) {
        if self.blocks[index].free || self.blocks[index].len == 0 {
            return;
        }
        self.blocks[index].class = class_for(self.blocks[index].len);
        self.insert_free(index);

        let mut current = index;
        loop {
            let offset = self.blocks[current].offset;
            let len = self.blocks[current].len;

            if let Some(next) = self.find_at(offset + len) {
                if self.blocks[next].free {
                    self.remove_free(current);
                    self.remove_free(next);
                    self.blocks[current].len += self.blocks[next].len;
                    self.blocks[next].len = 0;
                    self.blocks[next].free = false;
                    self.blocks[current].class = class_for(self.blocks[current].len);
                    self.insert_free(current);
                    continue;
                }
            }

            if let Some(prev) = self.find_ending_at(offset) {
                if self.blocks[prev].free {
                    self.remove_free(prev);
                    self.remove_free(current);
                    self.blocks[prev].len += self.blocks[current].len;
                    self.blocks[current].len = 0;
                    self.blocks[current].free = false;
                    self.blocks[prev].class = class_for(self.blocks[prev].len);
                    self.insert_free(prev);
                    current = prev;
                    continue;
                }
            }

            break;
        }
    }
}

/// Owns a set of allocations that are freed together.
///
/// `MemoryContext` is the safe-Rust analogue of PostgreSQL's memory contexts.
/// Allocate with [`alloc`](Self::alloc) or
/// [`alloc_zeroed`](Self::alloc_zeroed), access through [`AllocId`], and release
/// everything with [`reset`](Self::reset) or
/// [`reset_zeroized`](Self::reset_zeroized).
///
/// Scoped contexts use bump blocks and reset in constant time with respect to
/// their small allocations. Long-lived contexts persist and use size-class free
/// lists. Children created with [`create_child`](Self::create_child) share the
/// parent's accounting, so their usage counts against the parent limit.
#[derive(Debug)]
pub struct MemoryContext {
    name: String,
    limit: Option<usize>,
    kind: ContextKind,
    chunks: Vec<Option<Box<[u8]>>>,
    slots: Vec<Slot>,
    slot_len: usize,
    blocks: Vec<BumpBlock>,
    active_block: usize,
    bump_block_size: usize,
    free_list: FreeListAllocator,
    generation: u64,
    total_bytes: usize,
    peak_bytes: usize,
    allocation_count: usize,
    children: Vec<MemoryContext>,
    sensitive: bool,
    profile_enabled: bool,
    #[cfg(test)]
    drop_probe: Option<Rc<std::cell::Cell<usize>>>,
    account: Rc<RefCell<TreeAccount>>,
    shared: Arc<ContextShared>,
}

impl MemoryContext {
    /// Creates an unlimited scoped context with the given name.
    pub fn new(name: impl Into<String>) -> Self {
        Self::with_kind(name, ContextKind::Query)
    }

    /// Creates an unlimited context of the given kind and name.
    pub fn with_kind(name: impl Into<String>, kind: ContextKind) -> Self {
        let name = name.into();
        let shared = Arc::new(ContextShared::new(name.clone(), kind));
        Self {
            name,
            limit: None,
            kind,
            chunks: Vec::new(),
            slots: Vec::new(),
            slot_len: 0,
            blocks: Vec::new(),
            active_block: 0,
            bump_block_size: DEFAULT_BLOCK_SIZE,
            free_list: FreeListAllocator::new(),
            generation: 0,
            total_bytes: 0,
            peak_bytes: 0,
            allocation_count: 0,
            children: Vec::new(),
            sensitive: false,
            profile_enabled: false,
            #[cfg(test)]
            drop_probe: None,
            account: Rc::new(RefCell::new(TreeAccount {
                used: 0,
                limit: None,
                budget: None,
            })),
            shared,
        }
    }

    /// Creates a context that refuses to hold more than `limit_bytes` live
    /// bytes at once.
    pub fn with_limit(name: impl Into<String>, limit_bytes: usize) -> Self {
        let mut context = Self::new(name);
        context.limit = Some(limit_bytes);
        context.account.borrow_mut().limit = Some(limit_bytes);
        context.shared.set_limit(Some(limit_bytes));
        context
    }

    /// Creates a limited context of the given kind.
    pub fn with_kind_and_limit(
        name: impl Into<String>,
        kind: ContextKind,
        limit_bytes: usize,
    ) -> Self {
        let mut context = Self::with_kind(name, kind);
        context.limit = Some(limit_bytes);
        context.account.borrow_mut().limit = Some(limit_bytes);
        context.shared.set_limit(Some(limit_bytes));
        context
    }

    /// Creates a scoped context whose tree usage counts against `budget`.
    pub fn with_budget(name: impl Into<String>, budget: Arc<MemoryBudget>) -> Self {
        let context = Self::new(name);
        context.account.borrow_mut().budget = Some(budget);
        context
    }

    /// Creates a context of the given kind whose tree usage counts against
    /// `budget`.
    pub fn with_kind_and_budget(
        name: impl Into<String>,
        kind: ContextKind,
        budget: Arc<MemoryBudget>,
    ) -> Self {
        let context = Self::with_kind(name, kind);
        context.account.borrow_mut().budget = Some(budget);
        context
    }

    /// Returns the context name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the context kind.
    #[must_use]
    pub fn kind(&self) -> ContextKind {
        self.kind
    }

    /// Returns `true` when this context is reset per statement.
    #[must_use]
    pub fn is_scoped(&self) -> bool {
        self.kind.is_scoped()
    }

    /// Returns the configured byte limit, if any.
    #[must_use]
    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// Returns the shared memory budget this context tree charges against.
    #[must_use]
    pub fn budget(&self) -> Option<Arc<MemoryBudget>> {
        self.account.borrow().budget.clone()
    }

    /// Attaches or detaches the shared memory budget for this context tree.
    ///
    /// Existing tree usage is reserved from the new budget before the old one
    /// is released. On failure the context is unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::LimitExceeded`] when the new budget cannot cover
    /// the tree's current usage.
    pub fn set_budget(&mut self, budget: Option<Arc<MemoryBudget>>) -> Result<(), MemoryError> {
        let (used, current) = {
            let account = self.account.borrow();
            (account.used, account.budget.clone())
        };
        let same = match (&current, &budget) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        let reservation = match &budget {
            Some(new) if used > 0 => Some(new.reserve(used)?),
            _ => None,
        };
        if let Some(reservation) = reservation {
            reservation.commit();
        }
        if let Some(old) = current {
            old.release(used);
        }
        self.account.borrow_mut().budget = budget;
        Ok(())
    }

    /// Returns the number of bytes currently live in this context alone.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Returns the number of bytes live in this context tree, including
    /// children.
    #[must_use]
    pub fn tree_bytes(&self) -> usize {
        self.account.borrow().used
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

    /// Returns the number of currently live allocations in this context.
    #[must_use]
    pub fn allocation_count(&self) -> usize {
        self.allocation_count
    }

    /// Sets whether live allocations are zeroed when the context is dropped.
    pub fn set_zeroize_on_drop(&mut self, zeroize: bool) {
        self.sensitive = zeroize;
    }

    /// Returns whether the context zeroes live allocations on drop.
    #[must_use]
    pub fn zeroize_on_drop(&self) -> bool {
        self.sensitive
    }

    /// Enables or disables allocation profiling for this context.
    ///
    /// When enabled, successful allocations are recorded in
    /// [`Profiler::global`] under the caller's source location.
    pub fn profile(&mut self, enabled: bool) {
        self.profile_enabled = enabled;
    }

    /// Returns whether allocation profiling is enabled for this context.
    #[must_use]
    pub fn is_profiling(&self) -> bool {
        self.profile_enabled
    }

    /// Sets the bump block size, clamped to the supported 64-256 KiB range.
    pub fn set_block_size(&mut self, block_size: usize) {
        self.bump_block_size = block_size.clamp(MIN_BLOCK_SIZE, MAX_BLOCK_SIZE);
    }

    /// Adds a child context that shares this context's accounting.
    ///
    /// Returns the child's index, usable with [`child`](Self::child) and
    /// [`child_mut`](Self::child_mut).
    pub fn create_child(&mut self, name: impl Into<String>, kind: ContextKind) -> usize {
        let mut child = Self::with_kind(name, kind);
        child.account = Rc::clone(&self.account);
        child.sensitive = self.sensitive;
        child.profile_enabled = self.profile_enabled;
        self.shared.add_child(&child.shared);
        self.children.push(child);
        self.children.len() - 1
    }

    /// Returns the child at `index`.
    #[must_use]
    pub fn child(&self, index: usize) -> Option<&Self> {
        self.children.get(index)
    }

    /// Returns the child at `index` mutably.
    pub fn child_mut(&mut self, index: usize) -> Option<&mut Self> {
        self.children.get_mut(index)
    }

    /// Returns all children.
    #[must_use]
    pub fn children(&self) -> &[Self] {
        &self.children
    }

    /// Resets every scoped context in this subtree, leaving long-lived
    /// allocations intact.
    pub fn reset_scoped_children(&mut self) {
        for child in &mut self.children {
            child.reset_scope();
        }
    }

    fn reset_scope(&mut self) {
        if self.kind.is_scoped() {
            self.reset();
        }
        for child in &mut self.children {
            child.reset_scope();
        }
    }

    /// Allocates `len` bytes.
    ///
    /// Fresh memory is zero-initialized, but reused memory from a previous
    /// generation is not; use [`alloc_zeroed`](Self::alloc_zeroed) when zeroing
    /// is part of the contract.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::TooLarge`] when `len` exceeds `u32::MAX`,
    /// [`MemoryError::LimitExceeded`] when the context limit would be crossed,
    /// and [`MemoryError::OutOfMemory`] when the allocator cannot reserve the
    /// memory. It never panics for oversized or over-limit input.
    #[track_caller]
    pub fn alloc(&mut self, len: usize) -> Result<AllocId, MemoryError> {
        self.alloc_inner(len, false)
    }

    /// Allocates `len` bytes that are guaranteed to be zero.
    ///
    /// # Errors
    ///
    /// Same as [`alloc`](Self::alloc).
    #[track_caller]
    pub fn alloc_zeroed(&mut self, len: usize) -> Result<AllocId, MemoryError> {
        self.alloc_inner(len, true)
    }

    fn check_limit(&self, len: usize) -> Result<(), MemoryError> {
        let account = self.account.borrow();
        let used = account.used;
        let Some(tree_total) = used.checked_add(len) else {
            return Err(MemoryError::TooLarge);
        };
        if let Some(limit) = account.limit {
            if tree_total > limit {
                return Err(MemoryError::LimitExceeded {
                    requested: len,
                    used,
                    limit,
                });
            }
        }
        if let Some(limit) = self.limit {
            let Some(own_total) = self.total_bytes.checked_add(len) else {
                return Err(MemoryError::TooLarge);
            };
            if own_total > limit {
                return Err(MemoryError::LimitExceeded {
                    requested: len,
                    used: self.total_bytes,
                    limit,
                });
            }
        }
        Ok(())
    }

    #[track_caller]
    fn alloc_inner(&mut self, len: usize, zeroed: bool) -> Result<AllocId, MemoryError> {
        if len > MAX_ALLOC_SIZE {
            return Err(MemoryError::TooLarge);
        }
        self.check_limit(len)?;
        self.slots
            .try_reserve(1)
            .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
        let reservation = self.reserve_budget(len)?;

        let kind = if len == 0 {
            SlotKind::ZeroLen
        } else if self.kind.is_scoped() {
            let aligned = align_up(len, ALIGN).ok_or(MemoryError::TooLarge)?;
            if aligned > self.bump_block_size {
                SlotKind::Chunk {
                    chunk: self.alloc_chunk(len)?,
                }
            } else {
                let (block, offset) = self.alloc_bump(len, aligned, zeroed)?;
                SlotKind::Bump { block, offset }
            }
        } else {
            SlotKind::FreeList {
                block: self.free_list.alloc(len, zeroed)?,
            }
        };

        if let Some(reservation) = reservation {
            reservation.commit();
        }
        let index = self.push_slot(Slot { kind, len });
        self.account.borrow_mut().used += len;
        self.total_bytes += len;
        self.peak_bytes = self.peak_bytes.max(self.total_bytes);
        self.allocation_count += 1;
        self.publish_stats();
        if self.profile_enabled {
            Profiler::global().record(Location::from(std::panic::Location::caller()), len);
        }
        Ok(AllocId {
            index,
            generation: self.generation,
            len,
        })
    }

    fn reserve_budget(&self, len: usize) -> Result<Option<Reservation>, MemoryError> {
        let budget = self.account.borrow().budget.clone();
        match budget {
            Some(budget) => budget.reserve(len).map(Some),
            None => Ok(None),
        }
    }

    fn release_budget(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let budget = self.account.borrow().budget.clone();
        if let Some(budget) = budget {
            budget.release(bytes);
        }
    }

    fn publish_stats(&self) {
        let blocks = self.fragmentation().block_count;
        self.shared
            .update(self.total_bytes, self.peak_bytes, blocks);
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

    fn alloc_bump(
        &mut self,
        len: usize,
        aligned: usize,
        zeroed: bool,
    ) -> Result<(usize, usize), MemoryError> {
        loop {
            if self.active_block < self.blocks.len() {
                let index = self.active_block;
                {
                    let block = &mut self.blocks[index];
                    if block.generation != self.generation {
                        block.bump = 0;
                        block.generation = self.generation;
                    }
                    if block.bump + aligned <= block.data.len() {
                        let offset = block.bump;
                        block.bump += aligned;
                        if zeroed {
                            block.data[offset..offset + len].fill(0);
                        }
                        return Ok((index, offset));
                    }
                }
                self.active_block += 1;
            } else {
                self.blocks
                    .try_reserve(1)
                    .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
                let size = self.bump_block_size.max(aligned);
                let mut data = Vec::new();
                data.try_reserve_exact(size)
                    .map_err(|_| MemoryError::OutOfMemory { requested: len })?;
                data.resize(size, 0);
                let index = self.blocks.len();
                self.blocks.push(BumpBlock {
                    data,
                    bump: aligned,
                    generation: self.generation,
                });
                return Ok((index, 0));
            }
        }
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

    fn live_slot(&self, id: AllocId) -> Result<&Slot, MemoryError> {
        if id.generation != self.generation || id.index >= self.slot_len {
            return Err(MemoryError::InvalidHandle);
        }
        let slot = self.slots.get(id.index).ok_or(MemoryError::InvalidHandle)?;
        if slot.len != id.len {
            return Err(MemoryError::InvalidHandle);
        }
        Ok(slot)
    }

    /// Returns the allocation as a shared byte slice, or
    /// [`MemoryError::InvalidHandle`] when `id` is stale or invalid.
    pub fn try_read(&self, id: AllocId) -> Result<&[u8], MemoryError> {
        let slot = self.live_slot(id)?;
        match slot.kind {
            SlotKind::ZeroLen => Ok(&[]),
            SlotKind::Bump { block, offset } => self
                .blocks
                .get(block)
                .and_then(|block| block.data.get(offset..offset + id.len))
                .ok_or(MemoryError::InvalidHandle),
            SlotKind::Chunk { chunk } => self
                .chunks
                .get(chunk)
                .and_then(Option::as_deref)
                .and_then(|buf| buf.get(..id.len))
                .ok_or(MemoryError::InvalidHandle),
            SlotKind::FreeList { block } => {
                let block = self
                    .free_list
                    .blocks
                    .get(block)
                    .ok_or(MemoryError::InvalidHandle)?;
                self.free_list
                    .arena
                    .get(block.offset..block.offset + id.len)
                    .ok_or(MemoryError::InvalidHandle)
            }
            SlotKind::Freed => Err(MemoryError::InvalidHandle),
        }
    }

    /// Returns the allocation as a mutable byte slice, or
    /// [`MemoryError::InvalidHandle`] when `id` is stale or invalid.
    pub fn try_read_mut(&mut self, id: AllocId) -> Result<&mut [u8], MemoryError> {
        let (kind, len) = {
            let slot = self.live_slot(id)?;
            (slot.kind, slot.len)
        };
        match kind {
            SlotKind::ZeroLen => Ok(&mut []),
            SlotKind::Bump { block, offset } => self
                .blocks
                .get_mut(block)
                .and_then(|block| block.data.get_mut(offset..offset + len))
                .ok_or(MemoryError::InvalidHandle),
            SlotKind::Chunk { chunk } => self
                .chunks
                .get_mut(chunk)
                .and_then(Option::as_mut)
                .and_then(|buf| buf.get_mut(..len))
                .ok_or(MemoryError::InvalidHandle),
            SlotKind::FreeList { block } => {
                let offset = self
                    .free_list
                    .blocks
                    .get(block)
                    .ok_or(MemoryError::InvalidHandle)?
                    .offset;
                self.free_list
                    .arena
                    .get_mut(offset..offset + len)
                    .ok_or(MemoryError::InvalidHandle)
            }
            SlotKind::Freed => Err(MemoryError::InvalidHandle),
        }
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

    /// Frees one allocation, returning its memory to the size-class free list.
    ///
    /// Only allocations made by a long-lived context can be freed
    /// individually; bump and chunk allocations are released by
    /// [`reset`](Self::reset). The slot is not reused within the same
    /// generation, so the handle becomes permanently invalid.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::InvalidHandle`] for a stale handle or for an
    /// allocation that cannot be freed individually.
    pub fn free(&mut self, id: AllocId) -> Result<(), MemoryError> {
        let slot = *self.live_slot(id)?;
        let SlotKind::FreeList { block } = slot.kind else {
            return Err(MemoryError::InvalidHandle);
        };
        self.free_list.free(block);
        self.slots[id.index].kind = SlotKind::Freed;
        {
            let mut account = self.account.borrow_mut();
            account.used = account.used.saturating_sub(slot.len);
        }
        self.release_budget(slot.len);
        self.total_bytes -= slot.len;
        self.allocation_count -= 1;
        self.publish_stats();
        Ok(())
    }

    /// Frees every allocation and invalidates every existing [`AllocId`].
    ///
    /// For scoped contexts this rewinds the bump cursor and advances the
    /// generation, so previously allocated blocks are reused. The peak-byte
    /// high-water mark is retained.
    pub fn reset(&mut self) {
        let used = self.total_bytes;
        if used > 0 {
            let mut account = self.account.borrow_mut();
            account.used = account.used.saturating_sub(used);
        }
        if self.kind.is_scoped() {
            self.active_block = 0;
            self.slot_len = 0;
            self.chunks.clear();
        } else {
            self.free_list = FreeListAllocator::new();
            self.slot_len = 0;
            self.chunks.clear();
        }
        self.generation = self.generation.wrapping_add(1);
        self.total_bytes = 0;
        self.allocation_count = 0;
        self.release_budget(used);
        self.publish_stats();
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

impl Drop for MemoryContext {
    fn drop(&mut self) {
        if self.sensitive {
            self.zeroize_all();
            #[cfg(test)]
            if let Some(probe) = &self.drop_probe {
                probe.set(probe.get() + 1);
            }
        }
        let used = self.total_bytes;
        if used > 0 {
            let mut account = self.account.borrow_mut();
            account.used = account.used.saturating_sub(used);
        }
        self.release_budget(used);
    }
}

/// Overwrites `buf` with zeros in a way the optimizer cannot remove.
fn zeroize_bytes(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

/// A vector with `N` inline slots and a heap spill for additional elements.
///
/// The inline storage is `[Option<T>; N]`, which needs no `unsafe` and no
/// `T: Copy` bound. Elements pushed after the inline slots are full go to a
/// backing [`Vec`]; [`spilled`](Self::spilled) reports whether that happened.
#[derive(Debug, Clone)]
pub struct InlineVec<T, const N: usize> {
    inline: [Option<T>; N],
    overflow: Vec<T>,
    len: usize,
}

impl<T, const N: usize> InlineVec<T, N> {
    /// Creates an empty vector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inline: std::array::from_fn(|_| None),
            overflow: Vec::new(),
            len: 0,
        }
    }

    /// Returns the number of elements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the vector holds no elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the number of inline slots.
    #[must_use]
    pub fn inline_capacity(&self) -> usize {
        N
    }

    /// Returns `true` when at least one element lives on the heap.
    #[must_use]
    pub fn spilled(&self) -> bool {
        !self.overflow.is_empty()
    }

    /// Appends an element, spilling to the heap when the inline slots are full.
    pub fn push(&mut self, value: T) {
        if self.len < N {
            self.inline[self.len] = Some(value);
        } else {
            self.overflow.push(value);
        }
        self.len += 1;
    }

    /// Removes and returns the last element.
    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        if let Some(value) = self.overflow.pop() {
            Some(value)
        } else {
            self.inline[self.len].take()
        }
    }

    /// Returns a reference to the element at `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&T> {
        if index < N {
            self.inline.get(index).and_then(Option::as_ref)
        } else {
            self.overflow.get(index - N)
        }
    }

    /// Returns a mutable reference to the element at `index`.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        if index < N {
            self.inline.get_mut(index).and_then(Option::as_mut)
        } else {
            self.overflow.get_mut(index - N)
        }
    }

    /// Iterates over the elements in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.inline
            .iter()
            .filter_map(Option::as_ref)
            .chain(self.overflow.iter())
    }

    /// Removes every element.
    pub fn clear(&mut self) {
        for slot in &mut self.inline {
            *slot = None;
        }
        self.overflow.clear();
        self.len = 0;
    }
}

impl<T, const N: usize> Default for InlineVec<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

/// A handle to a region allocated from a [`ScratchArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScratchId {
    offset: usize,
    len: usize,
}

impl ScratchId {
    /// Returns the byte offset of the region.
    #[must_use]
    pub fn offset(self) -> usize {
        self.offset
    }

    /// Returns the length of the region.
    #[must_use]
    pub fn len(self) -> usize {
        self.len
    }

    /// Returns `true` when the region has zero length.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// A fixed-size stack-backed scratch arena.
///
/// Allocations are bump-allocated and aligned, and the whole arena is released
/// with [`reset`](Self::reset). Because the backing store lives on the stack,
/// callers choose the capacity as a const generic parameter.
#[derive(Debug)]
pub struct ScratchArena<const N: usize> {
    buf: [u8; N],
    used: usize,
}

impl<const N: usize> ScratchArena<N> {
    /// Creates an empty scratch arena.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            used: 0,
        }
    }

    /// Returns the number of bytes handed out so far.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used
    }

    /// Returns the number of bytes still available.
    #[must_use]
    pub fn remaining(&self) -> usize {
        N.saturating_sub(self.used)
    }

    /// Releases every allocation.
    pub fn reset(&mut self) {
        self.used = 0;
    }

    /// Reserves `len` aligned bytes and returns a handle to them.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::OutOfMemory`] when the arena is too small, in
    /// which case the arena is unchanged.
    pub fn allocate(&mut self, len: usize) -> Result<ScratchId, MemoryError> {
        let offset = align_up(self.used, ALIGN).ok_or(MemoryError::TooLarge)?;
        let end = offset.checked_add(len).ok_or(MemoryError::TooLarge)?;
        if end > N {
            return Err(MemoryError::OutOfMemory { requested: len });
        }
        self.used = end;
        Ok(ScratchId { offset, len })
    }

    /// Returns the region referenced by `id`.
    #[must_use]
    pub fn get(&self, id: ScratchId) -> Option<&[u8]> {
        self.buf.get(id.offset..id.offset + id.len)
    }

    /// Returns the region referenced by `id` mutably.
    pub fn get_mut(&mut self, id: ScratchId) -> Option<&mut [u8]> {
        self.buf.get_mut(id.offset..id.offset + id.len)
    }

    /// Reserves `len` aligned bytes and returns them as a mutable slice.
    ///
    /// # Errors
    ///
    /// Same as [`allocate`](Self::allocate).
    pub fn alloc(&mut self, len: usize) -> Result<&mut [u8], MemoryError> {
        let id = self.allocate(len)?;
        Ok(&mut self.buf[id.offset..id.offset + id.len])
    }
}

impl<const N: usize> Default for ScratchArena<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{ALIGN, ContextKind, InlineVec, MemoryBudget, Profiler, ScratchArena, SlotKind};
    use super::{AllocId, MemoryContext, MemoryError, zeroize_bytes};
    use std::sync::Arc;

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

    fn slot_kind(ctx: &MemoryContext, id: AllocId) -> SlotKind {
        ctx.slots[id.index()].kind
    }

    #[test]
    fn bump_reuses_blocks_after_reset() {
        let mut ctx = MemoryContext::new("bump-reuse");
        ctx.bump_block_size = 64;
        for _ in 0..8 {
            ctx.alloc(8).unwrap();
        }
        let blocks = ctx.blocks.len();
        assert!(blocks >= 1);

        ctx.reset();
        for _ in 0..8 {
            ctx.alloc(8).unwrap();
        }
        assert_eq!(ctx.blocks.len(), blocks);
        assert_eq!(ctx.active_block, 0);
    }

    #[test]
    fn stale_handles_across_multiple_generations() {
        let mut ctx = MemoryContext::new("multi-generation");
        let first = ctx.alloc(4).unwrap();
        ctx.reset();
        let second = ctx.alloc(4).unwrap();
        ctx.reset();
        let third = ctx.alloc(4).unwrap();

        assert_eq!(first.index(), second.index());
        assert_eq!(second.index(), third.index());
        assert_ne!(first.generation(), second.generation());
        assert_ne!(second.generation(), third.generation());
        assert!(ctx.try_read(first).is_err());
        assert!(ctx.try_read(second).is_err());
        ctx.write(third, b"live").unwrap();
        assert_eq!(ctx.read(third), b"live");
    }

    #[test]
    fn large_allocation_uses_chunk_fallback() {
        let mut ctx = MemoryContext::new("chunk-fallback");
        ctx.bump_block_size = 64;
        let id = ctx.alloc(128).unwrap();
        assert!(matches!(slot_kind(&ctx, id), SlotKind::Chunk { .. }));
        ctx.write(id, b"large").unwrap();
        assert_eq!(&ctx.read(id)[..5], b"large");
        assert_eq!(ctx.chunks.len(), 1);

        ctx.reset();
        assert!(ctx.chunks.is_empty());
        assert!(ctx.try_read(id).is_err());
    }

    #[test]
    fn bump_suballocations_are_aligned() {
        let mut ctx = MemoryContext::new("aligned");
        let first = ctx.alloc(1).unwrap();
        let second = ctx.alloc(1).unwrap();
        let first_offset = match slot_kind(&ctx, first) {
            SlotKind::Bump { offset, .. } => offset,
            other => panic!("expected bump slot, got {other:?}"),
        };
        let second_offset = match slot_kind(&ctx, second) {
            SlotKind::Bump { offset, .. } => offset,
            other => panic!("expected bump slot, got {other:?}"),
        };
        assert_eq!(first_offset % ALIGN, 0);
        assert_eq!(second_offset % ALIGN, 0);
        assert!(second_offset >= first_offset + ALIGN);
    }

    #[test]
    fn default_block_size_is_in_supported_range() {
        let ctx = MemoryContext::new("block-size");
        assert!((64 * 1024..=256 * 1024).contains(&ctx.bump_block_size));
    }

    #[test]
    fn zeroed_allocation_after_reset_is_zero() {
        let mut ctx = MemoryContext::new("zero-after-reset");
        let id = ctx.alloc(16).unwrap();
        ctx.write(id, b"dirty-data").unwrap();
        ctx.reset();

        let fresh = ctx.alloc_zeroed(16).unwrap();
        assert_eq!(ctx.read(fresh), &[0u8; 16][..]);
    }

    #[test]
    fn size_class_reuses_freed_block() {
        let mut ctx = MemoryContext::with_kind("session", ContextKind::Session);
        let first = ctx.alloc(10).unwrap();
        let first_block = match slot_kind(&ctx, first) {
            SlotKind::FreeList { block } => block,
            other => panic!("expected free-list slot, got {other:?}"),
        };
        ctx.write(first, b"0123456789").unwrap();
        ctx.free(first).unwrap();
        assert!(ctx.try_read(first).is_err());

        let second = ctx.alloc(10).unwrap();
        let second_block = match slot_kind(&ctx, second) {
            SlotKind::FreeList { block } => block,
            other => panic!("expected free-list slot, got {other:?}"),
        };
        assert_eq!(first_block, second_block);
        assert_eq!(ctx.total_bytes(), 10);
    }

    #[test]
    fn size_class_fragmentation_coalesces_adjacent_blocks() {
        let mut ctx = MemoryContext::with_kind("coalesce", ContextKind::Session);
        let a = ctx.alloc(16).unwrap();
        let b = ctx.alloc(16).unwrap();
        let c = ctx.alloc(16).unwrap();
        let arena_len = ctx.free_list.arena.len();
        assert_eq!(arena_len, 48);

        ctx.free(b).unwrap();
        ctx.free(a).unwrap();

        let merged = ctx.alloc(32).unwrap();
        assert_eq!(ctx.free_list.arena.len(), arena_len);
        assert_eq!(ctx.total_bytes(), 16 + 32);

        // The merged 32-byte block sits at the lowest address.
        let merged_block = match slot_kind(&ctx, merged) {
            SlotKind::FreeList { block } => block,
            other => panic!("expected free-list slot, got {other:?}"),
        };
        assert_eq!(ctx.free_list.blocks[merged_block].offset, 0);
        assert_eq!(ctx.free_list.blocks[merged_block].len, 32);
        assert_eq!(ctx.read(c).len(), 16);
    }

    #[test]
    fn scoped_reset_leaves_long_lived_allocations_intact() {
        let mut root = MemoryContext::with_kind("root", ContextKind::Session);
        let query = root.create_child("query", ContextKind::Query);
        let catalog = root.create_child("catalog", ContextKind::CatalogCache);

        let session_id = root.alloc(8).unwrap();
        let query_id = root.child_mut(query).unwrap().alloc(8).unwrap();
        let catalog_id = root.child_mut(catalog).unwrap().alloc(8).unwrap();
        root.child_mut(query)
            .unwrap()
            .write(query_id, b"query")
            .unwrap();
        root.child_mut(catalog)
            .unwrap()
            .write(catalog_id, b"catalog!")
            .unwrap();

        root.reset_scoped_children();

        assert_eq!(root.child(query).unwrap().total_bytes(), 0);
        assert_eq!(root.child(catalog).unwrap().total_bytes(), 8);
        assert_eq!(root.total_bytes(), 8);
        assert_eq!(root.tree_bytes(), 16);
        assert!(root.child(query).unwrap().try_read(query_id).is_err());
        assert_eq!(root.child(catalog).unwrap().read(catalog_id), b"catalog!");
        assert_eq!(root.read(session_id).len(), 8);
    }

    #[test]
    fn parent_limit_accounts_for_child_usage() {
        let mut root = MemoryContext::with_kind_and_limit("root", ContextKind::Session, 100);
        let child = root.create_child("query", ContextKind::Query);
        root.child_mut(child).unwrap().alloc(80).unwrap();
        assert_eq!(root.tree_bytes(), 80);

        match root.alloc(30) {
            Err(MemoryError::LimitExceeded {
                requested,
                used,
                limit,
            }) => {
                assert_eq!(requested, 30);
                assert_eq!(used, 80);
                assert_eq!(limit, 100);
            }
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
        assert_eq!(root.total_bytes(), 0);

        root.reset_scoped_children();
        assert_eq!(root.tree_bytes(), 0);
        root.alloc(30).unwrap();
        assert_eq!(root.total_bytes(), 30);
    }

    #[test]
    fn child_limit_failure_leaves_tree_unchanged() {
        let mut root = MemoryContext::with_kind_and_limit("root", ContextKind::Session, 16);
        let child = root.create_child("query", ContextKind::Query);
        let child = root.child_mut(child).unwrap();
        assert!(matches!(
            child.alloc(17),
            Err(MemoryError::LimitExceeded { .. })
        ));
        assert_eq!(child.total_bytes(), 0);
        assert_eq!(root.tree_bytes(), 0);
    }

    #[test]
    fn failed_allocation_leaves_bump_state_unchanged() {
        let mut ctx = MemoryContext::with_limit("steady", 8);
        let blocks_before = ctx.blocks.len();
        let slots_before = ctx.slot_len;
        let peak_before = ctx.peak_bytes;
        assert!(ctx.alloc(9).is_err());
        assert_eq!(ctx.blocks.len(), blocks_before);
        assert_eq!(ctx.slot_len, slots_before);
        assert_eq!(ctx.total_bytes(), 0);
        assert_eq!(ctx.allocation_count(), 0);
        assert_eq!(ctx.peak_bytes(), peak_before);
    }

    #[test]
    fn zeroize_on_drop_runs_for_sensitive_context() {
        let mut ctx = MemoryContext::new("sensitive");
        ctx.set_zeroize_on_drop(true);
        assert!(ctx.zeroize_on_drop());
        let probe = std::rc::Rc::new(std::cell::Cell::new(0));
        ctx.drop_probe = Some(std::rc::Rc::clone(&probe));
        let id = ctx.alloc(8).unwrap();
        ctx.write(id, b"secret!!").unwrap();
        drop(ctx);
        assert_eq!(probe.get(), 1);
    }

    #[test]
    fn zeroize_on_drop_skips_ordinary_context() {
        let mut ctx = MemoryContext::new("ordinary");
        let probe = std::rc::Rc::new(std::cell::Cell::new(0));
        ctx.drop_probe = Some(std::rc::Rc::clone(&probe));
        ctx.alloc(8).unwrap();
        drop(ctx);
        assert_eq!(probe.get(), 0);
    }

    #[test]
    fn reset_zeroized_overwrites_bump_storage() {
        let mut ctx = MemoryContext::new("zeroed-bump");
        let id = ctx.alloc(8).unwrap();
        ctx.write(id, b"secret!!").unwrap();
        ctx.reset_zeroized();
        assert!(ctx.blocks[0].data.iter().all(|byte| *byte == 0));
        assert!(ctx.try_read(id).is_err());
    }

    #[test]
    fn inline_vec_stays_inline_within_capacity() {
        let mut vec: InlineVec<u32, 4> = InlineVec::new();
        assert!(vec.is_empty());
        assert_eq!(vec.inline_capacity(), 4);
        for value in 0..4 {
            vec.push(value);
        }
        assert_eq!(vec.len(), 4);
        assert!(!vec.spilled());
        assert_eq!(vec.iter().copied().collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    }

    #[test]
    fn inline_vec_overflow_spills_to_heap() {
        let mut vec: InlineVec<u32, 2> = InlineVec::new();
        for value in 0..5 {
            vec.push(value);
        }
        assert_eq!(vec.len(), 5);
        assert!(vec.spilled());
        assert_eq!(vec.get(0), Some(&0));
        assert_eq!(vec.get(4), Some(&4));
        *vec.get_mut(4).unwrap() = 40;
        assert_eq!(vec.pop(), Some(40));
        assert_eq!(vec.pop(), Some(3));
        assert_eq!(vec.len(), 3);
        vec.clear();
        assert!(vec.is_empty());
        assert!(!vec.spilled());
    }

    #[test]
    fn scratch_arena_allocates_and_resets() {
        let mut arena: ScratchArena<64> = ScratchArena::new();
        assert_eq!(arena.remaining(), 64);
        let id = arena.allocate(8).unwrap();
        assert_eq!(id.len(), 8);
        arena.get_mut(id).unwrap().copy_from_slice(b"scratch!");
        assert_eq!(arena.get(id).unwrap(), b"scratch!");
        assert_eq!(arena.used(), 8);
        arena.reset();
        assert_eq!(arena.used(), 0);
        assert_eq!(arena.remaining(), 64);
    }

    #[test]
    fn scratch_arena_aligns_allocations() {
        let mut arena: ScratchArena<64> = ScratchArena::new();
        let first = arena.allocate(1).unwrap();
        let second = arena.allocate(1).unwrap();
        assert_eq!(first.offset() % ALIGN, 0);
        assert_eq!(second.offset() % ALIGN, 0);
        assert!(second.offset() >= first.offset() + ALIGN);
    }

    #[test]
    fn scratch_arena_oom_leaves_state_unchanged() {
        let mut arena: ScratchArena<8> = ScratchArena::new();
        let before = arena.used();
        assert!(matches!(
            arena.allocate(9),
            Err(MemoryError::OutOfMemory { requested: 9 })
        ));
        assert_eq!(arena.used(), before);
        assert!(arena.alloc(8).is_ok());
    }

    #[test]
    fn many_blocks_stress_with_tiny_block_size() {
        let mut ctx = MemoryContext::new("stress");
        ctx.bump_block_size = 64;
        let mut ids = Vec::new();
        for index in 0..1000usize {
            let len = (index % 32) + 1;
            let id = ctx.alloc(len).unwrap();
            let pattern = vec![(index % 251) as u8; len];
            ctx.write(id, &pattern).unwrap();
            ids.push((id, pattern));
        }
        for (id, pattern) in &ids {
            assert_eq!(ctx.read(*id), &pattern[..]);
        }
        let blocks = ctx.blocks.len();
        assert!(blocks > 1);

        ctx.reset();
        for index in 0..1000usize {
            let len = (index % 32) + 1;
            ctx.alloc(len).unwrap();
        }
        assert_eq!(ctx.blocks.len(), blocks);
    }

    #[test]
    fn large_fallback_splits_and_reuses_region() {
        let mut ctx = MemoryContext::with_kind("large", ContextKind::Session);
        let first = ctx.alloc(3000).unwrap();
        let arena_len = ctx.free_list.arena.len();
        assert!(arena_len >= 3000);
        ctx.free(first).unwrap();

        let second = ctx.alloc(2500).unwrap();
        assert_eq!(ctx.free_list.arena.len(), arena_len);
        let block = match slot_kind(&ctx, second) {
            SlotKind::FreeList { block } => block,
            other => panic!("expected free-list slot, got {other:?}"),
        };
        assert_eq!(ctx.free_list.blocks[block].offset, 0);
        assert!(ctx.free_list.blocks[block].len >= 2500);
        ctx.write(second, b"ok").unwrap();
        assert_eq!(&ctx.read(second)[..2], b"ok");
    }

    #[test]
    fn free_rejects_non_free_list_allocations() {
        let mut ctx = MemoryContext::new("cannot-free");
        let id = ctx.alloc(4).unwrap();
        assert!(matches!(ctx.free(id), Err(MemoryError::InvalidHandle)));
        assert_eq!(ctx.allocation_count(), 1);
    }

    #[test]
    fn kinds_report_scoped_and_long_lived() {
        assert!(ContextKind::Query.is_scoped());
        assert!(!ContextKind::Query.is_long_lived());
        assert!(ContextKind::Session.is_long_lived());
        assert!(ContextKind::CatalogCache.is_long_lived());
        let ctx = MemoryContext::with_kind("catalog", ContextKind::CatalogCache);
        assert_eq!(ctx.kind(), ContextKind::CatalogCache);
        assert!(!ctx.is_scoped());
    }

    #[test]
    fn context_usage_rolls_into_budget() {
        let budget = Arc::new(MemoryBudget::new(100));
        let mut ctx = MemoryContext::with_budget("budgeted", Arc::clone(&budget));
        assert_eq!(ctx.budget().unwrap().limit(), 100);

        ctx.alloc(40).unwrap();
        assert_eq!(budget.used(), 40);
        assert_eq!(budget.peak(), 40);

        ctx.reset();
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.peak(), 40);
    }

    #[test]
    fn child_usage_rolls_into_shared_budget() {
        let budget = Arc::new(MemoryBudget::new(100));
        let mut root =
            MemoryContext::with_kind_and_budget("root", ContextKind::Session, Arc::clone(&budget));
        let child = root.create_child("child", ContextKind::Query);
        root.child_mut(child).unwrap().alloc(30).unwrap();
        assert_eq!(budget.used(), 30);

        root.reset_scoped_children();
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn budget_rejects_context_allocation() {
        let budget = Arc::new(MemoryBudget::new(10));
        let mut ctx = MemoryContext::with_budget("budget-limited", Arc::clone(&budget));
        ctx.alloc(8).unwrap();
        assert!(matches!(
            ctx.alloc(3),
            Err(MemoryError::LimitExceeded {
                requested: 3,
                used: 8,
                limit: 10
            })
        ));
        assert_eq!(ctx.total_bytes(), 8);
        assert_eq!(budget.used(), 8);
    }

    #[test]
    fn set_budget_accounts_for_existing_usage() {
        let budget = Arc::new(MemoryBudget::new(100));
        let mut ctx = MemoryContext::new("attach");
        ctx.alloc(20).unwrap();

        ctx.set_budget(Some(Arc::clone(&budget))).unwrap();
        assert_eq!(budget.used(), 20);

        ctx.set_budget(None).unwrap();
        assert_eq!(budget.used(), 0);
        assert!(ctx.budget().is_none());
    }

    #[test]
    fn set_budget_failure_leaves_context_unchanged() {
        let small = Arc::new(MemoryBudget::new(5));
        let mut ctx = MemoryContext::new("attach-fail");
        ctx.alloc(6).unwrap();
        assert!(ctx.set_budget(Some(small)).is_err());
        assert!(ctx.budget().is_none());
    }

    #[test]
    fn context_drop_releases_budget() {
        let budget = Arc::new(MemoryBudget::new(100));
        {
            let mut ctx = MemoryContext::with_budget("dropped", Arc::clone(&budget));
            ctx.alloc(25).unwrap();
            assert_eq!(budget.used(), 25);
        }
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn memory_context_profile_records_counts_and_bytes() {
        let _guard = crate::profiler::profile_test_guard();
        let profiler = Profiler::global();
        profiler.reset();
        profiler.set_enabled(true);

        let mut ctx = MemoryContext::new("profiled");
        assert!(!ctx.is_profiling());
        ctx.profile(true);
        assert!(ctx.is_profiling());
        for _ in 0..10 {
            ctx.alloc(4).unwrap();
        }

        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].allocations, 10);
        assert_eq!(stats[0].bytes, 40);
        assert_eq!(stats[0].peak_bytes, 4);
    }

    #[test]
    fn memory_context_profile_disabled_records_nothing() {
        let _guard = crate::profiler::profile_test_guard();
        let profiler = Profiler::global();
        profiler.reset();
        profiler.set_enabled(true);

        let mut ctx = MemoryContext::new("unprofiled");
        ctx.alloc(16).unwrap();
        assert!(profiler.snapshot().is_empty());

        ctx.profile(true);
        ctx.alloc(16).unwrap();
        assert_eq!(profiler.snapshot().len(), 1);
        ctx.profile(false);
        ctx.alloc(16).unwrap();
        assert_eq!(profiler.snapshot()[0].allocations, 1);
    }

    #[test]
    fn track_caller_reports_the_caller_line() {
        let _guard = crate::profiler::profile_test_guard();
        let profiler = Profiler::global();
        profiler.reset();
        profiler.set_enabled(true);

        let mut ctx = MemoryContext::new("caller");
        ctx.profile(true);
        let expected_line = line!() + 1;
        ctx.alloc(8).unwrap();

        let stats = profiler.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].location.file, file!());
        assert_eq!(stats[0].location.line, expected_line);
        assert_ne!(
            stats[0].location.line, 0,
            "location must not come from the allocation implementation"
        );
    }
}
