//! `io_uring`: prepared asynchronous I/O on Linux.
//!
//! The ring is created, memory-mapped and torn down by [`IoUring`], which owns
//! every mapping and unmaps it exactly once on drop. Submission queue entries
//! are prepared and pushed only through safe methods that keep the referenced
//! buffers alive until their completion has been reaped, so no raw pointer ever
//! escapes this module.
//!
//! Only the Linux ABI is implemented. On kernels without `io_uring`
//! [`IoUring::new`] fails with [`io::ErrorKind::Unsupported`].

use std::collections::VecDeque;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crate::{CInt, COff, CSize, CVoid, MAP_SHARED, PROT_READ, PROT_WRITE};

/// `IORING_OFF_SQ_RING`
const IORING_OFF_SQ_RING: COff = 0;
/// `IORING_OFF_CQ_RING`
const IORING_OFF_CQ_RING: COff = 0x800_0000;
/// `IORING_OFF_SQES`
const IORING_OFF_SQES: COff = 0x1000_0000;

/// `IORING_FEAT_SINGLE_MMAP`
const IORING_FEAT_SINGLE_MMAP: u32 = 1;
/// `IORING_ENTER_GETEVENTS`
const IORING_ENTER_GETEVENTS: u32 = 1;
/// `IORING_ENTER_EXT_ARG`
const IORING_ENTER_EXT_ARG: u32 = 1 << 3;
/// `IORING_FSYNC_DATASYNC`
pub const IORING_FSYNC_DATASYNC: u32 = 1;
/// `MAP_POPULATE`
const MAP_POPULATE: CInt = 0x8000;
/// `F_SETFD`
const F_SETFD: CInt = 2;
/// `FD_CLOEXEC`
const FD_CLOEXEC: CInt = 1;

/// `IORING_OP_FSYNC`
const IORING_OP_FSYNC: u8 = 3;
/// `IORING_OP_ACCEPT`
const IORING_OP_ACCEPT: u8 = 13;
/// `IORING_OP_WRITE`
const IORING_OP_WRITE: u8 = 23;
/// `IORING_OP_READ`
const IORING_OP_READ: u8 = 22;

/// `__NR_io_uring_setup` on the generic 64-bit Linux syscall table.
const SYS_IO_URING_SETUP: i64 = 425;
/// `__NR_io_uring_enter` on the generic 64-bit Linux syscall table.
const SYS_IO_URING_ENTER: i64 = 426;
/// `__NR_io_uring_register` on the generic 64-bit Linux syscall table.
const SYS_IO_URING_REGISTER: i64 = 427;

/// `IORING_REGISTER_BUFFERS`
pub const IORING_REGISTER_BUFFERS: u32 = 0;
/// `IORING_UNREGISTER_BUFFERS`
pub const IORING_UNREGISTER_BUFFERS: u32 = 1;
/// `IORING_REGISTER_FILES`
pub const IORING_REGISTER_FILES: u32 = 2;
/// `IORING_UNREGISTER_FILES`
pub const IORING_UNREGISTER_FILES: u32 = 3;
/// `IORING_REGISTER_EVENTFD`
pub const IORING_REGISTER_EVENTFD: u32 = 4;
/// `IORING_UNREGISTER_EVENTFD`
pub const IORING_UNREGISTER_EVENTFD: u32 = 5;

const MAP_FAILED: *mut CVoid = usize::MAX as *mut CVoid;

#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the Linux UAPI layout.
struct SqRingOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    resv2: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the Linux UAPI layout.
struct CqRingOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    resv2: u64,
}

/// `struct io_uring_params` as defined by the Linux UAPI.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the Linux UAPI layout.
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: SqRingOffsets,
    cq_off: CqRingOffsets,
}

/// `struct io_uring_sqe` as defined by the Linux UAPI.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the Linux UAPI layout.
struct SqeRaw {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    fd: CInt,
    off: u64,
    addr: u64,
    len: u32,
    op_flags: u32,
    user_data: u64,
    buf_index: u16,
    personality: u16,
    splice_fd_in: CInt,
    addr3: u64,
    pad: u64,
}

/// `struct io_uring_cqe` as defined by the Linux UAPI.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CqeRaw {
    user_data: u64,
    res: i32,
    flags: u32,
}

/// `struct __kernel_timespec`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the Linux UAPI layout.
struct KernelTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

