//! Shared buffer pool with pin counting and clock-sweep replacement.
//!
//! The pool caches [`Page`]s keyed by [`BufferTag`]. A caller that wants a page
//! to stay resident pins it; the clock sweep only reuses slots with a pin count
//! of zero, giving recently used pages a second chance via a usage counter.
//!
//! Synchronisation currently uses a single [`Mutex`]. This is deliberately
//! simple: a custom LWLock (shared/exclusive, with per-buffer locks) replaces it
//! later without changing the public API.
//!
//! Dirty pages are never silently dropped. When the sweep evicts a dirty
//! buffer it moves it to a write-back queue, and [`BufferPool::flush`] sends
//! both resident dirty pages and queued pages to a caller-supplied writer.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use crate::error::StorageError;
use crate::page::Page;

/// Number of clock-sweep "second chances" a buffer gets after use.
pub const USAGE_MAX: u32 = 5;

/// Identifies a slot inside a [`BufferPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufferId(usize);

impl BufferId {
    /// Returns the slot index.
    #[must_use]
    pub fn index(self) -> usize {
        self.0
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

#[derive(Debug)]
struct BufferSlot {
    tag: Option<BufferTag>,
    page: Page,
    usage_count: u32,
    pin_count: u32,
    dirty: bool,
}

#[derive(Debug)]
struct PoolInner {
    slots: Vec<BufferSlot>,
    index: HashMap<BufferTag, usize>,
    clock_hand: usize,
    writeback: VecDeque<(BufferTag, Page)>,
    stats: BufferStats,
}

impl PoolInner {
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
            if slot.pin_count > 0 {
                continue;
            }
            if slot.usage_count > 0 {
                slot.usage_count -= 1;
                continue;
            }
            let evicted = slot.tag.take();
            let dirty_page = if slot.dirty {
                Some(slot.page.clone())
            } else {
                None
            };
            slot.dirty = false;

            if let Some(tag) = evicted {
                self.index.remove(&tag);
                if let Some(page) = dirty_page {
                    self.writeback.push_back((tag, page));
                }
                self.stats.evictions += 1;
            }
            return Ok(index);
        }
        Err(StorageError::OutOfBuffers)
    }
}

/// A fixed-capacity cache of pages.
#[derive(Debug)]
pub struct BufferPool {
    inner: Mutex<PoolInner>,
    capacity: usize,
}

