//! Signals.
//!
//! Handlers installed here do almost nothing: they set an [`AtomicBool`] and
//! write one byte to a self-pipe. No allocation, locking, logging or other
//! non-async-signal-safe work happens in the handler; the owning thread wakes
//! up and reacts to [`signal_pending`] or the pipe.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::CInt;

/// `SIGHUP`
pub const SIGHUP: CInt = 1;
/// `SIGINT`
pub const SIGINT: CInt = 2;
/// `SIGPIPE`
pub const SIGPIPE: CInt = 13;
/// `SIGTERM`
pub const SIGTERM: CInt = 15;
/// `SIGUSR1`
pub const SIGUSR1: CInt = 10;
/// `SIGUSR2`
pub const SIGUSR2: CInt = 12;
/// `SIG_BLOCK`
pub const SIG_BLOCK: CInt = 0;
/// `SIG_UNBLOCK`
pub const SIG_UNBLOCK: CInt = 1;
/// `SIG_SETMASK`
pub const SIG_SETMASK: CInt = 2;

/// Signals whose flags this module can track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Signal {
    /// `SIGHUP`
    Hup,
    /// `SIGINT`
    Int,
    /// `SIGPIPE`
    Pipe,
    /// `SIGTERM`
    Term,
    /// `SIGUSR1`
    Usr1,
    /// `SIGUSR2`
    Usr2,
}

impl Signal {
    /// The numeric signal used by the C ABI.
    pub fn number(self) -> CInt {
        match self {
            Self::Hup => SIGHUP,
            Self::Int => SIGINT,
            Self::Pipe => SIGPIPE,
            Self::Term => SIGTERM,
            Self::Usr1 => SIGUSR1,
            Self::Usr2 => SIGUSR2,
        }
    }

    fn from_number(number: CInt) -> Option<Self> {
        match number {
            SIGHUP => Some(Self::Hup),
            SIGINT => Some(Self::Int),
            SIGPIPE => Some(Self::Pipe),
            SIGTERM => Some(Self::Term),
            SIGUSR1 => Some(Self::Usr1),
            SIGUSR2 => Some(Self::Usr2),
            _ => None,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Hup => 0,
            Self::Int => 1,
            Self::Pipe => 2,
            Self::Term => 3,
            Self::Usr1 => 4,
            Self::Usr2 => 5,
        }
    }
}

static FLAGS: [AtomicBool; 6] = [const { AtomicBool::new(false) }; 6];
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

fn flag(signal: Signal) -> &'static AtomicBool {
    &FLAGS[signal.index()]
}

/// Whether `signal` has been delivered since the last [`take_signal`].
pub fn signal_pending(signal: Signal) -> bool {
    flag(signal).load(Ordering::SeqCst)
}

/// Clears and returns the pending flag for `signal`.
pub fn take_signal(signal: Signal) -> bool {
    flag(signal).swap(false, Ordering::SeqCst)
}

/// A signal set (`sigset_t`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigMask {
    bits: [u64; 16],
}

impl SigMask {
    /// An empty set.
    pub fn empty() -> Self {
        Self { bits: [0; 16] }
    }

    /// A set containing exactly `signals`.
    pub fn of(signals: &[Signal]) -> Self {
        let mut mask = Self::empty();
        for &signal in signals {
            mask.insert(signal);
        }
        mask
    }

    fn position(signal: Signal) -> (usize, u64) {
        let index = signal.number() as usize - 1;
        (index / 64, 1u64 << (index % 64))
    }

    /// Adds `signal` to the set.
    pub fn insert(&mut self, signal: Signal) {
        let (word, bit) = Self::position(signal);
        self.bits[word] |= bit;
    }

    /// Removes `signal` from the set.
    pub fn remove(&mut self, signal: Signal) {
        let (word, bit) = Self::position(signal);
        self.bits[word] &= !bit;
    }

