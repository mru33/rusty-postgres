//! Socket syscalls and `sockaddr` construction.
//!
//! Addresses are built from safe Rust types ([`SocketAddrV4`] and [`Path`]) into a
//! [`SockAddr`] buffer, so callers never assemble a C `sockaddr` by hand. New
//! descriptors are returned as [`OwnedFd`] values.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::time::Duration;

use crate::{CInt, CSize, CSsize, CUInt, CVoid, O_NONBLOCK};

/// `AF_UNSPEC`
pub const AF_UNSPEC: CInt = 0;
/// `AF_UNIX`
pub const AF_UNIX: CInt = 1;
/// `AF_INET`
pub const AF_INET: CInt = 2;
/// `AF_INET6`
pub const AF_INET6: CInt = 10;
/// `AI_PASSIVE`
pub const AI_PASSIVE: CInt = 0x0001;
/// `AI_NUMERICSERV`
pub const AI_NUMERICSERV: CInt = 0x0400;
/// `SOCK_STREAM`
pub const SOCK_STREAM: CInt = 1;
/// `SOCK_DGRAM`
pub const SOCK_DGRAM: CInt = 2;
/// `SOCK_NONBLOCK` (Linux shares the value with `O_NONBLOCK`)
pub const SOCK_NONBLOCK: CInt = O_NONBLOCK;
/// `SOCK_CLOEXEC` (Linux shares the value with `O_CLOEXEC`)
pub const SOCK_CLOEXEC: CInt = crate::O_CLOEXEC;
/// `SOL_SOCKET`
pub const SOL_SOCKET: CInt = 1;
/// `SO_REUSEADDR`
pub const SO_REUSEADDR: CInt = 2;
/// `SO_KEEPALIVE`
pub const SO_KEEPALIVE: CInt = 9;
/// `SO_REUSEPORT`
pub const SO_REUSEPORT: CInt = 15;
/// `IPPROTO_TCP`
pub const IPPROTO_TCP: CInt = 6;
/// `TCP_NODELAY`
pub const TCP_NODELAY: CInt = 1;
/// `MSG_NOSIGNAL`
pub const MSG_NOSIGNAL: CInt = 0x4000;
/// `F_GETFL`
const F_GETFL: CInt = 3;
/// `F_SETFL`
const F_SETFL: CInt = 4;
/// `SO_ERROR`
const SO_ERROR: CInt = 4;
/// `SO_RCVTIMEO`
const SO_RCVTIMEO: CInt = 20;
/// `SO_SNDTIMEO`
const SO_SNDTIMEO: CInt = 21;
/// `TCP_KEEPIDLE`
const TCP_KEEPIDLE: CInt = 4;
/// `TCP_KEEPINTVL`
const TCP_KEEPINTVL: CInt = 5;
/// `TCP_KEEPCNT`
const TCP_KEEPCNT: CInt = 6;
/// `TCP_USER_TIMEOUT`
const TCP_USER_TIMEOUT: CInt = 18;
/// `EINPROGRESS`
const EINPROGRESS: CInt = 115;
/// Length of `sun_path` in `sockaddr_un`.
const SUN_PATH_LEN: usize = 108;
/// Size of `sockaddr_storage`.
const SOCKADDR_STORAGE_LEN: usize = 128;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: [u8; 4],
    sin_zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrUn {
    sun_family: u16,
    sun_path: [core::ffi::c_char; SUN_PATH_LEN],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrIn6 {
    sin6_family: u16,
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
}

/// A `sockaddr_storage` large enough for every address family we support.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct SockAddrStorage {
    data: [u8; SOCKADDR_STORAGE_LEN],
}

