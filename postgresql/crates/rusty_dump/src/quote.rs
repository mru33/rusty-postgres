//! SQL identifier and literal quoting.
//!
//! Identifiers are always double-quoted, even when they are lowercase or not
//! keywords. Always quoting removes the need to track PostgreSQL's keyword
//! list and keeps output unambiguous. Embedded double quotes are doubled.
//!
//! Literals are emitted as standard string constants. When a value contains a
//! backslash the `E'...'` form is used with the backslash doubled, so the
//! result is correct whether or not `standard_conforming_strings` is on.

/// Quotes one SQL identifier, always using double quotes.
///
/// # Examples
///
/// ```
/// assert_eq!(rusty_dump::quote::quote_ident("users"), "\"users\"");
/// assert_eq!(rusty_dump::quote::quote_ident("a\"b"), "\"a\"\"b\"");
/// ```
pub fn quote_ident(name: &str) -> String {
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

/// Quotes a schema-qualified name, quoting both parts.
///
/// # Examples
///
/// ```
/// assert_eq!(
///     rusty_dump::quote::qualified_name("public", "users"),
///     "\"public\".\"users\""
/// );
/// ```
pub fn qualified_name(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// Quotes a string as a SQL literal.
///
/// # Examples
///
/// ```
/// assert_eq!(rusty_dump::quote::quote_literal("it's"), "'it''s'");
/// assert_eq!(rusty_dump::quote::quote_literal("a\\b"), "E'a\\\\b'");
/// ```
pub fn quote_literal(value: &str) -> String {
    let escape = value.contains('\\');
    let mut quoted = String::with_capacity(value.len() + 2);
    if escape {
        quoted.push('E');
    }
    quoted.push('\'');
    for character in value.chars() {
        match character {
            '\'' => quoted.push_str("''"),
            '\\' if escape => quoted.push_str("\\\\"),
            _ => quoted.push(character),
        }
    }
    quoted.push('\'');
    quoted
}

/// Appends a SQL literal for the raw bytes `value` to `out`.
///
/// Bytes are copied unchanged, so the result stays in the source encoding.
pub fn write_literal(out: &mut Vec<u8>, value: &[u8]) {
    let escape = value.contains(&b'\\');
    if escape {
        out.push(b'E');
    }
    out.push(b'\'');
    for &byte in value {
        match byte {
            b'\'' => out.extend_from_slice(b"''"),
            b'\\' if escape => out.extend_from_slice(b"\\\\"),
            _ => out.push(byte),
        }
    }
    out.push(b'\'');
}

/// Escapes `value` for use inside an SQL comment line.
///
/// Only line breaks need attention: they would end the comment and turn the
/// rest of the value into SQL.
pub fn comment_text(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

/// Renders `COMMENT ON <target> IS <literal>;`.
pub fn comment_statement(target: &str, value: &str) -> String {
    format!("COMMENT ON {target} IS {};\n", quote_literal(value))
}

/// Splits an `aclitem[]` rendered as space-separated text into its items.
///
/// An empty string means a null ACL, which is the default privilege set.
pub fn acl_items(acl: &str) -> impl Iterator<Item = &str> {
    acl.split_whitespace().filter(|item| !item.is_empty())
}

/// Parses an ACL value in either array text (`{a,b}`) or space-separated form.
pub fn parse_acl(acl: &str) -> Vec<String> {
    let acl = acl.trim();
    let Some(inner) = acl
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return acl_items(acl).map(str::to_owned).collect();
    };
    if inner.is_empty() {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = inner.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '"' => {
                if quoted && chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    quoted = !quoted;
                }
            }
            ',' if !quoted => items.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    items.push(current);
    items
}

/// Quotes a role name for `GRANT`/`REVOKE`, mapping the empty grantee to
/// `PUBLIC`.
pub fn quote_grantee(grantee: &str) -> String {
    if grantee.is_empty() {
        "PUBLIC".to_owned()
    } else {
        quote_ident(grantee)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_always_quoted() {
        assert_eq!(quote_ident("users"), "\"users\"");
        assert_eq!(quote_ident("Users"), "\"Users\"");
        assert_eq!(quote_ident("select"), "\"select\"");
    }

    #[test]
    fn identifier_quotes_are_doubled() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident("\""), "\"\"\"\"");
    }

    #[test]
    fn qualified_names_quote_each_part() {
        assert_eq!(qualified_name("my schema", "t"), "\"my schema\".\"t\"");
    }

    #[test]
    fn literals_escape_single_quotes() {
        assert_eq!(quote_literal("plain"), "'plain'");
        assert_eq!(quote_literal("it's"), "'it''s'");
    }

    #[test]
    fn literals_with_backslashes_use_escape_strings() {
        assert_eq!(quote_literal("a\\b"), "E'a\\\\b'");
        assert_eq!(quote_literal("\\'"), "E'\\\\'''");
    }

    #[test]
    fn literals_preserve_non_ascii_text() {
        assert_eq!(quote_literal("héllo"), "'héllo'");
        assert_eq!(quote_literal("hé\\llo"), "E'hé\\\\llo'");
    }

    #[test]
    fn raw_byte_literals_are_copied_unchanged() {
        let mut out = Vec::new();
        write_literal(&mut out, "hé".as_bytes());
        assert_eq!(out, b"'h\xc3\xa9'");
    }

    #[test]
    fn acl_items_are_split() {
        let items: Vec<_> = acl_items("owner=arwdDxt/owner =r/owner").collect();
        assert_eq!(items, ["owner=arwdDxt/owner", "=r/owner"]);
        assert_eq!(acl_items("").count(), 0);
    }

    #[test]
    fn grantees_map_empty_to_public() {
        assert_eq!(quote_grantee(""), "PUBLIC");
        assert_eq!(quote_grantee("alice"), "\"alice\"");
    }
}