    /// Whether `signal` is in the set.
    pub fn contains(&self, signal: Signal) -> bool {
        let (word, bit) = Self::position(signal);
        self.bits[word] & bit != 0
    }
}

/// How [`signal_mask`] changes the mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskHow {
    /// Add the given signals to the mask.
    Block,
    /// Remove the given signals from the mask.
    Unblock,
    /// Replace the mask with the given signals.
    SetMask,
}

impl MaskHow {
    fn as_int(self) -> CInt {
        match self {
            Self::Block => SIG_BLOCK,
            Self::Unblock => SIG_UNBLOCK,
            Self::SetMask => SIG_SETMASK,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SigAction {
    handler: usize,
    mask: SigMask,
    flags: CInt,
    restorer: usize,
}

impl SigAction {
    fn empty() -> Self {
        Self {
            handler: 0,
            mask: SigMask::empty(),
            flags: 0,
            restorer: 0,
        }
    }

    fn handler(handler: extern "C" fn(CInt)) -> Self {
        Self {
            handler: handler as extern "C" fn(CInt) as usize,
            ..Self::empty()
        }
    }
}

mod ffi {
    use super::{CInt, SigAction, SigMask};

    unsafe extern "C" {
        pub(super) fn sigaction(sig: CInt, act: *const SigAction, old: *mut SigAction) -> CInt;
        pub(super) fn sigprocmask(how: CInt, set: *const SigMask, old: *mut SigMask) -> CInt;
        pub(super) fn raise(sig: CInt) -> CInt;
        pub(super) fn write(fd: CInt, buf: *const core::ffi::c_void, count: usize) -> isize;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// The handler. It only records a flag and pokes the self-pipe.
extern "C" fn handle_signal(number: CInt) {
    if let Some(signal) = Signal::from_number(number) {
        flag(signal).store(true, Ordering::SeqCst);
    }
    let fd = WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [number as u8];
        // SAFETY: `write` is async-signal-safe. `fd` is the write end of a pipe
        // kept open by the live SignalWatch, and the byte buffer is on the stack.
        unsafe { ffi::write(fd, byte.as_ptr().cast(), 1) };
    }
}

/// Manipulates the calling thread's signal mask, returning the previous mask.
pub fn signal_mask(how: MaskHow, mask: &SigMask) -> io::Result<SigMask> {
    let mut old = SigMask::empty();
    // SAFETY: mask and old are valid sigset_t values for the duration of the call.
    if unsafe { ffi::sigprocmask(how.as_int(), mask, &mut old) } < 0 {
        Err(last_error())
    } else {
        Ok(old)
    }
}

/// Restores the previous signal mask when dropped.
#[derive(Debug)]
pub struct SigMaskGuard {
    old: SigMask,
}

impl Drop for SigMaskGuard {
    fn drop(&mut self) {
        let _ = signal_mask(MaskHow::SetMask, &self.old);
    }
}

/// Blocks `signals` on the calling thread until the returned guard is dropped.
pub fn block_signals(signals: &[Signal]) -> io::Result<SigMaskGuard> {
    let old = signal_mask(MaskHow::Block, &SigMask::of(signals))?;
    Ok(SigMaskGuard { old })
}

/// Installs a handler for `signals` and creates a self-pipe for wakeups.
///
/// Only one [`SignalWatch`] may be active per process; installing a second one
/// returns `AlreadyExists`.
pub fn install_handlers(signals: &[Signal]) -> io::Result<SignalWatch> {
    if signals.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least one signal is required",
        ));
    }
    let (reader, writer) = crate::pipe2(crate::O_CLOEXEC | crate::O_NONBLOCK)?;
    if WAKE_FD
        .compare_exchange(-1, writer.as_raw_fd(), Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a SignalWatch is already installed",
        ));
    }

    let mut installed: Vec<(CInt, SigAction)> = Vec::with_capacity(signals.len());
    for &signal in signals {
        let action = SigAction::handler(handle_signal);
        let mut old = SigAction::empty();
        // SAFETY: action and old are valid sigaction structs for the call.
        if unsafe { ffi::sigaction(signal.number(), &action, &mut old) } < 0 {
            let err = last_error();
            for (number, previous) in installed.iter().rev() {
                // SAFETY: previous was produced by sigaction for the same signal.
                unsafe { ffi::sigaction(*number, previous, null_mut()) };
            }
            WAKE_FD.store(-1, Ordering::SeqCst);
            return Err(err);
        }
        installed.push((signal.number(), old));
    }

    Ok(SignalWatch {
        reader,
        writer,
        installed,
    })
}