impl Default for SockAddrStorage {
    fn default() -> Self {
        Self {
            data: [0; SOCKADDR_STORAGE_LEN],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TimeVal {
    tv_sec: i64,
    tv_usec: i64,
}

#[repr(C)]
struct AddrInfo {
    ai_flags: CInt,
    ai_family: CInt,
    ai_socktype: CInt,
    ai_protocol: CInt,
    ai_addrlen: CUInt,
    ai_addr: *mut CVoid,
    ai_canonname: *mut core::ffi::c_char,
    ai_next: *mut AddrInfo,
}

#[derive(Clone, Copy)]
enum SockAddrInner {
    In(SockAddrIn),
    In6(SockAddrIn6),
    Un(SockAddrUn),
}

/// A filled-in `sockaddr` and its length, ready to hand to bind/connect.
#[derive(Clone, Copy)]
pub struct SockAddr {
    inner: SockAddrInner,
    len: CUInt,
}

impl SockAddr {
    /// Builds an IPv4 socket address.
    pub fn inet(addr: SocketAddrV4) -> Self {
        let raw = SockAddrIn {
            sin_family: AF_INET as u16,
            sin_port: addr.port().to_be(),
            sin_addr: addr.ip().octets(),
            sin_zero: [0; 8],
        };
        Self {
            inner: SockAddrInner::In(raw),
            len: size_of::<SockAddrIn>() as CUInt,
        }
    }

    /// Builds an IPv6 socket address.
    pub fn inet6(addr: SocketAddrV6) -> Self {
        let raw = SockAddrIn6 {
            sin6_family: AF_INET6 as u16,
            sin6_port: addr.port().to_be(),
            sin6_flowinfo: addr.flowinfo().to_be(),
            sin6_addr: addr.ip().octets(),
            sin6_scope_id: addr.scope_id(),
        };
        Self {
            inner: SockAddrInner::In6(raw),
            len: size_of::<SockAddrIn6>() as CUInt,
        }
    }

    /// Builds a socket address from a [`SocketAddr`].
    ///
    /// Both IPv4 and IPv6 addresses are supported.
    pub fn from_socket_addr(addr: SocketAddr) -> io::Result<Self> {
        match addr {
            SocketAddr::V4(v4) => Ok(Self::inet(v4)),
            SocketAddr::V6(v6) => Ok(Self::inet6(v6)),
        }
    }

    /// Builds a Unix-domain socket address from a filesystem path.
    ///
    /// A leading NUL byte selects the Linux abstract namespace, in which case the
    /// remaining bytes are the address name. Otherwise the path must be shorter
    /// than `sun_path` and must not contain an interior NUL.
    pub fn unix(path: &Path) -> io::Result<Self> {
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty Unix socket path",
            ));
        }
        let abstract_name = bytes[0] == 0;
        if bytes.len() > SUN_PATH_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unix socket path is longer than sun_path",
            ));
        }
        if !abstract_name && bytes.len() >= SUN_PATH_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unix socket path leaves no room for a terminating NUL",
            ));
        }
        if !abstract_name && bytes.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unix socket path contains an interior NUL",
            ));
        }
        let mut sun_path = [0 as core::ffi::c_char; SUN_PATH_LEN];
        for (dst, src) in sun_path.iter_mut().zip(bytes) {
            *dst = *src as core::ffi::c_char;
        }
        let len = if abstract_name {
            2 + bytes.len()
        } else {
            2 + bytes.len() + 1
        };
        Ok(Self {
            inner: SockAddrInner::Un(SockAddrUn {
                sun_family: AF_UNIX as u16,
                sun_path,
            }),
            len: len as CUInt,
        })
    }

    /// Length of the address in bytes, including the family field.
    pub fn len(&self) -> CUInt {
        self.len
    }

    /// Whether the address is empty (never true for a valid address).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn as_ptr(&self) -> *const CVoid {
        match &self.inner {
            SockAddrInner::In(addr) => (addr as *const SockAddrIn).cast(),
            SockAddrInner::In6(addr) => (addr as *const SockAddrIn6).cast(),
            SockAddrInner::Un(addr) => (addr as *const SockAddrUn).cast(),
        }
    }
}

/// How a [`shutdown`] call affects the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    /// Disable further receives.
    Read,
    /// Disable further sends.
    Write,
    /// Disable both directions.
    Both,
}

impl Shutdown {
    fn as_int(self) -> CInt {
        match self {
            Self::Read => 0,
            Self::Write => 1,
            Self::Both => 2,
        }
    }
}

mod ffi {
    use super::{AddrInfo, CInt, CSize, CSsize, CUInt, CVoid};

