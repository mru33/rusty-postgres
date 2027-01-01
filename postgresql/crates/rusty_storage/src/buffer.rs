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
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use crate::async_io::AsyncIo;
use crate::error::StorageError;
use crate::failpoint::{Failpoint, FailpointKind};
use crate::latch::Latch;
use crate::page::{Page, PageCodec};
use crate::smgr::{CacheAdvice, RelationFile};
use crate::wal::WalWriterHandle;

/// Number of clock-sweep "second chances" a buffer gets after use.
pub const USAGE_MAX: u32 = 5;

#[inline(always)]
fn mark_usage_max(usage: &AtomicU32) {
    // Hot pages are usually already at USAGE_MAX; skip the write to avoid
    // dirtying the slot cache line on every read hit.
    if usage.load(Ordering::Relaxed) != USAGE_MAX {
        usage.store(USAGE_MAX, Ordering::Relaxed);
    }
}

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BufferTag {
    /// Relation identifier.
    pub rel: u32,
    /// Block number within the relation.
    pub block: u32,
}

impl std::hash::Hash for BufferTag {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64((u64::from(self.rel) << 32) | u64::from(self.block));
    }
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

#[derive(Debug, Default)]
struct AtomicBufferStats {
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    writes: AtomicU64,
}

impl AtomicBufferStats {
    fn snapshot(&self) -> BufferStats {
        BufferStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
        }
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

/// Whether buffer pages are checksum-verified.
///
/// The default is [`Checksums::Off`], which accepts pages produced by callers
/// that do not maintain the page checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Checksums {
    /// Verify checksums on read and refresh them on write.
    On = 1,
    /// Do not touch the checksum field.
    #[default]
    Off = 0,
}

impl Checksums {
    fn from_u8(value: u8) -> Self {
        if value == 1 { Self::On } else { Self::Off }
    }
}

/// How far ahead the buffer pool records read-ahead requests.
///
/// The default is [`PrefetchPolicy::Off`]. A policy only records requests;
/// [`BufferPool::read_ahead`] performs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefetchPolicy {
    /// Record nothing.
    #[default]
    Off,
    /// Record the next block after each read.
    WillNeed,
    /// Record the next two blocks after each read.
    Sequential,
}

impl PrefetchPolicy {
    /// Returns how many blocks ahead this policy records.
    #[must_use]
    pub fn lookahead(self) -> usize {
        match self {
            Self::Off => 0,
            Self::WillNeed => 1,
            Self::Sequential => 2,
        }
    }

    /// Returns the page-cache advice matching this policy.
    #[must_use]
    pub fn advice(self) -> Option<CacheAdvice> {
        match self {
            Self::Off => None,
            Self::WillNeed => Some(CacheAdvice::WillNeed),
            Self::Sequential => Some(CacheAdvice::Sequential),
        }
    }
}

/// Counters for read-ahead requests served by the buffer pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrefetchStats {
    /// Requests whose page was already resident.
    pub hits: u64,
    /// Requests that had to load a page.
    pub misses: u64,
    /// Pages actually loaded by read-ahead.
    pub loaded: u64,
}

/// NUMA memory placement requested for shard allocations.
///
/// The default is [`NumaPolicy::Local`], meaning each allocation is served from
/// the node running the allocating thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NumaPolicy {
    /// Allocate on the node running the thread.
    #[default]
    Local,
    /// Round-robin across allowed nodes.
    Interleave,
    /// Prefer one node, falling back when it is full.
    Preferred(u32),
    /// Restrict allocations to one node.
    Bind(u32),
}

impl NumaPolicy {
    fn to_sys(self) -> rusty_sys::Mempolicy {
        match self {
            Self::Local => rusty_sys::Mempolicy::Local,
            Self::Interleave => rusty_sys::Mempolicy::Interleave,
            Self::Preferred(node) => rusty_sys::Mempolicy::Preferred(node),
            Self::Bind(node) => rusty_sys::Mempolicy::Bind(node),
        }
    }
}

/// Optional NUMA placement for the shards of a [`BufferPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NumaConfig {
    /// Whether to change the allocating thread's memory policy.
    pub enabled: bool,
    /// Policy applied while each shard is allocated.
    pub policy: NumaPolicy,
    /// Whether to pin the allocating thread to one CPU first.
    pub pin_cpu: bool,
}

/// Outcome of the NUMA request for one shard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumaOutcome {
    /// Default local allocation; no policy was requested.
    Local,
    /// The requested policy and affinity were applied.
    Applied,
    /// NUMA placement was unavailable; the shard was allocated normally.
    Unavailable,
}

/// Per-shard NUMA outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NumaReport {
    /// One outcome per shard, in shard order.
    pub per_shard: Vec<NumaOutcome>,
}

impl NumaReport {
    /// Returns how many shards used the requested policy.
    #[must_use]
    pub fn applied(&self) -> usize {
        self.per_shard
            .iter()
            .filter(|outcome| **outcome == NumaOutcome::Applied)
            .count()
    }

    /// Returns how many shards fell back because NUMA was unavailable.
    #[must_use]
    pub fn unavailable(&self) -> usize {
        self.per_shard
            .iter()
            .filter(|outcome| **outcome == NumaOutcome::Unavailable)
            .count()
    }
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

/// Applies a NUMA memory policy to an existing byte region with `mbind`.
///
/// The kernel only places pages fully covered by `region`; callers that need a
/// strict failure use [`rusty_sys::MPOL_MF_STRICT`], which this helper passes.
///
/// # Errors
///
/// Returns the kernel's error, for example when NUMA is unavailable or the
/// calling process lacks permission.
pub fn mbind_region(region: &mut [u8], policy: NumaPolicy) -> std::io::Result<()> {
    rusty_sys::mbind(region, policy.to_sys(), rusty_sys::MPOL_MF_STRICT)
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
    compressed: Option<Vec<u8>>,
    usage_count: AtomicU32,
    pin_count: AtomicU32,
    dirty: bool,
    lsn: u64,
    version: u64,
}

#[derive(Default)]
struct TagHasher(u64);

impl std::hash::Hasher for TagHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        self.0 = h;
    }

    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0 ^ u64::from(i)).wrapping_mul(0x9e37_79b1_85eb_ca87);
    }

    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x9e37_79b1_85eb_ca87);
    }
}

type TagBuildHasher = std::hash::BuildHasherDefault<TagHasher>;

#[derive(Debug)]
struct WritebackEntry {
    tag: BufferTag,
    page: Page,
    lsn: u64,
}

#[derive(Debug)]
struct ShardInner {
    slots: Vec<BufferSlot>,
    index: HashMap<BufferTag, usize, TagBuildHasher>,
    clock_hand: usize,
    writeback: VecDeque<WritebackEntry>,
}

