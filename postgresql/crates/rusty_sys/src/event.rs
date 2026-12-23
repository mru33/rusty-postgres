//! Event notification: `poll`, `epoll`, `eventfd` and `pipe2`.
//!
//! Handles are wrapped in owning types ([`Epoll`], [`EventFd`]) or [`OwnedFd`], so
//! descriptors are closed exactly once even on error paths.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use crate::{CInt, CUInt};

/// `POLLIN`
pub const POLLIN: i16 = 0x001;
/// `POLLPRI`
pub const POLLPRI: i16 = 0x002;
/// `POLLOUT`
pub const POLLOUT: i16 = 0x004;
/// `POLLERR`
pub const POLLERR: i16 = 0x008;
/// `POLLHUP`
pub const POLLHUP: i16 = 0x010;
/// `POLLNVAL`
pub const POLLNVAL: i16 = 0x020;

/// `EPOLLIN`
pub const EPOLLIN: u32 = 0x001;
/// `EPOLLOUT`
pub const EPOLLOUT: u32 = 0x004;
/// `EPOLLERR`
pub const EPOLLERR: u32 = 0x008;
/// `EPOLLHUP`
pub const EPOLLHUP: u32 = 0x010;
/// `EPOLLET`
pub const EPOLLET: u32 = 1 << 31;

/// `EPOLL_CTL_ADD`
pub const EPOLL_CTL_ADD: CInt = 1;
/// `EPOLL_CTL_DEL`
pub const EPOLL_CTL_DEL: CInt = 2;
/// `EPOLL_CTL_MOD`
pub const EPOLL_CTL_MOD: CInt = 3;
/// `EPOLL_CLOEXEC`
pub const EPOLL_CLOEXEC: CInt = crate::O_CLOEXEC;

/// `EFD_CLOEXEC`
pub const EFD_CLOEXEC: CInt = crate::O_CLOEXEC;
/// `EFD_NONBLOCK`
pub const EFD_NONBLOCK: CInt = crate::O_NONBLOCK;
/// `EFD_SEMAPHORE`
pub const EFD_SEMAPHORE: CInt = 1;

/// `nfds_t` on 64-bit Linux.
type NFds = u64;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct RawPollFd {
    fd: CInt,
    events: i16,
    revents: i16,
}

/// A `pollfd` entry.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct PollFd {
    raw: RawPollFd,
}

impl PollFd {
    /// Watches `fd` for the given `events` (a combination of [`POLLIN`], [`POLLOUT`], …).
    pub fn new(fd: RawFd, events: i16) -> Self {
        Self {
            raw: RawPollFd {
                fd,
                events,
                revents: 0,
            },
        }
    }

    /// The watched descriptor.
    pub fn fd(&self) -> RawFd {
        self.raw.fd
    }

    /// The requested event mask.
    pub fn events(&self) -> i16 {
        self.raw.events
    }

    /// The event mask reported by the last [`poll`] call.
    pub fn revents(&self) -> i16 {
        self.raw.revents
    }

    /// Whether the descriptor is readable.
    pub fn is_readable(&self) -> bool {
        self.raw.revents & POLLIN != 0
    }

    /// Whether the descriptor is writable.
    pub fn is_writable(&self) -> bool {
        self.raw.revents & POLLOUT != 0
    }

    /// Whether the descriptor reported an error or hangup.
    pub fn has_error(&self) -> bool {
        self.raw.revents & (POLLERR | POLLHUP | POLLNVAL) != 0
    }

    /// Clears the reported events so the entry can be reused.
    pub fn clear_revents(&mut self) {
        self.raw.revents = 0;
    }
}

/// An `epoll_event`.
///
/// The Linux ABI packs this structure on x86_64 but not on aarch64, hence the
/// conditional representation. Fields are only ever accessed by value.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy)]
pub struct EpollEvent {
    events: u32,
    token: u64,
}

impl EpollEvent {
    /// Builds an event with the given mask and user token.
    pub fn new(events: u32, token: u64) -> Self {
        Self { events, token }
    }

    /// The event mask.
    pub fn events(&self) -> u32 {
        self.events
    }

    /// The token that was registered with the descriptor.
    pub fn token(&self) -> u64 {
        self.token
    }
}

mod ffi {
    use super::{CInt, CUInt, EpollEvent, NFds, RawPollFd};