    unsafe extern "C" {
        pub(super) fn socket(domain: CInt, ty: CInt, protocol: CInt) -> CInt;
        pub(super) fn socketpair(domain: CInt, ty: CInt, protocol: CInt, sv: *mut CInt) -> CInt;
        pub(super) fn bind(fd: CInt, addr: *const CVoid, len: CUInt) -> CInt;
        pub(super) fn getsockname(fd: CInt, addr: *mut CVoid, len: *mut CUInt) -> CInt;
        pub(super) fn getpeername(fd: CInt, addr: *mut CVoid, len: *mut CUInt) -> CInt;
        pub(super) fn listen(fd: CInt, backlog: CInt) -> CInt;
        pub(super) fn accept4(fd: CInt, addr: *mut CVoid, len: *mut CUInt, flags: CInt) -> CInt;
        pub(super) fn connect(fd: CInt, addr: *const CVoid, len: CUInt) -> CInt;
        pub(super) fn send(fd: CInt, buf: *const CVoid, len: CSize, flags: CInt) -> CSsize;
        pub(super) fn recv(fd: CInt, buf: *mut CVoid, len: CSize, flags: CInt) -> CSsize;
        pub(super) fn setsockopt(
            fd: CInt,
            level: CInt,
            name: CInt,
            value: *const CVoid,
            len: CUInt,
        ) -> CInt;
        pub(super) fn getsockopt(
            fd: CInt,
            level: CInt,
            name: CInt,
            value: *mut CVoid,
            len: *mut CUInt,
        ) -> CInt;
        pub(super) fn shutdown(fd: CInt, how: CInt) -> CInt;
        pub(super) fn fcntl(fd: CInt, cmd: CInt, ...) -> CInt;
        pub(super) fn getaddrinfo(
            node: *const core::ffi::c_char,
            service: *const core::ffi::c_char,
            hints: *const AddrInfo,
            res: *mut *mut AddrInfo,
        ) -> CInt;
        pub(super) fn freeaddrinfo(res: *mut AddrInfo);
        pub(super) fn gai_strerror(code: CInt) -> *const core::ffi::c_char;
        pub(super) fn gethostname(name: *mut core::ffi::c_char, len: CSize) -> CInt;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// Creates a socket. `ty` may include [`SOCK_NONBLOCK`] and [`SOCK_CLOEXEC`].
pub fn socket(domain: CInt, ty: CInt) -> io::Result<OwnedFd> {
    // SAFETY: socket has no memory-safety preconditions; the result is checked.
    let fd = unsafe { ffi::socket(domain, ty, 0) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: fd is a fresh descriptor owned by us and not used elsewhere.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Creates a connected pair of sockets.
pub fn socketpair(domain: CInt, ty: CInt, protocol: CInt) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as CInt; 2];
    // SAFETY: fds points to two writable C ints.
    if unsafe { ffi::socketpair(domain, ty, protocol, fds.as_mut_ptr()) } < 0 {
        return Err(last_error());
    }
    // SAFETY: both descriptors are fresh and owned by us.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Binds `fd` to `addr`.
pub fn bind(fd: RawFd, addr: &SockAddr) -> io::Result<()> {
    // SAFETY: addr points to a live sockaddr of addr.len() bytes.
    if unsafe { ffi::bind(fd, addr.as_ptr(), addr.len()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Returns the local IPv4 address bound to `fd`.
///
/// This is the IPv4-only convenience form of [`getsockname`]; use that for
/// IPv6 and Unix sockets.
pub fn local_addr(fd: RawFd) -> io::Result<SocketAddrV4> {
    match getsockname(fd)? {
        SocketAddress::Inet(SocketAddr::V4(v4)) => Ok(v4),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket is not bound to an IPv4 address",
        )),
    }
}

/// A socket address of any supported family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketAddress {
    /// An IPv4 or IPv6 address.
    Inet(SocketAddr),
    /// A Unix-domain socket in the filesystem.
    Unix(PathBuf),
    /// A Linux abstract-namespace Unix socket.
    Abstract(Vec<u8>),
    /// An unbound Unix socket with no name.
    Unnamed,
}

impl SocketAddress {
    /// Returns the internet address, if this is an IPv4 or IPv6 address.
    pub fn as_inet(&self) -> Option<SocketAddr> {
        match self {
            Self::Inet(addr) => Some(*addr),
            _ => None,
        }
    }
}

fn socket_name(fd: RawFd, peer: bool) -> io::Result<SocketAddress> {
    let mut storage = SockAddrStorage::default();
    let mut len = SOCKADDR_STORAGE_LEN as CUInt;
    let ptr = (&mut storage as *mut SockAddrStorage).cast();
    // SAFETY: storage is a live sockaddr_storage, len describes its size, and
    // the kernel writes at most len bytes and updates len.
    let rc = unsafe {
        if peer {
            ffi::getpeername(fd, ptr, &mut len)
        } else {
            ffi::getsockname(fd, ptr, &mut len)
        }
    };
    if rc < 0 {
        return Err(last_error());
    }
    parse_socket_address(&storage, len)
}

fn parse_socket_address(storage: &SockAddrStorage, len: CUInt) -> io::Result<SocketAddress> {
    let len = (len as usize).min(SOCKADDR_STORAGE_LEN);
    if len < size_of::<u16>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel returned a short socket address",
        ));
    }
    // SAFETY: the buffer holds at least two bytes and is sufficiently aligned.
    let family = unsafe { std::ptr::read_unaligned(storage.data.as_ptr().cast::<u16>()) };
    match CInt::from(family) {
        AF_INET => {
            if len < size_of::<SockAddrIn>() {
                return Err(short_address());
            }
            // SAFETY: len covers a full sockaddr_in in an aligned buffer.
            let raw =
                unsafe { std::ptr::read_unaligned(storage.data.as_ptr().cast::<SockAddrIn>()) };
            Ok(SocketAddress::Inet(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(raw.sin_addr),
                u16::from_be(raw.sin_port),
            ))))
        }
        AF_INET6 => {
            if len < size_of::<SockAddrIn6>() {
                return Err(short_address());
            }
            // SAFETY: len covers a full sockaddr_in6 in an aligned buffer.
            let raw =
                unsafe { std::ptr::read_unaligned(storage.data.as_ptr().cast::<SockAddrIn6>()) };
            Ok(SocketAddress::Inet(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(raw.sin6_addr),
                u16::from_be(raw.sin6_port),
                u32::from_be(raw.sin6_flowinfo),
                raw.sin6_scope_id,
            ))))
        }
        AF_UNIX => {
            if len <= 2 {
                return Ok(SocketAddress::Unnamed);
            }
            let bytes = &storage.data[2..len];
            if bytes[0] == 0 {
                Ok(SocketAddress::Abstract(bytes[1..].to_vec()))
            } else {
                let path_len = bytes
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(bytes.len());
                Ok(SocketAddress::Unix(PathBuf::from(OsStr::from_bytes(
                    &bytes[..path_len],
                ))))
            }
        }
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported socket address family",
        )),
    }
}

fn short_address() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "kernel returned a truncated socket address",
    )
}

/// Returns the local address the socket is bound to.
pub fn getsockname(fd: RawFd) -> io::Result<SocketAddress> {
    socket_name(fd, false)
}

/// Returns the address of the peer connected to the socket.
pub fn getpeername(fd: RawFd) -> io::Result<SocketAddress> {
    socket_name(fd, true)
}

