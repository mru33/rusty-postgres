//! Recovery scanning and repair.
//!
//! [`scan_directory`] rebuilds the in-memory record index from the segment
//! files on every open; it never trusts state from before a crash.  It detects
//! gaps in the segment sequence and applies the recovery policy:
//!
//! * a torn tail in the active segment (with no later valid record) is
//!   truncated back to the last valid LSN;
//! * a torn tail in a sealed segment, or corruption with a later valid record,
//!   fails closed with [`WalError::Corrupt`] and requires explicit repair;
//! * stale active segments after the valid end and leftover `.tmp` rotation
//!   files are removed.
//!
//! Every create, rename, unlink and truncate performed here is followed by a
//! directory `fsync`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use crate::compression::{NO_COMPRESSION, WalCodec};
use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::replay::{ScanEnd, TailState, scan_bytes};
use crate::segment::SegmentNaming;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegmentKind {
    Active,
    Sealed,
}

/// The record index rebuilt from disk.
#[derive(Clone, Debug)]
pub struct WalIndex {
    records: Vec<WalRecord>,
    end_lsn: Lsn,
    tail: TailState,
}

impl WalIndex {
    /// Valid records in LSN order.
    pub fn records(&self) -> &[WalRecord] {
        &self.records
    }

    /// End of the valid prefix.
    pub fn end_lsn(&self) -> Lsn {
        self.end_lsn
    }

    /// How the scan ended.
    pub fn tail(&self) -> TailState {
        self.tail
    }

    /// Number of valid records.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no valid record was found.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The LSN of the last valid record, or zero when empty.
    pub fn last_record_lsn(&self) -> Lsn {
        self.records
            .last()
            .map(|record| record.lsn)
            .unwrap_or(Lsn::ZERO)
    }

    /// Finds a record by its starting LSN.
    pub fn find(&self, lsn: Lsn) -> Option<&WalRecord> {
        self.records
            .binary_search_by_key(&lsn, |record| record.lsn)
            .ok()
            .map(|index| &self.records[index])
    }
}

/// Scans (and repairs) the WAL directory, returning the rebuilt index.
pub fn scan_directory(dir: impl AsRef<Path>, naming: &SegmentNaming) -> Result<WalIndex, WalError> {
    scan_directory_with_codec(dir, naming, &NO_COMPRESSION)
}

