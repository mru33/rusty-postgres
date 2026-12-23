//! Process management: spawning, waiting, process groups, sessions and pidfds.
//!
//! Children are started with `posix_spawn`/`posix_spawnp`, so no `fork` is
//! performed and the caller's memory is never shared with a half-initialized
//! child. File descriptor changes and process attributes are described by
//! [`SpawnFileActions`] and [`SpawnAttr`], both initialized and destroyed by
//! their owning types.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null;
use std::time::Duration;

use crate::{CInt, CVoid, O_CLOEXEC, O_RDWR, POLLIN, PollFd, SigMask, Signal, poll};

/// `POSIX_SPAWN_SETPGROUP`
const POSIX_SPAWN_SETPGROUP: i16 = 0x02;
/// `POSIX_SPAWN_SETSIGDEF`
const POSIX_SPAWN_SETSIGDEF: i16 = 0x04;
/// `POSIX_SPAWN_SETSIGMASK`
const POSIX_SPAWN_SETSIGMASK: i16 = 0x08;
/// `POSIX_SPAWN_SETSID` (glibc extension)
const POSIX_SPAWN_SETSID: i16 = 0x80;
/// `WNOHANG`
const WNOHANG: CInt = 1;
/// `__NR_pidfd_send_signal` on the 64-bit Linux syscall tables.
const SYS_PIDFD_SEND_SIGNAL: i64 = 424;
/// `__NR_pidfd_open` on the 64-bit Linux syscall tables.
const SYS_PIDFD_OPEN: i64 = 434;

/// The descriptor a daemon writes to in order to announce readiness.
pub const DAEMON_READY_FD: RawFd = 3;

/// Opaque storage for `posix_spawn_file_actions_t`.
///
/// The buffer is larger than the glibc struct and correctly aligned; the C
/// library only ever touches the leading bytes that it defines.
#[repr(C)]
#[derive(Default)]
struct SpawnFileActionsRaw {
    data: [u64; 16],
}

/// Opaque storage for `posix_spawnattr_t`.
#[repr(C)]
struct SpawnAttrRaw {
    data: [u64; 64],
}

impl Default for SpawnAttrRaw {
    fn default() -> Self {
        Self { data: [0; 64] }
    }
}

mod ffi {
    use super::{CInt, CVoid, SpawnAttrRaw, SpawnFileActionsRaw};
    use crate::SigMask;

