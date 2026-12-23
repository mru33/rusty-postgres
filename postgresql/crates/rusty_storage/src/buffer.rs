//! Shared buffer pool with pin counting and clock-sweep replacement.
//!
//! The pool caches [`Page`]s keyed by [`BufferTag`]. A caller that wants a page
//! to stay resident pins it; the clock sweep only reuses slots with a pin count
//! of zero, giving recently used pages a second chance via a usage counter.
//!
//! [`BufferPool`] is split into a power-of-two number of shards. Each shard has
//! its own slots, [`Latch`](crate::latch::Latch), clock hand, write-back queue
//! and counters, so unrelated relations rarely contend on the same lock. A
//! tag's shard is selected by hashing its relation id, so every page of one
//! relation lands in the same shard while different relations spread across
//! the pool. Cross-shard operations such as flush, checkpoint and statistics
//! gather the per-shard results one shard at a time, never holding two shard
//! latches.
//!
//! Dirty pages are never silently dropped. When the sweep evicts a dirty
//! buffer it moves it to that shard's write-back queue, and
//! [`BufferPool::flush`] sends both resident dirty pages and queued pages to a
//! caller-supplied writer. With a [`WalWriterHandle`] installed, every dirty
//! page is preceded by a durable WAL record (or a flushed registered LSN), so
//! the write-ahead rule holds even across a crash.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::error::StorageError;
use crate::failpoint::{Failpoint, FailpointKind};
use crate::latch::{Latch, LatchWriteGuard};
use crate::page::Page;
use crate::wal::WalWriterHandle;

/// Number of clock-sweep "second chances" a buffer gets after use.
pub const USAGE_MAX: u32 = 5;

/// How long a buffer request waits for a pinned buffer to be released.
const BUFFER_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Identifies a slot inside a [`BufferPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufferId {
    shard: usize,
    slot: usize,
}

impl BufferId {
    fn new(shard: usize, slot: usize) -> Self {
        Self { shard, slot }
    }

    /// Returns the slot index inside the shard.
    #[must_use]
    pub fn index(self) -> usize {
        self.slot
    }

    /// Returns the shard that owns this buffer.
    #[must_use]
    pub fn shard_index(self) -> usize {
        self.shard
    }
}

/// Key identifying a cached page: relation id and block number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BufferTag {
    /// Relation identifier.
    pub rel: u32,
    /// Block number within the relation.
    pub block: u32,
}

impl BufferTag {
    /// Creates a tag for `block` of relation `rel`.
    #[must_use]
    pub fn new(rel: u32, block: u32) -> Self {
        Self { rel, block }
    }
}

/// Counters describing buffer-pool activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufferStats {
    /// Reads served from the cache.
    pub hits: u64,
    /// Reads that had to call the loader.
    pub misses: u64,
    /// Slots reused by the clock sweep.
    pub evictions: u64,
    /// Calls to [`BufferPool::write`].
    pub writes: u64,
}

impl BufferStats {
    fn add(&mut self, other: Self) {
        self.hits += other.hits;
        self.misses += other.misses;
        self.evictions += other.evictions;
        self.writes += other.writes;
    }
}

/// Options controlling buffer-pool memory behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufferPoolConfig {
    /// Ask the kernel to back the pool memory with huge pages.
    pub huge_pages: bool,
    /// Ask the kernel to fault the pool memory in ahead of first use.
    pub prefault: bool,
}

/// Result of one memory-advice request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryAdviceOutcome {
    /// The caller did not request this advice.
    #[default]
    NotRequested,
    /// The kernel accepted the advice.
    Applied,
    /// The pool memory is not an mmap region, so the advice cannot be applied.
    Unsupported,
    /// The kernel rejected the advice; the pool keeps its normal allocation.
    Failed,
}

/// Per-pool memory-advice results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryAdviceReport {
    /// Huge-page request outcome.
    pub huge_pages: MemoryAdviceOutcome,
    /// Prefault request outcome.
    pub prefault: MemoryAdviceOutcome,
}

fn apply_memory_advice(
    config: BufferPoolConfig,
    region: Option<&rusty_sys::Mmap>,
) -> MemoryAdviceReport {
    fn one(
        requested: bool,
        region: Option<&rusty_sys::Mmap>,
        advice: rusty_sys::MemoryAdvice,
    ) -> MemoryAdviceOutcome {
        if !requested {
            return MemoryAdviceOutcome::NotRequested;
        }
        match region {
            Some(region) => match rusty_sys::madvise(region, advice) {
                Ok(()) => MemoryAdviceOutcome::Applied,
                Err(_) => MemoryAdviceOutcome::Failed,
            },
            None => MemoryAdviceOutcome::Unsupported,
        }
    }
    MemoryAdviceReport {
        huge_pages: one(config.huge_pages, region, rusty_sys::MemoryAdvice::HugePage),
        prefault: one(config.prefault, region, rusty_sys::MemoryAdvice::WillNeed),
    }
}

#[derive(Debug)]
struct BufferSlot {
    tag: Option<BufferTag>,
    page: Page,
    usage_count: u32,
    pin_count: AtomicU32,
    dirty: bool,
    lsn: u64,
    version: u64,
}

#[derive(Debug)]
struct WritebackEntry {
    tag: BufferTag,
    page: Page,
    lsn: u64,
}

#[derive(Debug)]
struct ShardInner {
    slots: Vec<BufferSlot>,
    index: HashMap<BufferTag, usize>,
    clock_hand: usize,
    writeback: VecDeque<WritebackEntry>,
    stats: BufferStats,
}

impl ShardInner {
    fn new(capacity: usize) -> Self {
        let slots = (0..capacity)
            .map(|_| BufferSlot {
                tag: None,
                page: Page::new(),
                usage_count: 0,
                pin_count: AtomicU32::new(0),
                dirty: false,
                lsn: 0,
                version: 0,
            })
            .collect();
        Self {
            slots,
            index: HashMap::new(),
            clock_hand: 0,
            writeback: VecDeque::new(),
            stats: BufferStats::default(),
        }
    }

    /// Chooses a victim slot, queueing its page for write-back if dirty.
    fn evict_one(&mut self) -> Result<usize, StorageError> {
        let capacity = self.slots.len();
        if capacity == 0 {
            return Err(StorageError::OutOfBuffers);
        }
        let max_scans = capacity * (USAGE_MAX as usize + 2);
        for _ in 0..max_scans {
            let index = self.clock_hand;
            self.clock_hand = (self.clock_hand + 1) % capacity;

            let slot = &mut self.slots[index];
            if slot.pin_count.load(Ordering::SeqCst) > 0 {
                continue;
            }
            if slot.usage_count > 0 {
                slot.usage_count -= 1;
                continue;
            }
            let evicted = slot.tag.take();
            let dirty_page = if slot.dirty {
                Some((slot.page.clone(), slot.lsn))
            } else {
                None
            };
            slot.dirty = false;
            slot.lsn = 0;

            if let Some(tag) = evicted {
                self.index.remove(&tag);
                if let Some((page, lsn)) = dirty_page {
                    self.writeback.push_back(WritebackEntry { tag, page, lsn });
                }
                self.stats.evictions += 1;
            }
            return Ok(index);
        }
        Err(StorageError::OutOfBuffers)
    }
}

/// One independently latched shard.
///
/// The 64-byte alignment and padding keep neighbouring shards' latch words and
/// counters on separate cache lines.
#[repr(align(64))]
#[derive(Debug)]
struct Shard {
    inner: Latch<ShardInner>,
}

/// Result of a [`BufferPool::checkpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    /// LSN from which recovery must replay after a crash.
    pub redo_lsn: u64,
    /// Durable WAL LSN when the checkpoint finished.
    pub end_lsn: u64,
    /// Number of pages written by this checkpoint.
    pub flushed: usize,
}

