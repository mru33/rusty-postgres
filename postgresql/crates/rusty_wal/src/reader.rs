//! Sequential WAL replay.
//!
//! [`WalReader`] walks records from a starting LSN across segment boundaries.
//! A missing next segment, a zeroed header or a partially written record are
//! treated as the end of the log: this is how a crash leaves the WAL, with a
//! torn tail after the last durable record.  A record whose header is complete
//! but whose checksum does not match is reported as [`crate::WalError::Corrupt`]
//! instead of being silently skipped.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::compression::{NO_COMPRESSION, WalCodec};
use crate::error::WalError;
use crate::lsn::Lsn;
use crate::record::{HEADER_SIZE, WalRecord};
use crate::segment::SegmentNaming;
use crate::timeline::TimelineId;

/// Reads WAL records sequentially from a starting LSN.
pub struct WalReader {
    dir: PathBuf,
    naming: SegmentNaming,
    segment: u64,
    file: Option<File>,
    offset: u64,
    position: Lsn,
    codec: &'static dyn WalCodec,
}

impl WalReader {
    /// Opens the WAL in `dir` and positions the reader at `start`.
    ///
    /// The segment containing `start` must exist.  Records are decoded with
    /// [`crate::compression::NoCompression`]; use
    /// [`WalReader::open_with_codec`] for compressed WAL.
    pub fn open(
        dir: impl AsRef<Path>,
        timeline: TimelineId,
        segment_size: u64,
        start: Lsn,
    ) -> Result<Self, WalError> {
        Self::open_with_codec(dir, timeline, segment_size, start, &NO_COMPRESSION)
    }

    /// Opens the WAL with an explicit record codec.
    ///
    /// The segment containing `start` must exist.
    pub fn open_with_codec(
        dir: impl AsRef<Path>,
        timeline: TimelineId,
        segment_size: u64,
        start: Lsn,
        codec: &'static dyn WalCodec,
    ) -> Result<Self, WalError> {
        let dir = dir.as_ref().to_path_buf();
        let naming = SegmentNaming::new(timeline, segment_size)?;
        let segment = naming.segment_number(start);
        let offset = start.offset_in_segment(segment_size);
        let file = match open_segment(&naming, &dir, segment)? {
            Some(mut file) => {
                file.seek(SeekFrom::Start(offset))?;
                Some(file)
            }
            None => {
                return Err(WalError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("WAL segment {} not found", naming.file_name(segment)),
                )));
            }
        };
        Ok(Self {
            dir,
            naming,
            segment,
            file,
            offset,
            position: start,
            codec,
        })
    }

    /// The configured record codec.
    pub fn codec(&self) -> &'static dyn WalCodec {
        self.codec
    }

    /// The LSN of the next record to be read.
    pub fn position(&self) -> Lsn {
        self.position
    }

    /// The configured segment size.
    pub fn segment_size(&self) -> u64 {
        self.naming.segment_size()
    }

    /// Reads the next record, or `None` at the end of the log or a torn tail.
    pub fn next_record(&mut self) -> Result<Option<WalRecord>, WalError> {
        let start = self.position;
        let mut header = [0u8; HEADER_SIZE];
        let read = self.read_bytes(&mut header)?;
        if read < HEADER_SIZE {
            return Ok(None);
        }
        if header.iter().all(|&byte| byte == 0) {
            return Ok(None);
        }
        let total = WalRecord::peek_len(&header)?;
        let mut buf = vec![0u8; total];
        buf[..HEADER_SIZE].copy_from_slice(&header);
        let read = self.read_bytes(&mut buf[HEADER_SIZE..])?;
        if read < total - HEADER_SIZE {
            return Ok(None);
        }
        let record = WalRecord::decode_with(&buf, start, self.codec)?;
        self.position = start + total as u64;
        Ok(Some(record))
    }

    /// Returns an iterator over the remaining records.
    ///
    /// The iterator stops after the first error.
    pub fn records(&mut self) -> Records<'_> {
        Records {
            reader: self,
            done: false,
        }
    }

    fn read_bytes(&mut self, out: &mut [u8]) -> Result<usize, WalError> {
        let mut filled = 0;
        while filled < out.len() {
            if self.offset >= self.naming.segment_size() {
                self.segment += 1;
                self.offset = 0;
                self.file = open_segment(&self.naming, &self.dir, self.segment)?;
            }
            let Some(file) = self.file.as_mut() else {
                break;
            };
            let space = self.naming.segment_size() - self.offset;
            let want = usize::try_from(space)
                .unwrap_or(usize::MAX)
                .min(out.len() - filled);
            let read = file.read(&mut out[filled..filled + want])?;
            if read == 0 {
                break;
            }
            filled += read;
            self.offset += read as u64;
        }
        Ok(filled)
    }
}