    unsafe extern "C" {
        pub(super) fn posix_spawn(
            pid: *mut CInt,
            path: *const core::ffi::c_char,
            file_actions: *const SpawnFileActionsRaw,
            attr: *const SpawnAttrRaw,
            argv: *const *const core::ffi::c_char,
            envp: *const *const core::ffi::c_char,
        ) -> CInt;
        pub(super) fn posix_spawnp(
            pid: *mut CInt,
            file: *const core::ffi::c_char,
            file_actions: *const SpawnFileActionsRaw,
            attr: *const SpawnAttrRaw,
            argv: *const *const core::ffi::c_char,
            envp: *const *const core::ffi::c_char,
        ) -> CInt;
        pub(super) fn posix_spawn_file_actions_init(actions: *mut SpawnFileActionsRaw) -> CInt;
        pub(super) fn posix_spawn_file_actions_destroy(actions: *mut SpawnFileActionsRaw) -> CInt;
        pub(super) fn posix_spawn_file_actions_adddup2(
            actions: *mut SpawnFileActionsRaw,
            fd: CInt,
            new_fd: CInt,
        ) -> CInt;
        pub(super) fn posix_spawn_file_actions_addopen(
            actions: *mut SpawnFileActionsRaw,
            fd: CInt,
            path: *const core::ffi::c_char,
            oflag: CInt,
            mode: u32,
        ) -> CInt;
        pub(super) fn posix_spawn_file_actions_addclose(
            actions: *mut SpawnFileActionsRaw,
            fd: CInt,
        ) -> CInt;
        pub(super) fn posix_spawnattr_init(attr: *mut SpawnAttrRaw) -> CInt;
        pub(super) fn posix_spawnattr_destroy(attr: *mut SpawnAttrRaw) -> CInt;
        pub(super) fn posix_spawnattr_setflags(attr: *mut SpawnAttrRaw, flags: i16) -> CInt;
        pub(super) fn posix_spawnattr_setsigmask(
            attr: *mut SpawnAttrRaw,
            mask: *const SigMask,
        ) -> CInt;
        pub(super) fn posix_spawnattr_setsigdefault(
            attr: *mut SpawnAttrRaw,
            mask: *const SigMask,
        ) -> CInt;
        pub(super) fn posix_spawnattr_setpgroup(attr: *mut SpawnAttrRaw, pgroup: CInt) -> CInt;
        pub(super) fn waitpid(pid: CInt, status: *mut CInt, options: CInt) -> CInt;
        pub(super) fn setpgid(pid: CInt, pgid: CInt) -> CInt;
        pub(super) fn getpgid(pid: CInt) -> CInt;
        pub(super) fn setsid() -> CInt;
        pub(super) fn getsid(pid: CInt) -> CInt;
        pub(super) fn getppid() -> CInt;
        pub(super) fn getpid() -> CInt;
        pub(super) fn getuid() -> u32;
        pub(super) fn geteuid() -> u32;
        pub(super) fn getgid() -> u32;
        pub(super) fn syscall(number: i64, ...) -> i64;
        pub(super) fn read(fd: CInt, buf: *mut CVoid, count: usize) -> isize;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn check_spawn(rc: CInt) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

/// File descriptor changes applied to a child between spawn and exec.
pub struct SpawnFileActions {
    raw: SpawnFileActionsRaw,
}

impl SpawnFileActions {
    /// Creates an empty action list.
    pub fn new() -> io::Result<Self> {
        let mut raw = SpawnFileActionsRaw::default();
        // SAFETY: raw is a live, aligned buffer large enough for the C struct.
        check_spawn(unsafe { ffi::posix_spawn_file_actions_init(&mut raw) })?;
        Ok(Self { raw })
    }

    /// Makes `new_fd` in the child refer to the same file as `fd`.
    pub fn dup2(&mut self, fd: RawFd, new_fd: RawFd) -> io::Result<()> {
        // SAFETY: self.raw was initialized and the two descriptors are
        // integers interpreted by the C library.
        check_spawn(unsafe { ffi::posix_spawn_file_actions_adddup2(&mut self.raw, fd, new_fd) })
    }

    /// Opens `path` in the child as `fd` with `flags` and `mode`.
    pub fn open(&mut self, fd: RawFd, path: &Path, flags: CInt, mode: u32) -> io::Result<()> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path contains an interior NUL")
        })?;
        // SAFETY: path is NUL-terminated and lives for the call; self.raw was
        // initialized.
        check_spawn(unsafe {
            ffi::posix_spawn_file_actions_addopen(&mut self.raw, fd, path.as_ptr(), flags, mode)
        })
    }

    /// Closes `fd` in the child.
    pub fn close(&mut self, fd: RawFd) -> io::Result<()> {
        // SAFETY: self.raw was initialized and fd is a plain integer.
        check_spawn(unsafe { ffi::posix_spawn_file_actions_addclose(&mut self.raw, fd) })
    }
}

impl Drop for SpawnFileActions {
    fn drop(&mut self) {
        // SAFETY: self.raw was initialized by posix_spawn_file_actions_init and
        // is destroyed exactly once here.
        unsafe {
            ffi::posix_spawn_file_actions_destroy(&mut self.raw);
        }
    }
}

/// Attributes applied to a child between spawn and exec.
pub struct SpawnAttr {
    raw: SpawnAttrRaw,
    flags: i16,
}