impl BufferPool {
    /// Creates a pool with `capacity` buffers.
    ///
    /// A capacity of zero is allowed; every [`read`](Self::read) then fails
    /// with [`StorageError::OutOfBuffers`].
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let slots = (0..capacity)
            .map(|_| BufferSlot {
                tag: None,
                page: Page::new(),
                usage_count: 0,
                pin_count: 0,
                dirty: false,
            })
            .collect();
        Self {
            inner: Mutex::new(PoolInner {
                slots,
                index: HashMap::new(),
                clock_hand: 0,
                writeback: VecDeque::new(),
                stats: BufferStats::default(),
            }),
            capacity,
        }
    }

    fn lock(&self) -> MutexGuard<'_, PoolInner> {
        // A panic in another thread must not make the pool unusable.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the configured capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of slots currently holding a page.
    #[must_use]
    pub fn resident_count(&self) -> usize {
        self.lock().index.len()
    }

    /// Returns the number of dirty pages waiting in the write-back queue.
    #[must_use]
    pub fn writeback_len(&self) -> usize {
        self.lock().writeback.len()
    }

    /// Returns a snapshot of the pool counters.
    #[must_use]
    pub fn stats(&self) -> BufferStats {
        self.lock().stats
    }

    /// Returns `true` when `tag` is resident.
    #[must_use]
    pub fn contains(&self, tag: BufferTag) -> bool {
        self.lock().index.contains_key(&tag)
    }

    /// Reads `tag` through the cache, calling `loader` on a miss.
    ///
    /// The returned buffer is **pinned**; the caller must call
    /// [`unpin`](Self::unpin) when finished. `loader` runs without the pool lock
    /// held and must not re-enter the pool.
    ///
    /// # Errors
    ///
    /// Returns the loader's error, or [`StorageError::OutOfBuffers`] when every
    /// buffer is pinned.
    pub fn read<F>(&self, tag: BufferTag, loader: F) -> Result<BufferId, StorageError>
    where
        F: FnOnce(BufferTag) -> Result<Page, StorageError>,
    {
        {
            let mut inner = self.lock();
            if let Some(&index) = inner.index.get(&tag) {
                inner.slots[index].usage_count = USAGE_MAX;
                inner.slots[index].pin_count += 1;
                inner.stats.hits += 1;
                return Ok(BufferId(index));
            }
            inner.stats.misses += 1;
        }

        let page = loader(tag)?;

        let mut inner = self.lock();
        if let Some(&index) = inner.index.get(&tag) {
            // Another caller loaded the same page while we were outside the
            // lock; use theirs and discard ours.
            inner.slots[index].usage_count = USAGE_MAX;
            inner.slots[index].pin_count += 1;
            inner.stats.hits += 1;
            return Ok(BufferId(index));
        }
        let index = inner.evict_one()?;
        {
            let slot = &mut inner.slots[index];
            slot.tag = Some(tag);
            slot.page = page;
            slot.usage_count = USAGE_MAX;
            slot.pin_count = 1;
            slot.dirty = false;
        }
        inner.index.insert(tag, index);
        Ok(BufferId(index))
    }

    /// Stores `page` for `tag`, marking the buffer dirty.
    ///
    /// The returned buffer is pinned; call [`unpin`](Self::unpin) when done.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::OutOfBuffers`] when a new buffer is needed and
    /// every buffer is pinned.
    pub fn write(&self, tag: BufferTag, page: Page) -> Result<BufferId, StorageError> {
        let mut inner = self.lock();
        inner.stats.writes += 1;
        if let Some(&index) = inner.index.get(&tag) {
            let slot = &mut inner.slots[index];
            slot.page = page;
            slot.dirty = true;
            slot.usage_count = USAGE_MAX;
            slot.pin_count += 1;
            return Ok(BufferId(index));
        }
        let index = inner.evict_one()?;
        {
            let slot = &mut inner.slots[index];
            slot.tag = Some(tag);
            slot.page = page;
            slot.usage_count = USAGE_MAX;
            slot.pin_count = 1;
            slot.dirty = true;
        }
        inner.index.insert(tag, index);
        Ok(BufferId(index))
    }

    fn slot(&self, id: BufferId) -> Result<(), StorageError> {
        if id.0 < self.capacity {
            Ok(())
        } else {
            Err(StorageError::Corrupt(format!(
                "buffer id {} is out of range",
                id.0
            )))
        }
    }

    /// Pins a buffer, preventing the clock sweep from reusing it.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn pin(&self, id: BufferId) -> Result<(), StorageError> {
        self.slot(id)?;
        let mut inner = self.lock();
        let slot = &mut inner.slots[id.0];
        slot.pin_count = slot.pin_count.saturating_add(1);
        slot.usage_count = USAGE_MAX;
        Ok(())
    }

    /// Releases one pin.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id or when the
    /// buffer has no pin to release.
    pub fn unpin(&self, id: BufferId) -> Result<(), StorageError> {
        self.slot(id)?;
        let mut inner = self.lock();
        let slot = &mut inner.slots[id.0];
        if slot.pin_count == 0 {
            return Err(StorageError::Corrupt(format!(
                "buffer {} is not pinned",
                id.0
            )));
        }
        slot.pin_count -= 1;
        Ok(())
    }

    /// Returns the pin count of a buffer.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn pin_count(&self, id: BufferId) -> Result<u32, StorageError> {
        self.slot(id)?;
        Ok(self.lock().slots[id.0].pin_count)
    }

    /// Returns the clock-sweep usage count of a buffer.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn usage_count(&self, id: BufferId) -> Result<u32, StorageError> {
        self.slot(id)?;
        Ok(self.lock().slots[id.0].usage_count)
    }

    /// Returns whether a buffer is dirty.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn is_dirty(&self, id: BufferId) -> Result<bool, StorageError> {
        self.slot(id)?;
        Ok(self.lock().slots[id.0].dirty)
    }

    /// Marks a buffer dirty.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn mark_dirty(&self, id: BufferId) -> Result<(), StorageError> {
        self.slot(id)?;
        self.lock().slots[id.0].dirty = true;
        Ok(())
    }

    /// Returns a copy of a buffer's page.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn page(&self, id: BufferId) -> Result<Page, StorageError> {
        self.slot(id)?;
        Ok(self.lock().slots[id.0].page.clone())
    }

    /// Runs `f` on a buffer's page while the pool lock is held.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] for an out-of-range id.
    pub fn with_page<R>(
        &self,
        id: BufferId,
        f: impl FnOnce(&Page) -> R,
    ) -> Result<R, StorageError> {
        self.slot(id)?;
        let inner = self.lock();
        Ok(f(&inner.slots[id.0].page))
    }

    /// Writes back every dirty buffer and queued page through `writer`.
    ///
    /// `writer` runs with the pool lock held and must not re-enter the pool.
    /// Returns the number of pages written.
    ///
    /// # Errors
    ///
    /// Propagates the writer's error. Pages that were not written stay dirty
    /// (or queued) so a later flush can retry them.
    pub fn flush<F>(&self, mut writer: F) -> Result<usize, StorageError>
    where
        F: FnMut(BufferTag, &Page) -> Result<(), StorageError>,
    {
        let mut inner = self.lock();
        let mut flushed = 0;
        for index in 0..inner.slots.len() {
            let Some(tag) = inner.slots[index].tag else {
                continue;
            };
            if !inner.slots[index].dirty {
                continue;
            }
            writer(tag, &inner.slots[index].page)?;
            inner.slots[index].dirty = false;
            flushed += 1;
        }
        while let Some((tag, page)) = inner.writeback.pop_front() {
            match writer(tag, &page) {
                Ok(()) => flushed += 1,
                Err(err) => {
                    inner.writeback.push_front((tag, page));
                    return Err(err);
                }
            }
        }
        Ok(flushed)
    }

    /// Writes back one tag if it is dirty or queued.
    ///
    /// Returns `true` when a page was written.
    ///
    /// # Errors
    ///
    /// Propagates the writer's error, leaving the page dirty or queued.
    pub fn flush_one<F>(&self, tag: BufferTag, writer: F) -> Result<bool, StorageError>
    where
        F: FnOnce(BufferTag, &Page) -> Result<(), StorageError>,
    {
        let mut inner = self.lock();
        if let Some(&index) = inner.index.get(&tag) {
            if inner.slots[index].dirty {
                writer(tag, &inner.slots[index].page)?;
                inner.slots[index].dirty = false;
                return Ok(true);
            }
            return Ok(false);
        }
        if let Some(position) = inner
            .writeback
            .iter()
            .position(|(queued, _)| *queued == tag)
        {
            let page = inner.writeback[position].1.clone();
            writer(tag, &page)?;
            inner.writeback.remove(position);
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::{BufferPool, BufferStats, BufferTag, USAGE_MAX};
    use crate::error::StorageError;
    use crate::page::Page;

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
}