fn open_segment(
    naming: &SegmentNaming,
    dir: &Path,
    segment: u64,
) -> Result<Option<File>, WalError> {
    for path in [naming.path(dir, segment), naming.sealed_path(dir, segment)] {
        match File::open(path) {
            Ok(file) => return Ok(Some(file)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(WalError::Io(err)),
        }
    }
    Ok(None)
}

/// Iterator over WAL records produced by [`WalReader::records`].
pub struct Records<'a> {
    reader: &'a mut WalReader,
    done: bool,
}

impl Iterator for Records<'_> {
    type Item = Result<WalRecord, WalError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.reader.next_record() {
            Ok(Some(record)) => Some(Ok(record)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(err) => {
                self.done = true;
                Some(Err(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use super::WalReader;
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::segment::SegmentNaming;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::writer::{WalConfig, WalWriter};

    fn naming(segment_size: u64) -> SegmentNaming {
        SegmentNaming::new(TimelineId::FIRST, segment_size).unwrap()
    }

    fn open_reader(dir: &TempDir, segment_size: u64, start: Lsn) -> WalReader {
        WalReader::open(dir.path(), TimelineId::FIRST, segment_size, start).unwrap()
    }

    fn collect(reader: &mut WalReader) -> Vec<Vec<u8>> {
        reader
            .records()
            .map(|record| record.unwrap().payload)
            .collect()
    }

    /// Removes every segment after `lsn`'s segment and truncates that segment,
    /// simulating a crash that lost the unflushed tail.
    fn truncate_to(dir: &TempDir, segment_size: u64, lsn: Lsn) {
        let naming = naming(segment_size);
        let segment = naming.segment_number(lsn);
        let offset = lsn.offset_in_segment(segment_size);
        for extra in 1..=16 {
            let _ = std::fs::remove_file(naming.path(dir.path(), segment + extra));
        }
        if let Ok(file) = OpenOptions::new()
            .write(true)
            .open(naming.path(dir.path(), segment))
        {
            file.set_len(offset).unwrap();
        }
    }

    #[test]
    fn reader_returns_records_in_order() {
        let dir = TempDir::new("reader_order");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"alpha").unwrap();
        writer.append(2, 1, 0, b"beta").unwrap();
        writer.append(3, 1, 0, b"gamma").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader = open_reader(&dir, 1024, Lsn::ZERO);
        assert_eq!(
            collect(&mut reader),
            [b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]
        );
        assert_eq!(reader.next_record().unwrap(), None);
    }

    #[test]
    fn reader_starts_at_a_given_lsn() {
        let dir = TempDir::new("reader_start");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"first").unwrap();
        let second_lsn = writer.append(2, 1, 0, b"second").unwrap();
        writer.append(3, 1, 0, b"third").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader = open_reader(&dir, 1024, second_lsn);
        assert_eq!(reader.position(), second_lsn);
        assert_eq!(
            collect(&mut reader),
            [b"second".to_vec(), b"third".to_vec()]
        );
    }

    #[test]
    fn reader_crosses_segment_boundaries() {
        let dir = TempDir::new("reader_cross");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(32)).unwrap();
        let payload = vec![0x5A; 100];
        writer.append(1, 1, 0, &payload).unwrap();
        writer.append(2, 1, 0, b"tail").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader = open_reader(&dir, 32, Lsn::ZERO);
        assert_eq!(collect(&mut reader), [payload, b"tail".to_vec()]);
    }

    #[test]
    fn reader_stops_at_eof() {
        let dir = TempDir::new("reader_eof");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"only").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader = open_reader(&dir, 1024, Lsn::ZERO);
        assert!(reader.next_record().unwrap().is_some());
        assert_eq!(reader.next_record().unwrap(), None);
        assert_eq!(reader.next_record().unwrap(), None);
    }

    #[test]
    fn reader_stops_at_torn_tail() {
        let dir = TempDir::new("reader_torn");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"durable").unwrap();
        let durable_end = writer.write_lsn();
        writer.flush().unwrap();
        writer
            .append(2, 1, 0, b"torn tail that was never flushed")
            .unwrap();
        drop(writer);

        // Keep a partial header of the torn record.
        truncate_to(&dir, 1024, durable_end + 5);
        let mut reader = open_reader(&dir, 1024, Lsn::ZERO);
        assert_eq!(collect(&mut reader), [b"durable".to_vec()]);

        // Keep the full header but only part of the payload.
        truncate_to(&dir, 1024, durable_end + 10);
        let mut reader = open_reader(&dir, 1024, Lsn::ZERO);
        assert_eq!(collect(&mut reader), [b"durable".to_vec()]);
    }

    #[test]
    fn crash_simulation_recovers_to_last_flushed_lsn() {
        let dir = TempDir::new("reader_crash");
        let segment_size = 64;
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(segment_size)).unwrap();
        writer.append(1, 1, 0, &[1u8; 100]).unwrap();
        writer.append(2, 1, 0, &[2u8; 100]).unwrap();
        let flushed = writer.write_lsn();
        writer.flush_upto(flushed).unwrap();
        writer.append(3, 1, 0, &[3u8; 100]).unwrap();
        writer.append(4, 1, 0, &[4u8; 100]).unwrap();
        assert!(writer.write_lsn() > flushed);
        drop(writer);

        truncate_to(&dir, segment_size, flushed);

        let mut reader = open_reader(&dir, segment_size, Lsn::ZERO);
        let records: Vec<_> = reader.records().map(|record| record.unwrap()).collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].payload, vec![1u8; 100]);
        assert_eq!(records[1].payload, vec![2u8; 100]);
        let end = records[1].lsn + records[1].total_len() as u64;
        assert_eq!(end, flushed);
    }

    #[test]
    fn reader_rejects_a_bad_checksum() {
        let dir = TempDir::new("reader_corrupt");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"payload").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let path = naming(1024).path(dir.path(), 0);
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();

        let mut reader = open_reader(&dir, 1024, Lsn::ZERO);
        let err = reader.next_record().unwrap_err();
        assert!(matches!(err, WalError::Corrupt(_)), "{err}");
    }

    #[test]
    fn reader_decompresses_records_transparently() {
        use crate::compression::RleCodec;

        static RLE: RleCodec = RleCodec;
        let dir = TempDir::new("reader_compressed");
        let mut writer =
            WalWriter::create(dir.path(), WalConfig::new(1024).with_codec(&RLE)).unwrap();
        let payload = vec![0x5Au8; 300];
        writer.append(1, 1, 0, &payload).unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader =
            WalReader::open_with_codec(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO, &RLE)
                .unwrap();
        let record = reader.next_record().unwrap().unwrap();
        assert_eq!(record.payload, payload);
        assert_eq!(reader.next_record().unwrap(), None);
    }

    #[test]
    fn reader_with_the_wrong_codec_fails_closed() {
        use crate::compression::RleCodec;

        static RLE: RleCodec = RleCodec;
        let dir = TempDir::new("reader_wrong_codec");
        let mut writer =
            WalWriter::create(dir.path(), WalConfig::new(1024).with_codec(&RLE)).unwrap();
        writer.append(1, 1, 0, &[7u8; 200]).unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader = open_reader(&dir, 1024, Lsn::ZERO);
        let err = reader.next_record().unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        assert!(err.to_string().contains("NoCompression"), "{err}");
    }

    #[test]
    fn reader_decompresses_lz4_records() {
        use crate::compression::Lz4Codec;

        static LZ4: Lz4Codec = Lz4Codec;
        let dir = TempDir::new("reader_lz4");
        let mut writer =
            WalWriter::create(dir.path(), WalConfig::new(1024).with_codec(&LZ4)).unwrap();
        let payload = b"abcdefgh".repeat(100);
        writer.append(1, 1, 0, &payload).unwrap();
        writer.flush().unwrap();
        drop(writer);

        let mut reader =
            WalReader::open_with_codec(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO, &LZ4)
                .unwrap();
        assert_eq!(reader.next_record().unwrap().unwrap().payload, payload);
    }
}