impl SpawnAttr {
    /// Creates an empty attribute set.
    pub fn new() -> io::Result<Self> {
        let mut raw = SpawnAttrRaw::default();
        // SAFETY: raw is a live, aligned buffer large enough for the C struct.
        check_spawn(unsafe { ffi::posix_spawnattr_init(&mut raw) })?;
        Ok(Self { raw, flags: 0 })
    }

    fn set_flags(&mut self, flags: i16) -> io::Result<()> {
        let combined = self.flags | flags;
        // SAFETY: self.raw was initialized and the flag word is a plain integer.
        check_spawn(unsafe { ffi::posix_spawnattr_setflags(&mut self.raw, combined) })?;
        self.flags = combined;
        Ok(())
    }

    /// Gives the child `mask` as its signal mask before exec.
    pub fn set_signal_mask(&mut self, mask: &SigMask) -> io::Result<()> {
        self.set_flags(POSIX_SPAWN_SETSIGMASK)?;
        // SAFETY: mask is a live sigset_t and self.raw was initialized.
        check_spawn(unsafe { ffi::posix_spawnattr_setsigmask(&mut self.raw, mask) })
    }

    /// Resets the signals in `mask` to their default disposition in the child.
    pub fn set_signal_defaults(&mut self, mask: &SigMask) -> io::Result<()> {
        self.set_flags(POSIX_SPAWN_SETSIGDEF)?;
        // SAFETY: mask is a live sigset_t and self.raw was initialized.
        check_spawn(unsafe { ffi::posix_spawnattr_setsigdefault(&mut self.raw, mask) })
    }

    /// Places the child in process group `pgroup`.
    pub fn set_process_group(&mut self, pgroup: CInt) -> io::Result<()> {
        self.set_flags(POSIX_SPAWN_SETPGROUP)?;
        // SAFETY: self.raw was initialized and pgroup is a plain integer.
        check_spawn(unsafe { ffi::posix_spawnattr_setpgroup(&mut self.raw, pgroup) })
    }

    /// Starts the child in a new session with `setsid`.
    ///
    /// This uses the glibc `POSIX_SPAWN_SETSID` extension.
    pub fn set_session(&mut self) -> io::Result<()> {
        self.set_flags(POSIX_SPAWN_SETSID)
    }
}

impl Drop for SpawnAttr {
    fn drop(&mut self) {
        // SAFETY: self.raw was initialized by posix_spawnattr_init and is
        // destroyed exactly once here.
        unsafe {
            ffi::posix_spawnattr_destroy(&mut self.raw);
        }
    }
}

fn c_string_array(
    values: &[&str],
    what: &str,
) -> io::Result<(Vec<CString>, Vec<*const core::ffi::c_char>)> {
    let mut owned = Vec::with_capacity(values.len());
    for value in values {
        owned.push(CString::new(*value).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{what} contains an interior NUL"),
            )
        })?);
    }
    let mut pointers: Vec<*const core::ffi::c_char> =
        owned.iter().map(|value| value.as_ptr()).collect();
    pointers.push(null());
    Ok((owned, pointers))
}

fn spawn(
    search_path: bool,
    program: &Path,
    argv: &[&str],
    envp: &[&str],
    actions: Option<&SpawnFileActions>,
    attr: Option<&SpawnAttr>,
) -> io::Result<Child> {
    if argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "argv must contain at least the program name",
        ));
    }
    let program = CString::new(program.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "path contains an interior NUL")
    })?;
    let (_argv_owned, argv_ptr) = c_string_array(argv, "argument")?;
    let (_envp_owned, envp_ptr) = c_string_array(envp, "environment entry")?;
    let mut pid: CInt = -1;
    let actions_ptr = actions.map_or(null(), |value| &value.raw);
    let attr_ptr = attr.map_or(null(), |value| &value.raw);
    // SAFETY: program is NUL-terminated, argv_ptr and envp_ptr point to arrays
    // of live NUL-terminated strings terminated by a null pointer, and the
    // optional actions/attr buffers are initialized and outlive the call.
    let rc = unsafe {
        if search_path {
            ffi::posix_spawnp(
                &mut pid,
                program.as_ptr(),
                actions_ptr,
                attr_ptr,
                argv_ptr.as_ptr(),
                envp_ptr.as_ptr(),
            )
        } else {
            ffi::posix_spawn(
                &mut pid,
                program.as_ptr(),
                actions_ptr,
                attr_ptr,
                argv_ptr.as_ptr(),
                envp_ptr.as_ptr(),
            )
        }
    };
    check_spawn(rc)?;
    Ok(Child::new(pid))
}

