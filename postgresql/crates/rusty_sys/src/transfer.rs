//! Zero-copy transfer between files, pipes and sockets.
//!
//! These wrappers move bytes without bouncing them through user space. All
//! descriptors are borrowed for the duration of the call, and optional offsets
//! are updated in place with the position reached by the kernel.

use std::io;
use std::os::fd::RawFd;
use std::ptr::null_mut;

use crate::{CInt, COff, CSize, CSsize, CUInt};

/// `SPLICE_F_MOVE`
pub const SPLICE_F_MOVE: u32 = 1;
/// `SPLICE_F_NONBLOCK`
pub const SPLICE_F_NONBLOCK: u32 = 2;
/// `SPLICE_F_MORE`
pub const SPLICE_F_MORE: u32 = 4;
/// `SPLICE_F_GIFT`
pub const SPLICE_F_GIFT: u32 = 8;

mod ffi {
    use super::{CInt, COff, CSize, CSsize, CUInt};

    unsafe extern "C" {
        pub(super) fn sendfile(
            out_fd: CInt,
            in_fd: CInt,
            offset: *mut COff,
            count: CSize,
        ) -> CSsize;
        pub(super) fn splice(
            fd_in: CInt,
            off_in: *mut COff,
            fd_out: CInt,
            off_out: *mut COff,
            len: CSize,
            flags: CUInt,
        ) -> CSsize;
        pub(super) fn copy_file_range(
            fd_in: CInt,
            off_in: *mut COff,
            fd_out: CInt,
            off_out: *mut COff,
            len: CSize,
            flags: CUInt,
        ) -> CSsize;
        pub(super) fn tee(fd_in: CInt, fd_out: CInt, len: CSize, flags: CUInt) -> CSsize;
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn to_offset(value: u64) -> io::Result<i64> {
    i64::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "offset does not fit in a 64-bit signed off_t",
        )
    })
}

fn offsets(input: Option<&u64>, output: Option<&u64>) -> io::Result<(Option<i64>, Option<i64>)> {
    let in_off = match input {
        Some(value) => Some(to_offset(*value)?),
        None => None,
    };
    let out_off = match output {
        Some(value) => Some(to_offset(*value)?),
        None => None,
    };
    Ok((in_off, out_off))
}

fn write_back(slot: Option<&mut u64>, value: Option<i64>) {
    if let (Some(slot), Some(value)) = (slot, value) {
        *slot = value.max(0) as u64;
    }
}

/// Copies up to `count` bytes from `input` to `output` in the kernel.
///
/// `output` must be a socket (or a file that supports `sendfile`). When
/// `offset` is `Some`, it is the starting position in `input` and is advanced
/// by the number of bytes copied; otherwise `input`'s file position is used and
/// advanced. Returns the number of bytes copied.
pub fn sendfile(
    output: RawFd,
    input: RawFd,
    offset: Option<&mut u64>,
    count: usize,
) -> io::Result<usize> {
    let mut off = match offset.as_ref() {
        Some(value) => Some(to_offset(**value)?),
        None => None,
    };
    let off_ptr = off.as_mut().map_or(null_mut(), |value| value as *mut COff);
    // SAFETY: off_ptr is either null or points to a live off_t, and both
    // descriptors are borrowed by the caller for the duration of the call.
    let rc = unsafe { ffi::sendfile(output, input, off_ptr, count) };
    if rc < 0 {
        return Err(last_error());
    }
    write_back(offset, off);
    Ok(rc as usize)
}

/// Moves up to `len` bytes from `input` to `output` through a kernel pipe.
///
/// At least one of the descriptors must refer to a pipe. Offsets behave like
/// [`sendfile`]'s: `Some` uses and advances the given position, `None` uses the
/// descriptor's current position. `flags` is a combination of `SPLICE_F_*`.
pub fn splice(
    input: RawFd,
    input_offset: Option<&mut u64>,
    output: RawFd,
    output_offset: Option<&mut u64>,
    len: usize,
    flags: u32,
) -> io::Result<usize> {
    let (mut in_off, mut out_off) = offsets(input_offset.as_deref(), output_offset.as_deref())?;
    let in_ptr = in_off
        .as_mut()
        .map_or(null_mut(), |value| value as *mut COff);
    let out_ptr = out_off
        .as_mut()
        .map_or(null_mut(), |value| value as *mut COff);
    // SAFETY: both pointers are null or point to live off_t values, and the
    // descriptors are borrowed for the duration of the call.
    let rc = unsafe { ffi::splice(input, in_ptr, output, out_ptr, len, flags) };
    if rc < 0 {
        return Err(last_error());
    }
    write_back(input_offset, in_off);
    write_back(output_offset, out_off);
    Ok(rc as usize)
}