/// Scans (and repairs) the WAL directory using `codec` to decode records.
pub fn scan_directory_with_codec(
    dir: impl AsRef<Path>,
    naming: &SegmentNaming,
    codec: &dyn WalCodec,
) -> Result<WalIndex, WalError> {
    let dir = dir.as_ref();
    fs::create_dir_all(dir)?;
    crate::format::WalFormat::check(dir)?;
    let (segments, tmp_files) = discover_segments(dir, naming)?;

    // Leftover rotation temporaries are never part of the log.
    for tmp in &tmp_files {
        remove_file_if_exists(tmp)?;
    }
    if !tmp_files.is_empty() {
        fsync_dir(dir)?;
    }

    if segments.is_empty() {
        return Ok(WalIndex {
            records: Vec::new(),
            end_lsn: Lsn::ZERO,
            tail: TailState::Clean,
        });
    }

    let max_segment = *segments.keys().next_back().expect("non-empty");
    for segment in 0..=max_segment {
        if !segments.contains_key(&segment) {
            return Err(WalError::corrupt(format!(
                "gap in WAL: segment {segment} is missing"
            )));
        }
    }

    let mut bytes = Vec::new();
    let segment_size = naming.segment_size();
    let mut short_segment = None;
    for segment in 0..=max_segment {
        let kind = segments[&segment];
        let path = segment_path(dir, naming, segment, kind);
        let data = fs::read(&path)?;
        if data.len() as u64 > segment_size {
            return Err(WalError::corrupt(format!(
                "segment {} is {} bytes, larger than {segment_size}",
                naming.file_name(segment),
                data.len()
            )));
        }
        if segment != max_segment && data.len() as u64 != segment_size {
            short_segment = Some(segment);
            bytes.extend_from_slice(&data);
            break;
        }
        bytes.extend_from_slice(&data);
    }

    let scan = scan_bytes(&bytes, Lsn::ZERO, codec);
    if let Some(short) = short_segment {
        return match scan.end {
            ScanEnd::Clean => {
                // The short segment is a complete prefix and everything after
                // it is stale.
                for stale in short + 1..=max_segment {
                    for path in [naming.path(dir, stale), naming.sealed_path(dir, stale)] {
                        remove_file_if_exists(&path)?;
                    }
                }
                fsync_dir(dir)?;
                Ok(WalIndex {
                    records: scan.records,
                    end_lsn: Lsn::new(scan.valid_end as u64),
                    tail: TailState::Clean,
                })
            }
            _ => Err(WalError::corrupt(format!(
                "segment {} is short before a later segment and its content does not end cleanly",
                naming.file_name(short)
            ))),
        };
    }
    match scan.end {
        ScanEnd::Clean => Ok(WalIndex {
            records: scan.records,
            end_lsn: Lsn::new(scan.valid_end as u64),
            tail: TailState::Clean,
        }),
        ScanEnd::Corrupt { at } => Err(WalError::corrupt(format!(
            "invalid WAL record at LSN {} before a later valid record",
            Lsn::new(at as u64)
        ))),
        ScanEnd::Torn => {
            let valid_end = scan.valid_end;
            let valid_lsn = Lsn::new(valid_end as u64);
            let segment = naming.segment_number(valid_lsn);
            let kind = segments.get(&segment).copied().ok_or_else(|| {
                WalError::corrupt(format!("torn tail points at missing segment {segment}"))
            })?;
            if kind == SegmentKind::Sealed {
                return Err(WalError::corrupt(format!(
                    "torn record in sealed segment {} at LSN {valid_lsn}; explicit repair required",
                    naming.file_name(segment)
                )));
            }
            repair_active_tail(dir, naming, segment, valid_end, max_segment)?;
            Ok(WalIndex {
                records: scan.records,
                end_lsn: valid_lsn,
                tail: TailState::Torn { valid_end },
            })
        }
    }
}

fn discover_segments(
    dir: &Path,
    naming: &SegmentNaming,
) -> Result<(BTreeMap<u64, SegmentKind>, Vec<PathBuf>), WalError> {
    let mut segments = BTreeMap::new();
    let mut tmp_files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(base) = name.strip_suffix(".tmp") {
            if parse_segment(base, naming).is_some() {
                tmp_files.push(path);
            }
            continue;
        }
        if name.ends_with(".ready") {
            continue;
        }
        let (base, kind) = match name.strip_suffix(".sealed") {
            Some(base) => (base, SegmentKind::Sealed),
            None => (name, SegmentKind::Active),
        };
        if let Some(segment) = parse_segment(base, naming) {
            segments
                .entry(segment)
                .and_modify(|existing| {
                    if kind == SegmentKind::Active {
                        *existing = SegmentKind::Active;
                    }
                })
                .or_insert(kind);
        }
    }
    Ok((segments, tmp_files))
}

fn parse_segment(base: &str, naming: &SegmentNaming) -> Option<u64> {
    if base.len() != 24 || !base.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let timeline = u32::from_str_radix(&base[0..8], 16).ok()?;
    if timeline != naming.timeline().as_u32() {
        return None;
    }
    let log = u64::from_str_radix(&base[8..16], 16).ok()?;
    let seg = u64::from_str_radix(&base[16..24], 16).ok()?;
    if seg >= naming.segments_per_log() {
        return None;
    }
    Some(log * naming.segments_per_log() + seg)
}

fn segment_path(dir: &Path, naming: &SegmentNaming, segment: u64, kind: SegmentKind) -> PathBuf {
    match kind {
        SegmentKind::Active => naming.path(dir, segment),
        SegmentKind::Sealed => naming.sealed_path(dir, segment),
    }
}

