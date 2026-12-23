//! Process-wide memory budgeting and pressure notification.
//!
//! A [`MemoryBudget`] caps the bytes that a group of memory contexts may hold
//! at once. Reservations are taken atomically, so several contexts sharing one
//! budget can never collectively exceed its limit even when they live on
//! different threads.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::MemoryError;

/// Usage percentage at which the budget reports [`MemoryPressure::Warning`].
const WARNING_THRESHOLD: u128 = 75;

/// Usage percentage at which the budget reports [`MemoryPressure::Critical`].
const CRITICAL_THRESHOLD: u128 = 90;

/// Identifier of a pressure callback registered with [`MemoryBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallbackId(u64);

/// Severity of a budget's current usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MemoryPressure {
    /// Usage is below the warning threshold.
    Normal,
    /// Usage reached the warning threshold but not the critical one.
    Warning,
    /// Usage reached the critical threshold.
    Critical,
}

impl MemoryPressure {
    /// Returns the pressure level for `used` bytes out of `limit`.
    ///
    /// An empty budget is [`MemoryPressure::Normal`]; usage below 75% is
    /// normal, below 90% is a warning, and anything higher is critical.
    #[must_use]
    pub fn from_usage(used: usize, limit: usize) -> Self {
        if limit == 0 {
            return if used == 0 {
                Self::Normal
            } else {
                Self::Critical
            };
        }
        let percent = (used as u128).saturating_mul(100) / limit as u128;
        if percent >= CRITICAL_THRESHOLD {
            Self::Critical
        } else if percent >= WARNING_THRESHOLD {
            Self::Warning
        } else {
            Self::Normal
        }
    }
}

/// A registered pressure callback.
type PressureCallback = Arc<dyn Fn(MemoryPressure) + Send + Sync>;

/// Mutable state guarded by a budget's lock.
struct BudgetState {
    used: usize,
    peak: usize,
    next_callback: u64,
    callbacks: Vec<(CallbackId, PressureCallback)>,
}

impl fmt::Debug for BudgetState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BudgetState")
            .field("used", &self.used)
            .field("peak", &self.peak)
            .field("callbacks", &self.callbacks.len())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A shared byte budget for memory contexts.
///
/// Bytes are claimed with [`reserve`](Self::reserve), which returns a
/// [`Reservation`]. A reservation holds its bytes until it is committed,
/// released or dropped. Committed bytes stay counted until they are handed
/// back with [`release`](Self::release).
pub struct MemoryBudget {
    limit: usize,
    state: Mutex<BudgetState>,
}

impl fmt::Debug for MemoryBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("MemoryBudget")
            .field("limit", &self.limit)
            .field("used", &state.used)
            .field("peak", &state.peak)
            .finish()
    }
}

