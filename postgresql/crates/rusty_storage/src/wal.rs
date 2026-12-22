//! Write-ahead-log integration for the buffer pool.
//!
//! The buffer pool never writes a dirty data page before the log records that
//! describe the change are durable.  A [`WalWriterHandle`] is a cheap,
//! cloneable handle to a [`WalSink`] implementation supplied by the embedding
//! system; this crate does not depend on the WAL implementation itself.
//!
//! Every dirty buffer carries the LSN of the last log record that touched it.
//! When the buffer is written back, the pool first appends a full-page image if
//! the buffer has no registered LSN, then asks the sink to flush through that
//! LSN.  Only after the sink reports the LSN durable does the data writer run.
//!
//! Full-page images are self-describing: a small header names the buffer tag
//! followed by the complete 8 KiB page, so recovery can redo the change without
//! trusting the on-disk page.

use std::fmt;
use std::sync::Arc;

use crate::buffer::BufferTag;
use crate::error::StorageError;
use crate::page::{PAGE_SIZE, Page};

const FPI_MAGIC: u32 = 0x4650_4931;
const FPI_HEADER_SIZE: usize = 12;

/// A sink that appends and flushes write-ahead-log records.
///
/// Implementations are shared between threads, so every method takes `&self`.
/// `append` returns the LSN that must be flushed for the record to be durable
/// (normally the first LSN after the record).  `flush_upto` never reports more
/// than it was asked for and never claims durability it does not have.
pub trait WalSink: Send + Sync + fmt::Debug {
    /// Appends `payload` and returns the LSN that makes it durable.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Wal`] when the record cannot be written.
    fn append(&self, payload: &[u8]) -> Result<u64, StorageError>;

    /// Flushes the log through at least `lsn` and returns the durable LSN.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Wal`] when `lsn` is past the end of the log or
    /// the flush fails.
    fn flush_upto(&self, lsn: u64) -> Result<u64, StorageError>;

    /// Returns the highest LSN known to be durable.
    fn durable_lsn(&self) -> u64;

    /// Returns the LSN at which the next record will start.
    fn write_lsn(&self) -> u64;
}

/// A cloneable handle to a shared [`WalSink`].
#[derive(Clone)]
pub struct WalWriterHandle {
    sink: Arc<dyn WalSink>,
}

impl WalWriterHandle {
    /// Wraps a shared sink.
    pub fn new(sink: Arc<dyn WalSink>) -> Self {
        Self { sink }
    }

    /// Appends a raw record payload and returns its durable LSN.
    ///
    /// # Errors
    ///
    /// Propagates the sink's error.
    pub fn append_record(&self, payload: &[u8]) -> Result<u64, StorageError> {
        self.sink.append(payload)
    }

    /// Appends a full-page image for `tag` and returns its durable LSN.
    ///
    /// # Errors
    ///
    /// Propagates the sink's error.
    pub fn append_full_page_image(&self, tag: BufferTag, page: &Page) -> Result<u64, StorageError> {
        let payload = encode_full_page_image(tag, page);
        self.sink.append(&payload)
    }

    /// Flushes the log through `lsn`.
    ///
    /// # Errors
    ///
    /// Propagates the sink's error.
    pub fn flush_upto(&self, lsn: u64) -> Result<u64, StorageError> {
        self.sink.flush_upto(lsn)
    }

    /// Flushes the whole log written so far.
    ///
    /// # Errors
    ///
    /// Propagates the sink's error.
    pub fn flush(&self) -> Result<u64, StorageError> {
        self.sink.flush_upto(self.sink.write_lsn())
    }

    /// Returns the highest durable LSN.
    #[must_use]
    pub fn durable_lsn(&self) -> u64 {
        self.sink.durable_lsn()
    }

    /// Returns the LSN at which the next record will start.
    #[must_use]
    pub fn write_lsn(&self) -> u64 {
        self.sink.write_lsn()
    }
}

impl fmt::Debug for WalWriterHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalWriterHandle")
            .field("durable_lsn", &self.durable_lsn())
            .field("write_lsn", &self.write_lsn())
            .finish()
    }
}

/// Encodes a full-page image for `tag`.
#[must_use]
pub fn encode_full_page_image(tag: BufferTag, page: &Page) -> Vec<u8> {
    let mut payload = Vec::with_capacity(FPI_HEADER_SIZE + PAGE_SIZE);
    payload.extend_from_slice(&FPI_MAGIC.to_le_bytes());
    payload.extend_from_slice(&tag.rel.to_le_bytes());
    payload.extend_from_slice(&tag.block.to_le_bytes());
    payload.extend_from_slice(page.as_bytes());
    payload
}