fn addr_info_to_socket_addr(info: &AddrInfo) -> Option<SocketAddr> {
    let addr = info.ai_addr;
    let len = info.ai_addrlen as usize;
    if addr.is_null() || len < size_of::<u16>() {
        return None;
    }
    // SAFETY: getaddrinfo filled ai_addr with ai_addrlen bytes of sockaddr data.
    let family = unsafe { std::ptr::read_unaligned(addr.cast::<u16>()) };
    match CInt::from(family) {
        AF_INET if len >= size_of::<SockAddrIn>() => {
            // SAFETY: the kernel buffer holds a complete sockaddr_in.
            let raw = unsafe { std::ptr::read_unaligned(addr.cast::<SockAddrIn>()) };
            Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(raw.sin_addr),
                u16::from_be(raw.sin_port),
            )))
        }
        AF_INET6 if len >= size_of::<SockAddrIn6>() => {
            // SAFETY: the kernel buffer holds a complete sockaddr_in6.
            let raw = unsafe { std::ptr::read_unaligned(addr.cast::<SockAddrIn6>()) };
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(raw.sin6_addr),
                u16::from_be(raw.sin6_port),
                u32::from_be(raw.sin6_flowinfo),
                raw.sin6_scope_id,
            )))
        }
        _ => None,
    }
}

fn gai_error(code: CInt) -> io::Error {
    // SAFETY: gai_strerror returns a static NUL-terminated string for any code.
    let message = unsafe { CStr::from_ptr(ffi::gai_strerror(code)) }.to_string_lossy();
    io::Error::other(format!("getaddrinfo failed: {message} (EAI {code})"))
}

/// Resolves a host and service to stream socket addresses.
///
/// `host` may be a name or a numeric address; `None` yields wildcard addresses
/// because `AI_PASSIVE` is set. `service` must be a numeric port string or
/// `None` because `AI_NUMERICSERV` is set. The query uses `AF_UNSPEC`, so both
/// IPv4 and IPv6 results are returned.
pub fn resolve(host: Option<&str>, service: Option<&str>) -> io::Result<Vec<SocketAddr>> {
    let host = host
        .map(|name| CString::new(name).map_err(|_| nul_argument()))
        .transpose()?;
    let service = service
        .map(|name| CString::new(name).map_err(|_| nul_argument()))
        .transpose()?;
    let hints = AddrInfo {
        ai_flags: AI_PASSIVE | AI_NUMERICSERV,
        ai_family: AF_UNSPEC,
        ai_socktype: SOCK_STREAM,
        ai_protocol: 0,
        ai_addrlen: 0,
        ai_addr: null_mut(),
        ai_canonname: null_mut(),
        ai_next: null_mut(),
    };
    let mut res: *mut AddrInfo = null_mut();
    // SAFETY: host and service are live NUL-terminated strings (or null),
    // hints is a fully initialized addrinfo, and res is a valid out-pointer.
    let rc = unsafe {
        ffi::getaddrinfo(
            host.as_ref().map_or(std::ptr::null(), |name| name.as_ptr()),
            service
                .as_ref()
                .map_or(std::ptr::null(), |name| name.as_ptr()),
            &hints,
            &mut res,
        )
    };
    if rc != 0 {
        return Err(gai_error(rc));
    }
    let mut addrs = Vec::new();
    let mut cursor = res;
    while !cursor.is_null() {
        // SAFETY: cursor points to a node of the list returned by getaddrinfo.
        let info = unsafe { &*cursor };
        if let Some(addr) = addr_info_to_socket_addr(info) {
            addrs.push(addr);
        }
        cursor = info.ai_next;
    }
    // SAFETY: res was returned by getaddrinfo and is not used afterwards.
    unsafe { ffi::freeaddrinfo(res) };
    Ok(addrs)
}

fn nul_argument() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL")
}

/// Returns the host name of this machine.
pub fn gethostname() -> io::Result<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is a live writable buffer of buf.len() bytes.
    if unsafe { ffi::gethostname(buf.as_mut_ptr().cast(), buf.len()) } < 0 {
        return Err(last_error());
    }
    let end = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

fn set_timeout(fd: RawFd, option: CInt, timeout: Duration) -> io::Result<()> {
    let value = TimeVal {
        tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
        tv_usec: i64::from(timeout.subsec_micros()),
    };
    // SAFETY: value is a live timeval read by the kernel during the call.
    let rc = unsafe {
        ffi::setsockopt(
            fd,
            SOL_SOCKET,
            option,
            (&value as *const TimeVal).cast(),
            size_of::<TimeVal>() as CUInt,
        )
    };
    if rc < 0 { Err(last_error()) } else { Ok(()) }
}

fn get_timeout(fd: RawFd, option: CInt) -> io::Result<Duration> {
    let mut value = TimeVal {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = size_of::<TimeVal>() as CUInt;
    // SAFETY: value is a live timeval and len describes its size.
    if unsafe {
        ffi::getsockopt(
            fd,
            SOL_SOCKET,
            option,
            (&mut value as *mut TimeVal).cast(),
            &mut len,
        )
    } < 0
    {
        return Err(last_error());
    }
    if value.tv_sec < 0 || value.tv_usec < 0 || value.tv_usec >= 1_000_000 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel returned an invalid timeval",
        ));
    }
    Ok(Duration::new(
        value.tv_sec as u64,
        value.tv_usec as u32 * 1000,
    ))
}

/// Sets the receive timeout; [`Duration::ZERO`] disables it.
pub fn set_recv_timeout(fd: RawFd, timeout: Duration) -> io::Result<()> {
    set_timeout(fd, SO_RCVTIMEO, timeout)
}

