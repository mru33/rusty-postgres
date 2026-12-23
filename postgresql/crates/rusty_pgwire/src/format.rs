//! Parameter and result format codes, and per-column format lists.

use crate::PgWireError;

/// Wire format of a parameter value or result column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FormatCode {
    /// Textual representation (`0`).
    #[default]
    Text,
    /// Binary representation (`1`).
    Binary,
}

impl FormatCode {
    /// Converts the protocol's `i16` code into a [`FormatCode`].
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for any code other than `0` or `1`.
    pub fn from_i16(code: i16) -> Result<Self, PgWireError> {
        match code {
            0 => Ok(Self::Text),
            1 => Ok(Self::Binary),
            _ => Err(PgWireError::Protocol(
                "invalid parameter or result format code",
            )),
        }
    }

    /// Returns the protocol's `i16` code.
    pub fn as_i16(self) -> i16 {
        match self {
            Self::Text => 0,
            Self::Binary => 1,
        }
    }

    /// Returns `true` for [`FormatCode::Binary`].
    pub fn is_binary(self) -> bool {
        matches!(self, Self::Binary)
    }
}

/// A list of per-column [`FormatCode`]s.
///
/// The list follows PostgreSQL's rules: an empty list means every column is
/// text, a single entry applies to every column, and otherwise entry `i`
/// applies to column `i` (with text as the fallback when the list is shorter
/// than the row).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnFormats {
    codes: Vec<FormatCode>,
}

impl ColumnFormats {
    /// Creates a format list from explicit codes.
    pub fn new(codes: impl Into<Vec<FormatCode>>) -> Self {
        Self {
            codes: codes.into(),
        }
    }

    /// Creates an empty list, meaning every column is text.
    pub fn all_text() -> Self {
        Self::default()
    }

    /// Creates a list with `count` copies of `code`.
    pub fn uniform(code: FormatCode, count: usize) -> Self {
        Self {
            codes: vec![code; count],
        }
    }

    /// Resolves the format for `column` using PostgreSQL's list rules.
    pub fn get(&self, column: usize) -> FormatCode {
        match self.codes.as_slice() {
            [] => FormatCode::Text,
            [single] => *single,
            codes => codes.get(column).copied().unwrap_or(FormatCode::Text),
        }
    }

    /// Returns the number of explicit entries.
    pub fn len(&self) -> usize {
        self.codes.len()
    }

    /// Returns `true` when there are no explicit entries.
    pub fn is_empty(&self) -> bool {
        self.codes.is_empty()
    }

    /// Returns the explicit entries as protocol `i16` codes.
    pub fn as_i16(&self) -> Vec<i16> {
        self.codes.iter().map(|code| code.as_i16()).collect()
    }

    /// Returns the explicit entries.
    pub fn as_slice(&self) -> &[FormatCode] {
        &self.codes
    }
}

impl From<Vec<FormatCode>> for ColumnFormats {
    fn from(codes: Vec<FormatCode>) -> Self {
        Self::new(codes)
    }
}

impl From<&[FormatCode]> for ColumnFormats {
    fn from(codes: &[FormatCode]) -> Self {
        Self::new(codes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_code_roundtrip() {
        assert_eq!(FormatCode::from_i16(0).unwrap(), FormatCode::Text);
        assert_eq!(FormatCode::from_i16(1).unwrap(), FormatCode::Binary);
        assert_eq!(FormatCode::Text.as_i16(), 0);
        assert_eq!(FormatCode::Binary.as_i16(), 1);
        assert!(FormatCode::Binary.is_binary());
        assert!(matches!(
            FormatCode::from_i16(2),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn column_format_resolution_rules() {
        let empty = ColumnFormats::all_text();
        assert_eq!(empty.get(0), FormatCode::Text);
        assert_eq!(empty.get(99), FormatCode::Text);

        let uniform = ColumnFormats::uniform(FormatCode::Binary, 1);
        assert_eq!(uniform.len(), 1);
        assert_eq!(uniform.get(0), FormatCode::Binary);
        assert_eq!(uniform.get(42), FormatCode::Binary);

        let per_column =
            ColumnFormats::new(vec![FormatCode::Text, FormatCode::Binary, FormatCode::Text]);
        assert_eq!(per_column.get(0), FormatCode::Text);
        assert_eq!(per_column.get(1), FormatCode::Binary);
        assert_eq!(per_column.get(2), FormatCode::Text);
        assert_eq!(per_column.get(3), FormatCode::Text);
        assert_eq!(per_column.as_i16(), vec![0, 1, 0]);
        assert!(!per_column.is_empty());
    }
}
