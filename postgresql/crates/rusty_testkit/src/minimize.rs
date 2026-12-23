//! Reduction of a failing SQL script.
//!
//! [`minimize`] repeatedly applies a single reduction and keeps it when the
//! caller's predicate still reports the failure. Reductions are, in order:
//!
//! * delete one statement;
//! * remove a top-level clause (`WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`,
//!   `LIMIT`, `OFFSET`, `WINDOW`, `FETCH`, `FOR UPDATE`, ...) or `DISTINCT`;
//! * simplify `AND`/`OR` to one operand;
//! * replace a subquery with a literal (`EXISTS (...)` becomes `TRUE`,
//!   `IN (...)` keeps its parentheses, scalar subqueries become `NULL`);
//! * replace a column reference with a type-appropriate literal.
//!
//! The process stops when no single reduction keeps the failure, so the
//! result is 1-minimal with respect to the implemented reductions.

use crate::fuzz::{column_literal, is_column_name};

/// Reduce `script` while `predicate` returns `true`.
///
/// The predicate is expected to return `true` when the script still exhibits
/// the failure being minimized (for example, when both servers still
/// diverge). It may be called many times.
pub fn minimize<F>(script: &str, mut predicate: F) -> String
where
    F: FnMut(&str) -> bool,
{
    let mut current = script.to_string();
    loop {
        let statements = split_statements(&current);
        let mut accepted = None;

        if statements.len() > 1 {
            for index in 0..statements.len() {
                let mut candidate = statements.clone();
                candidate.remove(index);
                let text = join_statements(&candidate);
                if predicate(&text) {
                    accepted = Some(text);
                    break;
                }
            }
        }

        if accepted.is_none() {
            'outer: for index in 0..statements.len() {
                for candidate in statement_reductions(&statements[index]) {
                    let mut next = statements.clone();
                    next[index] = candidate;
                    let text = join_statements(&next);
                    if predicate(&text) {
                        accepted = Some(text);
                        break 'outer;
                    }
                }
            }
        }

        match accepted {
            Some(text) => current = text,
            None => return current,
        }
    }
}

/// Split SQL into statements at top-level semicolons.
///
/// String literals, quoted identifiers, dollar-quoted bodies, line comments
/// and nested block comments are respected. Returned statements are trimmed
/// and do not include their terminating semicolon.
pub fn split_statements(sql: &str) -> Vec<String> {
    let scan = scan(sql);
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b';' && scan.code[index] {
            let statement = sql[start..index].trim();
            if !statement.is_empty() {
                statements.push(statement.to_string());
            }
            start = index + 1;
        }
    }
    let rest = sql[start..].trim();
    if !rest.is_empty() {
        statements.push(rest.to_string());
    }
    statements
}

/// Join statements back into a script, adding semicolons and a final newline.
pub fn join_statements(statements: &[String]) -> String {
    if statements.is_empty() {
        return String::new();
    }
    let mut sql = statements.join(";\n");
    sql.push_str(";\n");
    sql
}

#[derive(Debug)]
struct ScanInfo {
    code: Vec<bool>,
    depth: Vec<usize>,
}