/// `struct io_uring_getevents_arg`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // Fields mirror the Linux UAPI layout.
struct GetEventsArg {
    sigmask: u64,
    sigmask_sz: u32,
    pad: u32,
    ts: u64,
}

mod ffi {
    use super::{CInt, COff, CSize, CVoid};

    unsafe extern "C" {
        pub(super) fn syscall(number: i64, ...) -> i64;
        pub(super) fn mmap(
            addr: *mut CVoid,
            len: CSize,
            prot: CInt,
            flags: CInt,
            fd: CInt,
            off: COff,
        ) -> *mut CVoid;
        pub(super) fn munmap(addr: *mut CVoid, len: CSize) -> CInt;
        pub(super) fn fcntl(fd: CInt, cmd: CInt, ...) -> CInt;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn unsupported(err: io::Error) -> io::Error {
    // ENOSYS: the kernel predates io_uring. EPERM: disabled by the kernel
    // configuration, a seccomp filter or the io_uring_disabled sysctl.
    match err.raw_os_error() {
        Some(38) | Some(1) => io::Error::new(
            io::ErrorKind::Unsupported,
            "io_uring is not available on this kernel",
        ),
        _ => err,
    }
}

/// A single completion queue entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    user_data: u64,
    result: i32,
    flags: u32,
}

impl Completion {
    /// The token that was attached to the submission.
    pub fn user_data(&self) -> u64 {
        self.user_data
    }

    /// The kernel result: bytes transferred, a descriptor, or a negative errno.
    pub fn result(&self) -> i32 {
        self.result
    }

    /// Completion flags set by the kernel.
    pub fn flags(&self) -> u32 {
        self.flags
    }

    /// Whether the operation failed (`result` is a negative errno).
    pub fn is_error(&self) -> bool {
        self.result < 0
    }

