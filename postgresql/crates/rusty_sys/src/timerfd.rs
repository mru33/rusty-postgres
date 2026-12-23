//! Timer file descriptors: `timerfd_create`, `timerfd_settime`,
//! `timerfd_gettime` and reads of the expiration counter.
//!
//! [`TimerFd`] owns its descriptor, so the timer is destroyed on drop. Expiration
//! counts are read as `u64` through the crate's ordinary read wrapper.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use crate::{CInt, CLOCK_MONOTONIC, CLOCK_REALTIME, O_CLOEXEC, O_NONBLOCK};

/// `TFD_TIMER_ABSTIME`
const TFD_TIMER_ABSTIME: CInt = 1;

/// A clock usable by [`TimerFd`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerClock {
    /// Wall-clock time (`CLOCK_REALTIME`).
    Realtime,
    /// Time that does not jump with the wall clock (`CLOCK_MONOTONIC`).
    Monotonic,
}

impl TimerClock {
    fn as_int(self) -> CInt {
        match self {
            Self::Realtime => CLOCK_REALTIME,
            Self::Monotonic => CLOCK_MONOTONIC,
        }
    }
}

/// A `timespec` used by the timer interfaces.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timespec {
    /// Whole seconds.
    pub sec: i64,
    /// Nanoseconds within the second.
    pub nsec: i64,
}

impl Timespec {
    /// Builds a timestamp from seconds and nanoseconds.
    pub fn new(sec: i64, nsec: i64) -> Self {
        Self { sec, nsec }
    }

    /// Converts a duration to a timestamp.
    pub fn from_duration(duration: Duration) -> Self {
        Self {
            sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
            nsec: i64::from(duration.subsec_nanos()),
        }
    }

    /// Converts the timestamp to a duration, clamping negative values to zero.
    pub fn as_duration(self) -> Duration {
        if self.sec < 0 || self.nsec < 0 {
            return Duration::ZERO;
        }
        Duration::new(self.sec as u64, self.nsec as u32)
    }
}

/// A `itimerspec`: the next expiration and the repeat interval.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Itimerspec {
    /// Reload interval; zero makes the timer fire once.
    pub interval: Timespec,
    /// Time until the next expiration.
    pub value: Timespec,
}

impl Itimerspec {
    /// A timer that fires once after `value`.
    pub fn one_shot(value: Duration) -> Self {
        Self {
            interval: Timespec::default(),
            value: Timespec::from_duration(value),
        }
    }

    /// A timer that first fires after `value` and then every `interval`.
    pub fn repeating(interval: Duration, value: Duration) -> Self {
        Self {
            interval: Timespec::from_duration(interval),
            value: Timespec::from_duration(value),
        }
    }
}

mod ffi {
    use super::{CInt, Itimerspec};