fn repair_active_tail(
    dir: &Path,
    naming: &SegmentNaming,
    segment: u64,
    valid_end: usize,
    max_segment: u64,
) -> Result<(), WalError> {
    let offset = valid_end as u64 % naming.segment_size();
    let path = naming.path(dir, segment);
    if offset == 0 {
        remove_file_if_exists(&path)?;
    } else {
        match OpenOptions::new().write(true).open(&path) {
            Ok(file) => file.set_len(offset)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(WalError::corrupt(format!(
                    "torn tail points into missing active segment {}",
                    naming.file_name(segment)
                )));
            }
            Err(err) => return Err(WalError::Io(err)),
        }
    }
    for stale in segment + 1..=max_segment {
        for path in [naming.path(dir, stale), naming.sealed_path(dir, stale)] {
            remove_file_if_exists(&path)?;
        }
    }
    fsync_dir(dir)?;
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<(), WalError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(WalError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use super::{scan_directory, scan_directory_with_codec};
    use crate::compression::RleCodec;
    use crate::lsn::Lsn;
    use crate::record::HEADER_SIZE;
    use crate::replay::TailState;
    use crate::segment::SegmentNaming;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::writer::{WalConfig, WalWriter};

    fn naming(segment_size: u64) -> SegmentNaming {
        SegmentNaming::new(TimelineId::FIRST, segment_size).unwrap()
    }

    fn write_records(dir: &TempDir, segment_size: u64, payloads: &[&[u8]], sealing: bool) -> Lsn {
        let mut writer = WalWriter::create(
            dir.path(),
            WalConfig::new(segment_size).with_sealing(sealing),
        )
        .unwrap();
        for payload in payloads {
            writer.append(1, 1, 0, payload).unwrap();
        }
        writer.flush().unwrap();
        writer.write_lsn()
    }

    fn truncate(path: &std::path::Path, len: u64) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(len).unwrap();
    }

    #[test]
    fn scan_rebuilds_index_from_disk() {
        let dir = TempDir::new("recovery_index");
        let end = write_records(&dir, 1024, &[b"one", b"two", b"three"], false);
        let index = scan_directory(dir.path(), &naming(1024)).unwrap();
        assert_eq!(index.len(), 3);
        assert_eq!(index.end_lsn(), end);
        assert_eq!(index.tail(), TailState::Clean);
        assert_eq!(index.records()[0].payload, b"one");
        assert_eq!(index.last_record_lsn(), index.records()[2].lsn);
        assert!(index.find(index.records()[1].lsn).is_some());
        assert!(index.find(Lsn::new(1)).is_none());
    }

    #[test]
    fn scan_truncates_torn_active_tail() {
        let dir = TempDir::new("recovery_torn");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"first").unwrap();
        writer.append(1, 1, 0, b"second").unwrap();
        let durable = writer.write_lsn();
        writer.flush().unwrap();
        writer.append(1, 1, 0, b"unflushed").unwrap();
        drop(writer);

        let path = naming(1024).path(dir.path(), 0);
        truncate(&path, durable.as_u64() + 5);
        let index = scan_directory(dir.path(), &naming(1024)).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index.end_lsn(), durable);
        assert_eq!(
            index.tail(),
            TailState::Torn {
                valid_end: durable.as_u64() as usize
            }
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), durable.as_u64());
    }

    #[test]
    fn scan_fails_closed_on_mid_log_corruption() {
        let dir = TempDir::new("recovery_midcorrupt");
        write_records(&dir, 1024, &[b"first", b"second", b"third"], false);
        let path = naming(1024).path(dir.path(), 0);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[HEADER_SIZE] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        let err = scan_directory(dir.path(), &naming(1024)).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn scan_fails_closed_on_sealed_torn_tail() {
        let dir = TempDir::new("recovery_sealedtorn");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"first").unwrap();
        let durable = writer.write_lsn();
        writer.flush().unwrap();
        writer.append(1, 1, 0, b"unflushed").unwrap();
        drop(writer);

        let naming = naming(1024);
        let active = naming.path(dir.path(), 0);
        truncate(&active, durable.as_u64() + 5);
        std::fs::rename(&active, naming.sealed_path(dir.path(), 0)).unwrap();
        let err = scan_directory(dir.path(), &naming).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn scan_detects_gaps_in_the_segment_sequence() {
        let dir = TempDir::new("recovery_gap");
        write_records(&dir, 32, &[&[7u8; 100], &[8u8; 100]], false);
        let naming = naming(32);
        assert!(naming.path(dir.path(), 1).exists());
        std::fs::remove_file(naming.path(dir.path(), 1)).unwrap();
        let err = scan_directory(dir.path(), &naming).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn scan_removes_a_stale_active_segment() {
        let dir = TempDir::new("recovery_stale");
        let end = write_records(&dir, 32, &[b"small"], false);
        assert!(end.as_u64() < 32);
        let naming = naming(32);
        std::fs::write(naming.path(dir.path(), 1), [0u8; 32]).unwrap();
        let index = scan_directory(dir.path(), &naming).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.end_lsn(), end);
        assert!(!naming.path(dir.path(), 1).exists());
    }

    #[test]
    fn scan_rejects_an_unsupported_format_version() {
        use crate::format::{WAL_FORMAT_VERSION, WalFormat};

        let dir = TempDir::new("recovery_format");
        WalFormat::new(WAL_FORMAT_VERSION + 1)
            .write(dir.path())
            .unwrap();
        let err = scan_directory(dir.path(), &naming(1024)).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        assert!(err.to_string().contains("unsupported WAL format"));
    }

    #[test]
    fn scan_removes_rotation_temporaries() {
        let dir = TempDir::new("recovery_tmp");
        let naming = naming(1024);
        let tmp = naming.tmp_path(dir.path(), 0);
        std::fs::write(&tmp, b"partial").unwrap();
        let index = scan_directory(dir.path(), &naming).unwrap();
        assert!(index.is_empty());
        assert!(!tmp.exists());
    }

    #[test]
    fn scan_reads_sealed_segments_after_rotation() {
        let dir = TempDir::new("recovery_sealed");
        let end = write_records(&dir, 64, &[&[3u8; 100], &[4u8; 100]], true);
        let naming = naming(64);
        assert!(naming.sealed_path(dir.path(), 0).exists());
        let index = scan_directory(dir.path(), &naming).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index.end_lsn(), end);
        assert_eq!(index.tail(), TailState::Clean);
    }

    #[test]
    fn writer_open_repairs_and_continues() {
        let dir = TempDir::new("recovery_open");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(1, 1, 0, b"first").unwrap();
        writer.append(1, 1, 0, b"second").unwrap();
        let durable = writer.write_lsn();
        let second_lsn = writer.prev_lsn();
        writer.flush().unwrap();
        writer.append(1, 1, 0, b"unflushed").unwrap();
        drop(writer);

        let path = naming(1024).path(dir.path(), 0);
        truncate(&path, durable.as_u64() + 5);

        let (mut writer, index) = WalWriter::open(dir.path(), WalConfig::new(1024)).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(writer.write_lsn(), durable);
        assert_eq!(writer.flushed_lsn(), durable);
        assert_eq!(writer.prev_lsn(), second_lsn);
        writer.append(1, 1, 0, b"replacement").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let index = scan_directory(dir.path(), &naming(1024)).unwrap();
        assert_eq!(index.len(), 3);
        assert_eq!(index.records()[2].payload, b"replacement");
        assert_eq!(index.tail(), TailState::Clean);
    }

    #[test]
    fn scan_uses_the_configured_codec_and_fails_closed_on_the_wrong_one() {
        static RLE: RleCodec = RleCodec;
        let dir = TempDir::new("recovery_codec");
        let mut writer =
            WalWriter::create(dir.path(), WalConfig::new(1024).with_codec(&RLE)).unwrap();
        let payload = vec![0x33u8; 256];
        writer.append(1, 1, 0, &payload).unwrap();
        writer.flush().unwrap();
        drop(writer);

        let index = scan_directory_with_codec(dir.path(), &naming(1024), &RLE).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.records()[0].payload, payload);

        let err = scan_directory(dir.path(), &naming(1024)).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        assert!(naming(1024).path(dir.path(), 0).exists());
    }

    #[test]
    fn scan_uses_lz4_codec() {
        use crate::compression::Lz4Codec;

        static LZ4: Lz4Codec = Lz4Codec;
        let dir = TempDir::new("recovery_lz4");
        let mut writer =
            WalWriter::create(dir.path(), WalConfig::new(1024).with_codec(&LZ4)).unwrap();
        let payload = b"lz4 recovery payload ".repeat(40);
        writer.append(1, 1, 0, &payload).unwrap();
        writer.flush().unwrap();
        drop(writer);

        let index = scan_directory_with_codec(dir.path(), &naming(1024), &LZ4).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.records()[0].payload, payload);
    }
}
