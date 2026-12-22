//! A small reader/writer latch built from a single atomic word.
//!
//! [`Latch`] tracks shared and exclusive holders in one [`AtomicU32`].  The low
//! sixteen bits count shared holders, bit 31 marks an exclusive holder and the
//! middle bits count writers waiting for the latch.  Contention is resolved by
//! cooperative spinning with [`std::thread::yield_now`], so the latch never
//! blocks the whole process on a futex and stays usable inside short critical
//! sections.
//!
//! # Fairness policy
//!
//! The latch is *writer-preferring*.  A writer announces itself by incrementing
//! the waiting-writer count before it starts spinning, and new shared holders
//! back off while any writer is waiting.  This prevents a stream of readers from
//! starving a writer.  It is not FIFO: among competing writers any one may win,
//! and a writer that arrives while another is releasing may barge ahead.  A
//! reader that already holds the latch may keep holding it, but new readers
//! wait behind a pending writer.
//!
//! Acquisitions are **not reentrant**.  Taking a second guard from the same
//! thread can deadlock, especially a shared guard while a writer waits, so
//! callers must drop a guard before taking another.
//!
//! The latch state itself is entirely safe Rust; the protected value lives in
//! a [`RwLock`] so that shared and exclusive guards can hand out references
//! without any `unsafe` interior mutability.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

const EXCLUSIVE: u32 = 1 << 31;
const SHARED_MASK: u32 = 0xFFFF;
const WRITER_UNIT: u32 = 1 << 16;
const WRITER_MASK: u32 = 0x7FFF;

/// A reader/writer latch over a value of type `T`.
pub struct Latch<T> {
    state: AtomicU32,
    data: RwLock<T>,
}

impl<T> Latch<T> {
    /// Creates an unlocked latch holding `value`.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            state: AtomicU32::new(0),
            data: RwLock::new(value),
        }
    }

    /// Returns the raw latch word.
    ///
    /// The low sixteen bits are the shared count, bit 31 is the exclusive flag
    /// and bits 16..31 are the waiting-writer count.
    #[must_use]
    pub fn state(&self) -> u32 {
        self.state.load(Ordering::SeqCst)
    }

    /// Returns the number of shared holders.
    #[must_use]
    pub fn shared_holders(&self) -> u32 {
        self.state() & SHARED_MASK
    }

    /// Returns the number of writers waiting for the latch.
    #[must_use]
    pub fn waiting_writers(&self) -> u32 {
        (self.state() >> 16) & WRITER_MASK
    }

    /// Returns `true` when an exclusive holder owns the latch.
    #[must_use]
    pub fn is_exclusive(&self) -> bool {
        self.state() & EXCLUSIVE != 0
    }

    /// Acquires a shared guard, spinning until readers are allowed.
    pub fn read(&self) -> LatchReadGuard<'_, T> {
        self.acquire_shared();
        let guard = self.data.read().unwrap_or_else(PoisonError::into_inner);
        LatchReadGuard { guard, latch: self }
    }

    /// Tries to acquire a shared guard without waiting.
    pub fn try_read(&self) -> Option<LatchReadGuard<'_, T>> {
        if !self.try_acquire_shared() {
            return None;
        }
        let guard = self.data.read().unwrap_or_else(PoisonError::into_inner);
        Some(LatchReadGuard { guard, latch: self })
    }

    /// Acquires an exclusive guard, spinning until every reader has left.
    pub fn write(&self) -> LatchWriteGuard<'_, T> {
        self.acquire_exclusive();
        let guard = self.data.write().unwrap_or_else(PoisonError::into_inner);
        LatchWriteGuard { guard, latch: self }
    }

    /// Tries to acquire an exclusive guard without waiting.
    ///
    /// This is the only way to ask for exclusive access while holding a shared
    /// guard: there is deliberately no in-place upgrade, because an upgrade can
    /// deadlock when two readers each wait for the other to release.
    pub fn try_write(&self) -> Option<LatchWriteGuard<'_, T>> {
        if !self.try_acquire_exclusive() {
            return None;
        }
        let guard = self.data.write().unwrap_or_else(PoisonError::into_inner);
        Some(LatchWriteGuard { guard, latch: self })
    }

    fn readers_allowed(state: u32) -> bool {
        state & EXCLUSIVE == 0 && (state >> 16) & WRITER_MASK == 0
    }

    fn acquire_shared(&self) {
        while !self.try_acquire_shared() {
            std::thread::yield_now();
        }
    }

    fn try_acquire_shared(&self) -> bool {
        let mut state = self.state.load(Ordering::SeqCst);
        loop {
            if !Self::readers_allowed(state) || state & SHARED_MASK == SHARED_MASK {
                return false;
            }
            match self.state.compare_exchange_weak(
                state,
                state + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(current) => state = current,
            }
        }
    }

    fn acquire_exclusive(&self) {
        self.state.fetch_add(WRITER_UNIT, Ordering::SeqCst);
        let mut state = self.state.load(Ordering::SeqCst);
        loop {
            if state & EXCLUSIVE == 0 && state & SHARED_MASK == 0 {
                let desired = (state - WRITER_UNIT) | EXCLUSIVE;
                match self.state.compare_exchange_weak(
                    state,
                    desired,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return,
                    Err(current) => {
                        state = current;
                        continue;
                    }
                }
            }
            std::thread::yield_now();
            state = self.state.load(Ordering::SeqCst);
        }
    }

    fn try_acquire_exclusive(&self) -> bool {
        let state = self.state.load(Ordering::SeqCst);
        if state & EXCLUSIVE != 0 || state & SHARED_MASK != 0 {
            return false;
        }
        self.state
            .compare_exchange(
                state,
                state | EXCLUSIVE,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    fn release_shared(&self) {
        self.state.fetch_sub(1, Ordering::Release);
    }

    fn release_exclusive(&self) {
        self.state.fetch_and(!EXCLUSIVE, Ordering::Release);
    }
}

impl<T: fmt::Debug> fmt::Debug for Latch<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Latch")
            .field("state", &self.state())
            .field("data", &self.data)
            .finish()
    }
}