/// Copies a byte range between two files owned by the same filesystem.
///
/// The kernel may perform the copy without reading the data into user space.
/// Offsets and `flags` follow [`splice`].
pub fn copy_file_range(
    input: RawFd,
    input_offset: Option<&mut u64>,
    output: RawFd,
    output_offset: Option<&mut u64>,
    len: usize,
    flags: u32,
) -> io::Result<usize> {
    let (mut in_off, mut out_off) = offsets(input_offset.as_deref(), output_offset.as_deref())?;
    let in_ptr = in_off
        .as_mut()
        .map_or(null_mut(), |value| value as *mut COff);
    let out_ptr = out_off
        .as_mut()
        .map_or(null_mut(), |value| value as *mut COff);
    // SAFETY: both pointers are null or point to live off_t values, and the
    // descriptors are borrowed for the duration of the call.
    let rc = unsafe { ffi::copy_file_range(input, in_ptr, output, out_ptr, len, flags) };
    if rc < 0 {
        return Err(last_error());
    }
    write_back(input_offset, in_off);
    write_back(output_offset, out_off);
    Ok(rc as usize)
}

/// Duplicates up to `len` bytes from one pipe to another without consuming them.
///
/// Both descriptors must refer to pipes. `flags` is a combination of
/// `SPLICE_F_*`. Returns the number of bytes duplicated.
pub fn tee(input: RawFd, output: RawFd, len: usize, flags: u32) -> io::Result<usize> {
    // SAFETY: tee only requires valid pipe descriptors and a length; the
    // descriptors are borrowed for the duration of the call.
    let rc = unsafe { ffi::tee(input, output, len, flags) };
    if rc < 0 {
        Err(last_error())
    } else {
        Ok(rc as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{O_CLOEXEC, O_CREAT, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, open_path};
    use std::os::fd::AsRawFd;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rusty_sys_{tag}_{}_{}.bin",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ))
    }

    #[test]
    fn splice_moves_pipe_to_file() {
        let path = temp_path("splice");
        let file = open_path(&path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600).unwrap();
        let (reader, writer) = crate::pipe2(O_CLOEXEC).unwrap();
        crate::write_all(writer.as_raw_fd(), b"splice payload").unwrap();
        drop(writer);

        let mut out_off = 0u64;
        let moved = splice(
            reader.as_raw_fd(),
            None,
            file.as_raw_fd(),
            Some(&mut out_off),
            64,
            0,
        )
        .unwrap();
        assert_eq!(moved, 14);
        assert_eq!(out_off, 14);
        drop(file);
        assert_eq!(std::fs::read(&path).unwrap(), b"splice payload");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn sendfile_copies_file_to_socket() {
        let path = temp_path("sendfile");
        std::fs::write(&path, b"zero copy").unwrap();
        let input = open_path(&path, O_RDONLY | O_CLOEXEC, 0).unwrap();
        let (a, b) =
            crate::socketpair(crate::AF_UNIX, crate::SOCK_STREAM | crate::SOCK_CLOEXEC, 0).unwrap();

        let mut offset = 0u64;
        let copied = sendfile(a.as_raw_fd(), input.as_raw_fd(), Some(&mut offset), 9).unwrap();
        assert_eq!(copied, 9);
        assert_eq!(offset, 9);
        let mut buf = [0u8; 9];
        assert_eq!(crate::recv(b.as_raw_fd(), &mut buf, 0).unwrap(), 9);
        assert_eq!(&buf, b"zero copy");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn copy_file_range_copies_between_files() {
        let source = temp_path("cfr_src");
        let target = temp_path("cfr_dst");
        std::fs::write(&source, b"range copy").unwrap();
        let input = open_path(&source, O_RDONLY | O_CLOEXEC, 0).unwrap();
        let output = open_path(&target, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600).unwrap();

        let mut in_off = 0u64;
        let copied = copy_file_range(
            input.as_raw_fd(),
            Some(&mut in_off),
            output.as_raw_fd(),
            None,
            10,
            0,
        )
        .unwrap();
        assert_eq!(copied, 10);
        assert_eq!(in_off, 10);
        drop(output);
        assert_eq!(std::fs::read(&target).unwrap(), b"range copy");
        std::fs::remove_file(&source).unwrap();
        std::fs::remove_file(&target).unwrap();
    }

    #[test]
    fn tee_duplicates_pipe_contents() {
        let (src_reader, src_writer) = crate::pipe2(O_CLOEXEC).unwrap();
        let (dup_reader, dup_writer) = crate::pipe2(O_CLOEXEC).unwrap();
        crate::write_all(src_writer.as_raw_fd(), b"tee").unwrap();

        let duplicated = tee(src_reader.as_raw_fd(), dup_writer.as_raw_fd(), 3, 0).unwrap();
        assert_eq!(duplicated, 3);

        let mut buf = [0u8; 3];
        assert_eq!(crate::read(dup_reader.as_raw_fd(), &mut buf).unwrap(), 3);
        assert_eq!(&buf, b"tee");
        // The source pipe still holds the original bytes.
        assert_eq!(crate::read(src_reader.as_raw_fd(), &mut buf).unwrap(), 3);
        assert_eq!(&buf, b"tee");
    }
}
