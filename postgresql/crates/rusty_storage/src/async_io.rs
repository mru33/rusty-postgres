//! Asynchronous file I/O with a synchronous fallback.
//!
//! [`AsyncIo`] wraps [`rusty_sys::IoUring`] when the kernel provides it. Each
//! submission is awaited before the borrowed buffer is released, so a caller's
//! pin or borrow stays valid for the whole in-flight operation. When the ring
//! cannot be created, or a submission fails, the same operation is retried
//! synchronously through [`std::os::unix::fs::FileExt`] and the reason is kept
//! for diagnostics.
//!
//! Batch helpers submit several operations through one ring, which amortises
//! ring setup across a group of dirty-page writes or read-ahead requests.

use std::fmt;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use crate::error::StorageError;

/// How an [`AsyncIo`] performs its operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncIoMode {
    /// Operations go through `io_uring`.
    IoUring,
    /// Operations use blocking positioned reads and writes.
    SynchronousFallback,
}

/// An `io_uring` engine with an automatic synchronous fallback.
pub struct AsyncIo {
    ring: Option<rusty_sys::IoUring>,
    fallback_reason: Option<String>,
    submissions: u64,
    fallbacks: u64,
}

impl AsyncIo {
    /// Creates an engine with room for `entries` submissions.
    ///
    /// A zero entry count, a kernel without `io_uring`, or a seccomp filter
    /// that blocks it all produce a synchronous fallback instead of an error.
    #[must_use]
    pub fn new(entries: u32) -> Self {
        match rusty_sys::IoUring::new(entries) {
            Ok(ring) => Self {
                ring: Some(ring),
                fallback_reason: None,
                submissions: 0,
                fallbacks: 0,
            },
            Err(err) => Self {
                ring: None,
                fallback_reason: Some(err.to_string()),
                submissions: 0,
                fallbacks: 0,
            },
        }
    }

    /// Creates an engine that always uses blocking positioned I/O.
    #[must_use]
    pub fn synchronous() -> Self {
        Self {
            ring: None,
            fallback_reason: Some("synchronous I/O selected".into()),
            submissions: 0,
            fallbacks: 0,
        }
    }

    /// Returns the current mode.
    #[must_use]
    pub fn mode(&self) -> AsyncIoMode {
        if self.ring.is_some() {
            AsyncIoMode::IoUring
        } else {
            AsyncIoMode::SynchronousFallback
        }
    }

    /// Returns why the engine is in fallback mode, if it is.
    #[must_use]
    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    /// Returns how many operations completed through `io_uring`.
    #[must_use]
    pub fn submissions(&self) -> u64 {
        self.submissions
    }

    /// Returns how many operations completed through the synchronous path.
    #[must_use]
    pub fn fallbacks(&self) -> u64 {
        self.fallbacks
    }

    fn disable(&mut self, reason: String) {
        self.ring = None;
        self.fallback_reason = Some(reason);
    }

    /// Writes all of `buf` at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when both the ring and the fallback fail.
    pub fn write(&mut self, file: &File, buf: &[u8], offset: u64) -> Result<(), StorageError> {
        if self.ring.is_some() {
            let result = {
                let ring = self.ring.as_mut().expect("the ring was just checked");
                ring.submit_write(file.as_raw_fd(), buf, offset)
                    .and_then(|completion| completion.into_result())
            };
            match result {
                Ok(written) if written == buf.len() => {
                    self.submissions += 1;
                    return Ok(());
                }
                Ok(written) => self.disable(format!(
                    "short io_uring write: {written} of {} bytes",
                    buf.len()
                )),
                Err(err) => self.disable(err.to_string()),
            }
        }
        file.write_all_at(buf, offset)?;
        self.fallbacks += 1;
        Ok(())
    }

    /// Reads at most `buf.len()` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when both the ring and the fallback fail.
    pub fn read(
        &mut self,
        file: &File,
        buf: &mut [u8],
        offset: u64,
    ) -> Result<usize, StorageError> {
        if self.ring.is_some() {
            let result = {
                let ring = self.ring.as_mut().expect("the ring was just checked");
                ring.submit_read(file.as_raw_fd(), buf, offset)
                    .and_then(|completion| completion.into_result())
            };
            match result {
                Ok(read) => {
                    self.submissions += 1;
                    return Ok(read);
                }
                Err(err) => self.disable(err.to_string()),
            }
        }
        let read = file.read_at(buf, offset)?;
        self.fallbacks += 1;
        Ok(read)
    }

    /// Flushes `file` through the engine.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when both the ring and the fallback fail.
    pub fn fsync(&mut self, file: &File) -> Result<(), StorageError> {
        if self.ring.is_some() {
            let result = {
                let ring = self.ring.as_mut().expect("the ring was just checked");
                ring.submit_fsync(file.as_raw_fd())
                    .and_then(|completion| completion.into_result())
            };
            match result {
                Ok(_) => {
                    self.submissions += 1;
                    return Ok(());
                }
                Err(err) => self.disable(err.to_string()),
            }
        }
        file.sync_all()?;
        self.fallbacks += 1;
        Ok(())
    }

    /// Writes every `(offset, bytes)` pair through one engine.
    ///
    /// # Errors
    ///
    /// Stops at the first failing write.
    pub fn write_batch(
        &mut self,
        file: &File,
        writes: &[(u64, &[u8])],
    ) -> Result<usize, StorageError> {
        for (offset, bytes) in writes {
            self.write(file, bytes, *offset)?;
        }
        Ok(writes.len())
    }