/// Returns the receive timeout, or [`Duration::ZERO`] when disabled.
pub fn recv_timeout(fd: RawFd) -> io::Result<Duration> {
    get_timeout(fd, SO_RCVTIMEO)
}

/// Sets the send timeout; [`Duration::ZERO`] disables it.
pub fn set_send_timeout(fd: RawFd, timeout: Duration) -> io::Result<()> {
    set_timeout(fd, SO_SNDTIMEO, timeout)
}

/// Returns the send timeout, or [`Duration::ZERO`] when disabled.
pub fn send_timeout(fd: RawFd) -> io::Result<Duration> {
    get_timeout(fd, SO_SNDTIMEO)
}

fn set_int_option(fd: RawFd, level: CInt, name: CInt, value: CInt) -> io::Result<()> {
    // SAFETY: value is a live C int read by the kernel during the call.
    let rc = unsafe {
        ffi::setsockopt(
            fd,
            level,
            name,
            (&value as *const CInt).cast(),
            size_of::<CInt>() as CUInt,
        )
    };
    if rc < 0 { Err(last_error()) } else { Ok(()) }
}

fn get_int_option(fd: RawFd, level: CInt, name: CInt) -> io::Result<CInt> {
    let mut value: CInt = 0;
    let mut len = size_of::<CInt>() as CUInt;
    // SAFETY: value is a live C int and len describes its size.
    if unsafe { ffi::getsockopt(fd, level, name, (&mut value as *mut CInt).cast(), &mut len) } < 0 {
        Err(last_error())
    } else {
        Ok(value)
    }
}

fn seconds(value: Duration) -> io::Result<CInt> {
    CInt::try_from(value.as_secs()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "duration does not fit in a 32-bit second count",
        )
    })
}

/// Sets `TCP_USER_TIMEOUT`: how long transmitted data may stay unacknowledged.
pub fn set_tcp_user_timeout(fd: RawFd, timeout: Duration) -> io::Result<()> {
    let millis = CInt::try_from(timeout.as_millis()).unwrap_or(CInt::MAX);
    set_int_option(fd, IPPROTO_TCP, TCP_USER_TIMEOUT, millis)
}

/// Enables TCP keepalive and sets the idle time, probe interval and probe count.
pub fn set_tcp_keepalive(
    fd: RawFd,
    idle: Duration,
    interval: Duration,
    count: u32,
) -> io::Result<()> {
    let count = CInt::try_from(count).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "keepalive probe count does not fit in a C int",
        )
    })?;
    set_int_option(fd, SOL_SOCKET, SO_KEEPALIVE, 1)?;
    set_int_option(fd, IPPROTO_TCP, TCP_KEEPIDLE, seconds(idle)?)?;
    set_int_option(fd, IPPROTO_TCP, TCP_KEEPINTVL, seconds(interval)?)?;
    set_int_option(fd, IPPROTO_TCP, TCP_KEEPCNT, count)
}

fn connect_deadline(fd: RawFd, addr: &SockAddr, timeout: Duration) -> io::Result<()> {
    match connect(fd, addr) {
        Ok(()) => return Ok(()),
        Err(err)
            if err.raw_os_error() == Some(EINPROGRESS)
                || err.kind() == io::ErrorKind::WouldBlock => {}
        Err(err) => return Err(err),
    }
    let mut fds = [crate::PollFd::new(fd, crate::POLLOUT)];
    if crate::poll(&mut fds, Some(timeout))? == 0 {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
    }
    let err = get_int_option(fd, SOL_SOCKET, SO_ERROR)?;
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err));
    }
    Ok(())
}

/// Connects `fd` to `addr`, giving up after `timeout`.
///
/// The socket is switched to non-blocking mode for the attempt and its original
/// flag is restored before returning. Returns [`io::ErrorKind::TimedOut`] when
/// the deadline expires.
pub fn connect_timeout(fd: RawFd, addr: &SockAddr, timeout: Duration) -> io::Result<()> {
    let was_nonblocking = is_nonblocking(fd)?;
    set_nonblocking(fd, true)?;
    let result = connect_deadline(fd, addr, timeout);
    let restored = set_nonblocking(fd, was_nonblocking);
    result.and(restored)
}

