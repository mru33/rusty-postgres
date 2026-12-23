//! Identifier rules: case folding, quoting, validation and 63-byte truncation.
//!
//! PostgreSQL stores identifiers as `NameData`, a fixed 64-byte buffer holding
//! at most 63 bytes plus a NUL terminator ([`NAMEDATALEN`]). The SQL scanner
//! folds unquoted identifiers to lower case, strips the quotes from quoted
//! ones (doubling an embedded quote), and truncates the result. This module
//! reproduces those rules on UTF-8 strings.

use std::fmt;

use crate::error::CatalogError;

/// `NAMEDATALEN`: the size of PostgreSQL's `NameData` buffer, including the
/// trailing NUL byte.
pub const NAMEDATALEN: usize = 64;

/// Maximum number of bytes stored in a name (`NAMEDATALEN - 1`, i.e. 63).
pub const MAX_IDENTIFIER_BYTES: usize = NAMEDATALEN - 1;

/// A validated SQL identifier.
///
/// Construction applies PostgreSQL's rules: unquoted input is folded to lower
/// case, quoted input keeps its case and turns `""` into `"`, and every result
/// is truncated to [`MAX_IDENTIFIER_BYTES`] without splitting a UTF-8
/// character. Empty identifiers and identifiers containing a NUL byte are
/// rejected with [`CatalogError::InvalidName`].
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ident(String);

impl Ident {
    /// Parses an unquoted identifier: ASCII letters are folded to lower case,
    /// the value is truncated to 63 bytes, and surrounding quotes are *not*
    /// stripped.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] for an empty identifier or one
    /// containing a NUL byte.
    pub fn unquoted(raw: &str) -> Result<Self, CatalogError> {
        validate(raw)?;
        let folded: String = raw.chars().map(|c| c.to_ascii_lowercase()).collect();
        Ok(Self(
            truncate_identifier(&folded, MAX_IDENTIFIER_BYTES).to_owned(),
        ))
    }

    /// Parses the contents of a quoted identifier.
    ///
    /// `raw` must not include the surrounding double quotes. Case is
    /// preserved and each doubled quote (`""`) is collapsed to one (`"`).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] for an empty identifier, one
    /// containing a NUL byte, or one containing an unpaired quote.
    pub fn quoted(raw: &str) -> Result<Self, CatalogError> {
        validate(raw)?;
        let mut result = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(character) = chars.next() {
            if character == '"' {
                match chars.next() {
                    Some('"') => result.push('"'),
                    _ => {
                        return Err(CatalogError::InvalidName(
                            "unpaired quote in quoted identifier".into(),
                        ));
                    }
                }
            } else {
                result.push(character);
            }
        }
        Ok(Self(
            truncate_identifier(&result, MAX_IDENTIFIER_BYTES).to_owned(),
        ))
    }

    /// Parses an identifier as written in SQL, detecting surrounding quotes.
    ///
    /// `foo` is treated as unquoted (folded), `"Foo"` as quoted (case kept).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] for an unterminated quote or any
    /// of the problems described on [`Ident::unquoted`] and
    /// [`Ident::quoted`].
    pub fn parse(raw: &str) -> Result<Self, CatalogError> {
        if let Some(rest) = raw.strip_prefix('"') {
            let Some(inner) = rest.strip_suffix('"') else {
                return Err(CatalogError::InvalidName(
                    "unterminated quoted identifier".into(),
                ));
            };
            Self::quoted(inner)
        } else {
            Self::unquoted(raw)
        }
    }

    /// Validates a name that is already in its stored form.
    ///
    /// No case folding or quote processing is applied, but the result still
    /// rejects empty names and NUL bytes and is truncated to 63 bytes. This is
    /// what catalog insertion uses for names produced by the parser or by
    /// bootstrap code.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] for an empty name or one
    /// containing a NUL byte.
    pub fn stored(raw: &str) -> Result<Self, CatalogError> {
        validate(raw)?;
        Ok(Self(
            truncate_identifier(raw, MAX_IDENTIFIER_BYTES).to_owned(),
        ))
    }

    /// Returns the identifier text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the identifier and returns the owned string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ident({:?})", self.0)
    }
}

