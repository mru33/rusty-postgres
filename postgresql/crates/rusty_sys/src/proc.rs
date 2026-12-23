//! Process attributes, resource usage and limits.
//!
//! Covers `getrusage`, `getrlimit`/`setrlimit`, `prctl`, `uname` and `sysconf`.

use std::ffi::{CStr, CString};
use std::io;
use std::time::Duration;

use crate::{CInt, Signal};

/// `RUSAGE_SELF`
pub const RUSAGE_SELF: CInt = 0;
/// `RUSAGE_CHILDREN`
pub const RUSAGE_CHILDREN: CInt = -1;
/// `RUSAGE_THREAD`
pub const RUSAGE_THREAD: CInt = 1;

/// `RLIM_INFINITY`
pub const RLIM_INFINITY: u64 = u64::MAX;

/// `RLIMIT_CORE`
const RLIMIT_CORE: CInt = 4;
/// `RLIMIT_NOFILE`
const RLIMIT_NOFILE: CInt = 7;
/// `RLIMIT_MEMLOCK`
const RLIMIT_MEMLOCK: CInt = 8;

/// `_SC_PAGESIZE`
const SC_PAGESIZE: CInt = 30;
/// `_SC_NPROCESSORS_ONLN`
const SC_NPROCESSORS_ONLN: CInt = 84;

/// `PR_GET_DUMPABLE`
pub const PR_GET_DUMPABLE: CInt = 3;
/// `PR_SET_DUMPABLE`
pub const PR_SET_DUMPABLE: CInt = 4;
/// `PR_SET_NAME`
pub const PR_SET_NAME: CInt = 15;
/// `PR_GET_NAME`
pub const PR_GET_NAME: CInt = 16;
/// `PR_SET_NO_NEW_PRIVS`
pub const PR_SET_NO_NEW_PRIVS: CInt = 38;
/// `PR_GET_NO_NEW_PRIVS`
pub const PR_GET_NO_NEW_PRIVS: CInt = 39;
/// `PR_SET_PDEATHSIG`
pub const PR_SET_PDEATHSIG: CInt = 1;
/// `PR_GET_PDEATHSIG`
pub const PR_GET_PDEATHSIG: CInt = 2;
/// `PR_SET_CHILD_SUBREAPER`
pub const PR_SET_CHILD_SUBREAPER: CInt = 36;
/// `PR_GET_CHILD_SUBREAPER`
pub const PR_GET_CHILD_SUBREAPER: CInt = 37;

/// Maximum length of a process name, excluding the terminating NUL.
pub const PROCESS_NAME_LEN: usize = 15;

/// Whose resource usage [`getrusage`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RusageWho {
    /// The calling process.
    SelfProcess,
    /// Terminated children of the calling process.
    Children,
    /// The calling thread.
    Thread,
}

impl RusageWho {
    fn as_int(self) -> CInt {
        match self {
            Self::SelfProcess => RUSAGE_SELF,
            Self::Children => RUSAGE_CHILDREN,
            Self::Thread => RUSAGE_THREAD,
        }
    }
}

/// Resource usage of a process, thread or its children.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RUsage {
    /// User CPU time.
    pub user_time: Duration,
    /// System CPU time.
    pub system_time: Duration,
    /// Maximum resident set size in kibibytes.
    pub max_rss_kib: i64,
    /// Minor page faults.
    pub minor_faults: i64,
    /// Major page faults.
    pub major_faults: i64,
    /// Block input operations.
    pub block_inputs: i64,
    /// Block output operations.
    pub block_outputs: i64,
    /// Voluntary context switches.
    pub voluntary_switches: i64,
    /// Involuntary context switches.
    pub involuntary_switches: i64,
}

/// A resource limit: the current soft limit and the hard ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RLimit {
    /// Soft limit enforced for the process.
    pub current: u64,
    /// Hard limit, the maximum the soft limit can be raised to.
    pub max: u64,
}

/// A limit selectable through [`getrlimit`] and [`setrlimit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    /// Maximum size of a core dump file.
    Core,
    /// Maximum number of open file descriptors.
    NoFile,
    /// Maximum locked memory in bytes.
    Memlock,
}

impl Resource {
    fn as_int(self) -> CInt {
        match self {
            Self::Core => RLIMIT_CORE,
            Self::NoFile => RLIMIT_NOFILE,
            Self::Memlock => RLIMIT_MEMLOCK,
        }
    }
}

