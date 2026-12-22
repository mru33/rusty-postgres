//! Timeline identifiers and timeline history files.
//!
//! A timeline is a branch of WAL history.  Timeline 1 is the original
//! timeline; after point-in-time recovery a new timeline is created and a
//! `<timeline>.history` file records where it forked from its parent.  History
//! file names use the same eight-hex-digit timeline prefix as WAL segments,
//! while the lines inside a history file use PostgreSQL's format:
//!
//! ```text
//! <parent timeline>\t<switchpoint LSN>\t<reason>
//! ```

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::WalError;
use crate::lsn::Lsn;

/// A PostgreSQL timeline identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimelineId(u32);

impl TimelineId {
    /// The invalid timeline (zero).
    pub const INVALID: Self = Self(0);

    /// The first timeline, created with a new cluster.
    pub const FIRST: Self = Self(1);

    /// Creates a timeline id from its numeric value.
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    /// Returns the numeric value.
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for TimelineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08X}", self.0)
    }
}

impl From<u32> for TimelineId {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

/// One line of a timeline history file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    /// The timeline that was left behind.
    pub timeline: TimelineId,
    /// The LSN at which the switch happened in that timeline.
    pub switchpoint: Lsn,
    /// Free-form reason (may be empty).
    pub reason: String,
}

impl HistoryEntry {
    /// Parses one history line (`timeline<TAB>lsn<TAB>reason`).
    ///
    /// Returns `None` for malformed lines.
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim_end_matches(['\r', '\n']);
        let mut parts = line.splitn(3, '\t');
        let timeline = parts.next()?.parse::<u32>().ok()?;
        let switchpoint = parse_lsn(parts.next()?)?;
        let reason = parts.next().unwrap_or("").to_string();
        Some(Self {
            timeline: TimelineId::new(timeline),
            switchpoint,
            reason,
        })
    }

    /// Formats the entry as a history line without a trailing newline.
    pub fn to_line(&self) -> String {
        format!(
            "{}\t{}\t{}",
            self.timeline.as_u32(),
            self.switchpoint,
            self.reason
        )
    }
}

fn parse_lsn(text: &str) -> Option<Lsn> {
    let (high, low) = text.split_once('/')?;
    let high = u64::from_str_radix(high, 16).ok()?;
    let low = u64::from_str_radix(low, 16).ok()?;
    if high > u64::from(u32::MAX) || low > u64::from(u32::MAX) {
        return None;
    }
    Some(Lsn::new((high << 32) | low))
}

/// A `<timeline>.history` file in the WAL directory.
#[derive(Clone, Debug)]
pub struct TimelineHistory {
    path: PathBuf,
}

impl TimelineHistory {
    /// Creates a handle for `timeline`'s history file in `dir`.
    pub fn new(dir: impl AsRef<Path>, timeline: TimelineId) -> Self {
        Self {
            path: dir
                .as_ref()
                .join(format!("{:08X}.history", timeline.as_u32())),
        }
    }

    /// The history file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `entries` atomically (temp file followed by a rename).
    pub fn write(&self, entries: &[HistoryEntry]) -> Result<(), WalError> {
        let mut contents = String::new();
        for entry in entries {
            contents.push_str(&entry.to_line());
            contents.push('\n');
        }
        let tmp = self.path.with_extension("history.tmp");
        fs::write(&tmp, contents.as_bytes())?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Writes a one-line stub recording a fork from `parent`.
    pub fn write_stub(&self, parent: TimelineId, switchpoint: Lsn) -> Result<(), WalError> {
        self.write(&[HistoryEntry {
            timeline: parent,
            switchpoint,
            reason: "timeline stub".to_string(),
        }])
    }

    /// Reads the history file.
    ///
    /// A missing file is treated as an empty history (timeline 1 has none).
    /// Malformed lines are skipped.
    pub fn read(&self) -> Result<Vec<HistoryEntry>, WalError> {
        let contents = match fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(WalError::Io(err)),
        };
        Ok(contents.lines().filter_map(HistoryEntry::parse).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{HistoryEntry, TimelineHistory, TimelineId};
    use crate::lsn::Lsn;
    use crate::test_support::TempDir;

    #[test]
    fn timeline_display_is_eight_hex_digits() {
        assert_eq!(TimelineId::FIRST.to_string(), "00000001");
        assert_eq!(TimelineId::new(0x1A).to_string(), "0000001A");
        assert_eq!(TimelineId::INVALID.to_string(), "00000000");
    }

    #[test]
    fn history_entry_line_roundtrip() {
        let entry = HistoryEntry {
            timeline: TimelineId::new(3),
            switchpoint: Lsn::new(0x1_2345_6789),
            reason: "promoted standby".to_string(),
        };
        let line = entry.to_line();
        assert_eq!(line, "3\t1/23456789\tpromoted standby");
        assert_eq!(HistoryEntry::parse(&line), Some(entry));
    }

    #[test]
    fn malformed_history_lines_are_rejected() {
        assert_eq!(HistoryEntry::parse(""), None);
        assert_eq!(HistoryEntry::parse("not-a-timeline\t0/0\treason"), None);
        assert_eq!(HistoryEntry::parse("1\tnot-an-lsn\treason"), None);
        assert_eq!(HistoryEntry::parse("1\t100000000/0\toverflow"), None);
        assert_eq!(HistoryEntry::parse("1\t0/100000000\toverflow"), None);
    }

    #[test]
    fn history_stub_write_and_read() {
        let dir = TempDir::new("timeline");
        let history = TimelineHistory::new(dir.path(), TimelineId::new(2));
        assert_eq!(
            history.path().file_name().unwrap().to_str().unwrap(),
            "00000002.history"
        );
        assert!(history.read().unwrap().is_empty());
        history
            .write_stub(TimelineId::FIRST, Lsn::new(0x10))
            .unwrap();
        let entries = history.read().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].timeline, TimelineId::FIRST);
        assert_eq!(entries[0].switchpoint, Lsn::new(0x10));
        assert_eq!(entries[0].reason, "timeline stub");
    }
}
