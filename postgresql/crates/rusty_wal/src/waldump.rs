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

use crate::error::WalError;
use crate::lsn::Lsn;
use crate::reader::WalReader;
use crate::record::WalRecord;
use crate::timeline::TimelineId;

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
    use super::{format_record, waldump};
    use crate::lsn::Lsn;
    use crate::record::WalRecord;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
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
}