fn scan(sql: &str) -> ScanInfo {
    let bytes = sql.as_bytes();
    let length = bytes.len();
    let mut code = vec![true; length];
    let mut depth = vec![0usize; length];
    let mut current_depth = 0usize;
    let mut index = 0;
    while index < length {
        match bytes[index] {
            b'\'' | b'"' => {
                let quote = bytes[index];
                code[index] = false;
                index += 1;
                while index < length {
                    code[index] = false;
                    if bytes[index] == quote {
                        if index + 1 < length && bytes[index + 1] == quote {
                            code[index + 1] = false;
                            index += 2;
                            continue;
                        }
                        index += 1;
                        break;
                    }
                    index += 1;
                }
            }
            b'-' if index + 1 < length && bytes[index + 1] == b'-' => {
                while index < length && bytes[index] != b'\n' {
                    code[index] = false;
                    index += 1;
                }
            }
            b'/' if index + 1 < length && bytes[index + 1] == b'*' => {
                let mut nesting = 1usize;
                code[index] = false;
                code[index + 1] = false;
                index += 2;
                while index < length && nesting > 0 {
                    if index + 1 < length && bytes[index] == b'/' && bytes[index + 1] == b'*' {
                        nesting += 1;
                        code[index] = false;
                        code[index + 1] = false;
                        index += 2;
                    } else if index + 1 < length && bytes[index] == b'*' && bytes[index + 1] == b'/'
                    {
                        nesting -= 1;
                        code[index] = false;
                        code[index + 1] = false;
                        index += 2;
                    } else {
                        code[index] = false;
                        index += 1;
                    }
                }
            }
            b'$' => {
                if let Some((tag_length, tag)) = dollar_tag(bytes, index) {
                    for _ in 0..tag_length {
                        code[index] = false;
                        index += 1;
                    }
                    let closing = format!("${tag}$");
                    if let Some(offset) = sql[index..].find(&closing) {
                        let end = index + offset + closing.len();
                        while index < end {
                            code[index] = false;
                            index += 1;
                        }
                    } else {
                        while index < length {
                            code[index] = false;
                            index += 1;
                        }
                    }
                } else {
                    index += 1;
                }
            }
            b'(' => {
                depth[index] = current_depth;
                current_depth += 1;
                index += 1;
            }
            b')' => {
                depth[index] = current_depth;
                current_depth = current_depth.saturating_sub(1);
                index += 1;
            }
            _ => {
                depth[index] = current_depth;
                index += 1;
            }
        }
    }
    ScanInfo { code, depth }
}

fn dollar_tag(bytes: &[u8], start: usize) -> Option<(usize, String)> {
    let mut index = start + 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'$' {
        let tag = String::from_utf8_lossy(&bytes[start + 1..index]).into_owned();
        Some((index - start + 1, tag))
    } else {
        None
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn keyword_starts_at(sql: &str, position: usize, keyword: &str) -> bool {
    let Some(candidate) = sql.get(position..position + keyword.len()) else {
        return false;
    };
    if !candidate.eq_ignore_ascii_case(keyword) {
        return false;
    }
    let bytes = sql.as_bytes();
    let before_ok = position == 0 || !is_word_byte(bytes[position - 1]);
    let after_ok = bytes
        .get(position + keyword.len())
        .is_none_or(|byte| !is_word_byte(*byte));
    before_ok && after_ok
}

fn keyword_ends_at(sql: &str, end: usize, keyword: &str) -> bool {
    if end + 1 < keyword.len() {
        return false;
    }
    keyword_starts_at(sql, end + 1 - keyword.len(), keyword)
}

fn match_words(sql: &str, position: usize, words: &[&str]) -> Option<usize> {
    let mut cursor = position;
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            while sql
                .as_bytes()
                .get(cursor)
                .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                cursor += 1;
            }
        }
        if !keyword_starts_at(sql, cursor, word) {
            return None;
        }
        cursor += word.len();
    }
    Some(cursor)
}

fn top_level_clauses(sql: &str, scan: &ScanInfo) -> Vec<(usize, usize)> {
    const CLAUSES: &[&[&str]] = &[
        &["where"],
        &["group", "by"],
        &["having"],
        &["order", "by"],
        &["limit"],
        &["offset"],
        &["window"],
        &["fetch"],
        &["for", "update"],
        &["for", "share"],
    ];
    let mut clauses = Vec::new();
    for index in 0..sql.len() {
        if !scan.code[index] || scan.depth[index] != 0 {
            continue;
        }
        for words in CLAUSES {
            if let Some(end) = match_words(sql, index, words) {
                clauses.push((index, end));
            }
        }
    }
    clauses
}