/// Installs handlers for `SIGINT`, `SIGTERM` and `SIGPIPE`.
pub fn install_default_handlers() -> io::Result<SignalWatch> {
    install_handlers(&[Signal::Int, Signal::Term, Signal::Pipe])
}

/// Sends `signal` to the calling thread.
pub fn raise(signal: Signal) -> io::Result<()> {
    // SAFETY: raise has no memory-safety preconditions.
    if unsafe { ffi::raise(signal.number()) } != 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Installed signal handlers plus the self-pipe they wake.
pub struct SignalWatch {
    reader: OwnedFd,
    writer: OwnedFd,
    installed: Vec<(CInt, SigAction)>,
}

impl SignalWatch {
    /// The read end of the self-pipe; readable after any handled signal.
    pub fn wakeup_reader(&self) -> &OwnedFd {
        &self.reader
    }

    /// The non-blocking write end of the self-pipe.
    pub fn wakeup_writer(&self) -> &OwnedFd {
        &self.writer
    }

    /// Reads and discards all pending wakeup bytes.
    pub fn drain(&self) -> io::Result<()> {
        let mut buf = [0u8; 64];
        loop {
            match crate::read(self.reader.as_raw_fd(), &mut buf) {
                Ok(0) => return Ok(()),
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for SignalWatch {
    fn drop(&mut self) {
        for (number, previous) in self.installed.drain(..).rev() {
            // SAFETY: previous was produced by sigaction for the same signal.
            unsafe { ffi::sigaction(number, &previous, null_mut()) };
        }
        // No handler can observe the pipe after this point; the descriptors are
        // closed when the fields drop.
        WAKE_FD.store(-1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static SIGNAL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn mask_tracks_signals() {
        let mut mask = SigMask::empty();
        assert!(!mask.contains(Signal::Int));
        mask.insert(Signal::Int);
        assert!(mask.contains(Signal::Int));
        assert!(!mask.contains(Signal::Term));
        mask.remove(Signal::Int);
        assert!(!mask.contains(Signal::Int));
        assert!(SigMask::of(&[Signal::Usr1, Signal::Usr2]).contains(Signal::Usr2));
    }

    #[test]
    fn block_signals_is_restored_on_drop() {
        let before = signal_mask(MaskHow::Block, &SigMask::empty()).unwrap();
        let guard = block_signals(&[Signal::Usr2]).unwrap();
        let during = signal_mask(MaskHow::Block, &SigMask::empty()).unwrap();
        assert!(during.contains(Signal::Usr2));
        drop(guard);
        let after = signal_mask(MaskHow::Block, &SigMask::empty()).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn raise_sets_flag_and_wakes_self_pipe() {
        let _guard = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let watch = install_handlers(&[Signal::Usr1]).unwrap();
        let _ = take_signal(Signal::Usr1);
        std::thread::spawn(|| raise(Signal::Usr1).unwrap())
            .join()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while !signal_pending(Signal::Usr1) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(take_signal(Signal::Usr1));
        assert!(!take_signal(Signal::Usr1));

        let mut fds = [crate::PollFd::new(
            watch.wakeup_reader().as_raw_fd(),
            crate::POLLIN,
        )];
        assert_eq!(
            crate::poll(&mut fds, Some(Duration::from_millis(100))).unwrap(),
            1
        );
        watch.drain().unwrap();
    }
}