impl ShardInner {
    fn new(capacity: usize) -> Self {
        let slots = (0..capacity)
            .map(|_| BufferSlot {
                tag: None,
                page: Page::new(),
                compressed: None,
                usage_count: AtomicU32::new(0),
                pin_count: AtomicU32::new(0),
                dirty: false,
                lsn: 0,
                version: 0,
            })
            .collect();
        Self {
            slots,
            index: HashMap::with_hasher(TagBuildHasher::default()),
            clock_hand: 0,
            writeback: VecDeque::new(),
        }
    }

    /// Chooses a victim slot, queueing its page for write-back if dirty.
    fn evict_one(&mut self, stats: &AtomicBufferStats) -> Result<usize, StorageError> {
        let capacity = self.slots.len();
        if capacity == 0 {
            return Err(StorageError::OutOfBuffers);
        }
        let max_scans = capacity * (USAGE_MAX as usize + 2);
        for _ in 0..max_scans {
            let index = self.clock_hand;
            self.clock_hand = (self.clock_hand + 1) % capacity;

            let slot = &mut self.slots[index];
            if slot.pin_count.load(Ordering::Relaxed) > 0 {
                continue;
            }
            let usage = slot.usage_count.load(Ordering::Relaxed);
            if usage > 0 {
                slot.usage_count.store(usage - 1, Ordering::Relaxed);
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
            slot.compressed = None;

            if let Some(tag) = evicted {
                self.index.remove(&tag);
                if let Some((page, lsn)) = dirty_page {
                    self.writeback.push_back(WritebackEntry { tag, page, lsn });
                }
                stats.evictions.fetch_add(1, Ordering::Relaxed);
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
    inner: RwLock<ShardInner>,
    stats: AtomicBufferStats,
    prefetch_requests: Latch<VecDeque<BufferTag>>,
    prefetch_stats: Latch<PrefetchStats>,
}

fn shard_read(inner: &RwLock<ShardInner>) -> RwLockReadGuard<'_, ShardInner> {
    inner.read().unwrap_or_else(|err| err.into_inner())
}

fn shard_write(inner: &RwLock<ShardInner>) -> RwLockWriteGuard<'_, ShardInner> {
    inner.write().unwrap_or_else(|err| err.into_inner())
}

fn allocate_shard(slots: usize, numa: NumaConfig) -> (Shard, NumaOutcome) {
    if !numa.enabled {
        return (
            Shard {
                inner: RwLock::new(ShardInner::new(slots)),
                stats: AtomicBufferStats::default(),
                prefetch_requests: Latch::new(VecDeque::new()),
                prefetch_stats: Latch::new(PrefetchStats::default()),
            },
            NumaOutcome::Local,
        );
    }

    let original_policy = rusty_sys::get_mempolicy().ok();
    let original_affinity = rusty_sys::get_affinity().ok();
    let mut applied = true;

    if numa.pin_cpu {
        match original_affinity.as_ref().and_then(|set| set.iter().next()) {
            Some(cpu) => {
                let mut single = rusty_sys::CpuSet::empty();
                single.insert(cpu);
                if rusty_sys::set_affinity(&single).is_err() {
                    applied = false;
                }
            }
            None => applied = false,
        }
    }

    match original_policy {
        Some(_) => {
            if applied && rusty_sys::set_mempolicy(numa.policy.to_sys()).is_err() {
                applied = false;
            }
        }
        None => applied = false,
    }

    let shard = Shard {
        inner: RwLock::new(ShardInner::new(slots)),
        stats: AtomicBufferStats::default(),
        prefetch_requests: Latch::new(VecDeque::new()),
        prefetch_stats: Latch::new(PrefetchStats::default()),
    };

    if let Some(policy) = original_policy {
        let _ = rusty_sys::set_mempolicy(policy);
    }
    if let Some(affinity) = original_affinity {
        let _ = rusty_sys::set_affinity(&affinity);
    }

    let outcome = if applied {
        NumaOutcome::Applied
    } else {
        NumaOutcome::Unavailable
    };
    (shard, outcome)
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
    numa_report: NumaReport,
    wal: Option<WalWriterHandle>,
    failpoint: Latch<Option<Arc<dyn Failpoint>>>,
    failpoint_enabled: AtomicBool,
    last_checkpoint: Latch<Option<Checkpoint>>,
    checksums: AtomicU8,
    codec: Latch<Option<PageCodec>>,
    codec_enabled: AtomicBool,
    prefetch_policy: Latch<PrefetchPolicy>,
    prefetch_depth: Latch<usize>,
    prefetch_depth_hint: AtomicUsize,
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
        Self::with_numa_config(capacity, config, NumaConfig::default())
    }

    /// Creates a pool with explicit memory options and per-shard NUMA placement.
    ///
    /// The default [`NumaConfig`] leaves allocation local to the creating
    /// thread. When NUMA placement is enabled but the kernel rejects it, the
    /// shard is allocated normally and the outcome is reported in
    /// [`numa_report`](Self::numa_report).
    #[must_use]
    pub fn with_numa_config(capacity: usize, config: BufferPoolConfig, numa: NumaConfig) -> Self {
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
        let mut shards = Vec::with_capacity(shard_count);
        let mut outcomes = Vec::with_capacity(shard_count);
        for slots in slot_counts {
            let (shard, outcome) = allocate_shard(slots, numa);
            shards.push(shard);
            outcomes.push(outcome);
        }
        let memory_advice = apply_memory_advice(config, None);
        Self {
            shards,
            shard_mask: shard_count - 1,
            capacity,
            config,
            memory_advice,
            numa_report: NumaReport {
                per_shard: outcomes,
            },
            wal: None,
            failpoint: Latch::new(None),
            failpoint_enabled: AtomicBool::new(false),
            last_checkpoint: Latch::new(None),
            checksums: AtomicU8::new(Checksums::Off as u8),
            codec: Latch::new(None),
            codec_enabled: AtomicBool::new(false),
            prefetch_policy: Latch::new(PrefetchPolicy::Off),
            prefetch_depth: Latch::new(0),
            prefetch_depth_hint: AtomicUsize::new(0),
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
        let enabled = failpoint.is_some();
        *self.failpoint.write() = failpoint;
        self.failpoint_enabled.store(enabled, Ordering::Release);
    }

    /// Selects whether pages are checksum-verified.
    pub fn set_checksums(&self, checksums: Checksums) {
        self.checksums.store(checksums as u8, Ordering::Relaxed);
    }

    /// Returns the checksum policy.
    #[must_use]
    pub fn checksums(&self) -> Checksums {
        Checksums::from_u8(self.checksums.load(Ordering::Relaxed))
    }

    #[inline]
    fn codec_snapshot(&self) -> Option<PageCodec> {
        if !self.codec_enabled.load(Ordering::Acquire) {
            return None;
        }
        *self.codec.read()
    }

    #[inline]
    fn failpoint_snapshot(&self) -> Option<Arc<dyn Failpoint>> {
        if !self.failpoint_enabled.load(Ordering::Acquire) {
            return None;
        }
        self.failpoint.read().clone()
    }

    /// Installs or clears the optional page compression hook.
    pub fn set_page_codec(&self, codec: Option<PageCodec>) {
        let enabled = codec.is_some();
        *self.codec.write() = codec;
        self.codec_enabled.store(enabled, Ordering::Release);
    }

    /// Returns the installed page compression hook.
    #[must_use]
    pub fn page_codec(&self) -> Option<PageCodec> {
        if !self.codec_enabled.load(Ordering::Acquire) {
            return None;
        }
        *self.codec.read()
    }

    /// Sets the read-ahead policy.
    pub fn set_prefetch_policy(&self, policy: PrefetchPolicy) {
        *self.prefetch_policy.write() = policy;
        self.sync_prefetch_depth_hint();
    }

    /// Returns the read-ahead policy.
    #[must_use]
    pub fn prefetch_policy(&self) -> PrefetchPolicy {
        *self.prefetch_policy.read()
    }

    /// Overrides the read-ahead window in blocks.
    ///
    /// A depth of zero uses the current policy's natural lookahead.
    pub fn set_prefetch_depth(&self, depth: usize) {
        *self.prefetch_depth.write() = depth;
        self.sync_prefetch_depth_hint();
    }

    /// Returns the configured read-ahead window override.
    #[must_use]
    pub fn prefetch_depth(&self) -> usize {
        *self.prefetch_depth.read()
    }

    fn sync_prefetch_depth_hint(&self) {
        let configured = *self.prefetch_depth.read();
        let effective = if configured == 0 {
            self.prefetch_policy.read().lookahead()
        } else {
            configured
        };
        self.prefetch_depth_hint.store(effective, Ordering::Relaxed);
    }

    /// Returns the effective read-ahead window.
    #[must_use]
    pub fn effective_prefetch_depth(&self) -> usize {
        let configured = self.prefetch_depth();
        if configured == 0 {
            self.prefetch_policy().lookahead()
        } else {
            configured
        }
    }

    /// Returns the read-ahead hit/miss counters.
    #[must_use]
    pub fn prefetch_stats(&self) -> PrefetchStats {
        let mut total = PrefetchStats::default();
        for shard in &self.shards {
            let stats = *shard.prefetch_stats.read();
            total.hits += stats.hits;
            total.misses += stats.misses;
            total.loaded += stats.loaded;
        }
        total
    }

    /// Resets the read-ahead hit/miss counters.
    pub fn reset_prefetch_stats(&self) {
        for shard in &self.shards {
            *shard.prefetch_stats.write() = PrefetchStats::default();
        }
    }

    /// Returns the recorded read-ahead requests, oldest first.
    #[must_use]
    pub fn prefetch_requests(&self) -> Vec<BufferTag> {
        let mut out = Vec::new();
        for shard in &self.shards {
            out.extend(shard.prefetch_requests.read().iter().copied());
        }
        out
    }

    /// Returns the page-cache advice selected by the current policy.
    #[must_use]
    pub fn prefetch_advice(&self) -> Option<CacheAdvice> {
        self.prefetch_policy().advice()
    }

    /// Clears the recorded read-ahead requests.
    pub fn clear_prefetch_requests(&self) {
        for shard in &self.shards {
            shard.prefetch_requests.write().clear();
        }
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

    /// Returns the per-shard NUMA outcomes recorded at construction.
    #[must_use]
    pub fn numa_report(&self) -> &NumaReport {
        &self.numa_report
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

    fn lock_shard(&self, shard: usize) -> RwLockWriteGuard<'_, ShardInner> {
        shard_write(&self.shards[shard].inner)
    }

    fn buffer(&self, id: BufferId) -> Result<RwLockWriteGuard<'_, ShardInner>, StorageError> {
        let shard = self.shards.get(id.shard).ok_or_else(|| {
            StorageError::Corrupt(format!("buffer shard {} is out of range", id.shard))
        })?;
        let inner = shard_write(&shard.inner);
        if id.slot >= inner.slots.len() {
            return Err(StorageError::Corrupt(format!(
                "buffer slot {} is out of range in shard {}",
                id.slot, id.shard
            )));
        }
        Ok(inner)
    }

    fn buffer_read(&self, id: BufferId) -> Result<RwLockReadGuard<'_, ShardInner>, StorageError> {
        let shard = self.shards.get(id.shard).ok_or_else(|| {
            StorageError::Corrupt(format!("buffer shard {} is out of range", id.shard))
        })?;
        let inner = shard_read(&shard.inner);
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
            .map(|shard| shard_read(&shard.inner).index.len())
            .sum()
    }

    /// Returns the number of dirty pages waiting in write-back queues.
    #[must_use]
    pub fn writeback_len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard_read(&shard.inner).writeback.len())
            .sum()
    }

    /// Returns a snapshot of the pool counters summed over every shard.
    #[must_use]
    pub fn stats(&self) -> BufferStats {
        let mut total = BufferStats::default();
        for shard in &self.shards {
            total.add(shard.stats.snapshot());
        }
        total
    }

    /// Returns `true` when `tag` is resident.
    #[must_use]
    pub fn contains(&self, tag: BufferTag) -> bool {
        let shard = self.shard_for(tag);
        shard_read(&self.shards[shard].inner)
            .index
            .contains_key(&tag)
    }

    /// Reads `tag` through the cache, calling `loader` on a miss.
    ///
    /// The returned buffer is **pinned**; the caller must call
    /// [`unpin`](Self::unpin) when finished. `loader` runs without the shard
    /// latch held and must not re-enter the pool. When a prefetch policy is
    /// active, the next block is recorded as a read-ahead request.
    ///
    /// # Errors
    ///
    /// Returns the loader's error, [`StorageError::Corrupt`] when checksums are
    /// on and the page checksum does not match, or
    /// [`StorageError::OutOfBuffers`] when every buffer in the tag's shard is
    /// pinned.
    pub fn read<F>(&self, tag: BufferTag, loader: F) -> Result<BufferId, StorageError>
    where
        F: FnOnce(BufferTag) -> Result<Page, StorageError>,
    {
        self.read_inner(tag, loader, true)
    }

    /// Reads `tag` through the cache and returns a copy of the page.
    ///
    /// This is the hot read path for callers that only need the page contents.
    /// Unlike [`read`](Self::read), it does not keep the buffer pinned after
    /// the copy is taken; the copy is made while the shard latch is held.
    ///
    /// # Errors
    ///
    /// Returns the loader's error, [`StorageError::Corrupt`] when checksums are
    /// on and the page checksum does not match, or
    /// [`StorageError::OutOfBuffers`] when every buffer in the tag's shard is
    /// pinned.
    #[inline]
    pub fn read_page<F>(&self, tag: BufferTag, loader: F) -> Result<Page, StorageError>
    where
        F: FnOnce(BufferTag) -> Result<Page, StorageError>,
    {
        let shard = self.shard_for(tag);
        let shard_ref = &self.shards[shard];
        let checksums = self.checksums();
        {
            // Fast hit path: shared latch allows concurrent readers.
            let inner = shard_read(&shard_ref.inner);
            if let Some(&index) = inner.index.get(&tag) {
                let slot = &inner.slots[index];
                if checksums == Checksums::Off && slot.compressed.is_none() {
                    let page = slot.page.clone();
                    mark_usage_max(&slot.usage_count);
                    drop(inner);
                    shard_ref.stats.hits.fetch_add(1, Ordering::Relaxed);
                    let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                    if lookahead > 0 {
                        self.note_prefetch(shard, tag, lookahead);
                    }
                    return Ok(page);
                }
                if checksums == Checksums::On && !slot.page.verify_checksum() {
                    return Err(StorageError::Corrupt(format!(
                        "buffer {index} failed its page checksum"
                    )));
                }
                let page = match &slot.compressed {
                    Some(bytes) => {
                        let codec = self.codec_snapshot();
                        let codec = codec.ok_or_else(|| {
                            StorageError::Corrupt(format!(
                                "buffer {index} holds compressed bytes without a codec"
                            ))
                        })?;
                        Page::from_bytes(&codec.decompress(bytes)?)?
                    }
                    None => slot.page.clone(),
                };
                mark_usage_max(&slot.usage_count);
                drop(inner);
                shard_ref.stats.hits.fetch_add(1, Ordering::Relaxed);
                let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                if lookahead > 0 {
                    self.note_prefetch(shard, tag, lookahead);
                }
                return Ok(page);
            }
            shard_ref.stats.misses.fetch_add(1, Ordering::Relaxed);
        }

        let page = loader(tag)?;
        if checksums == Checksums::On && !page.verify_checksum() {
            return Err(StorageError::Corrupt(format!(
                "loaded page for {tag:?} failed its checksum"
            )));
        }
        let codec = self.codec_snapshot();
        let compressed = match codec {
            Some(codec) => Some(codec.compress(page.as_bytes())?),
            None => None,
        };
        let lsn = page.lsn();

        let deadline = Instant::now() + BUFFER_WAIT_TIMEOUT;
        loop {
            let mut inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                let page = {
                    let slot = &inner.slots[index];
                    match &slot.compressed {
                        Some(bytes) => {
                            let codec = codec.ok_or_else(|| {
                                StorageError::Corrupt(format!(
                                    "buffer {index} holds compressed bytes without a codec"
                                ))
                            })?;
                            Page::from_bytes(&codec.decompress(bytes)?)?
                        }
                        None => slot.page.clone(),
                    }
                };
                mark_usage_max(&inner.slots[index].usage_count);
                drop(inner);
                self.shards[shard].stats.hits.fetch_add(1, Ordering::Relaxed);
                let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                if lookahead > 0 {
                    self.note_prefetch(shard, tag, lookahead);
                }
                return Ok(page);
            }
            match inner.evict_one(&self.shards[shard].stats) {
                Ok(index) => {
                    {
                        let slot = &mut inner.slots[index];
                        slot.tag = Some(tag);
                        slot.page = page.clone();
                        slot.compressed = compressed;
                        mark_usage_max(&slot.usage_count);
                        slot.pin_count.store(0, Ordering::Relaxed);
                        slot.dirty = false;
                        slot.lsn = lsn;
                        slot.version = slot.version.wrapping_add(1);
                    }
                    inner.index.insert(tag, index);
                    drop(inner);
                    let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                    if lookahead > 0 {
                        self.note_prefetch(shard, tag, lookahead);
                    }
                    return Ok(page);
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

    fn read_inner<F>(
        &self,
        tag: BufferTag,
        loader: F,
        record_prefetch: bool,
    ) -> Result<BufferId, StorageError>
    where
        F: FnOnce(BufferTag) -> Result<Page, StorageError>,
    {
        let shard = self.shard_for(tag);
        let checksums = self.checksums();
        {
            // Fast hit path: shared latch allows concurrent readers.
            let inner = shard_read(&self.shards[shard].inner);
            if let Some(&index) = inner.index.get(&tag) {
                if checksums == Checksums::On && !inner.slots[index].page.verify_checksum() {
                    return Err(StorageError::Corrupt(format!(
                        "buffer {index} failed its page checksum"
                    )));
                }
                let slot = &inner.slots[index];
                mark_usage_max(&slot.usage_count);
                slot.pin_count.fetch_add(1, Ordering::Relaxed);
                let id = BufferId::new(shard, index);
                drop(inner);
                self.shards[shard].stats.hits.fetch_add(1, Ordering::Relaxed);
                if record_prefetch {
                    let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                    if lookahead > 0 {
                        self.note_prefetch(shard, tag, lookahead);
                    }
                }
                return Ok(id);
            }
            self.shards[shard].stats.misses.fetch_add(1, Ordering::Relaxed);
        }

        let page = loader(tag)?;
        if checksums == Checksums::On && !page.verify_checksum() {
            return Err(StorageError::Corrupt(format!(
                "loaded page for {tag:?} failed its checksum"
            )));
        }
        let codec = self.codec_snapshot();
        let compressed = match codec {
            Some(codec) => Some(codec.compress(page.as_bytes())?),
            None => None,
        };
        let lsn = page.lsn();

        {
            let inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                let slot = &inner.slots[index];
                mark_usage_max(&slot.usage_count);
                slot.pin_count.fetch_add(1, Ordering::Relaxed);
                let id = BufferId::new(shard, index);
                drop(inner);
                self.shards[shard].stats.hits.fetch_add(1, Ordering::Relaxed);
                if record_prefetch {
                    let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                    if lookahead > 0 {
                        self.note_prefetch(shard, tag, lookahead);
                    }
                }
                return Ok(id);
            }
        }

        let deadline = Instant::now() + BUFFER_WAIT_TIMEOUT;
        loop {
            let mut inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                let slot = &inner.slots[index];
                mark_usage_max(&slot.usage_count);
                slot.pin_count.fetch_add(1, Ordering::Relaxed);
                let id = BufferId::new(shard, index);
                drop(inner);
                self.shards[shard].stats.hits.fetch_add(1, Ordering::Relaxed);
                if record_prefetch {
                    let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                    if lookahead > 0 {
                        self.note_prefetch(shard, tag, lookahead);
                    }
                }
                return Ok(id);
            }
            match inner.evict_one(&self.shards[shard].stats) {
                Ok(index) => {
                    {
                        let slot = &mut inner.slots[index];
                        slot.tag = Some(tag);
                        slot.page = page;
                        slot.compressed = compressed;
                        mark_usage_max(&slot.usage_count);
                        slot.pin_count.store(1, Ordering::Relaxed);
                        slot.dirty = false;
                        slot.lsn = lsn;
                        slot.version = slot.version.wrapping_add(1);
                    }
                    inner.index.insert(tag, index);
                    let id = BufferId::new(shard, index);
                    drop(inner);
                    if record_prefetch {
                        let lookahead = self.prefetch_depth_hint.load(Ordering::Relaxed);
                        if lookahead > 0 {
                            self.note_prefetch(shard, tag, lookahead);
                        }
                    }
                    return Ok(id);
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

    fn note_prefetch(&self, shard: usize, tag: BufferTag, lookahead: usize) {
        if lookahead == 0 {
            return;
        }
        let mut requests = self.shards[shard].prefetch_requests.write();
        for delta in 1..=lookahead {
            if let Some(block) = tag.block.checked_add(delta as u32) {
                requests.push_back(BufferTag::new(tag.rel, block));
            }
        }
        while requests.len() > 4096 {
            requests.pop_front();
        }
    }

    /// Loads the recorded read-ahead requests through `loader`.
    ///
    /// Missing pages are read and immediately unpinned. Returns how many pages
    /// were loaded. New requests generated by these reads are not recorded, so
    /// one call performs a bounded amount of work.
    ///
    /// # Errors
    ///
    /// Propagates the loader's or pool's error.
    pub fn read_ahead<F>(&self, mut loader: F) -> Result<usize, StorageError>
    where
        F: FnMut(BufferTag) -> Result<Page, StorageError>,
    {
        let mut requests = Vec::new();
        for shard in &self.shards {
            requests.extend(shard.prefetch_requests.write().drain(..));
        }
        let mut loaded = 0;
        for tag in requests {
            let shard = self.shard_for(tag);
            if self.contains(tag) {
                self.shards[shard].prefetch_stats.write().hits += 1;
                continue;
            }
            let id = self.read_inner(tag, &mut loader, false)?;
            self.unpin(id)?;
            {
                let mut stats = self.shards[shard].prefetch_stats.write();
                stats.misses += 1;
                stats.loaded += 1;
            }
            loaded += 1;
        }
        Ok(loaded)
    }

    /// Loads the recorded read-ahead requests through an [`AsyncIo`] engine.
    ///
    /// This is the asynchronous counterpart of [`read_ahead`](Self::read_ahead):
    /// each missing block is read through `relation` and `io`, then inserted
    /// into the pool and unpinned. Returns how many pages were loaded.
    ///
    /// # Errors
    ///
    /// Propagates the relation, async-I/O or pool error.
    pub fn read_ahead_async(
        &self,
        relation: &mut RelationFile,
        io: &mut AsyncIo,
    ) -> Result<usize, StorageError> {
        let mut requests = Vec::new();
        for shard in &self.shards {
            requests.extend(shard.prefetch_requests.write().drain(..));
        }
        let mut loaded = 0;
        for tag in requests {
            let shard = self.shard_for(tag);
            if self.contains(tag) {
                self.shards[shard].prefetch_stats.write().hits += 1;
                continue;
            }
            let id = self.read_inner(
                tag,
                |_| {
                    let mut page = Page::new();
                    relation.read_block_async(tag.block, &mut page, io)?;
                    Ok(page)
                },
                false,
            )?;
            self.unpin(id)?;
            {
                let mut stats = self.shards[shard].prefetch_stats.write();
                stats.misses += 1;
                stats.loaded += 1;
            }
            loaded += 1;
        }
        Ok(loaded)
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
        let mut page = page;
        let checksums = self.checksums();
        if checksums == Checksums::On {
            page.update_checksum();
        }
        let compressed = match self.codec_snapshot() {
            Some(codec) => Some(codec.compress(page.as_bytes())?),
            None => None,
        };
        let shard = self.shard_for(tag);
        let page_lsn = page.lsn();
        self.shards[shard].stats.writes.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + BUFFER_WAIT_TIMEOUT;
        loop {
            let mut inner = self.lock_shard(shard);
            if let Some(&index) = inner.index.get(&tag) {
                let slot = &mut inner.slots[index];
                slot.page = page;
                slot.compressed = compressed;
                slot.dirty = true;
                mark_usage_max(&slot.usage_count);
                slot.pin_count.fetch_add(1, Ordering::Relaxed);
                slot.lsn = page_lsn;
                slot.version = slot.version.wrapping_add(1);
                return Ok(BufferId::new(shard, index));
            }
            match inner.evict_one(&self.shards[shard].stats) {
                Ok(index) => {
                    {
                        let slot = &mut inner.slots[index];
                        slot.tag = Some(tag);
                        slot.page = page;
                        slot.compressed = compressed;
                        mark_usage_max(&slot.usage_count);
                        slot.pin_count.store(1, Ordering::Relaxed);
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
        mark_usage_max(&slot.usage_count);
        slot.version = slot.version.wrapping_add(1);
        Ok(BufferId::new(shard, index))
    }

    /// Pins a buffer, preventing the clock sweep from reusing it.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn pin(&self, id: BufferId) -> Result<(), StorageError> {
        let inner = self.buffer_read(id)?;
        let slot = &inner.slots[id.slot];
        slot.pin_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Releases one pin.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id or when the
    /// buffer has no pin to release.
    pub fn unpin(&self, id: BufferId) -> Result<(), StorageError> {
        let inner = self.buffer_read(id)?;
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
        let inner = self.buffer_read(id)?;
        Ok(inner.slots[id.slot].pin_count.load(Ordering::Relaxed))
    }

    /// Returns the clock-sweep usage count of a buffer.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn usage_count(&self, id: BufferId) -> Result<u32, StorageError> {
        let inner = self.buffer_read(id)?;
        Ok(inner.slots[id.slot].usage_count.load(Ordering::Relaxed))
    }

    /// Returns whether a buffer is dirty.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn is_dirty(&self, id: BufferId) -> Result<bool, StorageError> {
        let inner = self.buffer_read(id)?;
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
    /// When a compression hook is installed the page is decompressed, and when
    /// checksums are enabled the result is verified.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id, a failed
    /// decompression or a bad checksum.
    pub fn page(&self, id: BufferId) -> Result<Page, StorageError> {
        let codec = self.codec_snapshot();
        let checksums = self.checksums();
        let inner = self.buffer_read(id)?;
        let slot = &inner.slots[id.slot];
        let page = match &slot.compressed {
            Some(bytes) => {
                let codec = codec.ok_or_else(|| {
                    StorageError::Corrupt(format!(
                        "buffer {} holds compressed bytes without a codec",
                        id.slot
                    ))
                })?;
                Page::from_bytes(&codec.decompress(bytes)?)?
            }
            None => slot.page.clone(),
        };
        if checksums == Checksums::On && !page.verify_checksum() {
            return Err(StorageError::Corrupt(format!(
                "buffer {} failed its page checksum",
                id.slot
            )));
        }
        Ok(page)
    }

    /// Returns the stored compressed length of a buffer, if it is compressed.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn compressed_len(&self, id: BufferId) -> Result<Option<usize>, StorageError> {
        let inner = self.buffer_read(id)?;
        Ok(inner.slots[id.slot].compressed.as_ref().map(Vec::len))
    }

    #[cfg(test)]
    fn corrupt_compressed(&self, id: BufferId) {
        let mut inner = self.buffer(id).unwrap();
        if let Some(bytes) = inner.slots[id.slot].compressed.as_mut() {
            bytes[0] ^= 0xFF;
        }
    }

    #[cfg(test)]
    fn corrupt_page(&self, id: BufferId) {
        let mut inner = self.buffer(id).unwrap();
        let last = crate::page::PAGE_SIZE - 1;
        inner.slots[id.slot].page.as_bytes_mut()[last] ^= 0xFF;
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
        let failpoint = self.failpoint_snapshot();
        let mut flushed = 0;
        for shard in 0..self.shards.len() {
            flushed += self.flush_shard(shard, &mut writer, wal, failpoint.as_deref())?;
        }
        Ok(flushed)
    }

    /// Flushes every dirty buffer into `relation` through an [`AsyncIo`]
    /// engine.
    ///
    /// Each page keeps its pin until its submission completes. When
    /// `io_uring` is unavailable the engine writes synchronously, so the
    /// on-disk result is identical.
    ///
    /// # Errors
    ///
    /// Propagates the relation, WAL or async-I/O error.
    pub fn flush_async(
        &self,
        relation: &mut RelationFile,
        io: &mut AsyncIo,
    ) -> Result<usize, StorageError> {
        self.flush(|tag, page| relation.write_block_async(tag.block, page, io))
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
        let failpoint = self.failpoint_snapshot();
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
        let failpoint = self.failpoint_snapshot();
        let mut writer = Some(writer);

        let resident = {
            let inner = shard_read(&self.shards[shard].inner);
            match inner.index.get(&tag).copied() {
                Some(index) if inner.slots[index].dirty => {
                    inner.slots[index].pin_count.fetch_add(1, Ordering::Relaxed);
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

        let queued_count = self.lock_shard(shard).writeback.len();
        let mut queued_entries = Vec::with_capacity(queued_count);
        for _ in 0..queued_count {
            let Some(entry) = self.lock_shard(shard).writeback.pop_front() else {
                break;
            };
            queued_entries.push(entry);
        }
        for i in 0..queued_entries.len() {
            let (tag, page, lsn) = {
                let entry = &mut queued_entries[i];
                (entry.tag, &mut entry.page, &mut entry.lsn)
            };
            if let Err(err) = ensure_wal_lsn(wal, tag, page, lsn) {
                let mut inner = self.lock_shard(shard);
                for entry in queued_entries.into_iter().rev() {
                    inner.writeback.push_front(entry);
                }
                return Err(err);
            }
        }

        let jobs: Vec<(usize, BufferTag, Page, u64, u64)> = {
            let mut inner = self.lock_shard(shard);
            let mut jobs = Vec::new();
            for (index, slot) in inner.slots.iter_mut().enumerate() {
                if let Some(tag) = slot.tag {
                    if slot.dirty {
                        slot.pin_count.fetch_add(1, Ordering::Relaxed);
                        jobs.push((index, tag, slot.page.clone(), slot.lsn, slot.version));
                    }
                }
            }
            jobs
        };
        let mut resident_jobs: Vec<(usize, BufferTag, Page, u64, u64)> = Vec::with_capacity(jobs.len());
        for pos in 0..jobs.len() {
            let (index, tag, mut page, mut lsn, version) = jobs[pos].clone();
            if let Err(err) = ensure_wal_lsn(wal, tag, &mut page, &mut lsn) {
                let mut inner = self.lock_shard(shard);
                for entry in queued_entries.into_iter().rev() {
                    inner.writeback.push_front(entry);
                }
                for (idx, _, _, _, _) in &jobs {
                    release_pin(&inner.slots[*idx].pin_count);
                }
                return Err(err);
            }
            resident_jobs.push((index, tag, page, lsn, version));
        }

        let max_lsn = queued_entries
            .iter()
            .map(|e| e.lsn)
            .chain(resident_jobs.iter().map(|(_, _, _, lsn, _)| *lsn))
            .max()
            .unwrap_or(0);
        if let Err(err) = flush_wal_upto_max(wal, failpoint, max_lsn) {
            let mut inner = self.lock_shard(shard);
            for entry in queued_entries.into_iter().rev() {
                inner.writeback.push_front(entry);
            }
            for (index, _, _, _, _) in &resident_jobs {
                release_pin(&inner.slots[*index].pin_count);
            }
            return Err(err);
        }

        let mut queued_iter = queued_entries.into_iter();
        while let Some(entry) = queued_iter.next() {
            if let Err(err) = hit_failpoint(failpoint, FailpointKind::DuringDataWrite) {
                let mut inner = self.lock_shard(shard);
                let remaining: Vec<_> = queued_iter.collect();
                for rest in remaining.into_iter().rev() {
                    inner.writeback.push_front(rest);
                }
                inner.writeback.push_front(entry);
                for (index, _, _, _, _) in &resident_jobs {
                    release_pin(&inner.slots[*index].pin_count);
                }
                return Err(err);
            }
            if let Err(err) = writer(entry.tag, &entry.page) {
                let mut inner = self.lock_shard(shard);
                let remaining: Vec<_> = queued_iter.collect();
                for rest in remaining.into_iter().rev() {
                    inner.writeback.push_front(rest);
                }
                inner.writeback.push_front(entry);
                for (index, _, _, _, _) in &resident_jobs {
                    release_pin(&inner.slots[*index].pin_count);
                }
                return Err(err);
            }
            flushed += 1;
        }

        for (index, tag, page, lsn, version) in resident_jobs {
            let guard = PinnedBuffer {
                pool: self,
                shard,
                slot: index,
            };
            let result: Result<(), StorageError> = (|| {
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
        let inner = shard_write(&self.pool.shards[self.shard].inner);
        release_pin(&inner.slots[self.slot].pin_count);
    }
}

fn release_pin(counter: &AtomicU32) -> bool {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current == 0 {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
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
    ensure_wal_lsn(wal, tag, page, lsn)?;
    flush_wal_upto_max(wal, failpoint, *lsn)
}

fn ensure_wal_lsn(
    wal: Option<&WalWriterHandle>,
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
    Ok(())
}

fn flush_wal_upto_max(
    wal: Option<&WalWriterHandle>,
    failpoint: Option<&dyn Failpoint>,
    max_lsn: u64,
) -> Result<(), StorageError> {
    let Some(wal) = wal else {
        return Ok(());
    };
    if max_lsn == 0 {
        return Ok(());
    }
    wal.flush_upto(max_lsn)?;
    hit_failpoint(failpoint, FailpointKind::AfterWalFlush)
}
#[cfg(test)]
mod tests {
    use super::{
        BufferPool, BufferPoolConfig, BufferStats, BufferTag, Checksums, MemoryAdviceOutcome,
        NumaConfig, NumaOutcome, NumaPolicy, PrefetchPolicy, PrefetchStats, Shard, USAGE_MAX,
        apply_memory_advice,
    };
    use crate::async_io::AsyncIo;
    use crate::error::StorageError;
    use crate::failpoint::{Failpoint, FailpointKind};
    use crate::page::{Page, PageCodec};
    use crate::smgr::{CacheAdvice, RelationFile};
    use crate::test_support::TempDir;
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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

    fn test_compress(bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        let mut encoded = vec![0xAB];
        encoded.extend_from_slice(bytes);
        Ok(encoded)
    }

    fn test_decompress(bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        match bytes.split_first() {
            Some((0xAB, rest)) => Ok(rest.to_vec()),
            _ => Err(StorageError::Corrupt(
                "compressed page is missing its marker".into(),
            )),
        }
    }

    fn test_codec() -> PageCodec {
        PageCodec::new(test_compress, test_decompress)
    }

    fn retry<T>(mut op: impl FnMut() -> Result<T, StorageError>) -> T {
        loop {
            match op() {
                Ok(value) => return value,
                Err(StorageError::OutOfBuffers) => std::thread::yield_now(),
                Err(err) => panic!("unexpected pool error: {err}"),
            }
        }
    }

    #[test]
    fn prefetch_off_records_nothing() {
        let pool = BufferPool::new(8);
        assert_eq!(pool.prefetch_policy(), PrefetchPolicy::Off);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert!(pool.prefetch_requests().is_empty());
        assert_eq!(pool.prefetch_advice(), None);
    }

    #[test]
    fn prefetch_willneed_records_the_next_block() {
        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::WillNeed);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.prefetch_requests(), vec![tag(1)]);
        assert_eq!(pool.prefetch_advice(), Some(CacheAdvice::WillNeed));
    }

    #[test]
    fn prefetch_sequential_records_two_blocks() {
        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::Sequential);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.prefetch_requests(), vec![tag(1), tag(2)]);
        assert_eq!(pool.prefetch_advice(), Some(CacheAdvice::Sequential));
        assert_eq!(PrefetchPolicy::Sequential.lookahead(), 2);
    }

    #[test]
    fn read_ahead_loads_recorded_pages() {
        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::WillNeed);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert!(!pool.contains(tag(1)));
        assert_eq!(pool.read_ahead(load).unwrap(), 1);
        assert!(pool.contains(tag(1)));
        assert!(pool.prefetch_requests().is_empty());
    }

    #[test]
    fn async_read_ahead_loads_pages() {
        let dir = TempDir::new("async_read_ahead");
        let path = dir.join("rel");
        let mut page = Page::new();
        page.init();
        page.set_prune_xid(9);
        let mut relation = RelationFile::create(&path).unwrap();
        relation.extend_to(2).unwrap();
        relation.write_block(1, &page).unwrap();
        relation.fsync().unwrap();

        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::WillNeed);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.prefetch_requests(), vec![tag(1)]);

        let mut io = AsyncIo::new(8);
        assert_eq!(pool.read_ahead_async(&mut relation, &mut io).unwrap(), 1);
        assert!(pool.contains(tag(1)));
        let id = pool
            .read(tag(1), |_| panic!("page was prefetched"))
            .unwrap();
        assert_eq!(pool.page(id).unwrap().prune_xid(), 9);
        pool.unpin(id).unwrap();
    }

    #[test]
    fn checksums_on_roundtrip_and_detect_corruption() {
        let pool = BufferPool::new(8);
        assert_eq!(pool.checksums(), Checksums::Off);
        pool.set_checksums(Checksums::On);
        let mut page = Page::new();
        page.init();
        page.insert_item(b"checksummed").unwrap();
        let id = pool.write(tag(0), page).unwrap();
        assert!(pool.page(id).unwrap().verify_checksum());

        pool.corrupt_page(id);
        assert!(matches!(pool.page(id), Err(StorageError::Corrupt(_))));
        pool.unpin(id).unwrap();
    }

    #[test]
    fn checksums_off_accepts_a_corrupt_page() {
        let pool = BufferPool::new(8);
        let mut page = Page::new();
        page.init();
        let id = pool.write(tag(0), page).unwrap();
        pool.corrupt_page(id);
        assert!(pool.page(id).is_ok());
        pool.unpin(id).unwrap();
    }

    #[test]
    fn compression_roundtrip_through_the_pool() {
        let pool = BufferPool::new(8);
        assert!(pool.page_codec().is_none());
        pool.set_page_codec(Some(test_codec()));
        let mut page = Page::new();
        page.init();
        page.set_prune_xid(42);
        let id = pool.write(tag(0), page.clone()).unwrap();
        assert!(pool.compressed_len(id).unwrap().is_some());
        let decoded = pool.page(id).unwrap();
        assert_eq!(decoded.prune_xid(), 42);
        assert_eq!(decoded.as_bytes(), page.as_bytes());
        pool.unpin(id).unwrap();
    }

    #[test]
    fn compression_detects_corrupt_bytes() {
        let pool = BufferPool::new(8);
        pool.set_page_codec(Some(test_codec()));
        let mut page = Page::new();
        page.init();
        let id = pool.write(tag(0), page).unwrap();
        pool.corrupt_compressed(id);
        assert!(matches!(pool.page(id), Err(StorageError::Corrupt(_))));
        pool.unpin(id).unwrap();
    }

    #[test]
    fn async_flush_matches_sync_flush() {
        let dir = TempDir::new("async_flush");
        let async_path = dir.join("async_rel");
        let sync_path = dir.join("sync_rel");
        let async_pool = BufferPool::new(8);
        let sync_pool = BufferPool::new(8);
        for block in 0..3 {
            let mut page = Page::new();
            page.init();
            page.set_prune_xid(block + 1);
            let id = async_pool
                .write(BufferTag::new(1, block), page.clone())
                .unwrap();
            async_pool.unpin(id).unwrap();
            let id = sync_pool.write(BufferTag::new(1, block), page).unwrap();
            sync_pool.unpin(id).unwrap();
        }
        let mut async_relation = RelationFile::create(&async_path).unwrap();
        let mut sync_relation = RelationFile::create(&sync_path).unwrap();
        let mut io = AsyncIo::new(8);
        let async_count = async_pool
            .flush_async(&mut async_relation, &mut io)
            .unwrap();
        let sync_count = sync_pool
            .flush(|tag, page| sync_relation.write_block(tag.block, page))
            .unwrap();
        assert_eq!(async_count, 3);
        assert_eq!(sync_count, 3);
        async_relation.fsync().unwrap();
        sync_relation.fsync().unwrap();
        assert_eq!(
            std::fs::read(&async_path).unwrap(),
            std::fs::read(&sync_path).unwrap()
        );
        assert!(io.submissions() + io.fallbacks() >= 3);
    }

    #[test]
    fn async_flush_uses_the_synchronous_fallback() {
        let dir = TempDir::new("async_flush_fallback");
        let path = dir.join("rel");
        let pool = BufferPool::new(4);
        let id = pool.write(tag(0), dirty_page(5)).unwrap();
        pool.unpin(id).unwrap();
        let mut relation = RelationFile::create(&path).unwrap();
        let mut io = AsyncIo::synchronous();
        assert_eq!(pool.flush_async(&mut relation, &mut io).unwrap(), 1);
        relation.fsync().unwrap();
        assert!(io.fallbacks() >= 1);
        assert_eq!(io.submissions(), 0);
    }

    #[test]
    fn concurrent_checksummed_reads_and_writes() {
        const THREADS: usize = 8;
        const ITERATIONS: u32 = 200;
        let pool = Arc::new(BufferPool::new(64));
        pool.set_checksums(Checksums::On);
        let relations = distinct_relations(&BufferPool::new(64), THREADS);
        std::thread::scope(|scope| {
            for &relation in relations.iter().take(THREADS) {
                let pool = Arc::clone(&pool);
                scope.spawn(move || {
                    let tag = BufferTag::new(relation, 0);
                    for step in 0..ITERATIONS {
                        let mut page = Page::new();
                        page.init();
                        page.set_prune_xid(step + 1);
                        let expected = page.clone();
                        let id = retry(|| pool.write(tag, page.clone()));
                        pool.unpin(id).unwrap();
                        let id = retry(|| {
                            pool.read(tag, |_| {
                                let mut page = expected.clone();
                                page.update_checksum();
                                Ok(page)
                            })
                        });
                        assert_eq!(pool.page(id).unwrap().prune_xid(), step + 1);
                        pool.unpin(id).unwrap();
                    }
                });
            }
        });
        assert!(pool.stats().writes >= (THREADS as u64) * u64::from(ITERATIONS));
    }

    #[test]
    fn numa_default_is_local_allocation() {
        let pool = BufferPool::new(4);
        let report = pool.numa_report();
        assert_eq!(report.per_shard.len(), pool.shard_count());
        assert!(
            report
                .per_shard
                .iter()
                .all(|outcome| *outcome == NumaOutcome::Local)
        );
        assert_eq!(report.applied(), 0);
        assert_eq!(report.unavailable(), 0);
    }

    #[test]
    fn numa_unavailable_policy_falls_back() {
        let numa = NumaConfig {
            enabled: true,
            policy: NumaPolicy::Bind(9999),
            pin_cpu: false,
        };
        let pool = BufferPool::with_numa_config(4, BufferPoolConfig::default(), numa);
        assert_eq!(pool.numa_report().unavailable(), pool.shard_count());
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.resident_count(), 1);
    }

    #[test]
    fn prefetch_depth_overrides_the_policy_window() {
        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::WillNeed);
        assert_eq!(pool.effective_prefetch_depth(), 1);
        pool.set_prefetch_depth(3);
        assert_eq!(pool.prefetch_depth(), 3);
        assert_eq!(pool.effective_prefetch_depth(), 3);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.prefetch_requests(), vec![tag(1), tag(2), tag(3)]);
    }

    #[test]
    fn prefetch_stats_account_for_hits_and_misses() {
        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::WillNeed);
        let id = pool.read(tag(0), load).unwrap();
        pool.unpin(id).unwrap();
        let id = pool.read(tag(1), load).unwrap();
        pool.unpin(id).unwrap();
        assert_eq!(pool.prefetch_requests(), vec![tag(1), tag(2)]);

        assert_eq!(pool.read_ahead(load).unwrap(), 1);
        assert_eq!(
            pool.prefetch_stats(),
            PrefetchStats {
                hits: 1,
                misses: 1,
                loaded: 1,
            }
        );
        pool.reset_prefetch_stats();
        assert_eq!(pool.prefetch_stats(), PrefetchStats::default());
    }

    #[derive(Debug)]
    struct PinCheck {
        pool: Arc<BufferPool>,
        id: super::BufferId,
        seen: Arc<AtomicBool>,
    }

    impl Failpoint for PinCheck {
        fn hit(&self, kind: FailpointKind) -> Result<(), StorageError> {
            if kind == FailpointKind::DuringDataWrite {
                assert!(self.pool.pin_count(self.id).unwrap() >= 1);
                self.seen.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    #[test]
    fn async_flush_keeps_the_page_pinned_during_io() {
        let pool = Arc::new(BufferPool::new(4));
        let id = pool.write(tag(0), dirty_page(1)).unwrap();
        pool.unpin(id).unwrap();
        let seen = Arc::new(AtomicBool::new(false));
        pool.set_failpoint(Some(Arc::new(PinCheck {
            pool: Arc::clone(&pool),
            id,
            seen: Arc::clone(&seen),
        })));

        let dir = TempDir::new("async_pin");
        let mut relation = RelationFile::create(dir.join("rel")).unwrap();
        let mut io = AsyncIo::new(8);
        assert_eq!(pool.flush_async(&mut relation, &mut io).unwrap(), 1);
        assert!(seen.load(Ordering::SeqCst));
    }

    #[test]
    fn prefetch_request_queue_is_bounded() {
        let pool = BufferPool::new(8);
        pool.set_prefetch_policy(PrefetchPolicy::WillNeed);
        for block in 0..5_000u32 {
            let id = pool.read(tag(block), load).unwrap();
            pool.unpin(id).unwrap();
        }
        let requests = pool.prefetch_requests();
        assert_eq!(requests.len(), 4096);
        assert_eq!(requests.last(), Some(&tag(5_000)));
    }
}