/// Kernel identification returned by [`uname`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Uname {
    /// Kernel name, for example `Linux`.
    pub sysname: String,
    /// Host name.
    pub nodename: String,
    /// Kernel release.
    pub release: String,
    /// Kernel version.
    pub version: String,
    /// Machine hardware name, for example `x86_64`.
    pub machine: String,
    /// NIS or domain name.
    pub domainname: String,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeVal {
    tv_sec: i64,
    tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the C ABI; only a subset is exposed.
struct RawRusage {
    utime: TimeVal,
    stime: TimeVal,
    maxrss: i64,
    ixrss: i64,
    idrss: i64,
    isrss: i64,
    minflt: i64,
    majflt: i64,
    nswap: i64,
    inblock: i64,
    oublock: i64,
    msgsnd: i64,
    msgrcv: i64,
    nsignals: i64,
    nvcsw: i64,
    nivcsw: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawRLimit {
    current: u64,
    max: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UtsName {
    sysname: [core::ffi::c_char; 65],
    nodename: [core::ffi::c_char; 65],
    release: [core::ffi::c_char; 65],
    version: [core::ffi::c_char; 65],
    machine: [core::ffi::c_char; 65],
    domainname: [core::ffi::c_char; 65],
}

impl Default for UtsName {
    fn default() -> Self {
        Self {
            sysname: [0; 65],
            nodename: [0; 65],
            release: [0; 65],
            version: [0; 65],
            machine: [0; 65],
            domainname: [0; 65],
        }
    }
}

mod ffi {
    use super::{CInt, RawRLimit, RawRusage, UtsName};

    unsafe extern "C" {
        pub(super) fn getrusage(who: CInt, usage: *mut RawRusage) -> CInt;
        pub(super) fn getrlimit(resource: CInt, limit: *mut RawRLimit) -> CInt;
        pub(super) fn setrlimit(resource: CInt, limit: *const RawRLimit) -> CInt;
        pub(super) fn prctl(option: CInt, ...) -> CInt;
        pub(super) fn uname(buf: *mut UtsName) -> CInt;
        pub(super) fn sysconf(name: CInt) -> i64;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn duration(seconds: i64, micros: i64) -> Duration {
    if seconds < 0 || micros < 0 {
        return Duration::ZERO;
    }
    let extra = micros as u64 / 1_000_000;
    let nanos = (micros as u64 % 1_000_000) as u32 * 1000;
    Duration::new(seconds as u64 + extra, nanos)
}

/// Reports resource usage for `who`.
pub fn getrusage(who: RusageWho) -> io::Result<RUsage> {
    let mut raw = RawRusage::default();
    // SAFETY: raw is a live, writable rusage for the duration of the call.
    if unsafe { ffi::getrusage(who.as_int(), &mut raw) } < 0 {
        return Err(last_error());
    }
    Ok(RUsage {
        user_time: duration(raw.utime.tv_sec, raw.utime.tv_usec),
        system_time: duration(raw.stime.tv_sec, raw.stime.tv_usec),
        max_rss_kib: raw.maxrss,
        minor_faults: raw.minflt,
        major_faults: raw.majflt,
        block_inputs: raw.inblock,
        block_outputs: raw.oublock,
        voluntary_switches: raw.nvcsw,
        involuntary_switches: raw.nivcsw,
    })
}

/// Reads a resource limit.
pub fn getrlimit(resource: Resource) -> io::Result<RLimit> {
    let mut raw = RawRLimit::default();
    // SAFETY: raw is a live, writable rlimit for the duration of the call.
    if unsafe { ffi::getrlimit(resource.as_int(), &mut raw) } < 0 {
        Err(last_error())
    } else {
        Ok(RLimit {
            current: raw.current,
            max: raw.max,
        })
    }
}

/// Changes a resource limit for the calling process.
///
/// Lowering the hard limit is irreversible for unprivileged processes.
///
/// # Errors
///
/// Returns `EPERM` when raising the hard limit without privilege, and
/// `EINVAL` when the soft limit exceeds the hard limit.
pub fn setrlimit(resource: Resource, limit: RLimit) -> io::Result<()> {
    let raw = RawRLimit {
        current: limit.current,
        max: limit.max,
    };
    // SAFETY: raw is a live rlimit read by the kernel for the duration of the
    // call.
    if unsafe { ffi::setrlimit(resource.as_int(), &raw) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Sets `PR_SET_NO_NEW_PRIVS`, preventing later `execve` from gaining privileges.
pub fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: prctl is variadic; PR_SET_NO_NEW_PRIVS takes one integer argument.
    if unsafe { ffi::prctl(PR_SET_NO_NEW_PRIVS, 1u64, 0u64, 0u64, 0u64) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Reads whether `PR_SET_NO_NEW_PRIVS` is in effect.
pub fn no_new_privs() -> io::Result<bool> {
    // SAFETY: prctl is variadic; PR_GET_NO_NEW_PRIVS takes no arguments.
    let rc = unsafe { ffi::prctl(PR_GET_NO_NEW_PRIVS, 0u64, 0u64, 0u64, 0u64) };
    if rc < 0 {
        Err(last_error())
    } else {
        Ok(rc != 0)
    }
}

/// Sets the calling thread's name, truncated to [`PROCESS_NAME_LEN`] bytes.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when `name` contains an interior NUL.
pub fn set_process_name(name: &str) -> io::Result<()> {
    let mut bytes = name.as_bytes();
    if bytes.len() > PROCESS_NAME_LEN {
        bytes = &bytes[..PROCESS_NAME_LEN];
    }
    let c_name = CString::new(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains NUL"))?;
    // SAFETY: c_name is a live NUL-terminated string read during the call.
    if unsafe { ffi::prctl(PR_SET_NAME, c_name.as_ptr() as u64, 0u64, 0u64, 0u64) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Returns the calling thread's name.
pub fn process_name() -> io::Result<String> {
    let mut buf = [0 as core::ffi::c_char; PROCESS_NAME_LEN + 1];
    // SAFETY: buf has room for TASK_COMM_LEN bytes and the kernel
    // NUL-terminates the name it writes.
    if unsafe { ffi::prctl(PR_GET_NAME, buf.as_mut_ptr() as u64, 0u64, 0u64, 0u64) } < 0 {
        return Err(last_error());
    }
    // SAFETY: the kernel wrote a NUL-terminated name into buf.
    Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned())
}

/// Sets whether the process is dumpable (core dumps and `ptrace` access).
pub fn set_dumpable(dumpable: bool) -> io::Result<()> {
    // SAFETY: prctl is variadic; PR_SET_DUMPABLE takes one integer argument.
    if unsafe { ffi::prctl(PR_SET_DUMPABLE, u64::from(dumpable), 0u64, 0u64, 0u64) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Reads the dumpable attribute.
pub fn dumpable() -> io::Result<bool> {
    // SAFETY: prctl is variadic; PR_GET_DUMPABLE takes no arguments.
    let rc = unsafe { ffi::prctl(PR_GET_DUMPABLE, 0u64, 0u64, 0u64, 0u64) };
    if rc < 0 {
        Err(last_error())
    } else {
        Ok(rc != 0)
    }
}

/// Sets the signal delivered to this thread when its parent thread dies.
///
/// `None` clears the setting. The signal is reset in children created by
/// `fork`, so it is normally set inside the child after spawning.
pub fn set_pdeathsig(signal: Option<Signal>) -> io::Result<()> {
    let number = signal.map_or(0, Signal::number);
    // SAFETY: prctl is variadic; PR_SET_PDEATHSIG takes one integer argument.
    if unsafe { ffi::prctl(PR_SET_PDEATHSIG, number as u64, 0u64, 0u64, 0u64) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Returns the parent-death signal, if one is set.
pub fn pdeathsig() -> io::Result<Option<Signal>> {
    let mut value: CInt = 0;
    // SAFETY: prctl is variadic; PR_GET_PDEATHSIG writes one C int through the
    // pointer we pass, which is live for the duration of the call.
    if unsafe {
        ffi::prctl(
            PR_GET_PDEATHSIG,
            (&mut value as *mut CInt) as u64,
            0u64,
            0u64,
            0u64,
        )
    } < 0
    {
        return Err(last_error());
    }
    Ok(Signal::from_number(value))
}

/// Makes this process the subreaper for orphaned descendants.
///
/// A subreaper receives reparented grandchildren instead of init.
pub fn set_child_subreaper(enabled: bool) -> io::Result<()> {
    // SAFETY: prctl is variadic; PR_SET_CHILD_SUBREAPER takes one integer.
    if unsafe { ffi::prctl(PR_SET_CHILD_SUBREAPER, u64::from(enabled), 0u64, 0u64, 0u64) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Whether this process is a child subreaper.
pub fn child_subreaper() -> io::Result<bool> {
    let mut value: CInt = 0;
    // SAFETY: prctl is variadic; PR_GET_CHILD_SUBREAPER writes one C int
    // through the pointer we pass, which is live for the call.
    if unsafe {
        ffi::prctl(
            PR_GET_CHILD_SUBREAPER,
            (&mut value as *mut CInt) as u64,
            0u64,
            0u64,
            0u64,
        )
    } < 0
    {
        Err(last_error())
    } else {
        Ok(value != 0)
    }
}

/// Identifies the running kernel.
pub fn uname() -> io::Result<Uname> {
    let mut raw = UtsName::default();
    // SAFETY: raw is a live, writable utsname for the duration of the call.
    if unsafe { ffi::uname(&mut raw) } < 0 {
        return Err(last_error());
    }
    // SAFETY: the kernel NUL-terminates every field of utsname.
    let field = |ptr: *const core::ffi::c_char| {
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    };
    Ok(Uname {
        sysname: field(raw.sysname.as_ptr()),
        nodename: field(raw.nodename.as_ptr()),
        release: field(raw.release.as_ptr()),
        version: field(raw.version.as_ptr()),
        machine: field(raw.machine.as_ptr()),
        domainname: field(raw.domainname.as_ptr()),
    })
}

/// The system page size in bytes (`_SC_PAGESIZE`).
pub fn page_size() -> io::Result<usize> {
    sysconf_value(SC_PAGESIZE)
}

/// The number of CPUs currently online (`_SC_NPROCESSORS_ONLN`).
pub fn online_cpus() -> io::Result<usize> {
    sysconf_value(SC_NPROCESSORS_ONLN)
}

fn sysconf_value(name: CInt) -> io::Result<usize> {
    // SAFETY: sysconf has no memory-safety preconditions.
    let value = unsafe { ffi::sysconf(name) };
    if value <= 0 {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sysconf returned no value for the requested name",
        ))
    } else {
        Ok(value as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libc_mirror_layouts_match_the_declarations() {
        use std::mem::size_of;

        assert_eq!(size_of::<TimeVal>(), 16);
        assert_eq!(size_of::<RawRLimit>(), 16);
        // Two timevals plus fourteen 64-bit counters.
        assert_eq!(size_of::<RawRusage>(), 144);
        // Six 65-byte NUL-terminated fields.
        assert_eq!(size_of::<UtsName>(), 390);
    }

    #[test]
    fn rusage_self_reports_time_and_faults() {
        let usage = getrusage(RusageWho::SelfProcess).unwrap();
        assert!(usage.user_time + usage.system_time >= Duration::ZERO);
        assert!(usage.max_rss_kib >= 0);
        assert!(usage.minor_faults >= 0);
        let thread = getrusage(RusageWho::Thread).unwrap();
        assert!(thread.max_rss_kib >= 0);
    }

    #[test]
    fn rlimit_nofile_is_readable() {
        let limit = getrlimit(Resource::NoFile).unwrap();
        assert!(limit.current > 0);
        assert!(limit.max >= limit.current);
        let core = getrlimit(Resource::Core).unwrap();
        let memlock = getrlimit(Resource::Memlock).unwrap();
        assert!(core.max >= core.current);
        assert!(memlock.max >= memlock.current);
    }

    #[test]
    fn no_new_privs_can_be_enabled() {
        if no_new_privs().unwrap() {
            return;
        }
        set_no_new_privs().unwrap();
        assert!(no_new_privs().unwrap());
    }

    #[test]
    fn process_name_roundtrips() {
        let original = process_name().unwrap();
        set_process_name("rusty_sys_test").unwrap();
        assert_eq!(process_name().unwrap(), "rusty_sys_test");
        set_process_name(&original).unwrap();
        assert!(set_process_name("bad\0name").is_err());
    }

    #[test]
    fn dumpable_roundtrips() {
        let original = dumpable().unwrap();
        set_dumpable(!original).unwrap();
        assert_eq!(dumpable().unwrap(), !original);
        set_dumpable(original).unwrap();
    }

    #[test]
    fn pdeathsig_roundtrips() {
        let original = pdeathsig().unwrap();
        set_pdeathsig(Some(Signal::Usr1)).unwrap();
        assert_eq!(pdeathsig().unwrap(), Some(Signal::Usr1));
        set_pdeathsig(None).unwrap();
        assert_eq!(pdeathsig().unwrap(), None);
        set_pdeathsig(original).unwrap();
    }

    #[test]
    fn child_subreaper_roundtrips() {
        let original = child_subreaper().unwrap();
        set_child_subreaper(!original).unwrap();
        assert_eq!(child_subreaper().unwrap(), !original);
        set_child_subreaper(original).unwrap();
    }

    #[test]
    fn uname_identifies_linux() {
        let info = uname().unwrap();
        assert_eq!(info.sysname, "Linux");
        assert!(!info.release.is_empty());
        assert!(!info.machine.is_empty());
    }

    #[test]
    fn sysconf_reports_page_size_and_cpus() {
        let page = page_size().unwrap();
        assert!(page.is_power_of_two());
        assert!(page >= 4096);
        assert!(online_cpus().unwrap() >= 1);
    }
}