/// Spawns `program` with an explicit executable path.
///
/// `argv` must contain at least the program name and `envp` is the complete
/// environment. The optional actions and attributes are applied before exec.
pub fn posix_spawn(
    program: &Path,
    argv: &[&str],
    envp: &[&str],
    actions: Option<&SpawnFileActions>,
    attr: Option<&SpawnAttr>,
) -> io::Result<Child> {
    spawn(false, program, argv, envp, actions, attr)
}

/// Spawns `program`, searching `PATH` when it contains no slash.
pub fn posix_spawnp(
    program: &Path,
    argv: &[&str],
    envp: &[&str],
    actions: Option<&SpawnFileActions>,
    attr: Option<&SpawnAttr>,
) -> io::Result<Child> {
    spawn(true, program, argv, envp, actions, attr)
}

/// The decoded wait status of a child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    raw: CInt,
}

impl ExitStatus {
    /// The raw status word as returned by `waitpid`.
    pub fn raw(&self) -> CInt {
        self.raw
    }

    /// Whether the process exited normally with code zero.
    pub fn success(&self) -> bool {
        self.code() == Some(0)
    }

    /// The exit code, when the process exited normally.
    pub fn code(&self) -> Option<CInt> {
        if self.raw & 0x7f == 0 {
            Some((self.raw >> 8) & 0xff)
        } else {
            None
        }
    }

    /// The terminating signal number, when the process was killed.
    pub fn signal_number(&self) -> Option<CInt> {
        let signal = self.raw & 0x7f;
        if signal == 0 || signal == 0x7f {
            None
        } else {
            Some(signal)
        }
    }

    /// The terminating signal, when it is one this crate names.
    pub fn signal(&self) -> Option<Signal> {
        self.signal_number().and_then(Signal::from_number)
    }

    /// Whether the process produced a core dump.
    pub fn core_dumped(&self) -> bool {
        self.signal_number().is_some() && self.raw & 0x80 != 0
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.code(), self.signal_number()) {
            (Some(code), _) => write!(f, "exit status: {code}"),
            (_, Some(signal)) => write!(f, "signal: {signal}"),
            _ => write!(f, "status: {}", self.raw),
        }
    }
}

/// A spawned child process.
///
/// Dropping the handle reaps the child if it has already exited; a still
/// running child is left alone.
pub struct Child {
    pid: CInt,
    status: Option<ExitStatus>,
}

impl Child {
    fn new(pid: CInt) -> Self {
        Self { pid, status: None }
    }

    /// The process id.
    pub fn pid(&self) -> CInt {
        self.pid
    }

    /// Blocks until the child exits and returns its status.
    ///
    /// Retries when the wait is interrupted by a signal.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        loop {
            let mut raw: CInt = 0;
            // SAFETY: raw is a live out-parameter and pid is our unreaped child.
            let rc = unsafe { ffi::waitpid(self.pid, &mut raw, 0) };
            if rc < 0 {
                let err = last_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            let status = ExitStatus { raw };
            self.status = Some(status);
            return Ok(status);
        }
    }

    /// Returns the child's status if it has exited, without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let mut raw: CInt = 0;
        // SAFETY: raw is a live out-parameter and pid is our unreaped child.
        let rc = unsafe { ffi::waitpid(self.pid, &mut raw, WNOHANG) };
        if rc < 0 {
            return Err(last_error());
        }
        if rc == 0 {
            return Ok(None);
        }
        let status = ExitStatus { raw };
        self.status = Some(status);
        Ok(Some(status))
    }

    /// Sends `signal` to the child.
    pub fn kill(&self, signal: Signal) -> io::Result<()> {
        crate::kill(self.pid, signal)
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.try_wait();
    }
}