    unsafe extern "C" {
        pub(super) fn poll(fds: *mut RawPollFd, nfds: NFds, timeout: CInt) -> CInt;
        pub(super) fn epoll_create1(flags: CInt) -> CInt;
        pub(super) fn epoll_ctl(epfd: CInt, op: CInt, fd: CInt, event: *mut EpollEvent) -> CInt;
        pub(super) fn epoll_wait(
            epfd: CInt,
            events: *mut EpollEvent,
            maxevents: CInt,
            timeout: CInt,
        ) -> CInt;
        pub(super) fn eventfd(initval: CUInt, flags: CInt) -> CInt;
        pub(super) fn pipe2(fds: *mut CInt, flags: CInt) -> CInt;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn timeout_millis(timeout: Option<Duration>) -> CInt {
    match timeout {
        None => -1,
        Some(duration) => duration.as_millis().min(CInt::MAX as u128) as CInt,
    }
}

/// Waits until at least one descriptor is ready or the timeout expires.
///
/// Returns the number of entries with a non-zero `revents`. `None` blocks
/// indefinitely; `Some(Duration::ZERO)` returns immediately.
pub fn poll(fds: &mut [PollFd], timeout: Option<Duration>) -> io::Result<usize> {
    let deadline = timeout.map(|limit| Instant::now() + limit);
    loop {
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let raw = fds.as_mut_ptr().cast::<RawPollFd>();
        // SAFETY: fds is a contiguous slice of PollFd, which is repr(C) over RawPollFd,
        // and the kernel writes at most fds.len() entries.
        let n = unsafe { ffi::poll(raw, fds.len() as NFds, timeout_millis(remaining)) };
        if n < 0 {
            let err = last_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

/// Creates an epoll instance.
pub fn epoll_create1(flags: CInt) -> io::Result<OwnedFd> {
    // SAFETY: epoll_create1 has no memory-safety preconditions.
    let fd = unsafe { ffi::epoll_create1(flags) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// An owning epoll instance.
pub struct Epoll {
    fd: OwnedFd,
}

impl Epoll {
    /// Creates an epoll instance with `EPOLL_CLOEXEC`.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            fd: epoll_create1(EPOLL_CLOEXEC)?,
        })
    }

    /// Registers `fd` with the given event mask and token.
    pub fn add(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        self.control(EPOLL_CTL_ADD, fd, events, token)
    }

    /// Changes the event mask and token of a registered `fd`.
    pub fn modify(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        self.control(EPOLL_CTL_MOD, fd, events, token)
    }

    /// Removes `fd` from the interest list.
    pub fn delete(&self, fd: RawFd) -> io::Result<()> {
        // SAFETY: the event argument is ignored for EPOLL_CTL_DEL and may be null.
        let rc =
            unsafe { ffi::epoll_ctl(self.fd.as_raw_fd(), EPOLL_CTL_DEL, fd, std::ptr::null_mut()) };
        if rc < 0 { Err(last_error()) } else { Ok(()) }
    }

    fn control(&self, op: CInt, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut event = EpollEvent::new(events, token);
        // SAFETY: event is a live epoll_event for the duration of the call.
        let rc = unsafe { ffi::epoll_ctl(self.fd.as_raw_fd(), op, fd, &mut event) };
        if rc < 0 { Err(last_error()) } else { Ok(()) }
    }

    /// Waits for ready events.
    ///
    /// Returns the number of events stored in `events`. `None` blocks
    /// indefinitely; `Some(Duration::ZERO)` returns immediately.
    pub fn wait(&self, events: &mut [EpollEvent], timeout: Option<Duration>) -> io::Result<usize> {
        if events.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "epoll_wait needs room for at least one event",
            ));
        }
        let maxevents = events.len().min(CInt::MAX as usize) as CInt;
        let deadline = timeout.map(|limit| Instant::now() + limit);
        loop {
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            // SAFETY: events is valid for writes of maxevents epoll_event values.
            let n = unsafe {
                ffi::epoll_wait(
                    self.fd.as_raw_fd(),
                    events.as_mut_ptr(),
                    maxevents,
                    timeout_millis(remaining),
                )
            };
            if n < 0 {
                let err = last_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }
}

impl AsRawFd for Epoll {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl AsFd for Epoll {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Creates an eventfd object.
pub fn eventfd(initval: u32, flags: CInt) -> io::Result<OwnedFd> {
    // SAFETY: eventfd has no memory-safety preconditions.
    let fd = unsafe { ffi::eventfd(initval, flags) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// An owning eventfd counter.
pub struct EventFd {
    fd: OwnedFd,
}

impl EventFd {
    /// Creates an eventfd with the given initial value.
    ///
    /// When `nonblocking` is true, reads and writes return `WouldBlock` instead of
    /// sleeping.
    pub fn new(initial: u32, nonblocking: bool) -> io::Result<Self> {
        let flags = EFD_CLOEXEC | if nonblocking { EFD_NONBLOCK } else { 0 };
        Ok(Self {
            fd: eventfd(initial, flags)?,
        })
    }

    /// Adds `value` to the counter, waking any waiters.
    pub fn write(&self, value: u64) -> io::Result<()> {
        crate::write_all(self.fd.as_raw_fd(), &value.to_ne_bytes())
    }

    /// Reads and resets the counter.
    pub fn read(&self) -> io::Result<u64> {
        let mut buf = [0u8; 8];
        let n = crate::read(self.fd.as_raw_fd(), &mut buf)?;
        if n != buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short eventfd read",
            ));
        }
        Ok(u64::from_ne_bytes(buf))
    }
}

impl AsRawFd for EventFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl AsFd for EventFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Creates a pipe, returning `(reader, writer)`.
pub fn pipe2(flags: CInt) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as CInt; 2];
    // SAFETY: fds points to two writable C ints.
    if unsafe { ffi::pipe2(fds.as_mut_ptr(), flags) } < 0 {
        return Err(last_error());
    }
    // SAFETY: both descriptors are fresh and owned by us.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_CLOEXEC, O_NONBLOCK};

    #[test]
    fn pollfd_layout_matches_the_c_abi() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<PollFd>(), 8);
        assert_eq!(size_of::<RawPollFd>(), 8);
        assert_eq!(offset_of!(RawPollFd, fd), 0);
        assert_eq!(offset_of!(RawPollFd, events), 4);
        assert_eq!(offset_of!(RawPollFd, revents), 6);
    }