impl MemoryBudget {
    /// Creates a budget that allows at most `limit` bytes to be held.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::new(BudgetState {
                used: 0,
                peak: 0,
                next_callback: 0,
                callbacks: Vec::new(),
            }),
        }
    }

    /// Returns the maximum number of bytes this budget allows.
    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Returns the number of bytes currently reserved or committed.
    #[must_use]
    pub fn used(&self) -> usize {
        lock(&self.state).used
    }

    /// Returns the high-water mark of [`used`](Self::used).
    #[must_use]
    pub fn peak(&self) -> usize {
        lock(&self.state).peak
    }

    /// Returns the number of bytes still available.
    #[must_use]
    pub fn available(&self) -> usize {
        self.limit.saturating_sub(self.used())
    }

    /// Returns the pressure level for the current usage.
    #[must_use]
    pub fn pressure(&self) -> MemoryPressure {
        let state = lock(&self.state);
        MemoryPressure::from_usage(state.used, self.limit)
    }

    /// Atomically claims `bytes` from the budget.
    ///
    /// The returned [`Reservation`] keeps the bytes counted until it is
    /// committed, released or dropped. Concurrent callers serialize on the
    /// budget, so the total of all successful reservations never exceeds the
    /// limit.
    ///
    /// # Errors
    ///
    /// Returns [`MemoryError::LimitExceeded`] when the reservation would
    /// exceed the limit and [`MemoryError::TooLarge`] when the byte count
    /// overflows.
    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Reservation, MemoryError> {
        let (pressure, callbacks) = {
            let mut state = lock(&self.state);
            let Some(new_used) = state.used.checked_add(bytes) else {
                return Err(MemoryError::TooLarge);
            };
            if new_used > self.limit {
                return Err(MemoryError::LimitExceeded {
                    requested: bytes,
                    used: state.used,
                    limit: self.limit,
                });
            }
            let before = MemoryPressure::from_usage(state.used, self.limit);
            state.used = new_used;
            state.peak = state.peak.max(new_used);
            let after = MemoryPressure::from_usage(new_used, self.limit);
            let callbacks = if after == before {
                Vec::new()
            } else {
                state
                    .callbacks
                    .iter()
                    .map(|(_, cb)| Arc::clone(cb))
                    .collect()
            };
            (after, callbacks)
        };
        for callback in callbacks {
            callback(pressure);
        }
        Ok(Reservation {
            budget: Arc::clone(self),
            bytes,
            state: ReservationState::Held,
        })
    }

    /// Returns `bytes` previously reserved or committed back to the budget.
    ///
    /// Releasing more than is currently held saturates at zero.
    pub fn release(&self, bytes: usize) {
        let (pressure, callbacks) = {
            let mut state = lock(&self.state);
            let before = MemoryPressure::from_usage(state.used, self.limit);
            state.used = state.used.saturating_sub(bytes);
            let after = MemoryPressure::from_usage(state.used, self.limit);
            let callbacks = if after == before {
                Vec::new()
            } else {
                state
                    .callbacks
                    .iter()
                    .map(|(_, cb)| Arc::clone(cb))
                    .collect()
            };
            (after, callbacks)
        };
        for callback in callbacks {
            callback(pressure);
        }
    }

    /// Registers a callback invoked whenever the pressure level changes.
    ///
    /// The returned [`CallbackId`] can be passed to
    /// [`remove_callback`](Self::remove_callback).
    pub fn on_pressure<F>(&self, callback: F) -> CallbackId
    where
        F: Fn(MemoryPressure) + Send + Sync + 'static,
    {
        let mut state = lock(&self.state);
        let id = CallbackId(state.next_callback);
        state.next_callback += 1;
        state.callbacks.push((id, Arc::new(callback)));
        id
    }

    /// Removes a previously registered callback, returning whether it existed.
    pub fn remove_callback(&self, id: CallbackId) -> bool {
        let mut state = lock(&self.state);
        let before = state.callbacks.len();
        state.callbacks.retain(|(existing, _)| *existing != id);
        state.callbacks.len() != before
    }
}

/// State of a [`Reservation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationState {
    /// Bytes are held and released automatically when dropped.
    Held,
    /// Bytes stay counted until [`MemoryBudget::release`] is called.
    Committed,
    /// Bytes were released explicitly.
    Released,
}

/// A temporary claim on a [`MemoryBudget`].
///
/// Dropping a held reservation returns its bytes to the budget. Call
/// [`commit`](Self::commit) to keep the bytes counted after the value is
/// dropped, or [`release`](Self::release) to return them immediately.
#[derive(Debug)]
pub struct Reservation {
    budget: Arc<MemoryBudget>,
    bytes: usize,
    state: ReservationState,
}

