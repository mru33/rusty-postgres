//! A small `pg_waldump`-style record dumper.
//!
//! Records between two LSNs are formatted one per line:
//!
//! ```text
//! <lsn> rmid=<rmid> info=<info> xid=<xid> len=<total length> payload=<hex>
//! ```
//!
//! The range is `[start, end)`: a record is printed when its starting LSN is
//! at least `start` and less than `end`.  Payload hex is lowercase.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use crate::commit_ts::{CommitTimestampRecord, XACT_COMMIT};
use crate::error::WalError;
use crate::fpi::{FPI_IMAGE, FPI_RMID, FullPageImage};
use crate::lsn::Lsn;
use crate::reader::WalReader;
use crate::record::WalRecord;
use crate::redo::PAGE_IMAGE_RMID;
use crate::timeline::TimelineId;
use crate::two_phase::{TwoPhaseRecord, XACT_RMID};
use crate::wal_records::{HEAP_RMID, HeapRecord, LOGICAL_RMID, LogicalRecord, heap_op_name};

/// Human-readable name for a resource manager id.
pub fn rmid_name(rmid: u8) -> &'static str {
    match rmid {
        PAGE_IMAGE_RMID => "PAGE",
        HEAP_RMID => "HEAP",
        XACT_RMID => "XACT",
        FPI_RMID => "FPI",
        LOGICAL_RMID => "LOGICAL",
        _ => "UNKNOWN",
    }
}

