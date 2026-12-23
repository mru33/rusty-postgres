//! `pg_restore --list` / `--use-list` format.
//!
//! Lines starting with `;` are comments. A selection line is
//! `id; oid oid TYPE name owner`; only the id is needed for filtering, but the
//! remaining description is kept for roundtripping and diagnostics.

use std::collections::BTreeSet;
use std::fmt;

/// One line of a restore list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListEntry {
    /// TOC id, one-based in archive record order.
    pub id: u32,
    /// First object OID, when the line carries OIDs.
    pub oid1: Option<u32>,
    /// Second object OID, when the line carries OIDs.
    pub oid2: Option<u32>,
    /// Everything after the OIDs: type, name and owner.
    pub description: String,
}

/// A list parsing or validation error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListError {
    /// A non-comment line has no `id;` prefix.
    MissingSeparator {
        /// One-based line number.
        line: usize,
    },
    /// The id is not a number.
    BadId {
        /// One-based line number.
        line: usize,
        /// Offending text.
        value: String,
    },
    /// A selected id does not exist in the archive.
    UnknownId(u32),
}

impl fmt::Display for ListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSeparator { line } => {
                write!(f, "restore list line {line} has no 'id;' prefix")
            }
            Self::BadId { line, value } => {
                write!(f, "restore list line {line} has an invalid id {value:?}")
            }
            Self::UnknownId(id) => write!(f, "restore list selects unknown TOC id {id}"),
        }
    }
}

impl std::error::Error for ListError {}

/// Parses a restore list.
///
/// # Errors
///
/// Returns a [`ListError`] for a malformed selection line.
pub fn parse_list(input: &str) -> Result<Vec<ListEntry>, ListError> {
    let mut entries = Vec::new();
    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        let number = index + 1;
        let (id, rest) = line
            .split_once(';')
            .ok_or(ListError::MissingSeparator { line: number })?;
        let id: u32 = id.trim().parse().map_err(|_| ListError::BadId {
            line: number,
            value: id.trim().to_owned(),
        })?;
        let mut tokens = rest.split_whitespace();
        let oid1 = tokens.next().and_then(|token| token.parse::<u32>().ok());
        let oid2 = tokens.next().and_then(|token| token.parse::<u32>().ok());
        let description = rest
            .trim()
            .strip_prefix(&format!(
                "{} {}",
                oid1.map(|oid| oid.to_string()).unwrap_or_default(),
                oid2.map(|oid| oid.to_string()).unwrap_or_default()
            ))
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .unwrap_or_else(|| rest.trim())
            .to_owned();
        entries.push(ListEntry {
            id,
            oid1,
            oid2,
            description,
        });
    }
    Ok(entries)
}

/// The ids selected by a parsed list.
pub fn selected_ids(entries: &[ListEntry]) -> BTreeSet<u32> {
    entries.iter().map(|entry| entry.id).collect()
}

/// Checks that every id exists in an archive with `record_count` records.
///
/// # Errors
///
/// Returns [`ListError::UnknownId`] for the first id outside `1..=record_count`.
pub fn validate_ids(ids: &BTreeSet<u32>, record_count: usize) -> Result<(), ListError> {
    for id in ids {
        match usize::try_from(*id) {
            Ok(id) if id > 0 && id <= record_count => {}
            _ => return Err(ListError::UnknownId(*id)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\
;
; Archive: Rusty custom format
; Database: app
;
1; 0 0 SCHEMA public postgres
2; 1259 16384 TABLE users postgres
3; 0 0 DATA users - 
;

; Section: post-data
4; 0 0 INDEX users_id_idx postgres
";

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let entries = parse_list(LIST).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].id, 1);
        assert_eq!(entries[3].id, 4);
    }

    #[test]
    fn oids_and_description_are_parsed() {
        let entries = parse_list(LIST).unwrap();
        assert_eq!(entries[1].oid1, Some(1259));
        assert_eq!(entries[1].oid2, Some(16384));
        assert_eq!(entries[1].description, "TABLE users postgres");
        assert_eq!(entries[0].oid1, Some(0));
        assert_eq!(entries[0].oid2, Some(0));
    }

    #[test]
    fn selected_ids_are_deduplicated() {
        let entries = parse_list("1; 0 0 TABLE a b\n1; 0 0 TABLE a b\n2; 0 0 TABLE c d\n").unwrap();
        assert_eq!(selected_ids(&entries), BTreeSet::from([1, 2]));
    }

    #[test]
    fn malformed_lines_are_rejected() {
        assert_eq!(
            parse_list("no separator\n").unwrap_err(),
            ListError::MissingSeparator { line: 1 }
        );
        assert!(matches!(
            parse_list("x; 0 0 TABLE a b\n").unwrap_err(),
            ListError::BadId { line: 1, .. }
        ));
    }

    #[test]
    fn unknown_ids_are_rejected() {
        let ids = BTreeSet::from([1, 3]);
        assert_eq!(validate_ids(&ids, 2).unwrap_err(), ListError::UnknownId(3));
        assert_eq!(validate_ids(&ids, 3), Ok(()));
        assert_eq!(
            validate_ids(&BTreeSet::from([0]), 3).unwrap_err(),
            ListError::UnknownId(0)
        );
    }
}