    #[test]
    fn poll_reports_readiness() {
        let (reader, writer) = pipe2(O_CLOEXEC | O_NONBLOCK).unwrap();
        crate::write_all(writer.as_raw_fd(), b"x").unwrap();
        let mut fds = [PollFd::new(reader.as_raw_fd(), POLLIN)];
        assert_eq!(poll(&mut fds, Some(Duration::from_millis(100))).unwrap(), 1);
        assert!(fds[0].is_readable());
        assert_eq!(fds[0].fd(), reader.as_raw_fd());
        assert_eq!(fds[0].events(), POLLIN);
        fds[0].clear_revents();
        assert_eq!(fds[0].revents(), 0);
    }

    #[test]
    fn poll_times_out() {
        let (reader, _writer) = pipe2(O_CLOEXEC | O_NONBLOCK).unwrap();
        let mut fds = [PollFd::new(reader.as_raw_fd(), POLLIN)];
        let start = std::time::Instant::now();
        assert_eq!(poll(&mut fds, Some(Duration::from_millis(30))).unwrap(), 0);
        assert!(start.elapsed() >= Duration::from_millis(20));
        assert_eq!(
            poll(&mut fds, Some(Duration::ZERO)).unwrap(),
            0,
            "zero timeout must not block"
        );
    }

    #[test]
    fn epoll_reports_readiness() {
        let epoll = Epoll::new().unwrap();
        let event = EventFd::new(0, true).unwrap();
        epoll.add(event.as_raw_fd(), EPOLLIN, 42).unwrap();
        event.write(7).unwrap();
        let mut events = [EpollEvent::new(0, 0); 8];
        assert_eq!(
            epoll
                .wait(&mut events, Some(Duration::from_millis(100)))
                .unwrap(),
            1
        );
        assert_eq!(events[0].token(), 42);
        assert_ne!(events[0].events() & EPOLLIN, 0);
        assert_eq!(event.read().unwrap(), 7);

        epoll.modify(event.as_raw_fd(), EPOLLOUT, 43).unwrap();
        epoll.delete(event.as_raw_fd()).unwrap();
    }

    #[test]
    fn epoll_times_out() {
        let epoll = Epoll::new().unwrap();
        let event = EventFd::new(0, true).unwrap();
        epoll.add(event.as_raw_fd(), EPOLLIN, 1).unwrap();
        let mut events = [EpollEvent::new(0, 0); 4];
        assert_eq!(
            epoll
                .wait(&mut events, Some(Duration::from_millis(30)))
                .unwrap(),
            0
        );
        assert!(epoll.wait(&mut [], Some(Duration::ZERO)).is_err());
    }

    #[test]
    fn eventfd_signals() {
        let event = EventFd::new(3, true).unwrap();
        assert_eq!(event.read().unwrap(), 3);
        event.write(5).unwrap();
        assert_eq!(event.read().unwrap(), 5);
        event.write(1).unwrap();
        event.write(1).unwrap();
        assert_eq!(event.read().unwrap(), 2);
        assert_eq!(event.read().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn pipe2_roundtrip() {
        let (reader, writer) = pipe2(O_CLOEXEC | O_NONBLOCK).unwrap();
        crate::write_all(writer.as_raw_fd(), b"pipe bytes").unwrap();
        let mut buf = [0u8; 16];
        let n = crate::read(reader.as_raw_fd(), &mut buf).unwrap();
        assert_eq!(&buf[..n], b"pipe bytes");
        assert_eq!(
            crate::read(reader.as_raw_fd(), &mut buf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