impl Reservation {
    /// Returns the number of bytes this reservation holds.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Returns `true` while the reservation still holds bytes.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.state != ReservationState::Released
    }

    /// Finalizes the reservation.
    ///
    /// The bytes stay counted against the budget after this value is dropped;
    /// hand them back later with [`MemoryBudget::release`].
    pub fn commit(mut self) {
        self.state = ReservationState::Committed;
    }

    /// Returns the reserved bytes to the budget immediately.
    pub fn release(mut self) {
        self.state = ReservationState::Released;
        self.budget.release(self.bytes);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.state == ReservationState::Held {
            self.budget.release(self.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryBudget, MemoryPressure};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn reserve_commit_release_accounting() {
        let budget = Arc::new(MemoryBudget::new(100));
        assert_eq!(budget.limit(), 100);
        assert_eq!(budget.used(), 0);

        let reservation = budget.reserve(40).unwrap();
        assert_eq!(reservation.bytes(), 40);
        assert_eq!(budget.used(), 40);
        assert_eq!(budget.available(), 60);

        reservation.commit();
        assert_eq!(budget.used(), 40);
        budget.release(40);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn dropping_held_reservation_releases_bytes() {
        let budget = Arc::new(MemoryBudget::new(64));
        {
            let _reservation = budget.reserve(32).unwrap();
            assert_eq!(budget.used(), 32);
        }
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn explicit_release_returns_bytes() {
        let budget = Arc::new(MemoryBudget::new(64));
        let reservation = budget.reserve(16).unwrap();
        reservation.release();
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn reserve_rejects_over_limit_without_changing_usage() {
        let budget = Arc::new(MemoryBudget::new(10));
        let _held = budget.reserve(8).unwrap();
        assert!(budget.reserve(3).is_err());
        assert_eq!(budget.used(), 8);
        assert_eq!(budget.peak(), 8);
    }

    #[test]
    fn concurrent_reservations_never_overshoot() {
        let budget = Arc::new(MemoryBudget::new(1000));
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let granted = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..threads {
            let budget = Arc::clone(&budget);
            let barrier = Arc::clone(&barrier);
            let granted = Arc::clone(&granted);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..100 {
                    if let Ok(reservation) = budget.reserve(7) {
                        granted.fetch_add(7, Ordering::SeqCst);
                        reservation.commit();
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(budget.used(), granted.load(Ordering::SeqCst));
        assert!(budget.used() <= budget.limit());
        assert_eq!(budget.used(), 994);
    }

    #[test]
    fn peak_tracks_high_water_mark() {
        let budget = Arc::new(MemoryBudget::new(100));
        let first = budget.reserve(30).unwrap();
        let second = budget.reserve(50).unwrap();
        assert_eq!(budget.peak(), 80);
        first.release();
        second.release();
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.peak(), 80);
    }

    #[test]
    fn pressure_thresholds() {
        assert_eq!(MemoryPressure::from_usage(0, 100), MemoryPressure::Normal);
        assert_eq!(MemoryPressure::from_usage(74, 100), MemoryPressure::Normal);
        assert_eq!(MemoryPressure::from_usage(75, 100), MemoryPressure::Warning);
        assert_eq!(MemoryPressure::from_usage(89, 100), MemoryPressure::Warning);
        assert_eq!(
            MemoryPressure::from_usage(90, 100),
            MemoryPressure::Critical
        );
        assert_eq!(
            MemoryPressure::from_usage(100, 100),
            MemoryPressure::Critical
        );
        assert_eq!(MemoryPressure::from_usage(0, 0), MemoryPressure::Normal);
    }

    #[test]
    fn pressure_callbacks_fire_on_transitions() {
        let budget = Arc::new(MemoryBudget::new(100));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let _id = budget.on_pressure(move |pressure| {
            recorder.lock().unwrap().push(pressure);
        });

        let first = budget.reserve(75).unwrap();
        assert_eq!(budget.pressure(), MemoryPressure::Warning);
        let second = budget.reserve(15).unwrap();
        assert_eq!(budget.pressure(), MemoryPressure::Critical);
        first.release();
        second.release();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                MemoryPressure::Warning,
                MemoryPressure::Critical,
                MemoryPressure::Normal
            ]
        );
    }

    #[test]
    fn callback_removal_stops_notifications() {
        let budget = Arc::new(MemoryBudget::new(100));
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let id = budget.on_pressure(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert!(budget.remove_callback(id));
        assert!(!budget.remove_callback(id));
        let reservation = budget.reserve(80).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        reservation.release();
    }
}