    /// Writes a batch and then flushes the file through the same engine.
    ///
    /// # Errors
    ///
    /// Stops at the first failing write or at a failing flush.
    pub fn write_batch_and_fsync(
        &mut self,
        file: &File,
        writes: &[(u64, &[u8])],
    ) -> Result<usize, StorageError> {
        let written = self.write_batch(file, writes)?;
        self.fsync(file)?;
        Ok(written)
    }

    /// Reads into every `(offset, buffer)` pair through one engine.
    ///
    /// # Errors
    ///
    /// Stops at the first failing read.
    pub fn read_batch(
        &mut self,
        file: &File,
        reads: &mut [(u64, &mut [u8])],
    ) -> Result<usize, StorageError> {
        let count = reads.len();
        for (offset, buffer) in reads.iter_mut() {
            self.read(file, buffer, *offset)?;
        }
        Ok(count)
    }
}

impl fmt::Debug for AsyncIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncIo")
            .field("mode", &self.mode())
            .field("fallback_reason", &self.fallback_reason)
            .field("submissions", &self.submissions)
            .field("fallbacks", &self.fallbacks)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{AsyncIo, AsyncIoMode};
    use crate::test_support::TempDir;
    use std::os::unix::fs::FileExt;

    fn payloads() -> [&'static [u8]; 3] {
        [b"alpha-alpha", b"bravo-bravo", b"charlie-cha"]
    }

    #[test]
    fn batch_write_matches_sync_writes() {
        let dir = TempDir::new("async_write");
        let async_path = dir.join("async");
        let sync_path = dir.join("sync");
        let async_file = std::fs::File::create(&async_path).unwrap();
        let sync_file = std::fs::File::create(&sync_path).unwrap();
        let payloads = payloads();
        let writes: Vec<(u64, &[u8])> = payloads
            .iter()
            .enumerate()
            .map(|(index, bytes)| (index as u64 * 512, *bytes))
            .collect();

        let mut io = AsyncIo::new(8);
        assert_eq!(io.write_batch(&async_file, &writes).unwrap(), 3);
        for (offset, bytes) in &writes {
            sync_file.write_all_at(bytes, *offset).unwrap();
        }
        async_file.sync_all().unwrap();
        sync_file.sync_all().unwrap();
        assert_eq!(
            std::fs::read(&async_path).unwrap(),
            std::fs::read(&sync_path).unwrap()
        );
    }

    #[test]
    fn batch_read_returns_written_bytes() {
        let dir = TempDir::new("async_read");
        let path = dir.join("rel");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let payloads = payloads();
        let writes: Vec<(u64, &[u8])> = payloads
            .iter()
            .enumerate()
            .map(|(index, bytes)| (index as u64 * 512, *bytes))
            .collect();
        let mut writer = AsyncIo::new(8);
        writer.write_batch(&file, &writes).unwrap();
        file.sync_all().unwrap();

        let mut buffers = vec![vec![0u8; 16]; 3];
        {
            let mut reads: Vec<(u64, &mut [u8])> = buffers
                .iter_mut()
                .enumerate()
                .map(|(index, buffer)| (index as u64 * 512, buffer.as_mut_slice()))
                .collect();
            let mut reader = AsyncIo::new(8);
            assert_eq!(reader.read_batch(&file, &mut reads).unwrap(), 3);
        }
        for (buffer, expected) in buffers.iter().zip(payloads.iter()) {
            assert_eq!(&buffer[..expected.len()], *expected);
        }
    }

    #[test]
    fn synchronous_fallback_roundtrip() {
        let dir = TempDir::new("async_fallback");
        let path = dir.join("rel");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut io = AsyncIo::synchronous();
        assert_eq!(io.mode(), AsyncIoMode::SynchronousFallback);
        assert!(io.fallback_reason().is_some());

        io.write(&file, b"fallback", 0).unwrap();
        let mut buffer = [0u8; 8];
        assert_eq!(io.read(&file, &mut buffer, 0).unwrap(), 8);
        assert_eq!(&buffer, b"fallback");
        assert_eq!(io.submissions(), 0);
        assert_eq!(io.fallbacks(), 2);
    }

    #[test]
    fn mode_and_reason_are_consistent() {
        let io = AsyncIo::new(8);
        match io.mode() {
            AsyncIoMode::IoUring => assert!(io.fallback_reason().is_none()),
            AsyncIoMode::SynchronousFallback => assert!(io.fallback_reason().is_some()),
        }
        let invalid = AsyncIo::new(0);
        assert_eq!(invalid.mode(), AsyncIoMode::SynchronousFallback);
        assert!(invalid.fallback_reason().is_some());
    }

    #[test]
    fn batched_write_and_fsync_is_readable() {
        let dir = TempDir::new("async_fsync");
        let path = dir.join("rel");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let payloads = payloads();
        let writes: Vec<(u64, &[u8])> = payloads
            .iter()
            .enumerate()
            .map(|(index, bytes)| (index as u64 * 512, *bytes))
            .collect();
        let mut io = AsyncIo::new(8);
        assert_eq!(io.write_batch_and_fsync(&file, &writes).unwrap(), 3);
        assert!(io.submissions() + io.fallbacks() >= 4);

        let mut buffer = [0u8; 11];
        file.read_exact_at(&mut buffer, 512).unwrap();
        assert_eq!(&buffer, payloads[1]);
    }
}