/// Decodes a full-page image written by [`encode_full_page_image`].
///
/// # Errors
///
/// Returns [`StorageError::Corrupt`] when the magic or length is wrong, or when
/// the embedded page is malformed.
pub fn decode_full_page_image(payload: &[u8]) -> Result<(BufferTag, Page), StorageError> {
    if payload.len() != FPI_HEADER_SIZE + PAGE_SIZE {
        return Err(StorageError::Corrupt(format!(
            "full-page image is {} bytes, expected {}",
            payload.len(),
            FPI_HEADER_SIZE + PAGE_SIZE
        )));
    }
    let magic = u32::from_le_bytes(
        payload[0..4]
            .try_into()
            .expect("the magic field is exactly four bytes"),
    );
    if magic != FPI_MAGIC {
        return Err(StorageError::Corrupt(format!(
            "full-page image magic {magic:#010X} is not {FPI_MAGIC:#010X}"
        )));
    }
    let rel = u32::from_le_bytes(
        payload[4..8]
            .try_into()
            .expect("the relation field is exactly four bytes"),
    );
    let block = u32::from_le_bytes(
        payload[8..12]
            .try_into()
            .expect("the block field is exactly four bytes"),
    );
    let page = Page::from_bytes(&payload[FPI_HEADER_SIZE..])?;
    Ok((BufferTag::new(rel, block), page))
}

#[cfg(test)]
mod tests {
    use super::{decode_full_page_image, encode_full_page_image};
    use crate::buffer::BufferTag;
    use crate::error::StorageError;
    use crate::page::Page;
    use crate::test_support::{RecordingWal, TempDir};
    use crate::wal::{WalSink, WalWriterHandle};
    use std::fmt;
    use std::sync::{Arc, Mutex};

    struct RealWalSink {
        writer: Mutex<rusty_wal::WalWriter>,
    }

    impl WalSink for RealWalSink {
        fn append(&self, payload: &[u8]) -> Result<u64, StorageError> {
            let mut writer = self.writer.lock().expect("wal writer");
            writer
                .append(0, 0, 0, payload)
                .map_err(|err| StorageError::Wal(err.to_string()))?;
            Ok(writer.write_lsn().as_u64())
        }

        fn flush_upto(&self, lsn: u64) -> Result<u64, StorageError> {
            let mut writer = self.writer.lock().expect("wal writer");
            let flushed = writer
                .flush_upto(rusty_wal::Lsn::new(lsn))
                .map_err(|err| StorageError::Wal(err.to_string()))?;
            Ok(flushed.as_u64())
        }

        fn durable_lsn(&self) -> u64 {
            self.writer
                .lock()
                .expect("wal writer")
                .flushed_lsn()
                .as_u64()
        }

        fn write_lsn(&self) -> u64 {
            self.writer.lock().expect("wal writer").write_lsn().as_u64()
        }
    }

    impl fmt::Debug for RealWalSink {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RealWalSink")
                .field("write_lsn", &self.write_lsn())
                .field("durable_lsn", &self.durable_lsn())
                .finish()
        }
    }

    #[test]
    fn full_page_image_roundtrip() {
        let mut page = Page::new();
        page.init();
        page.set_lsn(0x1234);
        page.insert_item(b"payload").unwrap();
        let tag = BufferTag::new(7, 3);
        let encoded = encode_full_page_image(tag, &page);
        let (decoded_tag, decoded) = decode_full_page_image(&encoded).unwrap();
        assert_eq!(decoded_tag, tag);
        assert_eq!(decoded.lsn(), 0x1234);
        assert_eq!(decoded.get_item(0).unwrap(), b"payload");
    }

    #[test]
    fn full_page_image_rejects_bad_length_and_magic() {
        assert!(matches!(
            decode_full_page_image(&[0u8; 3]),
            Err(StorageError::Corrupt(_))
        ));
        let mut encoded = encode_full_page_image(BufferTag::new(1, 1), &Page::new());
        encoded[0] ^= 0xFF;
        assert!(matches!(
            decode_full_page_image(&encoded),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn handle_appends_records_and_flushes() {
        let wal = Arc::new(RecordingWal::new());
        let handle = WalWriterHandle::new(wal.clone());
        let first = handle.append_record(b"one").unwrap();
        let second = handle.append_record(b"two").unwrap();
        assert!(second > first);
        assert_eq!(handle.durable_lsn(), 0);
        assert_eq!(handle.flush_upto(first).unwrap(), first);
        assert_eq!(handle.durable_lsn(), first);
        assert_eq!(handle.flush().unwrap(), second);
        assert_eq!(handle.durable_lsn(), second);
        assert_eq!(wal.entries().len(), 2);
    }

    #[test]
    fn flushing_past_the_log_is_a_wal_error() {
        let wal = Arc::new(RecordingWal::new());
        let handle = WalWriterHandle::new(wal);
        assert!(matches!(handle.flush_upto(10), Err(StorageError::Wal(_))));
    }

    #[test]
    fn real_wal_writer_can_back_the_handle() {
        let dir = TempDir::new("real_wal");
        let writer =
            rusty_wal::WalWriter::create(dir.join("pg_wal"), rusty_wal::WalConfig::default())
                .unwrap();
        let sink = Arc::new(RealWalSink {
            writer: Mutex::new(writer),
        });
        let handle = WalWriterHandle::new(sink);

        let lsn = handle.append_record(b"real record").unwrap();
        assert!(lsn > 0);
        assert_eq!(handle.durable_lsn(), 0);
        assert_eq!(handle.flush_upto(lsn).unwrap(), lsn);
        assert_eq!(handle.durable_lsn(), lsn);
    }
}