    /// Converts the result into the number of bytes transferred.
    ///
    /// # Errors
    ///
    /// Returns the kernel error when the operation failed.
    pub fn into_result(self) -> io::Result<usize> {
        if self.result < 0 {
            Err(io::Error::from_raw_os_error(-self.result))
        } else {
            Ok(self.result as usize)
        }
    }
}

/// An owning `io_uring` instance.
///
/// The ring maps the submission queue, completion queue and submission queue
/// entries, and unmaps them when dropped.
pub struct IoUring {
    fd: OwnedFd,
    sq_ring: NonNull<u8>,
    sq_ring_len: usize,
    cq_ring: NonNull<u8>,
    cq_ring_len: usize,
    cq_separate: bool,
    sqes: NonNull<u8>,
    sqes_len: usize,
    sq_off: SqRingOffsets,
    cq_off: CqRingOffsets,
    sq_entries: u32,
    cq_entries: u32,
    next_token: u64,
    deferred: VecDeque<Completion>,
    registered_buffers: Vec<Vec<u8>>,
}

// The ring is exclusively borrowed for every operation, and the mappings are
// plain kernel-shared memory, so moving it between threads is sound.
unsafe impl Send for IoUring {}

impl IoUring {
    /// Creates a ring able to track at least `entries` submissions.
    ///
    /// The descriptor is close-on-exec. The kernel may round `entries` up to a
    /// power of two.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Unsupported`] when the kernel does not provide
    /// `io_uring`, and [`io::ErrorKind::InvalidInput`] when `entries` is zero.
    pub fn new(entries: u32) -> io::Result<Self> {
        if entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "io_uring needs room for at least one entry",
            ));
        }
        let mut params = IoUringParams::default();
        // SAFETY: params is a live, writable io_uring_params for the call.
        let fd = unsafe {
            ffi::syscall(
                SYS_IO_URING_SETUP,
                u64::from(entries),
                (&mut params as *mut IoUringParams) as u64,
            )
        };
        if fd < 0 {
            return Err(unsupported(last_error()));
        }
        let fd = CInt::try_from(fd)
            .map_err(|_| io::Error::other("io_uring_setup returned an out-of-range descriptor"))?;
        // SAFETY: fd is a fresh descriptor owned by us and not used elsewhere.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: fd is owned by us and F_SETFD only changes a descriptor flag.
        if unsafe { ffi::fcntl(fd.as_raw_fd(), F_SETFD, FD_CLOEXEC) } < 0 {
            return Err(last_error());
        }

        let sq_ring_len =
            params.sq_off.array as usize + params.sq_entries as usize * size_of::<u32>();
        let cq_ring_len =
            params.cq_off.cqes as usize + params.cq_entries as usize * size_of::<CqeRaw>();
        let single_mmap = params.features & IORING_FEAT_SINGLE_MMAP != 0;
        let sq_len = if single_mmap {
            sq_ring_len.max(cq_ring_len)
        } else {
            sq_ring_len
        };
        let sq_ring = map(fd.as_raw_fd(), sq_len, IORING_OFF_SQ_RING)?;
        let (cq_ring, cq_ring_len, cq_separate) = if single_mmap {
            (sq_ring, sq_len, false)
        } else {
            match map(fd.as_raw_fd(), cq_ring_len, IORING_OFF_CQ_RING) {
                Ok(cq_ring) => (cq_ring, cq_ring_len, true),
                Err(err) => {
                    // SAFETY: sq_ring was just mapped here and is not used
                    // anywhere else yet.
                    unsafe { ffi::munmap(sq_ring.as_ptr().cast(), sq_len) };
                    return Err(err);
                }
            }
        };
        let sqes_len = params.sq_entries as usize * size_of::<SqeRaw>();
        let sqes = match map(fd.as_raw_fd(), sqes_len, IORING_OFF_SQES) {
            Ok(sqes) => sqes,
            Err(err) => {
                // SAFETY: both mappings were just created here and are not
                // used anywhere else yet.
                unsafe {
                    if cq_separate {
                        ffi::munmap(cq_ring.as_ptr().cast(), cq_ring_len);
                    }
                    ffi::munmap(sq_ring.as_ptr().cast(), sq_len);
                }
                return Err(err);
            }
        };

        Ok(Self {
            fd,
            sq_ring,
            sq_ring_len: sq_len,
            cq_ring,
            cq_ring_len,
            cq_separate,
            sqes,
            sqes_len,
            sq_off: params.sq_off,
            cq_off: params.cq_off,
            sq_entries: params.sq_entries,
            cq_entries: params.cq_entries,
            next_token: 0,
            deferred: VecDeque::new(),
            registered_buffers: Vec::new(),
        })
    }

    /// The raw ring descriptor.
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Number of submission queue entries.
    pub fn sq_entries(&self) -> u32 {
        self.sq_entries
    }

    /// Number of completion queue entries.
    pub fn cq_entries(&self) -> u32 {
        self.cq_entries
    }

    /// Prepares, submits and waits for a read into `buf` at `offset`.
    ///
    /// The buffer is borrowed until the completion is reaped, so it cannot be
    /// freed while the kernel writes into it.
    pub fn submit_read(
        &mut self,
        fd: RawFd,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<Completion> {
        let len = u32::try_from(buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "buffer too large"))?;
        let sqe = SqeRaw {
            opcode: IORING_OP_READ,
            fd,
            off: offset,
            addr: buf.as_mut_ptr() as u64,
            len,
            ..SqeRaw::default()
        };
        self.submit_one(sqe)
    }

    /// Prepares, submits and waits for a write of `buf` at `offset`.
    ///
    /// The buffer is borrowed until the completion is reaped.
    pub fn submit_write(&mut self, fd: RawFd, buf: &[u8], offset: u64) -> io::Result<Completion> {
        let len = u32::try_from(buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "buffer too large"))?;
        let sqe = SqeRaw {
            opcode: IORING_OP_WRITE,
            fd,
            off: offset,
            addr: buf.as_ptr() as u64,
            len,
            ..SqeRaw::default()
        };
        self.submit_one(sqe)
    }

    /// Prepares, submits and waits for a data-and-metadata flush of `fd`.
    pub fn submit_fsync(&mut self, fd: RawFd) -> io::Result<Completion> {
        let sqe = SqeRaw {
            opcode: IORING_OP_FSYNC,
            fd,
            ..SqeRaw::default()
        };
        self.submit_one(sqe)
    }

    /// Prepares, submits and waits for an accept on `fd`.
    ///
    /// A successful completion carries the new descriptor as its non-negative
    /// result. `flags` are the usual `accept4` flags.
    pub fn submit_accept(&mut self, fd: RawFd, flags: CInt) -> io::Result<Completion> {
        let sqe = SqeRaw {
            opcode: IORING_OP_ACCEPT,
            fd,
            op_flags: flags as u32,
            ..SqeRaw::default()
        };
        self.submit_one(sqe)
    }

    /// Submits every prepared entry and returns how many the kernel consumed.
    pub fn submit(&mut self) -> io::Result<u32> {
        let pending = self.sq_tail().wrapping_sub(self.sq_head());
        if pending == 0 {
            return Ok(0);
        }
        self.enter_raw(pending, 0, 0, null(), 0)
    }

    /// Submits every pending entry and optionally waits for completions.
    ///
    /// `flags` is a combination of `IORING_ENTER_*` values; with
    /// `IORING_ENTER_GETEVENTS` the call blocks until `min_complete`
    /// completions are available. Only entries prepared through this type are
    /// ever submitted. Returns the number of submitted entries.
    pub fn enter(&mut self, min_complete: u32, flags: u32) -> io::Result<u32> {
        let pending = self.sq_tail().wrapping_sub(self.sq_head());
        self.enter_raw(pending, min_complete, flags, null(), 0)
    }

    /// Waits until at least `min_complete` completions are available and drains
    /// up to that many.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when `min_complete` is zero or
    /// larger than the completion queue.
    pub fn wait(&mut self, min_complete: usize) -> io::Result<Vec<Completion>> {
        self.check_wait_count(min_complete)?;
        let mut out = self.drain(min_complete);
        while out.len() < min_complete {
            let missing = (min_complete - out.len()) as u32;
            match self.enter_raw(0, missing, IORING_ENTER_GETEVENTS, null(), 0) {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
            out.extend(self.drain(min_complete - out.len()));
        }
        Ok(out)
    }

    /// Waits at most `timeout` for completions and drains what is available.
    ///
    /// A zero timeout polls without blocking. When the timeout expires the
    /// call returns the completions that did arrive, possibly none, instead of
    /// blocking further.
    pub fn wait_timeout(
        &mut self,
        min_complete: usize,
        timeout: Duration,
    ) -> io::Result<Vec<Completion>> {
        self.check_wait_count(min_complete)?;
        let mut out = self.drain(min_complete);
        if out.len() >= min_complete {
            return Ok(out);
        }
        let ts = KernelTimespec {
            tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(timeout.subsec_nanos()),
        };
        let arg = GetEventsArg {
            sigmask: 0,
            sigmask_sz: 0,
            pad: 0,
            ts: (&ts as *const KernelTimespec) as u64,
        };
        let missing = (min_complete - out.len()) as u32;
        match self.enter_raw(
            0,
            missing,
            IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG,
            (&arg as *const GetEventsArg).cast(),
            size_of::<GetEventsArg>(),
        ) {
            Ok(_) => {}
            // ETIME: the timeout expired, so report whatever arrived.
            Err(err) if err.raw_os_error() == Some(62) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
        out.extend(self.drain(min_complete - out.len()));
        Ok(out)
    }

    /// Pops one completion without entering the kernel, if any is ready.
    pub fn completion(&mut self) -> Option<Completion> {
        if let Some(done) = self.deferred.pop_front() {
            return Some(done);
        }
        self.pop_cq()
    }

    /// Registers `bufs` as fixed buffers for the ring.
    ///
    /// The buffers are owned by the ring until [`Self::unregister_buffers`] is
    /// called or the ring is dropped, so the kernel can pin them safely.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for an empty vector and the
    /// kernel error otherwise (for example `ENOMEM` when the locked-memory
    /// limit is too small).
    pub fn register_buffers(&mut self, bufs: Vec<Vec<u8>>) -> io::Result<()> {
        if bufs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no buffers to register",
            ));
        }
        #[repr(C)]
        struct IoVec {
            base: *mut CVoid,
            len: usize,
        }
        let iovecs: Vec<IoVec> = bufs
            .iter()
            .map(|buf| IoVec {
                base: buf.as_ptr().cast_mut().cast(),
                len: buf.len(),
            })
            .collect();
        self.register(
            IORING_REGISTER_BUFFERS,
            iovecs.as_ptr().cast(),
            iovecs.len() as u32,
        )?;
        self.registered_buffers = bufs;
        Ok(())
    }

    /// Unregisters the fixed buffers and releases them.
    pub fn unregister_buffers(&mut self) -> io::Result<()> {
        self.register(IORING_UNREGISTER_BUFFERS, null(), 0)?;
        self.registered_buffers.clear();
        Ok(())
    }

    /// Registers `fds` as fixed files for the ring.
    pub fn register_files(&self, fds: &[RawFd]) -> io::Result<()> {
        if fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no files to register",
            ));
        }
        self.register(IORING_REGISTER_FILES, fds.as_ptr().cast(), fds.len() as u32)
    }

    /// Unregisters the fixed files.
    pub fn unregister_files(&self) -> io::Result<()> {
        self.register(IORING_UNREGISTER_FILES, null(), 0)
    }

    /// Registers `fd` as the eventfd that receives completion notifications.
    pub fn register_eventfd(&self, fd: RawFd) -> io::Result<()> {
        self.register(IORING_REGISTER_EVENTFD, (&fd as *const RawFd).cast(), 1)
    }

    /// Unregisters the completion eventfd.
    pub fn unregister_eventfd(&self) -> io::Result<()> {
        self.register(IORING_UNREGISTER_EVENTFD, null(), 0)
    }

    fn register(&self, opcode: u32, arg: *const CVoid, nr_args: u32) -> io::Result<()> {
        // SAFETY: arg points to nr_args items of the type the opcode expects,
        // and the pointer is only read for the duration of the call.
        let rc = unsafe {
            ffi::syscall(
                SYS_IO_URING_REGISTER,
                self.fd.as_raw_fd() as u64,
                u64::from(opcode),
                arg as u64,
                u64::from(nr_args),
            )
        };
        if rc < 0 { Err(last_error()) } else { Ok(()) }
    }

    fn check_wait_count(&self, min_complete: usize) -> io::Result<()> {
        if min_complete == 0 || min_complete > self.cq_entries as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wait count must be between one and the completion queue size",
            ));
        }
        Ok(())
    }

    fn enter_raw(
        &self,
        to_submit: u32,
        min_complete: u32,
        flags: u32,
        sig: *const CVoid,
        sigsz: usize,
    ) -> io::Result<u32> {
        // SAFETY: syscall is variadic; the arguments are integers and, for
        // IORING_ENTER_EXT_ARG, a pointer to a live io_uring_getevents_arg that
        // the kernel only reads during the call.
        let rc = unsafe {
            ffi::syscall(
                SYS_IO_URING_ENTER,
                self.fd.as_raw_fd() as u64,
                u64::from(to_submit),
                u64::from(min_complete),
                u64::from(flags),
                sig as u64,
                sigsz as u64,
            )
        };
        if rc < 0 {
            Err(last_error())
        } else {
            Ok(rc as u32)
        }
    }

    fn submit_one(&mut self, sqe: SqeRaw) -> io::Result<Completion> {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        let sqe = SqeRaw {
            user_data: token,
            ..sqe
        };
        self.push_sqe(sqe)?;
        self.submit()?;
        loop {
            match self.pop_cq() {
                Some(completion) if completion.user_data == token => return Ok(completion),
                Some(other) => self.deferred.push_back(other),
                None => {
                    self.enter_raw(0, 1, IORING_ENTER_GETEVENTS, null(), 0)?;
                }
            }
        }
    }

    fn push_sqe(&mut self, sqe: SqeRaw) -> io::Result<()> {
        let mut tail = self.sq_tail();
        if tail.wrapping_sub(self.sq_head()) >= self.sq_entries {
            self.submit()?;
            tail = self.sq_tail();
            if tail.wrapping_sub(self.sq_head()) >= self.sq_entries {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "submission queue is full",
                ));
            }
        }
        let index = tail & self.sq_mask();
        // SAFETY: index is within sq_entries, the SQE slot is owned by us until
        // the tail is published, and the array slot maps one-to-one onto it.
        unsafe {
            self.sqe_ptr(index).write(sqe);
            self.sq_array().add(index as usize).write(index);
        }
        self.sq_tail_atomic()
            .store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    fn drain(&mut self, max: usize) -> Vec<Completion> {
        let mut out = Vec::with_capacity(max);
        while out.len() < max {
            if let Some(done) = self.deferred.pop_front() {
                out.push(done);
            } else if let Some(done) = self.pop_cq() {
                out.push(done);
            } else {
                break;
            }
        }
        out
    }

    fn pop_cq(&mut self) -> Option<Completion> {
        let head = self.cq_head();
        let tail = self.cq_tail();
        if head == tail {
            return None;
        }
        let index = head & self.cq_mask();
        // SAFETY: index is within cq_entries and the kernel has published this
        // entry before advancing the tail we just observed.
        let raw = unsafe { self.cqe_ptr(index).read() };
        self.cq_head_atomic()
            .store(head.wrapping_add(1), Ordering::Release);
        Some(Completion {
            user_data: raw.user_data,
            result: raw.res,
            flags: raw.flags,
        })
    }

    fn sq_mask(&self) -> u32 {
        // SAFETY: ring_mask points into the mapped SQ ring and is immutable.
        unsafe {
            self.sq_ring
                .as_ptr()
                .add(self.sq_off.ring_mask as usize)
                .cast::<u32>()
                .read()
        }
    }

    fn cq_mask(&self) -> u32 {
        // SAFETY: ring_mask points into the mapped CQ ring and is immutable.
        unsafe {
            self.cq_ring
                .as_ptr()
                .add(self.cq_off.ring_mask as usize)
                .cast::<u32>()
                .read()
        }
    }

    fn sq_head(&self) -> u32 {
        // SAFETY: head points into the mapped SQ ring and is u32 aligned.
        unsafe {
            (&*self
                .sq_ring
                .as_ptr()
                .add(self.sq_off.head as usize)
                .cast::<AtomicU32>())
                .load(Ordering::Acquire)
        }
    }

    fn sq_tail(&self) -> u32 {
        // SAFETY: tail points into the mapped SQ ring and is u32 aligned.
        unsafe {
            (&*self
                .sq_ring
                .as_ptr()
                .add(self.sq_off.tail as usize)
                .cast::<AtomicU32>())
                .load(Ordering::Relaxed)
        }
    }

    fn sq_tail_atomic(&self) -> &AtomicU32 {
        // SAFETY: tail points into the mapped SQ ring and is u32 aligned; the
        // mapping outlives the borrow of self.
        unsafe {
            &*self
                .sq_ring
                .as_ptr()
                .add(self.sq_off.tail as usize)
                .cast::<AtomicU32>()
        }
    }

    fn cq_head(&self) -> u32 {
        // SAFETY: head points into the mapped CQ ring and is u32 aligned.
        unsafe {
            (&*self
                .cq_ring
                .as_ptr()
                .add(self.cq_off.head as usize)
                .cast::<AtomicU32>())
                .load(Ordering::Relaxed)
        }
    }

    fn cq_tail(&self) -> u32 {
        // SAFETY: tail points into the mapped CQ ring and is u32 aligned.
        unsafe {
            (&*self
                .cq_ring
                .as_ptr()
                .add(self.cq_off.tail as usize)
                .cast::<AtomicU32>())
                .load(Ordering::Acquire)
        }
    }

    fn cq_head_atomic(&self) -> &AtomicU32 {
        // SAFETY: head points into the mapped CQ ring and is u32 aligned.
        unsafe {
            &*self
                .cq_ring
                .as_ptr()
                .add(self.cq_off.head as usize)
                .cast::<AtomicU32>()
        }
    }

    fn sq_array(&self) -> *mut u32 {
        // SAFETY: array is an offset into the mapped SQ ring with room for
        // sq_entries u32 values.
        unsafe { self.sq_ring.as_ptr().add(self.sq_off.array as usize).cast() }
    }

    fn sqe_ptr(&self, index: u32) -> *mut SqeRaw {
        // SAFETY: index is masked to sq_entries and the SQE array is mapped for
        // sq_entries entries.
        unsafe {
            self.sqes
                .as_ptr()
                .add(index as usize * size_of::<SqeRaw>())
                .cast()
        }
    }

    fn cqe_ptr(&self, index: u32) -> *mut CqeRaw {
        // SAFETY: index is masked to cq_entries and the CQ ring is mapped for
        // cq_entries completion entries.
        unsafe {
            self.cq_ring
                .as_ptr()
                .add(self.cq_off.cqes as usize + index as usize * size_of::<CqeRaw>())
                .cast()
        }
    }
}