fn statement_reductions(statement: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let scan = scan(statement);

    for (start, _) in top_level_clauses(statement, &scan) {
        if let Some(candidate) = remove_clause(statement, &scan, start) {
            push_unique(&mut candidates, candidate, statement);
        }
    }
    for index in 0..statement.len() {
        if scan.code[index]
            && scan.depth[index] == 0
            && keyword_starts_at(statement, index, "distinct")
        {
            let mut end = index + "distinct".len();
            while statement
                .as_bytes()
                .get(end)
                .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                end += 1;
            }
            let candidate = format!("{}{}", &statement[..index], &statement[end..]);
            push_unique(&mut candidates, candidate, statement);
        }
    }
    for index in 0..statement.len() {
        if !scan.code[index] {
            continue;
        }
        for (operator, keyword) in [(3usize, "and"), (2, "or")] {
            if !keyword_starts_at(statement, index, keyword) {
                continue;
            }
            let left = operand_start(statement, &scan, index);
            if keyword == "and" && contains_keyword(statement, left, index, "between") {
                continue;
            }
            let right = operand_end(statement, &scan, index + operator);
            let keep_left = format!("{}{}", &statement[..index], &statement[right..]);
            push_unique(&mut candidates, keep_left, statement);
            let keep_right = format!("{}{}", &statement[..left], &statement[index + operator..]);
            push_unique(&mut candidates, keep_right, statement);
        }
    }
    for candidate in subquery_reductions(statement, &scan) {
        push_unique(&mut candidates, candidate, statement);
    }
    for candidate in column_reductions(statement, &scan) {
        push_unique(&mut candidates, candidate, statement);
    }
    candidates
}

fn remove_clause(statement: &str, scan: &ScanInfo, start: usize) -> Option<String> {
    let clauses = top_level_clauses(statement, scan);
    let end = clauses
        .iter()
        .find(|(position, _)| *position > start)
        .map(|(position, _)| *position)
        .unwrap_or(statement.len());
    let candidate = format!("{}{}", statement[..start].trim_end(), &statement[end..]);
    let candidate = candidate.trim().to_string();
    (!candidate.is_empty()).then_some(candidate)
}

fn contains_keyword(sql: &str, start: usize, end: usize, keyword: &str) -> bool {
    (start..end).any(|index| keyword_starts_at(sql, index, keyword))
}

fn operand_start(sql: &str, scan: &ScanInfo, position: usize) -> usize {
    const BOUNDARIES: &[&str] = &[
        "where", "on", "having", "when", "then", "else", "select", "and", "or", "by", "set",
    ];
    let mut index = position;
    while index > 0 {
        index -= 1;
        if !scan.code[index] {
            continue;
        }
        if matches!(sql.as_bytes()[index], b'(' | b',') {
            return index + 1;
        }
        if BOUNDARIES
            .iter()
            .any(|keyword| keyword_ends_at(sql, index, keyword))
        {
            return index + 1;
        }
    }
    0
}

fn operand_end(sql: &str, scan: &ScanInfo, position: usize) -> usize {
    const BOUNDARIES: &[&str] = &[
        "and", "or", "where", "group", "order", "having", "limit", "offset", "when", "then", "else",
    ];
    let depth = scan.depth.get(position).copied().unwrap_or(0);
    for index in position..sql.len() {
        if !scan.code[index] || scan.depth[index] != depth {
            continue;
        }
        if matches!(sql.as_bytes()[index], b')' | b',') {
            return index;
        }
        if BOUNDARIES
            .iter()
            .any(|keyword| keyword_starts_at(sql, index, keyword))
        {
            return index;
        }
    }
    sql.len()
}