/// A fixed-capacity cache of pages.
#[derive(Debug)]
pub struct BufferPool {
    shards: Vec<Shard>,
    shard_mask: usize,
    capacity: usize,
    config: BufferPoolConfig,
    memory_advice: MemoryAdviceReport,
    wal: Option<WalWriterHandle>,
    failpoint: Latch<Option<Arc<dyn Failpoint>>>,
    last_checkpoint: Latch<Option<Checkpoint>>,
}

impl BufferPool {
    /// Creates a pool with `capacity` buffers and the default configuration.
    ///
    /// A capacity of zero is allowed; every [`read`](Self::read) then fails
    /// with [`StorageError::OutOfBuffers`].
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::with_config(capacity, BufferPoolConfig::default())
    }

    /// Creates a pool with `capacity` buffers and explicit memory options.
    ///
    /// The pool is split into `capacity.next_power_of_two()` shards. Slots are
    /// shared evenly. A pool of one or two buffers keeps that many slots in
    /// every shard so the clock sweep still has a full window; larger pools
    /// divide their capacity, and every shard receives at least one slot.
    #[must_use]
    pub fn with_config(capacity: usize, config: BufferPoolConfig) -> Self {
        let shard_count = capacity.next_power_of_two();
        let mut slot_counts = vec![0usize; shard_count];
        if capacity > 0 {
            let floor = if capacity <= 2 { capacity } else { 1 };
            for count in &mut slot_counts {
                *count = (capacity / shard_count).max(floor);
            }
            let assigned: usize = slot_counts.iter().sum();
            let mut extra = capacity.saturating_sub(assigned);
            for count in &mut slot_counts {
                if extra == 0 {
                    break;
                }
                *count += 1;
                extra -= 1;
            }
        }
        let shards = slot_counts
            .into_iter()
            .map(|slots| Shard {
                inner: Latch::new(ShardInner::new(slots)),
            })
            .collect();
        let memory_advice = apply_memory_advice(config, None);
        Self {
            shards,
            shard_mask: shard_count - 1,
            capacity,
            config,
            memory_advice,
            wal: None,
            failpoint: Latch::new(None),
            last_checkpoint: Latch::new(None),
        }
    }

    /// Installs a WAL handle used to enforce the write-ahead rule.
    #[must_use]
    pub fn with_wal(mut self, wal: WalWriterHandle) -> Self {
        self.wal = Some(wal);
        self
    }

    /// Installs or clears the crash-simulation hook.
    pub fn set_failpoint(&self, failpoint: Option<Arc<dyn Failpoint>>) {
        *self.failpoint.write() = failpoint;
    }

    /// Returns the pool configuration.
    #[must_use]
    pub fn config(&self) -> BufferPoolConfig {
        self.config
    }

    /// Returns the memory-advice results recorded at construction.
    #[must_use]
    pub fn memory_advice(&self) -> MemoryAdviceReport {
        self.memory_advice
    }

    /// Returns the durable WAL LSN, or zero without a WAL.
    #[must_use]
    pub fn wal_durable_lsn(&self) -> u64 {
        self.wal.as_ref().map_or(0, WalWriterHandle::durable_lsn)
    }

    /// Returns the last recorded checkpoint.
    #[must_use]
    pub fn last_checkpoint(&self) -> Option<Checkpoint> {
        *self.last_checkpoint.read()
    }

    /// Returns the configured capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of shards.
    #[must_use]
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    fn shard_for(&self, tag: BufferTag) -> usize {
        let mut hash = u64::from(tag.rel).wrapping_mul(0x9E37_79B1_85EB_CA87);
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        hash ^= hash >> 33;
        (hash as usize) & self.shard_mask
    }

    fn lock_shard(&self, shard: usize) -> LatchWriteGuard<'_, ShardInner> {
        self.shards[shard].inner.write()
    }

    fn buffer(&self, id: BufferId) -> Result<LatchWriteGuard<'_, ShardInner>, StorageError> {
        let shard = self.shards.get(id.shard).ok_or_else(|| {
            StorageError::Corrupt(format!("buffer shard {} is out of range", id.shard))
        })?;
        let inner = shard.inner.write();
        if id.slot >= inner.slots.len() {
            return Err(StorageError::Corrupt(format!(
                "buffer slot {} is out of range in shard {}",
                id.slot, id.shard
            )));
        }
        Ok(inner)
    }

    /// Returns the number of slots currently holding a page.
    #[must_use]
    pub fn resident_count(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.inner.read().index.len())
            .sum()
    }

    /// Returns the number of dirty pages waiting in write-back queues.
    #[must_use]
    pub fn writeback_len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.inner.read().writeback.len())
            .sum()
    }

    /// Returns a snapshot of the pool counters summed over every shard.
    #[must_use]
    pub fn stats(&self) -> BufferStats {
        let mut total = BufferStats::default();
        for shard in &self.shards {
            total.add(shard.inner.read().stats);
        }
        total
    }

    /// Returns `true` when `tag` is resident.
    #[must_use]
    pub fn contains(&self, tag: BufferTag) -> bool {
        let shard = self.shard_for(tag);
        self.shards[shard].inner.read().index.contains_key(&tag)
    }

    /// Reads `tag` through the cache, calling `loader` on a miss.
    ///
    /// The returned buffer is **pinned**; the caller must call
    /// [`unpin`](Self::unpin) when finished. `loader` runs without the shard
    /// latch held and must not re-enter the pool.
    ///
    /// # Errors
    ///
    /// Returns the loader's error, or [`StorageError::OutOfBuffers`] when every
    /// buffer in the tag's shard is pinned.
    pub fn read<F>(&self, tag: BufferTag, loader: F) -> Result<BufferId, StorageError>
    where
        F: FnOnce(BufferTag) -> Result<Page, StorageError>,
    {
        let shard = self.shard_for(tag);
        {
            let mut inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                inner.slots[index].usage_count = USAGE_MAX;
                inner.slots[index].pin_count.fetch_add(1, Ordering::SeqCst);
                inner.stats.hits += 1;
                return Ok(BufferId::new(shard, index));
            }
            inner.stats.misses += 1;
        }

        let page = loader(tag)?;
        let lsn = page.lsn();

        let mut inner = self.lock_shard(shard);
        if let Some(&index) = inner.index.get(&tag) {
            inner.slots[index].usage_count = USAGE_MAX;
            inner.slots[index].pin_count.fetch_add(1, Ordering::SeqCst);
            inner.stats.hits += 1;
            return Ok(BufferId::new(shard, index));
        }
        drop(inner);

        let deadline = Instant::now() + BUFFER_WAIT_TIMEOUT;
        loop {
            let mut inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                inner.slots[index].usage_count = USAGE_MAX;
                inner.slots[index].pin_count.fetch_add(1, Ordering::SeqCst);
                inner.stats.hits += 1;
                return Ok(BufferId::new(shard, index));
            }
            match inner.evict_one() {
                Ok(index) => {
                    {
                        let slot = &mut inner.slots[index];
                        slot.tag = Some(tag);
                        slot.page = page;
                        slot.usage_count = USAGE_MAX;
                        slot.pin_count.store(1, Ordering::SeqCst);
                        slot.dirty = false;
                        slot.lsn = lsn;
                        slot.version = slot.version.wrapping_add(1);
                    }
                    inner.index.insert(tag, index);
                    return Ok(BufferId::new(shard, index));
                }
                Err(StorageError::OutOfBuffers) => {}
                Err(err) => return Err(err),
            }
            drop(inner);
            if Instant::now() >= deadline {
                return Err(StorageError::OutOfBuffers);
            }
            std::thread::yield_now();
        }
    }

    /// Stores `page` for `tag`, marking the buffer dirty.
    ///
    /// The returned buffer is pinned; call [`unpin`](Self::unpin) when done.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::OutOfBuffers`] when a new buffer is needed and
    /// every buffer in the tag's shard is pinned.
    pub fn write(&self, tag: BufferTag, page: Page) -> Result<BufferId, StorageError> {
        let shard = self.shard_for(tag);
        let page_lsn = page.lsn();
        self.lock_shard(shard).stats.writes += 1;
        let deadline = Instant::now() + BUFFER_WAIT_TIMEOUT;
        loop {
            let mut inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                let slot = &mut inner.slots[index];
                slot.page = page;
                slot.dirty = true;
                slot.usage_count = USAGE_MAX;
                slot.pin_count.fetch_add(1, Ordering::SeqCst);
                slot.lsn = page_lsn;
                slot.version = slot.version.wrapping_add(1);
                return Ok(BufferId::new(shard, index));
            }
            match inner.evict_one() {
                Ok(index) => {
                    {
                        let slot = &mut inner.slots[index];
                        slot.tag = Some(tag);
                        slot.page = page;
                        slot.usage_count = USAGE_MAX;
                        slot.pin_count.store(1, Ordering::SeqCst);
                        slot.dirty = true;
                        slot.lsn = page_lsn;
                        slot.version = slot.version.wrapping_add(1);
                    }
                    inner.index.insert(tag, index);
                    return Ok(BufferId::new(shard, index));
                }
                Err(StorageError::OutOfBuffers) => {}
                Err(err) => return Err(err),
            }
            drop(inner);
            if Instant::now() >= deadline {
                return Err(StorageError::OutOfBuffers);
            }
            std::thread::yield_now();
        }
    }

    /// Marks a resident buffer dirty and records the WAL LSN that must be
    /// durable before it can be written back.
    ///
    /// This is the normal path for a page changed by a logged operation: the
    /// caller appends the WAL record, then registers its end LSN here.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] when `tag` is not resident.
    pub fn register_dirty(&self, tag: BufferTag, lsn: u64) -> Result<BufferId, StorageError> {
        let shard = self.shard_for(tag);
        let mut inner = self.lock_shard(shard);
        let index = *inner.index.get(&tag).ok_or_else(|| {
            StorageError::Corrupt(format!(
                "cannot register a WAL record for non-resident tag {tag:?}"
            ))
        })?;
        let slot = &mut inner.slots[index];
        slot.dirty = true;
        slot.lsn = lsn;
        if slot.page.lsn() < lsn {
            slot.page.set_lsn(lsn);
        }
        slot.usage_count = USAGE_MAX;
        slot.version = slot.version.wrapping_add(1);
        Ok(BufferId::new(shard, index))
    }

    /// Pins a buffer, preventing the clock sweep from reusing it.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn pin(&self, id: BufferId) -> Result<(), StorageError> {
        let inner = self.buffer(id)?;
        let slot = &inner.slots[id.slot];
        slot.pin_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Releases one pin.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id or when the
    /// buffer has no pin to release.
    pub fn unpin(&self, id: BufferId) -> Result<(), StorageError> {
        let inner = self.buffer(id)?;
        let slot = &inner.slots[id.slot];
        if !release_pin(&slot.pin_count) {
            return Err(StorageError::Corrupt(format!(
                "buffer {} is not pinned",
                id.slot
            )));
        }
        Ok(())
    }

    /// Returns the pin count of a buffer.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn pin_count(&self, id: BufferId) -> Result<u32, StorageError> {
        let inner = self.buffer(id)?;
        Ok(inner.slots[id.slot].pin_count.load(Ordering::SeqCst))
    }

    /// Returns the clock-sweep usage count of a buffer.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn usage_count(&self, id: BufferId) -> Result<u32, StorageError> {
        let inner = self.buffer(id)?;
        Ok(inner.slots[id.slot].usage_count)
    }

    /// Returns whether a buffer is dirty.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn is_dirty(&self, id: BufferId) -> Result<bool, StorageError> {
        let inner = self.buffer(id)?;
        Ok(inner.slots[id.slot].dirty)
    }

    /// Marks a buffer dirty.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn mark_dirty(&self, id: BufferId) -> Result<(), StorageError> {
        let mut inner = self.buffer(id)?;
        let slot = &mut inner.slots[id.slot];
        slot.dirty = true;
        slot.version = slot.version.wrapping_add(1);
        Ok(())
    }

    /// Returns a copy of a buffer's page.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn page(&self, id: BufferId) -> Result<Page, StorageError> {
        let inner = self.buffer(id)?;
        Ok(inner.slots[id.slot].page.clone())
    }

    /// Runs `f` on a buffer's page while the shard latch is held.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn with_page<R>(
        &self,
        id: BufferId,
        f: impl FnOnce(&Page) -> R,
    ) -> Result<R, StorageError> {
        let inner = self.buffer(id)?;
        Ok(f(&inner.slots[id.slot].page))
    }

    /// Writes back every dirty buffer and queued page through `writer`.
    ///
    /// Queued pages are written before resident pages: the queue holds older
    /// versions that were evicted earlier, so writing them first preserves the
    /// final order of versions for a tag.
    ///
    /// With a WAL installed, each page's registered LSN (or a freshly appended
    /// full-page image) is flushed before `writer` runs. `writer` runs without
    /// the shard latch held, while the page being written stays pinned.
    /// Returns the number of pages written.
    ///
    /// # Errors
    ///
    /// Propagates the writer's or WAL's error. Pages that were not written stay
    /// dirty (or queued) so a later flush can retry them.
    pub fn flush<F>(&self, mut writer: F) -> Result<usize, StorageError>
    where
        F: FnMut(BufferTag, &Page) -> Result<(), StorageError>,
    {
        let wal = self.wal.as_ref();
        let failpoint = self.failpoint.read().clone();
        let mut flushed = 0;
        for shard in 0..self.shards.len() {
            flushed += self.flush_shard(shard, &mut writer, wal, failpoint.as_deref())?;
        }
        Ok(flushed)
    }

    /// Flushes every dirty buffer, then records the redo LSN.
    ///
    /// `redo_lsn` is the durable WAL position when the checkpoint started, so
    /// recovery can replay everything after it. The checkpoint is only recorded
    /// when the flush and the simulated fsync barrier both succeed.
    ///
    /// # Errors
    ///
    /// Propagates the writer's, WAL's or failpoint's error.
    pub fn checkpoint<F>(&self, mut writer: F) -> Result<Checkpoint, StorageError>
    where
        F: FnMut(BufferTag, &Page) -> Result<(), StorageError>,
    {
        let redo_lsn = self.wal_durable_lsn();
        let wal = self.wal.as_ref();
        let failpoint = self.failpoint.read().clone();
        let mut flushed = 0;
        for shard in 0..self.shards.len() {
            flushed += self.flush_shard(shard, &mut writer, wal, failpoint.as_deref())?;
        }
        hit_failpoint(failpoint.as_deref(), FailpointKind::DuringFsync)?;
        let end_lsn = self.wal_durable_lsn();
        let checkpoint = Checkpoint {
            redo_lsn,
            end_lsn,
            flushed,
        };
        *self.last_checkpoint.write() = Some(checkpoint);
        Ok(checkpoint)
    }

    /// Writes back one tag if it is dirty or queued.
    ///
    /// Returns `true` when a page was written.
    ///
    /// # Errors
    ///
    /// Propagates the writer's or WAL's error, leaving the page dirty or
    /// queued.
    pub fn flush_one<F>(&self, tag: BufferTag, writer: F) -> Result<bool, StorageError>
    where
        F: FnOnce(BufferTag, &Page) -> Result<(), StorageError>,
    {
        let shard = self.shard_for(tag);
        let wal = self.wal.as_ref();
        let failpoint = self.failpoint.read().clone();
        let mut writer = Some(writer);

        let resident = {
            let inner = self.lock_shard(shard);
            match inner.index.get(&tag).copied() {
                Some(index) if inner.slots[index].dirty => {
                    inner.slots[index].pin_count.fetch_add(1, Ordering::SeqCst);
                    let slot = &inner.slots[index];
                    Some((index, slot.page.clone(), slot.lsn, slot.version))
                }
                Some(_) => return Ok(false),
                None => None,
            }
        };

        if let Some((index, mut page, mut lsn, version)) = resident {
            let guard = PinnedBuffer {
                pool: self,
                shard,
                slot: index,
            };
            let result = (|| {
                prepare_wal(wal, failpoint.as_deref(), tag, &mut page, &mut lsn)?;
                hit_failpoint(failpoint.as_deref(), FailpointKind::DuringDataWrite)?;
                writer.take().expect("the writer is called once")(tag, &page)?;
                Ok(())
            })();
            drop(guard);
            if result.is_ok() {
                let mut inner = self.lock_shard(shard);
                let slot = &mut inner.slots[index];
                if slot.tag == Some(tag) && slot.version == version {
                    slot.dirty = false;
                    slot.lsn = lsn;
                    if slot.page.lsn() < lsn {
                        slot.page.set_lsn(lsn);
                    }
                }
            }
            return result.map(|()| true);
        }

        let queued = {
            let mut inner = self.lock_shard(shard);
            inner
                .writeback
                .iter()
                .position(|entry| entry.tag == tag)
                .map(|position| {
                    (
                        position,
                        inner
                            .writeback
                            .remove(position)
                            .expect("the position came from the queue"),
                    )
                })
        };
        let Some((position, mut entry)) = queued else {
            return Ok(false);
        };
        let result = (|| {
            prepare_wal(
                wal,
                failpoint.as_deref(),
                tag,
                &mut entry.page,
                &mut entry.lsn,
            )?;
            hit_failpoint(failpoint.as_deref(), FailpointKind::DuringDataWrite)?;
            writer.take().expect("the writer is called once")(tag, &entry.page)?;
            Ok(())
        })();
        if result.is_err() {
            self.lock_shard(shard).writeback.insert(position, entry);
        }
        result.map(|()| true)
    }

    fn flush_shard<F>(
        &self,
        shard: usize,
        writer: &mut F,
        wal: Option<&WalWriterHandle>,
        failpoint: Option<&dyn Failpoint>,
    ) -> Result<usize, StorageError>
    where
        F: FnMut(BufferTag, &Page) -> Result<(), StorageError>,
    {
        let mut flushed = 0;

        let queued = self.lock_shard(shard).writeback.len();
        for _ in 0..queued {
            let entry = self.lock_shard(shard).writeback.pop_front();
            let Some(mut entry) = entry else {
                break;
            };
            if let Err(err) =
                prepare_wal(wal, failpoint, entry.tag, &mut entry.page, &mut entry.lsn)
            {
                self.lock_shard(shard).writeback.push_front(entry);
                return Err(err);
            }
            if let Err(err) = hit_failpoint(failpoint, FailpointKind::DuringDataWrite) {
                self.lock_shard(shard).writeback.push_front(entry);
                return Err(err);
            }
            if let Err(err) = writer(entry.tag, &entry.page) {
                self.lock_shard(shard).writeback.push_front(entry);
                return Err(err);
            }
            flushed += 1;
        }

        let slots = self.shards[shard].inner.read().slots.len();
        for index in 0..slots {
            let job = {
                let mut inner = self.lock_shard(shard);
                let slot = &mut inner.slots[index];
                match slot.tag {
                    Some(tag) if slot.dirty => {
                        slot.pin_count.fetch_add(1, Ordering::SeqCst);
                        Some((tag, slot.page.clone(), slot.lsn, slot.version))
                    }
                    _ => None,
                }
            };
            let Some((tag, mut page, mut lsn, version)) = job else {
                continue;
            };
            let guard = PinnedBuffer {
                pool: self,
                shard,
                slot: index,
            };
            let result: Result<(), StorageError> = (|| {
                prepare_wal(wal, failpoint, tag, &mut page, &mut lsn)?;
                hit_failpoint(failpoint, FailpointKind::DuringDataWrite)?;
                writer(tag, &page)?;
                Ok(())
            })();
            drop(guard);
            if result.is_ok() {
                let mut inner = self.lock_shard(shard);
                let slot = &mut inner.slots[index];
                if slot.tag == Some(tag) && slot.version == version {
                    slot.dirty = false;
                    slot.lsn = lsn;
                    if slot.page.lsn() < lsn {
                        slot.page.set_lsn(lsn);
                    }
                }
            }
            result?;
            flushed += 1;
        }
        Ok(flushed)
    }
}