impl Drop for IoUring {
    fn drop(&mut self) {
        // SAFETY: every mapping was created in `new`, is still owned by self,
        // and is unmapped exactly once here.
        unsafe {
            if self.cq_separate {
                ffi::munmap(self.cq_ring.as_ptr().cast(), self.cq_ring_len);
            }
            ffi::munmap(self.sq_ring.as_ptr().cast(), self.sq_ring_len);
            ffi::munmap(self.sqes.as_ptr().cast(), self.sqes_len);
        }
    }
}

fn map(fd: RawFd, len: usize, offset: COff) -> io::Result<NonNull<u8>> {
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot map an empty io_uring region",
        ));
    }
    // SAFETY: mmap with a valid ring descriptor and a length/offset reported by
    // the kernel; the returned pointer is validated below.
    let ptr = unsafe {
        ffi::mmap(
            null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED | MAP_POPULATE,
            fd,
            offset,
        )
    };
    if ptr == MAP_FAILED || ptr.is_null() {
        return Err(last_error());
    }
    // SAFETY: mmap succeeded and returned a non-null pointer for `len` bytes.
    Ok(unsafe { NonNull::new_unchecked(ptr.cast()) })
}

/// Probes whether the kernel can create an `io_uring` ring.
///
/// A ring of two entries is created and immediately torn down. Returns
/// [`io::ErrorKind::Unsupported`] when the kernel has no `io_uring` support,
/// and the kernel error otherwise.
pub fn io_uring_supported() -> io::Result<()> {
    IoUring::new(2).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_CLOEXEC, O_CREAT, O_RDWR, O_TRUNC, open_path};
    use std::os::fd::AsRawFd;

    fn ring_or_skip() -> Option<IoUring> {
        match IoUring::new(8) {
            Ok(ring) => Some(ring),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ) =>
            {
                eprintln!("skipping io_uring test: {err}");
                None
            }
            Err(err) => panic!("unexpected io_uring setup error: {err}"),
        }
    }

    #[test]
    fn io_uring_read_write_fsync_roundtrip() {
        let Some(mut ring) = ring_or_skip() else {
            return;
        };
        let path = std::env::temp_dir().join(format!("rusty_sys_uring_{}.bin", std::process::id()));
        let fd = open_path(&path, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600).unwrap();
        let raw = fd.as_raw_fd();

        let written = ring.submit_write(raw, b"uring bytes", 0).unwrap();
        assert_eq!(written.into_result().unwrap(), 11);
        ring.submit_fsync(raw).unwrap().into_result().unwrap();

        let mut buf = [0u8; 11];
        let read = ring.submit_read(raw, &mut buf, 0).unwrap();
        assert_eq!(read.into_result().unwrap(), 11);
        assert_eq!(&buf, b"uring bytes");

        drop(fd);
        assert_eq!(std::fs::read(&path).unwrap(), b"uring bytes");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn io_uring_accepts_a_connection() {
        let Some(mut ring) = ring_or_skip() else {
            return;
        };
        let listener =
            crate::socket(crate::AF_INET, crate::SOCK_STREAM | crate::SOCK_CLOEXEC).unwrap();
        let addr = crate::SockAddr::inet(std::net::SocketAddrV4::new(
            std::net::Ipv4Addr::LOCALHOST,
            0,
        ));
        crate::bind(listener.as_raw_fd(), &addr).unwrap();
        crate::listen(listener.as_raw_fd(), 4).unwrap();
        let bound = crate::local_addr(listener.as_raw_fd()).unwrap();

        let client =
            crate::socket(crate::AF_INET, crate::SOCK_STREAM | crate::SOCK_CLOEXEC).unwrap();
        crate::connect(client.as_raw_fd(), &crate::SockAddr::inet(bound)).unwrap();

        let accepted = ring
            .submit_accept(listener.as_raw_fd(), crate::O_CLOEXEC)
            .unwrap();
        assert!(!accepted.is_error());
        // SAFETY: a non-negative accept result is a fresh descriptor we own.
        let server = unsafe { OwnedFd::from_raw_fd(accepted.result()) };
        crate::send(client.as_raw_fd(), b"hi", 0).unwrap();
        let mut buf = [0u8; 2];
        assert_eq!(crate::recv(server.as_raw_fd(), &mut buf, 0).unwrap(), 2);
        assert_eq!(&buf, b"hi");
    }

    #[test]
    fn io_uring_wait_timeout_returns_early() {
        let Some(mut ring) = ring_or_skip() else {
            return;
        };
        let started = std::time::Instant::now();
        let done = ring.wait_timeout(1, Duration::from_millis(10)).unwrap();
        assert!(done.is_empty());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn probe_reports_kernel_support() {
        match io_uring_supported() {
            Ok(()) => {}
            Err(err) => assert_eq!(err.kind(), io::ErrorKind::Unsupported),
        }
        assert!(IoUring::new(0).is_err());
    }
}
