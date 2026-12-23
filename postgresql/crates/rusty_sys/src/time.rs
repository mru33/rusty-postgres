//! Clocks and entropy.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::{CInt, CSize, CSsize, CVoid, O_CLOEXEC, O_RDONLY};

/// `CLOCK_REALTIME`
pub const CLOCK_REALTIME: CInt = 0;
/// `CLOCK_MONOTONIC`
pub const CLOCK_MONOTONIC: CInt = 1;
/// `CLOCK_MONOTONIC_RAW`
pub const CLOCK_MONOTONIC_RAW: CInt = 4;

/// `ENOSYS`
const ENOSYS: CInt = 38;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

mod ffi {
    use super::{CInt, CSize, CSsize, CVoid, Timespec};

    unsafe extern "C" {
        pub(super) fn clock_gettime(clockid: CInt, tp: *mut Timespec) -> CInt;
        pub(super) fn getrandom(buf: *mut CVoid, buflen: CSize, flags: CInt) -> CSsize;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// Reads a clock and returns the elapsed value since its epoch.
///
/// `CLOCK_MONOTONIC` values are suitable for measuring intervals;
/// `CLOCK_REALTIME` counts since the Unix epoch.
pub fn clock_gettime(clock_id: CInt) -> io::Result<Duration> {
    let mut ts = Timespec::default();
    // SAFETY: ts is a writable timespec for the duration of the call.
    if unsafe { ffi::clock_gettime(clock_id, &mut ts) } < 0 {
        return Err(last_error());
    }
    if ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clock returned an invalid timespec",
        ));
    }
    Ok(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

/// The monotonic clock, for measuring elapsed time.
///
/// # Panics
///
/// Panics if the kernel rejects `CLOCK_MONOTONIC`, which cannot happen on a
/// supported platform.
pub fn monotonic_now() -> Duration {
    clock_gettime(CLOCK_MONOTONIC).expect("CLOCK_MONOTONIC is always available")
}

/// The wall clock.
///
/// # Panics
///
/// Panics if the kernel rejects `CLOCK_REALTIME`, which cannot happen on a
/// supported platform.
pub fn realtime_now() -> SystemTime {
    let elapsed = clock_gettime(CLOCK_REALTIME).expect("CLOCK_REALTIME is always available");
    SystemTime::UNIX_EPOCH + elapsed
}

/// Fills `buf` with entropy from `getrandom(2)`.
///
/// If the kernel does not provide `getrandom`, the data is read from
/// `/dev/urandom` instead.
pub fn getrandom(buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let remaining = buf.len() - filled;
        // SAFETY: buf[filled..] is valid for writes of `remaining` bytes.
        let n = unsafe { ffi::getrandom(buf[filled..].as_mut_ptr().cast(), remaining, 0) };
        if n < 0 {
            let err = last_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                _ if err.raw_os_error() == Some(ENOSYS) => {
                    return urandom_fill(&mut buf[filled..]);
                }
                _ => return Err(err),
            }
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "getrandom made no progress",
            ));
        }
        filled += n as usize;
    }
    Ok(())
}

fn urandom_fill(buf: &mut [u8]) -> io::Result<()> {
    let fd = crate::open_path(Path::new("/dev/urandom"), O_RDONLY | O_CLOEXEC, 0)?;
    let mut filled = 0;
    while filled < buf.len() {
        match crate::read(std::os::fd::AsRawFd::as_raw_fd(&fd), &mut buf[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "/dev/urandom returned end of file",
                ));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn timespec_layout_matches_the_c_abi() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<Timespec>(), 16);
        assert_eq!(offset_of!(Timespec, tv_sec), 0);
        assert_eq!(offset_of!(Timespec, tv_nsec), 8);
    }

    #[test]
    fn monotonic_clock_is_ordered() {
        let first = monotonic_now();
        std::thread::sleep(Duration::from_millis(2));
        let second = monotonic_now();
        assert!(second >= first);
        assert!(second - first >= Duration::from_millis(1));
        let third = clock_gettime(CLOCK_MONOTONIC_RAW).unwrap();
        assert!(!third.is_zero());
    }

    #[test]
    fn realtime_is_after_epoch() {
        let now = realtime_now();
        let since = now.duration_since(UNIX_EPOCH).unwrap();
        assert!(since.as_secs() > 0);
        assert!(clock_gettime(CLOCK_REALTIME).is_ok());
    }

    #[test]
    fn getrandom_is_nonzero_and_varies() {
        let mut first = [0u8; 64];
        let mut second = [0u8; 64];
        getrandom(&mut first).unwrap();
        getrandom(&mut second).unwrap();
        assert!(first.iter().any(|&b| b != 0));
        assert_ne!(first, second, "two draws must not be identical");
        getrandom(&mut []).unwrap();
    }
}