impl AsRef<str> for Ident {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<Ident> for String {
    fn from(ident: Ident) -> Self {
        ident.0
    }
}

/// Truncates `name` to at most `max_bytes`, never splitting a UTF-8 character.
///
/// This mirrors PostgreSQL's `truncate_identifier`, which is multibyte-aware:
/// a 63-byte limit can hold only 31 two-byte characters.
pub fn truncate_identifier(name: &str, max_bytes: usize) -> &str {
    if name.len() <= max_bytes {
        return name;
    }
    let mut end = max_bytes;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Quotes an identifier the way PostgreSQL's `quote_ident` does.
///
/// A name is returned unchanged when it is a bare identifier of lower-case
/// letters, digits, underscores and dollar signs (starting with a letter or
/// underscore) and is not a reserved SQL keyword. Anything else is wrapped in
/// double quotes with embedded quotes doubled.
pub fn quote_ident(name: &str) -> String {
    if is_bare_identifier(name) && !is_reserved_keyword(name) {
        return name.to_owned();
    }
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for character in name.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

fn is_bare_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first == '_' || (first.is_alphabetic() && !first.is_uppercase())) {
        return false;
    }
    characters.all(|character| {
        character == '_'
            || character == '$'
            || character.is_ascii_digit()
            || (character.is_alphanumeric() && !character.is_uppercase())
    })
}

/// PostgreSQL's reserved SQL keywords.
fn is_reserved_keyword(name: &str) -> bool {
    matches!(
        name,
        "all"
            | "analyse"
            | "analyze"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "asymmetric"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "column"
            | "constraint"
            | "create"
            | "current_catalog"
            | "current_date"
            | "current_role"
            | "current_time"
            | "current_timestamp"
            | "current_user"
            | "default"
            | "deferrable"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "from"
            | "grant"
            | "group"
            | "having"
            | "in"
            | "initially"
            | "intersect"
            | "into"
            | "lateral"
            | "leading"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "not"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "select"
            | "session_user"
            | "some"
            | "symmetric"
            | "system_user"
            | "table"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "when"
            | "where"
            | "window"
            | "with"
    )
}

/// Rejects empty identifiers and identifiers containing a NUL byte.
fn validate(raw: &str) -> Result<(), CatalogError> {
    if raw.is_empty() {
        return Err(CatalogError::InvalidName(
            "identifier must not be empty".into(),
        ));
    }
    if raw.contains('\0') {
        return Err(CatalogError::InvalidName(
            "identifier must not contain a NUL byte".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Ident, MAX_IDENTIFIER_BYTES, truncate_identifier};
    use crate::CatalogError;

    #[test]
    fn unquoted_folds_ascii_only() {
        assert_eq!(Ident::unquoted("MyTable").unwrap().as_str(), "mytable");
        // Non-ASCII characters are left alone, like PostgreSQL's scanner.
        assert_eq!(Ident::unquoted("Über").unwrap().as_str(), "Über");
    }

    #[test]
    fn quoted_keeps_case_and_unescapes() {
        assert_eq!(Ident::quoted("MyTable").unwrap().as_str(), "MyTable");
        assert_eq!(Ident::quoted("a\"\"b").unwrap().as_str(), "a\"b");
        assert_eq!(Ident::parse("\"a\"\"b\"").unwrap().as_str(), "a\"b");
    }

    #[test]
    fn truncation_stops_at_a_character_boundary() {
        let name = "é".repeat(40); // 80 bytes, 2 bytes per character
        let truncated = truncate_identifier(&name, MAX_IDENTIFIER_BYTES);
        assert_eq!(truncated.len(), 62);
        assert!(truncated.chars().all(|c| c == 'é'));
    }

    #[test]
    fn rejects_empty_and_nul() {
        assert!(matches!(
            Ident::unquoted(""),
            Err(CatalogError::InvalidName(_))
        ));
        assert!(matches!(
            Ident::quoted(""),
            Err(CatalogError::InvalidName(_))
        ));
        assert!(matches!(
            Ident::unquoted("a\0b"),
            Err(CatalogError::InvalidName(_))
        ));
    }

    #[test]
    fn rejects_unterminated_quote() {
        assert!(matches!(
            Ident::parse("\"abc"),
            Err(CatalogError::InvalidName(_))
        ));
    }

    #[test]
    fn quoting_follows_postgresql_rules() {
        use super::quote_ident;
        assert_eq!(quote_ident("simple"), "simple");
        assert_eq!(quote_ident("_ok$1"), "_ok$1");
        assert_eq!(quote_ident("Mixed"), "\"Mixed\"");
        assert_eq!(quote_ident("select"), "\"select\"");
        assert_eq!(quote_ident("has space"), "\"has space\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident("1abc"), "\"1abc\"");
        assert_eq!(quote_ident(""), "\"\"");
    }
}
