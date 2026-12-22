//! Socket syscalls and `sockaddr` construction.
//!
//! Addresses are built from safe Rust types ([`SocketAddrV4`] and [`Path`]) into a
//! [`SockAddr`] buffer, so callers never assemble a C `sockaddr` by hand. New
//! descriptors are returned as [`OwnedFd`] values.

use std::io;
use std::mem::size_of;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

use crate::{CInt, CSize, CSsize, CUInt, CVoid, O_NONBLOCK};

/// `AF_UNIX`
pub const AF_UNIX: CInt = 1;
/// `AF_INET`
pub const AF_INET: CInt = 2;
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
/// Length of `sun_path` in `sockaddr_un`.
const SUN_PATH_LEN: usize = 108;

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

#[derive(Clone, Copy)]
enum SockAddrInner {
    In(SockAddrIn),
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

    /// Builds a socket address from a [`SocketAddr`].
    ///
    /// IPv4 addresses are supported; IPv6 returns `Unsupported`.
    pub fn from_socket_addr(addr: SocketAddr) -> io::Result<Self> {
        match addr {
            SocketAddr::V4(v4) => Ok(Self::inet(v4)),
            SocketAddr::V6(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "IPv6 socket addresses are not supported",
            )),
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
    use super::{CInt, CSize, CSsize, CUInt, CVoid};

    unsafe extern "C" {
        pub(super) fn socket(domain: CInt, ty: CInt, protocol: CInt) -> CInt;
        pub(super) fn socketpair(domain: CInt, ty: CInt, protocol: CInt, sv: *mut CInt) -> CInt;
        pub(super) fn bind(fd: CInt, addr: *const CVoid, len: CUInt) -> CInt;
        pub(super) fn getsockname(fd: CInt, addr: *mut CVoid, len: *mut CUInt) -> CInt;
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
        pub(super) fn shutdown(fd: CInt, how: CInt) -> CInt;
        pub(super) fn fcntl(fd: CInt, cmd: CInt, ...) -> CInt;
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
pub fn local_addr(fd: RawFd) -> io::Result<SocketAddrV4> {
    let mut storage = SockAddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: [0; 4],
        sin_zero: [0; 8],
    };
    let mut len = size_of::<SockAddrIn>() as CUInt;
    // SAFETY: storage is large enough for an IPv4 sockaddr and len says so.
    if unsafe { ffi::getsockname(fd, (&mut storage as *mut SockAddrIn).cast(), &mut len) } < 0 {
        return Err(last_error());
    }
    if CInt::from(storage.sin_family) != AF_INET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket is not bound to an IPv4 address",
        ));
    }
    Ok(SocketAddrV4::new(
        Ipv4Addr::from(storage.sin_addr),
        u16::from_be(storage.sin_port),
    ))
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
    fn socket_addr_conversion_supports_ipv4_only() {
        let v4: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        assert!(SockAddr::from_socket_addr(v4).is_ok());
        let v6: SocketAddr = "[::1]:5432".parse().unwrap();
        assert!(SockAddr::from_socket_addr(v6).is_err());
    }
}