/// Formats one record with its resource-manager name and decoded payload.
pub fn format_record_decoded(record: &WalRecord) -> String {
    let mut line = format_record(record);
    let _ = write!(line, " rm={}", rmid_name(record.rmid));
    match record.rmid {
        HEAP_RMID => match HeapRecord::from_record(record) {
            Ok(heap) => {
                let _ = write!(
                    line,
                    " heap_op={} rel={} block={} tuple_len={} tuple={}",
                    heap_op_name(record.info),
                    heap.rel,
                    heap.block,
                    heap.tuple.len(),
                    hex(&heap.tuple)
                );
            }
            Err(_) => line.push_str(" heap=<corrupt>"),
        },
        FPI_RMID if record.info == FPI_IMAGE => match FullPageImage::decode(&record.payload) {
            Ok(image) => {
                let _ = write!(
                    line,
                    " fpi_block={} chunks={} encoded_len={}",
                    image.block(),
                    image.chunk_count(),
                    image.encoded_len()
                );
            }
            Err(_) => line.push_str(" fpi=<corrupt>"),
        },
        XACT_RMID if record.info == XACT_COMMIT => {
            match CommitTimestampRecord::from_record(record) {
                Ok(commit) => {
                    let _ = write!(line, " xact=commit timestamp={}", commit.timestamp);
                }
                Err(_) => line.push_str(" xact=commit <corrupt>"),
            }
        }
        XACT_RMID => match TwoPhaseRecord::from_record(record) {
            Ok(xact) => {
                let _ = write!(
                    line,
                    " xact={:?} gid={:?} subxids={:?}",
                    xact.kind, xact.gid, xact.subxids
                );
            }
            Err(_) => line.push_str(" xact=<corrupt>"),
        },
        LOGICAL_RMID => match LogicalRecord::from_record(record) {
            Ok(logical) => {
                let _ = write!(line, " logical={:?}", logical.message);
            }
            Err(_) => line.push_str(" logical=<corrupt>"),
        },
        _ => {}
    }
    line
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Formats one record as a dump line (without a trailing newline).
pub fn format_record(record: &WalRecord) -> String {
    let mut payload = String::with_capacity(record.payload.len() * 2);
    for byte in &record.payload {
        let _ = write!(payload, "{byte:02x}");
    }
    format!(
        "{} rmid={} info={} xid={} len={} payload={}",
        record.lsn,
        record.rmid,
        record.info,
        record.xid,
        record.total_len(),
        payload
    )
}

/// Collects records in `[start, end)`.
pub fn waldump_records(
    dir: impl AsRef<Path>,
    timeline: TimelineId,
    segment_size: u64,
    start: Lsn,
    end: Lsn,
) -> Result<Vec<WalRecord>, WalError> {
    let mut reader = WalReader::open(dir, timeline, segment_size, start)?;
    let mut records = Vec::new();
    while let Some(record) = reader.next_record()? {
        if record.lsn >= end {
            break;
        }
        records.push(record);
    }
    Ok(records)
}

/// Renders records in `[start, end)` as dump lines.
pub fn waldump(
    dir: impl AsRef<Path>,
    timeline: TimelineId,
    segment_size: u64,
    start: Lsn,
    end: Lsn,
) -> Result<String, WalError> {
    let records = waldump_records(dir, timeline, segment_size, start, end)?;
    let mut out = String::new();
    for record in records {
        out.push_str(&format_record(&record));
        out.push('\n');
    }
    Ok(out)
}

/// Renders records in `[start, end)` with decoded resource-manager details.
pub fn waldump_decoded(
    dir: impl AsRef<Path>,
    timeline: TimelineId,
    segment_size: u64,
    start: Lsn,
    end: Lsn,
) -> Result<String, WalError> {
    let records = waldump_records(dir, timeline, segment_size, start, end)?;
    let mut out = String::new();
    for record in records {
        out.push_str(&format_record_decoded(&record));
        out.push('\n');
    }
    Ok(out)
}

/// Writes dump lines in `[start, end)` to `writer`.
pub fn waldump_to<W: Write>(
    writer: &mut W,
    dir: impl AsRef<Path>,
    timeline: TimelineId,
    segment_size: u64,
    start: Lsn,
    end: Lsn,
) -> Result<(), WalError> {
    let text = waldump(dir, timeline, segment_size, start, end)?;
    writer.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusty_storage::Page;

    use super::{format_record, format_record_decoded, rmid_name, waldump, waldump_decoded};
    use crate::commit_ts::{CommitTimestampRecord, XACT_COMMIT};
    use crate::fpi::{FPI_IMAGE, FPI_RMID, FullPageImage};
    use crate::lsn::Lsn;
    use crate::record::WalRecord;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::two_phase::{TwoPhaseKind, TwoPhaseRecord, XACT_RMID};
    use crate::wal_records::{HEAP_INSERT, HeapRecord, LogicalRecord};
    use crate::writer::{WalConfig, WalWriter};

    #[test]
    fn format_record_is_stable() {
        let record = WalRecord::new(Lsn::new(0x10), 7, 3, 9, vec![0x00, 0xAB, 0xFF])
            .with_lsn(Lsn::new(0x20));
        assert_eq!(
            format_record(&record),
            "0/20 rmid=3 info=9 xid=7 len=25 payload=00abff"
        );
    }

    #[test]
    fn waldump_output_matches_golden_text_and_range() {
        let dir = TempDir::new("waldump");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        writer.append(10, 1, 2, b"abc").unwrap();
        let second = writer.append(11, 5, 7, b"beta").unwrap();
        writer.append(12, 5, 8, b"gamma").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let all = waldump(
            dir.path(),
            TimelineId::FIRST,
            1024,
            Lsn::ZERO,
            Lsn::new(u64::MAX),
        )
        .unwrap();
        assert_eq!(
            all,
            "0/0 rmid=1 info=2 xid=10 len=25 payload=616263\n\
             0/19 rmid=5 info=7 xid=11 len=26 payload=62657461\n\
             0/33 rmid=5 info=8 xid=12 len=27 payload=67616d6d61\n"
        );

        let first_only = waldump(dir.path(), TimelineId::FIRST, 1024, Lsn::ZERO, second).unwrap();
        assert_eq!(first_only.lines().count(), 1);
        assert!(first_only.starts_with("0/0 "));
        let from_second = waldump(
            dir.path(),
            TimelineId::FIRST,
            1024,
            second,
            Lsn::new(u64::MAX),
        )
        .unwrap();
        assert_eq!(from_second.lines().count(), 2);
        assert!(from_second.starts_with("0/19 "));
    }

    #[test]
    fn resource_manager_names_are_stable() {
        assert_eq!(rmid_name(1), "PAGE");
        assert_eq!(rmid_name(2), "HEAP");
        assert_eq!(rmid_name(3), "XACT");
        assert_eq!(rmid_name(4), "FPI");
        assert_eq!(rmid_name(5), "LOGICAL");
        assert_eq!(rmid_name(200), "UNKNOWN");
    }

    #[test]
    fn decoded_heap_and_logical_records_match_golden_lines() {
        let heap = HeapRecord {
            rel: 7,
            block: 42,
            tuple: vec![0xAB, 0xCD],
        }
        .to_record(Lsn::ZERO, 5, HEAP_INSERT)
        .with_lsn(Lsn::new(0x10));
        assert_eq!(
            format_record_decoded(&heap),
            "0/10 rmid=2 info=1 xid=5 len=32 payload=070000002a000000abcd \
             rm=HEAP heap_op=insert rel=7 block=42 tuple_len=2 tuple=abcd"
        );

        let logical = LogicalRecord {
            message: "hi".to_string(),
        }
        .to_record(Lsn::ZERO, 9)
        .unwrap()
        .with_lsn(Lsn::new(0x40));
        assert_eq!(
            format_record_decoded(&logical),
            "0/40 rmid=5 info=1 xid=9 len=26 payload=02006869 rm=LOGICAL logical=\"hi\""
        );
    }

    #[test]
    fn decoded_two_phase_and_commit_timestamp_records() {
        let prepare = TwoPhaseRecord::new(TwoPhaseKind::Prepare, "g", [7])
            .to_record(Lsn::ZERO, 42)
            .unwrap()
            .with_lsn(Lsn::new(0x30));
        assert_eq!(
            format_record_decoded(&prepare),
            "0/30 rmid=3 info=16 xid=42 len=32 payload=10010067010007000000 \
             rm=XACT xact=Prepare gid=\"g\" subxids={7}"
        );

        let commit = CommitTimestampRecord::new(1234)
            .to_record(Lsn::ZERO, 8)
            .with_lsn(Lsn::new(0x50));
        assert_eq!(
            format_record_decoded(&commit),
            "0/50 rmid=3 info=64 xid=8 len=30 payload=d204000000000000 \
             rm=XACT xact=commit timestamp=1234"
        );
    }

    #[test]
    fn decoded_fpi_record_reports_block_and_chunks() {
        let mut page = Page::new();
        page.init();
        page.insert_item(b"decoded fpi").unwrap();
        page.set_lsn(7);
        page.update_checksum();
        let image = FullPageImage::capture(3, &page);
        let record = WalRecord::new(Lsn::ZERO, 0, FPI_RMID, FPI_IMAGE, image.encode())
            .with_lsn(Lsn::new(0x60));
        let line = format_record_decoded(&record);
        assert!(line.contains("rm=FPI"), "{line}");
        assert!(line.contains("fpi_block=3"), "{line}");
        assert!(
            line.contains(&format!("chunks={}", image.chunk_count())),
            "{line}"
        );
        assert!(
            line.contains(&format!("encoded_len={}", image.encoded_len())),
            "{line}"
        );
    }

    #[test]
    fn decoded_waldump_reads_commit_timestamp_from_wal() {
        let dir = TempDir::new("waldump_decoded");
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(1024)).unwrap();
        let timestamp = CommitTimestampRecord::new(1234);
        writer
            .append(8, XACT_RMID, XACT_COMMIT, &timestamp.encode())
            .unwrap();
        writer.flush().unwrap();
        drop(writer);
        let text = waldump_decoded(
            dir.path(),
            TimelineId::FIRST,
            1024,
            Lsn::ZERO,
            Lsn::new(u64::MAX),
        )
        .unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("rm=XACT"), "{text}");
        assert!(text.contains("xact=commit timestamp=1234"), "{text}");
    }
}