fn subquery_reductions(statement: &str, scan: &ScanInfo) -> Vec<String> {
    let bytes = statement.as_bytes();
    let mut candidates = Vec::new();
    for index in 0..statement.len() {
        if !scan.code[index] || bytes[index] != b'(' {
            continue;
        }
        let mut inner = index + 1;
        while inner < statement.len() && (!scan.code[inner] || bytes[inner].is_ascii_whitespace()) {
            inner += 1;
        }
        if !keyword_starts_at(statement, inner, "select") {
            continue;
        }
        let Some(close) = matching_paren(statement, scan, index) else {
            continue;
        };
        let previous = previous_word(statement, scan, index);
        let candidate = match previous.as_ref().map(|(_, word)| word.as_str()) {
            Some("exists") => {
                let start = previous.map(|(start, _)| start).unwrap_or(index);
                format!("{}TRUE{}", &statement[..start], &statement[close + 1..])
            }
            Some("in") => {
                format!("{}(1){}", &statement[..index], &statement[close + 1..])
            }
            Some("from" | "join" | "as" | "into" | "update" | "table") => continue,
            _ => format!("{}NULL{}", &statement[..index], &statement[close + 1..]),
        };
        push_unique(&mut candidates, candidate, statement);
    }
    candidates
}

fn matching_paren(statement: &str, scan: &ScanInfo, open: usize) -> Option<usize> {
    let inner_depth = scan.depth[open] + 1;
    (open + 1..statement.len()).find(|&index| {
        scan.code[index] && statement.as_bytes()[index] == b')' && scan.depth[index] == inner_depth
    })
}

fn previous_word(sql: &str, scan: &ScanInfo, position: usize) -> Option<(usize, String)> {
    let bytes = sql.as_bytes();
    let mut index = position;
    while index > 0 {
        index -= 1;
        if !scan.code[index] {
            continue;
        }
        if is_word_byte(bytes[index]) {
            let end = index + 1;
            while index > 0 && is_word_byte(bytes[index - 1]) {
                index -= 1;
            }
            return Some((index, sql[index..end].to_ascii_lowercase()));
        }
        if !bytes[index].is_ascii_whitespace() {
            return None;
        }
    }
    None
}

fn column_reductions(statement: &str, scan: &ScanInfo) -> Vec<String> {
    let bytes = statement.as_bytes();
    let mut candidates = Vec::new();
    let mut index = 0;
    while index < statement.len() && candidates.len() < 16 {
        if !scan.code[index] || !(bytes[index].is_ascii_alphabetic() || bytes[index] == b'_') {
            index += 1;
            continue;
        }
        let start = index;
        while index < statement.len() && is_word_byte(bytes[index]) {
            index += 1;
        }
        let end = index;
        let token = &statement[start..end];
        let mut next = end;
        while next < statement.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        if next < statement.len() && bytes[next] == b'(' {
            continue;
        }
        if !is_column_name(token) {
            continue;
        }
        let literal = column_literal(token).unwrap_or("NULL");
        if start > 0 && bytes[start - 1] == b'.' {
            let mut qualifier = start - 1;
            while qualifier > 0 && is_word_byte(bytes[qualifier - 1]) {
                qualifier -= 1;
            }
            let candidate = format!(
                "{}{}{}",
                &statement[..qualifier],
                literal,
                &statement[end..]
            );
            push_unique(&mut candidates, candidate, statement);
        } else {
            let candidate = format!("{}{}{}", &statement[..start], literal, &statement[end..]);
            push_unique(&mut candidates, candidate, statement);
        }
    }
    candidates
}