/// Sets the process group of `pid` (zero means the caller).
pub fn setpgid(pid: CInt, pgid: CInt) -> io::Result<()> {
    // SAFETY: setpgid has no memory-safety preconditions.
    if unsafe { ffi::setpgid(pid, pgid) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Returns the process group of `pid` (zero means the caller).
pub fn getpgid(pid: CInt) -> io::Result<CInt> {
    // SAFETY: getpgid has no memory-safety preconditions.
    let pgid = unsafe { ffi::getpgid(pid) };
    if pgid < 0 {
        Err(last_error())
    } else {
        Ok(pgid)
    }
}

/// Creates a new session with the caller as leader and returns its id.
pub fn setsid() -> io::Result<CInt> {
    // SAFETY: setsid has no memory-safety preconditions.
    let sid = unsafe { ffi::setsid() };
    if sid < 0 { Err(last_error()) } else { Ok(sid) }
}

/// Returns the session id of `pid` (zero means the caller).
pub fn getsid(pid: CInt) -> io::Result<CInt> {
    // SAFETY: getsid has no memory-safety preconditions.
    let sid = unsafe { ffi::getsid(pid) };
    if sid < 0 { Err(last_error()) } else { Ok(sid) }
}

/// The process id.
pub fn getpid() -> CInt {
    // SAFETY: getpid has no memory-safety preconditions.
    unsafe { ffi::getpid() }
}

/// The parent process id.
pub fn getppid() -> CInt {
    // SAFETY: getppid has no memory-safety preconditions.
    unsafe { ffi::getppid() }
}

/// The real user id.
pub fn getuid() -> u32 {
    // SAFETY: getuid has no memory-safety preconditions.
    unsafe { ffi::getuid() }
}

/// The effective user id.
pub fn geteuid() -> u32 {
    // SAFETY: geteuid has no memory-safety preconditions.
    unsafe { ffi::geteuid() }
}

/// The real group id.
pub fn getgid() -> u32 {
    // SAFETY: getgid has no memory-safety preconditions.
    unsafe { ffi::getgid() }
}

/// Opens a descriptor referring to `pid`, usable for signalling.
///
/// `flags` is currently zero; `PIDFD_NONBLOCK` is not exposed.
pub fn pidfd_open(pid: CInt, flags: u32) -> io::Result<OwnedFd> {
    // SAFETY: the syscall takes two integers and returns an fd or -errno.
    let rc = unsafe { ffi::syscall(SYS_PIDFD_OPEN, pid as u64, u64::from(flags)) };
    if rc < 0 {
        return Err(last_error());
    }
    let fd = CInt::try_from(rc)
        .map_err(|_| io::Error::other("pidfd_open returned an out-of-range descriptor"))?;
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Sends `signal` to the process behind `pidfd`.
pub fn pidfd_send_signal(pidfd: RawFd, signal: Signal) -> io::Result<()> {
    // SAFETY: the syscall takes the descriptor, a signal number, a null
    // siginfo pointer and a flags word of zero.
    let rc = unsafe {
        ffi::syscall(
            SYS_PIDFD_SEND_SIGNAL,
            u64::from(pidfd as u32),
            signal.number() as u64,
            0u64,
            0u64,
        )
    };
    if rc < 0 { Err(last_error()) } else { Ok(()) }
}

/// A daemonized process started by [`daemonize`].
pub struct Daemon {
    child: Child,
    ready: OwnedFd,
}

impl Daemon {
    /// The daemon's process id.
    pub fn pid(&self) -> CInt {
        self.child.pid()
    }

    /// Waits until the daemon writes one byte to [`DAEMON_READY_FD`].
    ///
    /// `None` waits indefinitely. Returns [`io::ErrorKind::TimedOut`] when the
    /// timeout expires first.
    pub fn wait_ready(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let mut fds = [PollFd::new(self.ready.as_raw_fd(), POLLIN)];
        if poll(&mut fds, timeout)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon did not signal readiness",
            ));
        }
        let mut byte = [0u8; 1];
        // SAFETY: byte is writable for one byte; ready is a live descriptor.
        let n = unsafe { ffi::read(self.ready.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
        if n < 0 {
            return Err(last_error());
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon closed the readiness pipe without signalling",
            ));
        }
        Ok(())
    }

    /// Sends `signal` to the daemon.
    pub fn kill(&self, signal: Signal) -> io::Result<()> {
        self.child.kill(signal)
    }

    /// Waits for the daemon to exit.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}

/// Starts `program` as a daemon in a new session.
///
/// Standard input, output and error are redirected to `/dev/null`, and the
/// child inherits [`DAEMON_READY_FD`] so it can announce readiness once it has
/// initialized. The caller waits with [`Daemon::wait_ready`].
///
/// The child is started with `posix_spawn` and the `POSIX_SPAWN_SETSID`
/// attribute, which performs `setsid` before exec; no `fork` is involved.
pub fn daemonize(program: &Path, argv: &[&str], envp: &[&str]) -> io::Result<Daemon> {
    let (ready_read, ready_write) = crate::pipe2(0)?;
    let devnull = crate::open_path(Path::new("/dev/null"), O_RDWR | O_CLOEXEC, 0)?;
    let mut actions = SpawnFileActions::new()?;
    for fd in [0, 1, 2] {
        actions.dup2(devnull.as_raw_fd(), fd)?;
    }
    // Close the read end first so that a read end numbered 3 cannot be closed
    // after the readiness descriptor has been installed there.
    actions.close(ready_read.as_raw_fd())?;
    actions.dup2(ready_write.as_raw_fd(), DAEMON_READY_FD)?;
    if ready_write.as_raw_fd() != DAEMON_READY_FD {
        actions.close(ready_write.as_raw_fd())?;
    }
    if devnull.as_raw_fd() != DAEMON_READY_FD && devnull.as_raw_fd() > 2 {
        actions.close(devnull.as_raw_fd())?;
    }
    let mut attr = SpawnAttr::new()?;
    attr.set_session()?;
    let child = posix_spawn(program, argv, envp, Some(&actions), Some(&attr))?;
    drop(ready_write);
    drop(devnull);
    Ok(Daemon {
        child,
        ready: ready_read,
    })
}

/// Waits until `predicate` holds or `timeout` elapses.
///
/// Used by callers that must observe an asynchronous attribute of a child.
pub fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> io::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    while !predicate() {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "condition was not reached before the deadline",
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_RDONLY, SIGTERM};

    fn drain(fd: RawFd) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            match crate::read(fd, &mut buf) {
                Ok(0) => return out,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => panic!("read failed: {err}"),
            }
        }
    }

    #[test]
    fn spawn_true_exits_zero() {
        let mut child = posix_spawn(Path::new("/bin/true"), &["true"], &[], None, None).unwrap();
        assert!(child.pid() > 0);
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(status.code(), Some(0));
        assert_eq!(status.signal(), None);
    }

    #[test]
    fn spawn_false_decodes_exit_one() {
        let mut child = posix_spawn(Path::new("/bin/false"), &["false"], &[], None, None).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert_eq!(status.code(), Some(1));
    }

    #[test]
    fn spawnp_finds_program_in_path() {
        let mut child = posix_spawnp(Path::new("true"), &["true"], &[], None, None).unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn spawn_file_actions_redirect_stdin() {
        let path = std::env::temp_dir().join(format!(
            "rusty_sys_spawn_{}_{}.bin",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        std::fs::write(&path, b"redirected").unwrap();
        let (reader, writer) = crate::pipe2(O_CLOEXEC).unwrap();
        let mut actions = SpawnFileActions::new().unwrap();
        actions.open(0, &path, O_RDONLY, 0).unwrap();
        actions.dup2(writer.as_raw_fd(), 1).unwrap();
        let mut child =
            posix_spawn(Path::new("/bin/cat"), &["cat"], &[], Some(&actions), None).unwrap();
        drop(writer);
        let output = drain(reader.as_raw_fd());
        assert!(child.wait().unwrap().success());
        assert_eq!(output, b"redirected");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn kill_sleeping_child_decodes_signal() {
        let mut child =
            posix_spawn(Path::new("/bin/sleep"), &["sleep", "30"], &[], None, None).unwrap();
        child.kill(Signal::Term).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(Signal::Term));
        assert_eq!(status.signal_number(), Some(SIGTERM));
        assert_eq!(status.code(), None);
    }

    #[test]
    fn process_group_and_session_roundtrip() {
        // Setting the caller's own group to its current value is a no-op that
        // still exercises both wrappers.
        let pgid = getpgid(0).unwrap();
        setpgid(0, pgid).unwrap();
        assert_eq!(getpgid(0).unwrap(), pgid);

        let mut attr = SpawnAttr::new().unwrap();
        attr.set_process_group(0).unwrap();
        let mut child = posix_spawn(
            Path::new("/bin/sleep"),
            &["sleep", "30"],
            &[],
            None,
            Some(&attr),
        )
        .unwrap();
        let pid = child.pid();
        assert_eq!(getpgid(pid).unwrap(), pid);
        child.kill(Signal::Term).unwrap();
        child.wait().unwrap();

        let mut attr = SpawnAttr::new().unwrap();
        attr.set_session().unwrap();
        let mut child = posix_spawn(
            Path::new("/bin/sleep"),
            &["sleep", "30"],
            &[],
            None,
            Some(&attr),
        )
        .unwrap();
        let pid = child.pid();
        wait_until(Duration::from_secs(5), || getsid(pid).ok() == Some(pid)).unwrap();
        assert_eq!(getsid(pid).unwrap(), pid);
        assert_eq!(getpgid(pid).unwrap(), pid);
        child.kill(Signal::Term).unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn process_ids_are_sane() {
        assert_eq!(getpid(), std::process::id() as CInt);
        assert!(getppid() >= 0);
        assert!(getsid(0).unwrap() > 0);
        assert!(getpgid(0).unwrap() > 0);
        let _ = (getuid(), geteuid(), getgid());
    }

    #[test]
    fn pidfd_can_signal_a_child() {
        let mut child =
            posix_spawn(Path::new("/bin/sleep"), &["sleep", "30"], &[], None, None).unwrap();
        let pidfd = match pidfd_open(child.pid(), 0) {
            Ok(fd) => fd,
            Err(err) if err.raw_os_error() == Some(38) => return,
            Err(err) => panic!("pidfd_open failed: {err}"),
        };
        pidfd_send_signal(pidfd.as_raw_fd(), Signal::Term).unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(Signal::Term));
    }

    #[test]
    fn daemonize_notifies_readiness() {
        let mut daemon =
            daemonize(Path::new("/bin/sh"), &["sh", "-c", "echo ready >&3"], &[]).unwrap();
        daemon.wait_ready(Some(Duration::from_secs(5))).unwrap();
        assert!(daemon.wait().unwrap().success());
    }

    #[test]
    fn daemonize_times_out_without_notification() {
        let mut daemon =
            daemonize(Path::new("/bin/sh"), &["sh", "-c", "exec sleep 30"], &[]).unwrap();
        let err = daemon
            .wait_ready(Some(Duration::from_millis(50)))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        daemon.kill(Signal::Term).unwrap();
        daemon.wait().unwrap();
    }
}