/// A pin held for the duration of an in-flight buffer write.
struct PinnedBuffer<'a> {
    pool: &'a BufferPool,
    shard: usize,
    slot: usize,
}

impl Drop for PinnedBuffer<'_> {
    fn drop(&mut self) {
        let inner = self.pool.shards[self.shard].inner.write();
        release_pin(&inner.slots[self.slot].pin_count);
    }
}

fn release_pin(counter: &AtomicU32) -> bool {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        if current == 0 {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current - 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn hit_failpoint(
    failpoint: Option<&dyn Failpoint>,
    kind: FailpointKind,
) -> Result<(), StorageError> {
    match failpoint {
        Some(failpoint) => failpoint.hit(kind),
        None => Ok(()),
    }
}

fn prepare_wal(
    wal: Option<&WalWriterHandle>,
    failpoint: Option<&dyn Failpoint>,
    tag: BufferTag,
    page: &mut Page,
    lsn: &mut u64,
) -> Result<(), StorageError> {
    let Some(wal) = wal else {
        return Ok(());
    };
    if *lsn == 0 {
        let appended = wal.append_full_page_image(tag, page)?;
        *lsn = appended;
        page.set_lsn(appended);
    }
    wal.flush_upto(*lsn)?;
    hit_failpoint(failpoint, FailpointKind::AfterWalFlush)
}
#[cfg(test)]
mod tests {
    use super::{
        BufferPool, BufferPoolConfig, BufferStats, BufferTag, MemoryAdviceOutcome, Shard,
        USAGE_MAX, apply_memory_advice,
    };
    use crate::error::StorageError;
    use crate::page::Page;
    use crate::test_support::TempDir;
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::fd::AsRawFd;

    fn tag(block: u32) -> BufferTag {
        BufferTag::new(1, block)
    }

    fn load(tag: BufferTag) -> Result<Page, StorageError> {
        let mut page = Page::new();
        page.init();
        page.set_lsn((u64::from(tag.rel) << 32) | u64::from(tag.block));
        Ok(page)
    }

    fn dirty_page(lsn: u64) -> Page {
        let mut page = Page::new();
        page.init();
        page.set_lsn(lsn);
        page
    }

    #[test]
    fn repeated_reads_hit_the_cache() {
        let pool = BufferPool::new(4);
        let id1 = pool.read(tag(0), load).unwrap();
        pool.unpin(id1).unwrap();
        let id2 = pool
            .read(tag(0), |_| {
                Err(StorageError::Corrupt("unexpected loader call".into()))
            })
            .unwrap();
        assert_eq!(id1, id2);
        pool.unpin(id2).unwrap();
        assert_eq!(
            pool.stats(),
            BufferStats {
                hits: 1,
                misses: 1,
                evictions: 0,
                writes: 0,
            }
        );
    }

    #[test]
    fn read_pins_and_pin_counts_are_balanced() {
        let pool = BufferPool::new(1);
        let id = pool.read(tag(0), load).unwrap();
        assert_eq!(pool.pin_count(id).unwrap(), 1);
        pool.pin(id).unwrap();
        assert_eq!(pool.pin_count(id).unwrap(), 2);
        pool.unpin(id).unwrap();
        assert_eq!(pool.pin_count(id).unwrap(), 1);
        pool.unpin(id).unwrap();
        assert_eq!(pool.pin_count(id).unwrap(), 0);
        assert!(matches!(pool.unpin(id), Err(StorageError::Corrupt(_))));
    }

    #[test]
    fn pin_prevents_eviction() {
        let pool = BufferPool::new(2);
        let a = pool.read(tag(0), load).unwrap();
        let b = pool.read(tag(1), load).unwrap();
        pool.unpin(b).unwrap();
        let c = pool.read(tag(2), load).unwrap();

        assert!(pool.contains(tag(0)));
        assert!(!pool.contains(tag(1)));
        assert!(pool.contains(tag(2)));

        pool.unpin(a).unwrap();
        pool.unpin(c).unwrap();
    }

    #[test]
    fn clock_sweep_keeps_resident_set_at_capacity() {
        let pool = BufferPool::new(2);
        for block in 0..5 {
            let id = pool.read(tag(block), load).unwrap();
            pool.unpin(id).unwrap();
        }
        assert_eq!(pool.resident_count(), 2);
        assert_eq!(pool.stats().evictions, 3);
    }

    #[test]
    fn all_pinned_buffers_report_out_of_buffers() {
        let pool = BufferPool::new(1);
        let a = pool.read(tag(0), load).unwrap();
        assert!(matches!(
            pool.read(tag(1), load),
            Err(StorageError::OutOfBuffers)
        ));
        pool.unpin(a).unwrap();
    }

    #[test]
    fn zero_capacity_pool_cannot_read() {
        let pool = BufferPool::new(0);
        assert_eq!(pool.capacity(), 0);
        assert!(matches!(
            pool.read(tag(0), load),
            Err(StorageError::OutOfBuffers)
        ));
        assert!(matches!(
            pool.write(tag(0), dirty_page(1)),
            Err(StorageError::OutOfBuffers)
        ));
    }

    #[test]
    fn dirty_pages_flush_through_the_writer() {
        let pool = BufferPool::new(2);
        let id = pool.write(tag(0), dirty_page(5)).unwrap();
        assert!(pool.is_dirty(id).unwrap());

        let mut seen = Vec::new();
        let written = pool
            .flush(|tag, page| {
                seen.push((tag, page.lsn()));
                Ok(())
            })
            .unwrap();

        assert_eq!(written, 1);
        assert_eq!(seen, vec![(tag(0), 5)]);
        assert!(!pool.is_dirty(id).unwrap());
        assert_eq!(pool.flush(|_, _| Ok(())).unwrap(), 0);
        pool.unpin(id).unwrap();
    }

    #[test]
    fn write_then_read_returns_the_new_page() {
        let pool = BufferPool::new(2);
        let id = pool.write(tag(0), dirty_page(7)).unwrap();
        pool.unpin(id).unwrap();
        let read = pool
            .read(tag(0), |_| {
                Err(StorageError::Corrupt("unexpected loader call".into()))
            })
            .unwrap();
        assert_eq!(pool.page(read).unwrap().lsn(), 7);
        pool.unpin(read).unwrap();
    }

    #[test]
    fn evicted_dirty_page_is_queued_and_flushed() {
        let pool = BufferPool::new(1);
        let id = pool.write(tag(0), dirty_page(99)).unwrap();
        pool.unpin(id).unwrap();
        let other = pool.read(tag(1), load).unwrap();
        pool.unpin(other).unwrap();

        assert_eq!(pool.writeback_len(), 1);
        let mut seen = Vec::new();
        let written = pool
            .flush(|tag, page| {
                seen.push((tag, page.lsn()));
                Ok(())
            })
            .unwrap();
        assert_eq!(written, 1);
        assert_eq!(seen, vec![(tag(0), 99)]);
        assert_eq!(pool.writeback_len(), 0);
    }

    #[test]
    fn loader_errors_do_not_consume_a_slot() {
        let pool = BufferPool::new(1);
        assert!(matches!(
            pool.read(tag(0), |_| Err(StorageError::Corrupt("nope".into()))),
            Err(StorageError::Corrupt(_))
        ));
        assert_eq!(pool.resident_count(), 0);
        assert_eq!(pool.stats().misses, 1);
    }

    #[test]
    fn write_updates_an_existing_buffer_in_place() {
        let pool = BufferPool::new(2);
        let first = pool.write(tag(0), dirty_page(1)).unwrap();
        pool.unpin(first).unwrap();
        let second = pool.write(tag(0), dirty_page(2)).unwrap();
        assert_eq!(first, second);
        assert_eq!(pool.page(second).unwrap().lsn(), 2);
        assert_eq!(pool.resident_count(), 1);
        pool.unpin(second).unwrap();
    }

    #[test]
    fn flush_one_targets_a_single_tag() {
        let pool = BufferPool::new(1);
        let id = pool.write(tag(0), dirty_page(3)).unwrap();
        pool.unpin(id).unwrap();
        let mut seen = None;
        assert!(
            pool.flush_one(tag(0), |tag, page| {
                seen = Some((tag, page.lsn()));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(seen, Some((tag(0), 3)));
        assert!(!pool.flush_one(tag(0), |_, _| Ok(())).unwrap());
    }

    #[test]
    fn usage_count_starts_at_max_and_decays_on_sweep() {
        let pool = BufferPool::new(1);
        let id = pool.read(tag(0), load).unwrap();
        assert_eq!(pool.usage_count(id).unwrap(), USAGE_MAX);
        pool.unpin(id).unwrap();
        let other = pool.read(tag(1), load).unwrap();
        pool.unpin(other).unwrap();
        assert!(!pool.contains(tag(0)));
    }

    fn shard_map(pool: &BufferPool, relations: impl IntoIterator<Item = u32>) -> Vec<(u32, usize)> {
        let mut map = Vec::new();
        for rel in relations {
            let id = pool.read(BufferTag::new(rel, 0), load).unwrap();
            map.push((rel, id.shard_index()));
            pool.unpin(id).unwrap();
        }
        map
    }

    fn distinct_relations(pool: &BufferPool, count: usize) -> Vec<u32> {
        let mut seen = BTreeSet::new();
        let mut chosen = Vec::new();
        for (rel, shard) in shard_map(pool, 1..=256) {
            if seen.insert(shard) {
                chosen.push(rel);
                if chosen.len() == count {
                    break;
                }
            }
        }
        assert_eq!(chosen.len(), count);
        chosen
    }

    #[test]
    fn shard_count_is_next_power_of_two() {
        assert_eq!(BufferPool::new(0).shard_count(), 1);
        assert_eq!(BufferPool::new(1).shard_count(), 1);
        assert_eq!(BufferPool::new(2).shard_count(), 2);
        assert_eq!(BufferPool::new(3).shard_count(), 4);
        assert_eq!(BufferPool::new(5).shard_count(), 8);
        assert_eq!(BufferPool::new(8).shard_count(), 8);
        assert_eq!(BufferPool::new(9).shard_count(), 16);
    }

    #[test]
    fn same_relation_pages_share_a_shard() {
        let pool = BufferPool::new(8);
        let first = pool.read(BufferTag::new(1, 0), load).unwrap();
        let shard = first.shard_index();
        pool.unpin(first).unwrap();
        let second = pool.read(BufferTag::new(1, 99), load).unwrap();
        assert_eq!(shard, second.shard_index());
        assert!(shard < pool.shard_count());
        pool.unpin(second).unwrap();
    }

    #[test]
    fn different_relations_spread_across_shards() {
        let pool = BufferPool::new(8);
        let shards: BTreeSet<_> = shard_map(&pool, 1..=64)
            .into_iter()
            .map(|(_, shard)| shard)
            .collect();
        assert!(shards.len() > 1, "all relations landed in one shard");
    }

    #[test]
    fn per_shard_eviction_is_independent() {
        let probe = BufferPool::new(8);
        let mut groups: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
        for (rel, shard) in shard_map(&probe, 1..=128) {
            groups.entry(shard).or_default().push(rel);
        }
        let (&shard_a, pair) = groups
            .iter()
            .find(|(_, relations)| relations.len() >= 2)
            .expect("pigeonhole guarantees a shard with two relations");
        let (ra, rb) = (pair[0], pair[1]);
        let (_, other) = groups
            .iter()
            .find(|(shard, _)| **shard != shard_a)
            .expect("more than one shard is used");
        let rc = other[0];

        let pool = BufferPool::new(8);
        let a = pool.read(BufferTag::new(ra, 0), load).unwrap();
        pool.unpin(a).unwrap();
        let c = pool.read(BufferTag::new(rc, 0), load).unwrap();
        pool.unpin(c).unwrap();
        assert!(pool.contains(BufferTag::new(ra, 0)));
        assert!(pool.contains(BufferTag::new(rc, 0)));

        let b = pool.read(BufferTag::new(rb, 0), load).unwrap();
        pool.unpin(b).unwrap();
        assert!(pool.contains(BufferTag::new(rb, 0)));
        assert!(!pool.contains(BufferTag::new(ra, 0)));
        assert!(pool.contains(BufferTag::new(rc, 0)));
    }

    #[test]
    fn flush_gathers_every_shard() {
        let pool = BufferPool::new(8);
        for rel in 1..=8 {
            let id = pool
                .write(BufferTag::new(rel, 0), dirty_page(u64::from(rel)))
                .unwrap();
            pool.unpin(id).unwrap();
        }
        let mut seen = BTreeSet::new();
        let flushed = pool
            .flush(|tag, page| {
                seen.insert((tag.rel, page.lsn()));
                Ok(())
            })
            .unwrap();
        assert_eq!(flushed, 8);
        assert_eq!(seen.len(), 8);
    }

    #[test]
    fn stats_sum_across_shards() {
        let probe = BufferPool::new(8);
        let relations = distinct_relations(&probe, 3);
        let pool = BufferPool::new(8);
        for &rel in &relations {
            let id = pool.read(BufferTag::new(rel, 0), load).unwrap();
            pool.unpin(id).unwrap();
        }
        let id = pool.read(BufferTag::new(relations[0], 0), load).unwrap();
        pool.unpin(id).unwrap();
        let id = pool
            .write(BufferTag::new(relations[0], 0), dirty_page(5))
            .unwrap();
        pool.unpin(id).unwrap();

        let stats = pool.stats();
        assert_eq!(
            stats,
            BufferStats {
                hits: 1,
                misses: 3,
                evictions: 0,
                writes: 1,
            }
        );
    }

    #[test]
    fn huge_page_fallback_without_mmap() {
        let config = BufferPoolConfig {
            huge_pages: true,
            prefault: true,
        };
        let pool = BufferPool::with_config(4, config);
        assert_eq!(pool.config(), config);
        assert_eq!(
            pool.memory_advice().huge_pages,
            MemoryAdviceOutcome::Unsupported
        );
        assert_eq!(
            pool.memory_advice().prefault,
            MemoryAdviceOutcome::Unsupported
        );

        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.resident_count(), 1);
    }

    #[test]
    fn huge_page_fallback_keeps_the_pool_usable() {
        let config = BufferPoolConfig {
            huge_pages: true,
            prefault: false,
        };
        let pool = BufferPool::with_config(2, config);
        assert_eq!(
            pool.memory_advice().huge_pages,
            MemoryAdviceOutcome::Unsupported
        );
        assert_eq!(
            pool.memory_advice().prefault,
            MemoryAdviceOutcome::NotRequested
        );

        let id = pool.write(tag(0), dirty_page(1)).unwrap();
        assert!(pool.is_dirty(id).unwrap());
        pool.unpin(id).unwrap();
        assert_eq!(pool.flush(|_, _| Ok(())).unwrap(), 1);
    }

    #[test]
    fn madvise_requests_are_attempted_on_mmap() {
        let dir = TempDir::new("madvise");
        let path = dir.join("region.bin");
        std::fs::write(&path, vec![0u8; 128 * 1024]).unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let map = rusty_sys::Mmap::map(file.as_raw_fd(), 128 * 1024, 0, true).unwrap();

        let config = BufferPoolConfig {
            huge_pages: true,
            prefault: true,
        };
        let report = apply_memory_advice(config, Some(&map));
        assert!(matches!(
            report.huge_pages,
            MemoryAdviceOutcome::Applied | MemoryAdviceOutcome::Failed
        ));
        assert!(matches!(
            report.prefault,
            MemoryAdviceOutcome::Applied | MemoryAdviceOutcome::Failed
        ));

        let fallback = apply_memory_advice(config, None);
        assert_eq!(fallback.huge_pages, MemoryAdviceOutcome::Unsupported);
        assert_eq!(fallback.prefault, MemoryAdviceOutcome::Unsupported);
    }

    #[test]
    fn pin_during_io_blocks_eviction() {
        let pool = BufferPool::new(1);
        let first = pool.write(tag(0), dirty_page(1)).unwrap();
        pool.unpin(first).unwrap();

        let mut checked = false;
        pool.flush(|flushed_tag, _page| {
            if flushed_tag == tag(0) {
                assert!(matches!(
                    pool.read(tag(1), load),
                    Err(StorageError::OutOfBuffers)
                ));
                checked = true;
            }
            Ok(())
        })
        .unwrap();
        assert!(checked);
        assert!(pool.contains(tag(0)));
        let second = pool.read(tag(1), load).unwrap();
        pool.unpin(second).unwrap();
        assert!(pool.contains(tag(1)));
    }

    #[test]
    fn flush_one_targets_a_single_shard() {
        let pool = BufferPool::new(8);
        let first = pool.write(BufferTag::new(1, 0), dirty_page(1)).unwrap();
        pool.unpin(first).unwrap();
        let second = pool.write(BufferTag::new(2, 0), dirty_page(2)).unwrap();
        pool.unpin(second).unwrap();

        let mut written = Vec::new();
        assert!(
            pool.flush_one(BufferTag::new(1, 0), |tag, _| {
                written.push(tag);
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(written, vec![BufferTag::new(1, 0)]);
        assert!(pool.contains(BufferTag::new(2, 0)));
    }

    #[test]
    fn flush_one_writes_a_queued_entry() {
        let pool = BufferPool::new(1);
        let id = pool.write(tag(0), dirty_page(9)).unwrap();
        pool.unpin(id).unwrap();
        let other = pool.read(tag(1), load).unwrap();
        pool.unpin(other).unwrap();
        assert_eq!(pool.writeback_len(), 1);

        let mut seen = None;
        assert!(
            pool.flush_one(tag(0), |tag, page| {
                seen = Some((tag, page.lsn()));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(seen, Some((tag(0), 9)));
        assert_eq!(pool.writeback_len(), 0);
        assert!(!pool.flush_one(tag(0), |_, _| Ok(())).unwrap());
    }

    #[test]
    fn shards_are_cache_line_aligned() {
        assert_eq!(std::mem::align_of::<Shard>(), 64);
        assert_eq!(std::mem::size_of::<Shard>() % 64, 0);
    }
}