    unsafe extern "C" {
        pub(super) fn timerfd_create(clockid: CInt, flags: CInt) -> CInt;
        pub(super) fn timerfd_settime(
            fd: CInt,
            flags: CInt,
            new: *const Itimerspec,
            old: *mut Itimerspec,
        ) -> CInt;
        pub(super) fn timerfd_gettime(fd: CInt, curr: *mut Itimerspec) -> CInt;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// An owned timer descriptor.
pub struct TimerFd {
    fd: OwnedFd,
}

impl TimerFd {
    /// Creates a blocking, close-on-exec timer on `clock`.
    pub fn new(clock: TimerClock) -> io::Result<Self> {
        Self::with_flags(clock, false)
    }

    /// Creates a non-blocking, close-on-exec timer on `clock`.
    pub fn nonblocking(clock: TimerClock) -> io::Result<Self> {
        Self::with_flags(clock, true)
    }

    fn with_flags(clock: TimerClock, nonblocking: bool) -> io::Result<Self> {
        let flags = O_CLOEXEC | if nonblocking { O_NONBLOCK } else { 0 };
        // SAFETY: timerfd_create has no memory-safety preconditions.
        let fd = unsafe { ffi::timerfd_create(clock.as_int(), flags) };
        if fd < 0 {
            return Err(last_error());
        }
        // SAFETY: fd is a fresh descriptor owned by us.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn set(&self, flags: CInt, spec: &Itimerspec) -> io::Result<Itimerspec> {
        let mut old = Itimerspec::default();
        // SAFETY: spec is a live itimerspec for reading and old is writable.
        if unsafe { ffi::timerfd_settime(self.fd.as_raw_fd(), flags, spec, &mut old) } < 0 {
            Err(last_error())
        } else {
            Ok(old)
        }
    }

    /// Arms the timer relative to now and returns the previous setting.
    pub fn set_relative(&self, spec: &Itimerspec) -> io::Result<Itimerspec> {
        self.set(0, spec)
    }

    /// Arms the timer at an absolute clock deadline and returns the previous
    /// setting.
    pub fn set_absolute(&self, spec: &Itimerspec) -> io::Result<Itimerspec> {
        self.set(TFD_TIMER_ABSTIME, spec)
    }

    /// Returns the current setting, including the time left on the clock.
    pub fn get(&self) -> io::Result<Itimerspec> {
        let mut current = Itimerspec::default();
        // SAFETY: current is a writable itimerspec for the duration of the call.
        if unsafe { ffi::timerfd_gettime(self.fd.as_raw_fd(), &mut current) } < 0 {
            Err(last_error())
        } else {
            Ok(current)
        }
    }

    /// Blocks until the timer expires and returns the number of expirations.
    ///
    /// A non-blocking timer returns `WouldBlock` when nothing has expired yet.
    pub fn read(&self) -> io::Result<u64> {
        let mut bytes = [0u8; 8];
        loop {
            match crate::read(self.fd.as_raw_fd(), &mut bytes) {
                Ok(8) => return Ok(u64::from_ne_bytes(bytes)),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "timerfd returned a short expiration count",
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

impl AsRawFd for TimerFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl AsFd for TimerFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timespec_and_itimerspec_layout_match_the_c_abi() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<Timespec>(), 16);
        assert_eq!(offset_of!(Timespec, sec), 0);
        assert_eq!(offset_of!(Timespec, nsec), 8);
        assert_eq!(size_of::<Itimerspec>(), 32);
        assert_eq!(offset_of!(Itimerspec, interval), 0);
        assert_eq!(offset_of!(Itimerspec, value), 16);
    }

    #[test]
    fn timerfd_fires_after_timeout() {
        let timer = TimerFd::new(TimerClock::Monotonic).unwrap();
        let previous = timer
            .set_relative(&Itimerspec::one_shot(Duration::from_millis(5)))
            .unwrap();
        assert_eq!(previous.value.as_duration(), Duration::ZERO);
        assert!(timer.read().unwrap() >= 1);
    }

    #[test]
    fn timerfd_absolute_deadline() {
        let timer = TimerFd::new(TimerClock::Monotonic).unwrap();
        let deadline = crate::monotonic_now() + Duration::from_millis(5);
        timer.set_absolute(&Itimerspec::one_shot(deadline)).unwrap();
        assert!(timer.read().unwrap() >= 1);
        let remaining = timer.get().unwrap();
        assert_eq!(remaining.value.as_duration(), Duration::ZERO);
    }

    #[test]
    fn timerfd_repeats() {
        let timer = TimerFd::new(TimerClock::Monotonic).unwrap();
        timer
            .set_relative(&Itimerspec::repeating(
                Duration::from_millis(5),
                Duration::from_millis(5),
            ))
            .unwrap();
        assert!(timer.read().unwrap() >= 1);
        assert!(timer.read().unwrap() >= 1);
        let current = timer.get().unwrap();
        assert!(current.interval.as_duration() >= Duration::from_millis(1));
    }

    #[test]
    fn nonblocking_timer_reports_would_block() {
        let timer = TimerFd::nonblocking(TimerClock::Monotonic).unwrap();
        timer
            .set_relative(&Itimerspec::one_shot(Duration::from_secs(30)))
            .unwrap();
        assert_eq!(timer.read().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
}