fn push_unique(candidates: &mut Vec<String>, candidate: String, original: &str) {
    if candidate != original && !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_statements_respecting_strings_and_comments() {
        let sql = "SELECT ';' AS x; -- a; comment\nSELECT 2; /* ; */ SELECT 3;\n";
        assert_eq!(
            split_statements(sql),
            vec![
                "SELECT ';' AS x",
                "-- a; comment\nSELECT 2",
                "/* ; */ SELECT 3"
            ]
        );
    }

    #[test]
    fn splits_dollar_quoted_bodies() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;\nSELECT f();";
        let statements = split_statements(sql);
        assert_eq!(statements.len(), 2);
        assert!(statements[0].contains("SELECT 1;"));
    }

    #[test]
    fn joins_statements_with_semicolons() {
        let statements = vec!["SELECT 1".to_string(), "SELECT 2".to_string()];
        assert_eq!(join_statements(&statements), "SELECT 1;\nSELECT 2;\n");
        assert_eq!(join_statements(&[]), "");
    }

    #[test]
    fn minimizes_to_the_statement_that_triggers_the_failure() {
        let script = "\
CREATE TABLE t (a int);
SELECT 1;
SELECT a FROM t WHERE a = 1 AND bad = 2;
SELECT 2;";
        let minimized = minimize(script, |sql| sql.contains("bad"));
        assert!(minimized.contains("bad"), "{minimized}");
        assert!(!minimized.contains("CREATE TABLE"), "{minimized}");
        assert!(!minimized.contains("SELECT 1"), "{minimized}");
        assert!(!minimized.contains("SELECT 2"), "{minimized}");
    }

    #[test]
    fn minimizes_and_to_one_operand() {
        let script = "SELECT 1 FROM t WHERE keep_me AND drop_me;";
        let minimized = minimize(script, |sql| sql.contains("keep_me"));
        assert!(!minimized.contains("AND"), "{minimized}");
        assert!(minimized.contains("keep_me"), "{minimized}");
    }

    #[test]
    fn minimizes_or_to_one_operand() {
        let script = "SELECT 1 FROM t WHERE keep_me OR drop_me;";
        let minimized = minimize(script, |sql| sql.contains("keep_me"));
        assert!(!minimized.contains("OR"), "{minimized}");
        assert!(minimized.contains("keep_me"), "{minimized}");
    }

    #[test]
    fn replaces_a_subquery_with_a_literal() {
        let script = "SELECT (SELECT max(a) FROM t) AS value FROM u;";
        let minimized = minimize(script, |sql| sql.contains("SELECT") && !sql.contains("max"));
        assert!(!minimized.contains("max"), "{minimized}");
        assert!(minimized.contains("NULL"), "{minimized}");
    }

    #[test]
    fn replaces_a_column_with_a_literal() {
        let script = "SELECT a FROM fuzz_int;";
        let minimized = minimize(script, |sql| sql.contains("SELECT 0"));
        assert!(minimized.contains("SELECT 0"), "{minimized}");
        assert!(!minimized.contains(" a "), "{minimized}");
    }

    #[test]
    fn replaces_exists_subquery_with_true() {
        let script = "SELECT EXISTS (SELECT 1 FROM t) AS e;";
        let minimized = minimize(script, |sql| sql.contains("TRUE"));
        assert!(minimized.contains("TRUE"), "{minimized}");
        assert!(!minimized.contains("EXISTS"), "{minimized}");
    }

    #[test]
    fn replaces_in_subquery_with_a_list() {
        let script = "SELECT 1 WHERE x IN (SELECT y FROM u);";
        let minimized = minimize(script, |sql| sql.contains("(1)"));
        assert!(minimized.contains("(1)"), "{minimized}");
        assert!(!minimized.contains("SELECT y"), "{minimized}");
    }

    #[test]
    fn removes_a_where_clause() {
        let script = "SELECT id FROM t WHERE id = 1 ORDER BY id;";
        let minimized = minimize(script, |sql| {
            !sql.contains("WHERE") && sql.contains("ORDER BY")
        });
        assert!(!minimized.contains("WHERE"), "{minimized}");
        assert!(minimized.contains("ORDER BY"), "{minimized}");
    }

    #[test]
    fn stops_when_no_reduction_keeps_the_failure() {
        let script = "SELECT 1;";
        let minimized = minimize(script, |sql| sql.contains("SELECT 1"));
        assert_eq!(minimized, "SELECT 1;");
    }
}