/// A shared guard returned by [`Latch::read`].
pub struct LatchReadGuard<'a, T> {
    guard: RwLockReadGuard<'a, T>,
    latch: &'a Latch<T>,
}

impl<T> Deref for LatchReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> Drop for LatchReadGuard<'_, T> {
    fn drop(&mut self) {
        self.latch.release_shared();
    }
}

impl<T: fmt::Debug> fmt::Debug for LatchReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("LatchReadGuard").field(&*self.guard).finish()
    }
}

/// An exclusive guard returned by [`Latch::write`].
pub struct LatchWriteGuard<'a, T> {
    guard: RwLockWriteGuard<'a, T>,
    latch: &'a Latch<T>,
}

impl<T> Deref for LatchWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for LatchWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl<T> Drop for LatchWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.latch.release_exclusive();
    }
}

impl<T: fmt::Debug> fmt::Debug for LatchWriteGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("LatchWriteGuard")
            .field(&*self.guard)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::Latch;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "condition was not reached in time"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn shared_guards_coexist() {
        let latch = Latch::new(41);
        let first = latch.read();
        let second = latch.read();
        assert_eq!(*first, 41);
        assert_eq!(*second, 41);
        assert_eq!(latch.shared_holders(), 2);
        assert!(!latch.is_exclusive());
        drop(first);
        drop(second);
        assert_eq!(latch.shared_holders(), 0);
    }

    #[test]
    fn exclusive_guard_waits_for_readers() {
        let latch = Arc::new(Latch::new(0u32));
        let read = latch.read();
        let write_done = Arc::new(AtomicBool::new(false));
        let handle = {
            let latch = Arc::clone(&latch);
            let write_done = Arc::clone(&write_done);
            std::thread::spawn(move || {
                let mut guard = latch.write();
                *guard += 1;
                write_done.store(true, Ordering::SeqCst);
            })
        };
        wait_until(|| latch.waiting_writers() == 1);
        std::thread::yield_now();
        assert!(!write_done.load(Ordering::SeqCst));
        drop(read);
        handle.join().unwrap();
        assert!(write_done.load(Ordering::SeqCst));
        assert_eq!(*latch.read(), 1);
    }

    #[test]
    fn waiting_writer_blocks_new_readers() {
        let latch = Arc::new(Latch::new(0u32));
        let read = latch.read();
        let handle = {
            let latch = Arc::clone(&latch);
            std::thread::spawn(move || {
                let mut guard = latch.write();
                *guard += 1;
            })
        };
        wait_until(|| latch.waiting_writers() == 1);
        assert!(latch.try_read().is_none());
        drop(read);
        handle.join().unwrap();
        assert_eq!(latch.waiting_writers(), 0);
    }

    #[test]
    fn try_write_while_reading_reports_contention() {
        let latch = Latch::new(7u32);
        let read = latch.read();
        assert!(latch.try_write().is_none());
        assert!(latch.try_read().is_some());
        drop(read);
        let mut write = latch.try_write().expect("latch is free");
        *write = 9;
        drop(write);
        assert_eq!(*latch.read(), 9);
    }

    #[test]
    fn contended_writers_do_not_lose_updates() {
        const THREADS: usize = 8;
        const ITERATIONS: u64 = 2_000;
        let latch = Arc::new(Latch::new(0u64));
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let latch = Arc::clone(&latch);
            handles.push(std::thread::spawn(move || {
                for _ in 0..ITERATIONS {
                    let mut guard = latch.write();
                    *guard += 1;
                    if *guard % 7 == 0 {
                        drop(guard);
                        let observed = *latch.read();
                        assert!(observed >= 1);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(*latch.read(), THREADS as u64 * ITERATIONS);
    }

    #[test]
    fn reader_and_writer_stress_terminates() {
        const THREADS: usize = 8;
        const ITERATIONS: usize = 1_000;
        let latch = Arc::new(Latch::new(0u64));
        let reads = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for worker in 0..THREADS {
            let latch = Arc::clone(&latch);
            let reads = Arc::clone(&reads);
            handles.push(std::thread::spawn(move || {
                for step in 0..ITERATIONS {
                    if (worker + step) % 3 == 0 {
                        let mut guard = latch.write();
                        *guard += 1;
                    } else {
                        let guard = latch.read();
                        let _value = *guard;
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let expected: usize = (0..THREADS)
            .map(|worker| {
                (0..ITERATIONS)
                    .filter(|step| (worker + step) % 3 == 0)
                    .count()
            })
            .sum();
        assert_eq!(latch.shared_holders(), 0);
        assert_eq!(latch.waiting_writers(), 0);
        assert_eq!(*latch.read(), expected as u64);
        assert!(reads.load(Ordering::Relaxed) > 0);
    }
}