/// Marks `fd` as a passive socket with the given connection backlog.
pub fn listen(fd: RawFd, backlog: CInt) -> io::Result<()> {
    // SAFETY: listen only requires a valid socket descriptor.
    if unsafe { ffi::listen(fd, backlog) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Accepts a pending connection, applying `flags` such as [`SOCK_CLOEXEC`].
pub fn accept4(fd: RawFd, flags: CInt) -> io::Result<OwnedFd> {
    // SAFETY: a null address buffer with a null length is accepted by accept4.
    let new_fd = unsafe { ffi::accept4(fd, null_mut(), null_mut(), flags) };
    if new_fd < 0 {
        return Err(last_error());
    }
    // SAFETY: new_fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(new_fd) })
}

/// Connects `fd` to `addr`.
pub fn connect(fd: RawFd, addr: &SockAddr) -> io::Result<()> {
    // SAFETY: addr points to a live sockaddr of addr.len() bytes.
    if unsafe { ffi::connect(fd, addr.as_ptr(), addr.len()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Sends bytes once, returning how many were written.
pub fn send(fd: RawFd, buf: &[u8], flags: CInt) -> io::Result<usize> {
    // SAFETY: buf is valid for reads of buf.len() bytes.
    let n = unsafe { ffi::send(fd, buf.as_ptr().cast(), buf.len(), flags) };
    if n < 0 {
        Err(last_error())
    } else {
        Ok(n as usize)
    }
}

/// Receives bytes once, returning how many were read (zero means end of stream).
pub fn recv(fd: RawFd, buf: &mut [u8], flags: CInt) -> io::Result<usize> {
    // SAFETY: buf is valid for writes of buf.len() bytes.
    let n = unsafe { ffi::recv(fd, buf.as_mut_ptr().cast(), buf.len(), flags) };
    if n < 0 {
        Err(last_error())
    } else {
        Ok(n as usize)
    }
}

/// Sets an integer socket option.
pub fn setsockopt_int(fd: RawFd, level: CInt, name: CInt, value: CInt) -> io::Result<()> {
    // SAFETY: value points to a C int that outlives the call.
    let rc = unsafe {
        ffi::setsockopt(
            fd,
            level,
            name,
            (&value as *const CInt).cast(),
            size_of::<CInt>() as CUInt,
        )
    };
    if rc < 0 { Err(last_error()) } else { Ok(()) }
}

/// Enables `SO_REUSEADDR`.
pub fn set_reuseaddr(fd: RawFd) -> io::Result<()> {
    setsockopt_int(fd, SOL_SOCKET, SO_REUSEADDR, 1)
}

/// Enables `SO_REUSEPORT`.
pub fn set_reuseport(fd: RawFd) -> io::Result<()> {
    setsockopt_int(fd, SOL_SOCKET, SO_REUSEPORT, 1)
}

/// Enables `SO_KEEPALIVE`.
pub fn set_keepalive(fd: RawFd) -> io::Result<()> {
    setsockopt_int(fd, SOL_SOCKET, SO_KEEPALIVE, 1)
}

/// Enables `TCP_NODELAY`.
pub fn set_nodelay(fd: RawFd) -> io::Result<()> {
    setsockopt_int(fd, IPPROTO_TCP, TCP_NODELAY, 1)
}

/// Shuts down part or all of a connection.
pub fn shutdown(fd: RawFd, how: Shutdown) -> io::Result<()> {
    // SAFETY: shutdown only requires a valid descriptor.
    if unsafe { ffi::shutdown(fd, how.as_int()) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Sets or clears `O_NONBLOCK` on an existing descriptor.
pub fn set_nonblocking(fd: RawFd, nonblocking: bool) -> io::Result<()> {
    // SAFETY: F_GETFL takes no extra argument and returns the current flags.
    let flags = unsafe { ffi::fcntl(fd, F_GETFL) };
    if flags < 0 {
        return Err(last_error());
    }
    let updated = if nonblocking {
        flags | O_NONBLOCK
    } else {
        flags & !O_NONBLOCK
    };
    // SAFETY: F_SETFL expects the new flag word as its third argument.
    if unsafe { ffi::fcntl(fd, F_SETFL, updated) } < 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Reports whether `O_NONBLOCK` is set on a descriptor.
pub fn is_nonblocking(fd: RawFd) -> io::Result<bool> {
    // SAFETY: F_GETFL takes no extra argument.
    let flags = unsafe { ffi::fcntl(fd, F_GETFL) };
    if flags < 0 {
        Err(last_error())
    } else {
        Ok(flags & O_NONBLOCK != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::net::Ipv4Addr;
    use std::os::fd::AsRawFd;
    use std::path::PathBuf;

    #[test]
    fn repr_c_socket_layouts_match_the_kernel_abi() {
        use std::mem::{align_of, offset_of, size_of};

        assert_eq!(size_of::<SockAddrIn>(), 16);
        assert_eq!(offset_of!(SockAddrIn, sin_family), 0);
        assert_eq!(offset_of!(SockAddrIn, sin_port), 2);
        assert_eq!(offset_of!(SockAddrIn, sin_addr), 4);

        assert_eq!(size_of::<SockAddrIn6>(), 28);
        assert_eq!(offset_of!(SockAddrIn6, sin6_family), 0);
        assert_eq!(offset_of!(SockAddrIn6, sin6_port), 2);
        assert_eq!(offset_of!(SockAddrIn6, sin6_flowinfo), 4);
        assert_eq!(offset_of!(SockAddrIn6, sin6_addr), 8);
        assert_eq!(offset_of!(SockAddrIn6, sin6_scope_id), 24);

        assert_eq!(size_of::<SockAddrUn>(), 110);
        assert_eq!(offset_of!(SockAddrUn, sun_family), 0);
        assert_eq!(offset_of!(SockAddrUn, sun_path), 2);

        assert_eq!(size_of::<SockAddrStorage>(), 128);
        assert_eq!(align_of::<SockAddrStorage>(), 8);

        assert_eq!(size_of::<TimeVal>(), 16);
        assert_eq!(offset_of!(TimeVal, tv_sec), 0);
        assert_eq!(offset_of!(TimeVal, tv_usec), 8);
    }

    fn temp_socket_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rusty_sys_{tag}_{}_{}.sock",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ))
    }

    #[test]
    fn socketpair_roundtrip() {
        let (a, b) = socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0).unwrap();
        let (a, b) = (a.as_raw_fd(), b.as_raw_fd());
        assert_eq!(send(a, b"hello", 0).unwrap(), 5);
        let mut buf = [0u8; 8];
        assert_eq!(recv(b, &mut buf, 0).unwrap(), 5);
        assert_eq!(&buf[..5], b"hello");
    }

    #[test]
    fn tcp_ephemeral_bind_accept_roundtrip() {
        let listener = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        set_reuseaddr(listener.as_raw_fd()).unwrap();
        let addr = SockAddr::inet(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        bind(listener.as_raw_fd(), &addr).unwrap();
        listen(listener.as_raw_fd(), 8).unwrap();
        let bound = local_addr(listener.as_raw_fd()).unwrap();
        assert_ne!(bound.port(), 0);

        let client = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        connect(client.as_raw_fd(), &SockAddr::inet(bound)).unwrap();
        let server = accept4(listener.as_raw_fd(), SOCK_CLOEXEC).unwrap();

        send(client.as_raw_fd(), b"ping", 0).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(recv(server.as_raw_fd(), &mut buf, 0).unwrap(), 4);
        assert_eq!(&buf, b"ping");
    }

    #[test]
    fn unix_socket_bind_connect() {
        let path = temp_socket_path("unix");
        let _ = std::fs::remove_file(&path);
        let listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        bind(listener.as_raw_fd(), &SockAddr::unix(&path).unwrap()).unwrap();
        listen(listener.as_raw_fd(), 4).unwrap();

        let client = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        connect(client.as_raw_fd(), &SockAddr::unix(&path).unwrap()).unwrap();
        let server = accept4(listener.as_raw_fd(), SOCK_CLOEXEC).unwrap();

        send(client.as_raw_fd(), b"unix", 0).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(recv(server.as_raw_fd(), &mut buf, 0).unwrap(), 4);
        assert_eq!(&buf, b"unix");
        drop(listener);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn nonblocking_flags_roundtrip() {
        let (a, b) = socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0).unwrap();
        assert!(!is_nonblocking(a.as_raw_fd()).unwrap());
        set_nonblocking(a.as_raw_fd(), true).unwrap();
        assert!(is_nonblocking(a.as_raw_fd()).unwrap());
        let mut buf = [0u8; 4];
        let err = recv(a.as_raw_fd(), &mut buf, 0).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        send(b.as_raw_fd(), b"x", 0).unwrap();
        assert_eq!(recv(a.as_raw_fd(), &mut buf, 0).unwrap(), 1);
        set_nonblocking(a.as_raw_fd(), false).unwrap();
        assert!(!is_nonblocking(a.as_raw_fd()).unwrap());
    }

    #[test]
    fn tcp_options_and_shutdown() {
        let listener = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        set_reuseaddr(listener.as_raw_fd()).unwrap();
        set_reuseport(listener.as_raw_fd()).unwrap();
        bind(
            listener.as_raw_fd(),
            &SockAddr::inet(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
        )
        .unwrap();
        listen(listener.as_raw_fd(), 4).unwrap();
        let bound = local_addr(listener.as_raw_fd()).unwrap();

        let client = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        set_keepalive(client.as_raw_fd()).unwrap();
        set_nodelay(client.as_raw_fd()).unwrap();
        connect(client.as_raw_fd(), &SockAddr::inet(bound)).unwrap();
        let server = accept4(listener.as_raw_fd(), SOCK_CLOEXEC).unwrap();
        set_nodelay(server.as_raw_fd()).unwrap();

        shutdown(client.as_raw_fd(), Shutdown::Write).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(recv(server.as_raw_fd(), &mut buf, 0).unwrap(), 0);
    }

    #[test]
    fn unix_addr_rejects_oversized_path() {
        let long = "x".repeat(SUN_PATH_LEN);
        assert!(SockAddr::unix(Path::new(&long)).is_err());
        assert!(SockAddr::unix(Path::new("")).is_err());
    }

    #[test]
    fn socket_addr_conversion_supports_both_families() {
        let v4: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        let SockAddr { inner, .. } = SockAddr::from_socket_addr(v4).unwrap();
        assert!(matches!(inner, SockAddrInner::In(_)));
        let v6: SocketAddr = "[::1]:5432".parse().unwrap();
        let SockAddr { inner, .. } = SockAddr::from_socket_addr(v6).unwrap();
        assert!(matches!(inner, SockAddrInner::In6(_)));
    }

    #[test]
    fn resolve_localhost_returns_loopback() {
        let addrs = resolve(Some("localhost"), Some("5432")).unwrap();
        assert!(!addrs.is_empty());
        assert!(
            addrs.iter().all(|addr| addr.ip().is_loopback()),
            "{addrs:?}"
        );
        assert!(addrs.iter().all(|addr| addr.port() == 5432));
    }

    #[test]
    fn resolve_numeric_service_sets_port() {
        let addrs = resolve(Some("127.0.0.1"), Some("8080")).unwrap();
        assert!(!addrs.is_empty());
        assert!(
            addrs
                .iter()
                .all(|addr| addr.ip() == Ipv4Addr::LOCALHOST && addr.port() == 8080)
        );
    }

    #[test]
    fn resolve_without_host_yields_wildcards() {
        let addrs = resolve(None, Some("0")).unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|addr| addr.ip().is_unspecified()));
        assert!(resolve(Some("127.0.0.1"), Some("not-a-port")).is_err());
    }

    #[test]
    fn gethostname_is_nonempty() {
        let name = gethostname().unwrap();
        assert!(!name.is_empty());
        assert!(!name.contains('\0'));
    }

    #[test]
    fn ipv6_bind_and_name_when_available() {
        let listener = match socket(AF_INET6, SOCK_STREAM | SOCK_CLOEXEC) {
            Ok(fd) => fd,
            Err(_) => return,
        };
        let addr = SockAddr::inet6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0));
        if bind(listener.as_raw_fd(), &addr).is_err() {
            return;
        }
        match getsockname(listener.as_raw_fd()).unwrap() {
            SocketAddress::Inet(SocketAddr::V6(v6)) => {
                assert_eq!(*v6.ip(), Ipv6Addr::LOCALHOST);
                assert_ne!(v6.port(), 0);
            }
            other => panic!("unexpected address: {other:?}"),
        }
    }

    #[test]
    fn timeout_options_roundtrip() {
        let (a, _b) = socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0).unwrap();
        let fd = a.as_raw_fd();
        assert_eq!(recv_timeout(fd).unwrap(), Duration::ZERO);
        set_recv_timeout(fd, Duration::from_millis(200)).unwrap();
        assert_eq!(recv_timeout(fd).unwrap(), Duration::from_millis(200));
        set_send_timeout(fd, Duration::from_millis(100)).unwrap();
        assert_eq!(send_timeout(fd).unwrap(), Duration::from_millis(100));
        set_recv_timeout(fd, Duration::ZERO).unwrap();
        assert_eq!(recv_timeout(fd).unwrap(), Duration::ZERO);
    }

    #[test]
    fn tcp_keepalive_and_user_timeout_apply() {
        let sock = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        let fd = sock.as_raw_fd();
        set_tcp_keepalive(fd, Duration::from_secs(10), Duration::from_secs(2), 3).unwrap();
        assert_eq!(get_int_option(fd, SOL_SOCKET, SO_KEEPALIVE).unwrap(), 1);
        assert_eq!(get_int_option(fd, IPPROTO_TCP, TCP_KEEPIDLE).unwrap(), 10);
        assert_eq!(get_int_option(fd, IPPROTO_TCP, TCP_KEEPINTVL).unwrap(), 2);
        assert_eq!(get_int_option(fd, IPPROTO_TCP, TCP_KEEPCNT).unwrap(), 3);
        set_tcp_user_timeout(fd, Duration::from_secs(5)).unwrap();
        assert_eq!(
            get_int_option(fd, IPPROTO_TCP, TCP_USER_TIMEOUT).unwrap(),
            5000
        );
    }

    #[test]
    fn connect_timeout_expires_on_blackhole() {
        let sock = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        let addr = SockAddr::inet(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9));
        let started = std::time::Instant::now();
        let err = connect_timeout(sock.as_raw_fd(), &addr, Duration::from_millis(50)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "unexpected error: {err}"
        );
    }

    #[test]
    fn getpeername_matches_bound_address() {
        let listener = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        set_reuseaddr(listener.as_raw_fd()).unwrap();
        let addr = SockAddr::inet(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        bind(listener.as_raw_fd(), &addr).unwrap();
        listen(listener.as_raw_fd(), 4).unwrap();
        let bound = local_addr(listener.as_raw_fd()).unwrap();

        let client = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        connect(client.as_raw_fd(), &SockAddr::inet(bound)).unwrap();
        let server = accept4(listener.as_raw_fd(), SOCK_CLOEXEC).unwrap();

        let expected = SocketAddress::Inet(SocketAddr::V4(bound));
        assert_eq!(getsockname(listener.as_raw_fd()).unwrap(), expected);
        assert_eq!(getpeername(client.as_raw_fd()).unwrap(), expected);
        let client_local = getsockname(client.as_raw_fd()).unwrap();
        assert_eq!(getpeername(server.as_raw_fd()).unwrap(), client_local);
    }

    #[test]
    fn unix_socket_names_roundtrip() {
        let path = temp_socket_path("names");
        let _ = std::fs::remove_file(&path);
        let listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        bind(listener.as_raw_fd(), &SockAddr::unix(&path).unwrap()).unwrap();
        listen(listener.as_raw_fd(), 4).unwrap();
        assert_eq!(
            getsockname(listener.as_raw_fd()).unwrap(),
            SocketAddress::Unix(path.clone())
        );

        let client = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        connect(client.as_raw_fd(), &SockAddr::unix(&path).unwrap()).unwrap();
        let server = accept4(listener.as_raw_fd(), SOCK_CLOEXEC).unwrap();
        assert_eq!(
            getpeername(client.as_raw_fd()).unwrap(),
            SocketAddress::Unix(path.clone())
        );
        // The client never bound a path, so its address is unnamed.
        assert_eq!(
            getpeername(server.as_raw_fd()).unwrap(),
            SocketAddress::Unnamed
        );

        drop((listener, client, server));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn abstract_unix_socket_name() {
        let name = format!("rusty_sys_abstract_{}", std::process::id());
        let raw_path = format!("\0{name}");
        let path = Path::new(&raw_path);
        let listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC).unwrap();
        bind(listener.as_raw_fd(), &SockAddr::unix(path).unwrap()).unwrap();
        assert_eq!(
            getsockname(listener.as_raw_fd()).unwrap(),
            SocketAddress::Abstract(name.into_bytes())
        );
    }
}
