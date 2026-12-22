//! Conservative read-only SQL classification.
//!
//! This guards the UI's read-only profile option: statements that are not
//! clearly read-only are rejected before they reach the database. It is **not**
//! a security boundary. Functions, operators and extensions can have side
//! effects, and only a database role with read-only privileges can enforce
//! that. The classifier deliberately over-rejects rather than under-rejects.

/// Returns whether `sql` is a single statement that is conservatively
/// read-only.
///
/// Allowed leading keywords are `SELECT`, `SHOW`, `EXPLAIN`, `VALUES`, `TABLE`
/// and `WITH` (when the statement contains a `SELECT`, `VALUES` or `TABLE`).
/// Statements containing data-changing or session-changing keywords, multiple
/// statements, `SELECT ... INTO`, or row-locking clauses are rejected.
pub fn is_read_only(sql: &str) -> bool {
    let tokens = tokenize(sql);
    let Some(first) = tokens.first() else {
        return false;
    };
    if has_multiple_statements(&tokens)
        || has_forbidden_keyword(&tokens)
        || has_locking_clause(&tokens)
    {
        return false;
    }
    match first.as_str() {
        "SELECT" | "SHOW" | "VALUES" | "TABLE" | "EXPLAIN" => true,
        // A data-modifying CTE (`WITH x AS (INSERT ...) SELECT`) is caught by
        // the forbidden-keyword check above.
        "WITH" => tokens
            .iter()
            .any(|token| matches!(token.as_str(), "SELECT" | "VALUES" | "TABLE")),
        _ => false,
    }
}

const FORBIDDEN: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "COPY",
    "CALL",
    "DO",
    "VACUUM",
    "REINDEX",
    "CLUSTER",
    "REFRESH",
    "COMMENT",
    "LOCK",
    "SET",
    "RESET",
    "DISCARD",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "INTO",
    "ANALYZE",
    "EXECUTE",
    "PREPARE",
    "DEALLOCATE",
    "LISTEN",
    "NOTIFY",
    "UNLISTEN",
    "IMPORT",
    "SECURITY",
];

fn has_forbidden_keyword(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|token| FORBIDDEN.contains(&token.as_str()))
}

fn has_locking_clause(tokens: &[String]) -> bool {
    tokens.windows(2).any(|pair| {
        pair[0] == "FOR" && matches!(pair[1].as_str(), "UPDATE" | "SHARE" | "KEY" | "NO")
    })
}

fn has_multiple_statements(tokens: &[String]) -> bool {
    match tokens.iter().position(|token| token == ";") {
        Some(index) => tokens[index + 1..].iter().any(|token| token != ";"),
        None => false,
    }
}

/// Splits SQL into uppercased word tokens plus `;`, skipping strings, quoted
/// identifiers, dollar-quoted bodies and comments.
fn tokenize(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' => index = skip_quoted(bytes, index, b'\''),
            b'"' => index = skip_quoted(bytes, index, b'"'),
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index += 2;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = skip_block_comment(bytes, index);
            }
            b'$' => match dollar_tag_end(bytes, index) {
                Some(tag_end) => {
                    let delimiter = &bytes[index..=tag_end];
                    index = find_bytes(&bytes[tag_end + 1..], delimiter)
                        .map(|offset| tag_end + 1 + offset + delimiter.len())
                        .unwrap_or(bytes.len());
                }
                None => index += 1,
            },
            b';' => {
                tokens.push(";".to_owned());
                index += 1;
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                tokens.push(sql[start..index].to_ascii_uppercase());
            }
            _ => index += 1,
        }
    }
    tokens
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    bytes.len()
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut depth = 1usize;
    let mut index = start + 2;
    while index < bytes.len() && depth > 0 {
        if bytes[index..].starts_with(b"/*") {
            depth += 1;
            index += 2;
        } else if bytes[index..].starts_with(b"*/") {
            depth -= 1;
            index += 2;
        } else {
            index += 1;
        }
    }
    index
}

fn dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    (bytes.get(index) == Some(&b'$')).then_some(index)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_simple_reads() {
        assert!(is_read_only("SELECT 1"));
        assert!(is_read_only("select * from users where id = 1;"));
        assert!(is_read_only("SHOW server_version"));
        assert!(is_read_only("VALUES (1), (2)"));
        assert!(is_read_only("TABLE users"));
    }

    #[test]
    fn rejects_empty_and_non_read_statements() {
        assert!(!is_read_only(""));
        assert!(!is_read_only("   -- nothing\n"));
        assert!(!is_read_only("INSERT INTO t VALUES (1)"));
        assert!(!is_read_only("UPDATE t SET a = 1"));
        assert!(!is_read_only("DELETE FROM t"));
        assert!(!is_read_only("CREATE TABLE t (a int)"));
        assert!(!is_read_only("VACUUM"));
    }

    #[test]
    fn rejects_multiple_statements() {
        assert!(!is_read_only("SELECT 1; DELETE FROM t"));
        assert!(!is_read_only("SELECT 1; SELECT 2"));
        assert!(is_read_only("SELECT 1;;"));
    }

    #[test]
    fn handles_with_clauses() {
        assert!(is_read_only("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(is_read_only("WITH x AS (VALUES (1)) TABLE x"));
        assert!(!is_read_only(
            "WITH x AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM x"
        ));
        assert!(!is_read_only("WITH x AS (SELECT 1) DELETE FROM t"));
    }

    #[test]
    fn handles_explain() {
        assert!(is_read_only("EXPLAIN SELECT 1"));
        assert!(is_read_only("EXPLAIN (FORMAT JSON) SELECT 1"));
        assert!(!is_read_only("EXPLAIN ANALYZE SELECT 1"));
        assert!(!is_read_only("EXPLAIN ANALYZE DELETE FROM t"));
    }

    #[test]
    fn ignores_strings_identifiers_and_comments() {
        assert!(is_read_only(
            "SELECT 'delete from t', \"update\" FROM t -- drop table\n/* insert */"
        ));
        assert!(is_read_only("SELECT $$ insert into t $$"));
        assert!(is_read_only("SELECT $tag$ delete $tag$"));
    }

    #[test]
    fn rejects_select_into_and_locking() {
        assert!(!is_read_only("SELECT * INTO backup FROM t"));
        assert!(!is_read_only("SELECT * FROM t FOR UPDATE"));
        assert!(!is_read_only("SELECT * FROM t FOR SHARE"));
        assert!(!is_read_only("SELECT * FROM t FOR KEY SHARE"));
    }

    #[test]
    fn rejects_session_changes() {
        assert!(!is_read_only("SET search_path = public"));
        assert!(!is_read_only("BEGIN"));
        assert!(!is_read_only("LISTEN channel"));
    }
}
