//! Schema diffing against a previous plain dump.
//!
//! [`parse_plain_dump`] splits a plain SQL dump into statements, skips data
//! (COPY payloads, INSERTs, setval and refreshes) and gives every schema
//! statement a stable object key. [`diff_objects`] compares two parses and
//! [`render_diff`] writes either the changed object SQL or a line diff.

use std::collections::BTreeMap;
use std::io::Write;

use crate::cli::DiffMode;

/// One schema object parsed from a plain dump.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DumpObject {
    /// Stable identity used for matching.
    pub key: String,
    /// SQL of the statement, without the trailing semicolon.
    pub sql: String,
}

/// Added, removed and changed object keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectDiff {
    /// Keys only in the new dump.
    pub added: Vec<String>,
    /// Keys only in the old dump.
    pub removed: Vec<String>,
    /// Keys present in both with different SQL.
    pub changed: Vec<String>,
}

impl ObjectDiff {
    /// Whether the two dumps are identical.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

/// Parses the schema objects of a plain SQL dump.
pub fn parse_plain_dump(input: &str) -> Vec<DumpObject> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut objects = Vec::new();
    for statement in split_statements(input) {
        let Some(mut key) = object_key(&statement) else {
            continue;
        };
        let count = seen.entry(key.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            key = format!("{key}#{count}");
        }
        objects.push(DumpObject {
            key,
            sql: statement,
        });
    }
    objects
}

/// Compares two parsed dumps.
pub fn diff_objects(previous: &[DumpObject], current: &[DumpObject]) -> ObjectDiff {
    let old: BTreeMap<&str, &str> = previous
        .iter()
        .map(|object| (object.key.as_str(), object.sql.as_str()))
        .collect();
    let new: BTreeMap<&str, &str> = current
        .iter()
        .map(|object| (object.key.as_str(), object.sql.as_str()))
        .collect();

    let mut diff = ObjectDiff::default();
    for object in current {
        match old.get(object.key.as_str()) {
            None => diff.added.push(object.key.clone()),
            Some(sql) if normalize(sql) != normalize(&object.sql) => {
                diff.changed.push(object.key.clone());
            }
            Some(_) => {}
        }
    }
    for object in previous {
        if !new.contains_key(object.key.as_str()) {
            diff.removed.push(object.key.clone());
        }
    }
    diff
}

/// Writes a diff in the requested mode.
///
/// # Errors
///
/// Returns an I/O error if `out` fails.
pub fn render_diff<W: Write>(
    out: &mut W,
    previous: &[DumpObject],
    current: &[DumpObject],
    diff: &ObjectDiff,
    mode: DiffMode,
) -> std::io::Result<()> {
    let old: BTreeMap<&str, &str> = previous
        .iter()
        .map(|object| (object.key.as_str(), object.sql.as_str()))
        .collect();
    let new: BTreeMap<&str, &str> = current
        .iter()
        .map(|object| (object.key.as_str(), object.sql.as_str()))
        .collect();

    match mode {
        DiffMode::Objects => {
            for key in &diff.added {
                if let Some(sql) = new.get(key.as_str()) {
                    writeln!(out, "-- added: {key}")?;
                    writeln!(out, "{};", sql.trim_end_matches(';'))?;
                }
            }
            for key in &diff.changed {
                if let Some(sql) = new.get(key.as_str()) {
                    writeln!(out, "-- changed: {key}")?;
                    writeln!(out, "{};", sql.trim_end_matches(';'))?;
                }
            }
            for key in &diff.removed {
                writeln!(out, "-- removed: {key}")?;
            }
        }
        DiffMode::Sql => {
            for key in &diff.added {
                if let Some(sql) = new.get(key.as_str()) {
                    writeln!(out, "--- /dev/null")?;
                    writeln!(out, "+++ {key}")?;
                    for line in sql.lines() {
                        writeln!(out, "+{line}")?;
                    }
                }
            }
            for key in &diff.changed {
                let (Some(before), Some(after)) = (old.get(key.as_str()), new.get(key.as_str()))
                else {
                    continue;
                };
                writeln!(out, "--- {key}")?;
                writeln!(out, "+++ {key}")?;
                for (sign, line) in line_diff(before, after) {
                    writeln!(out, "{sign}{line}")?;
                }
            }
            for key in &diff.removed {
                if let Some(sql) = old.get(key.as_str()) {
                    writeln!(out, "--- {key}")?;
                    writeln!(out, "+++ /dev/null")?;
                    for line in sql.lines() {
                        writeln!(out, "-{line}")?;
                    }
                }
            }
        }
    }
    writeln!(
        out,
        "-- diff summary: {} added, {} removed, {} changed",
        diff.added.len(),
        diff.removed.len(),
        diff.changed.len()
    )?;
    Ok(())
}

fn normalize(sql: &str) -> Vec<String> {
    sql.lines()
        .map(|line| line.trim_end().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

/// A shortest-common-subsequence line diff.
fn line_diff(before: &str, after: &str) -> Vec<(char, String)> {
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();
    let mut table = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            out.push((' ', old[i].to_owned()));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            out.push(('-', old[i].to_owned()));
            i += 1;
        } else {
            out.push(('+', new[j].to_owned()));
            j += 1;
        }
    }
    while i < old.len() {
        out.push(('-', old[i].to_owned()));
        i += 1;
    }
    while j < new.len() {
        out.push(('+', new[j].to_owned()));
        j += 1;
    }
    out
}

fn split_statements(input: &str) -> Vec<String> {
    let bytes = input.as_bytes();
    let length = bytes.len();
    let mut statements = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < length {
        match bytes[index] {
            b'-' if index + 1 < length && bytes[index + 1] == b'-' => {
                index += 2;
                while index < length && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if index + 1 < length && bytes[index + 1] == b'*' => {
                index += 2;
                let mut depth = 1;
                while index < length && depth > 0 {
                    if index + 1 < length && bytes[index] == b'/' && bytes[index + 1] == b'*' {
                        depth += 1;
                        index += 2;
                    } else if index + 1 < length && bytes[index] == b'*' && bytes[index + 1] == b'/'
                    {
                        depth -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
            }
            b'\'' => {
                let escape = index > 0 && matches!(bytes[index - 1], b'E' | b'e');
                index += 1;
                while index < length {
                    if escape && bytes[index] == b'\\' {
                        index = (index + 2).min(length);
                    } else if bytes[index] == b'\'' {
                        if index + 1 < length && bytes[index + 1] == b'\'' {
                            index += 2;
                        } else {
                            index += 1;
                            break;
                        }
                    } else {
                        index += 1;
                    }
                }
            }
            b'"' => {
                index += 1;
                while index < length {
                    if bytes[index] == b'"' {
                        if index + 1 < length && bytes[index + 1] == b'"' {
                            index += 2;
                        } else {
                            index += 1;
                            break;
                        }
                    } else {
                        index += 1;
                    }
                }
            }
            b'$' => match dollar_tag(&input[index..]) {
                Some((tag_length, tag)) => {
                    let open = &input[index..index + tag_length];
                    let rest = index + tag_length;
                    match input[rest..].find(&tag) {
                        Some(position) => index = rest + position + tag.len(),
                        None => index = length,
                    }
                    let _ = open;
                }
                None => index += 1,
            },
            b';' => {
                let statement = input[start..=index].trim().to_owned();
                index += 1;
                if statement.is_empty() {
                    start = index;
                    continue;
                }
                if is_copy_from_stdin(&statement) {
                    let rest = &input[index..];
                    let mut offset = 0;
                    for line in rest.split_inclusive('\n') {
                        offset += line.len();
                        if line.trim_end() == "\\." {
                            break;
                        }
                    }
                    index += offset;
                } else if !is_data_statement(&statement) {
                    statements.push(statement);
                }
                start = index;
            }
            _ => index += 1,
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() && !is_data_statement(tail) {
        statements.push(tail.to_owned());
    }
    statements
}

fn dollar_tag(input: &str) -> Option<(usize, String)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    if bytes.get(index) == Some(&b'$') {
        Some((index + 1, input[..=index].to_owned()))
    } else {
        None
    }
}

fn is_copy_from_stdin(statement: &str) -> bool {
    let upper = statement.trim_start().to_ascii_uppercase();
    upper.starts_with("COPY ") && upper.contains("FROM STDIN")
}

fn is_data_statement(statement: &str) -> bool {
    let upper = statement.trim_start().to_ascii_uppercase();
    is_copy_from_stdin(statement)
        || upper.starts_with("INSERT INTO ")
        || upper.starts_with("SELECT PG_CATALOG.SETVAL")
        || upper.starts_with("REFRESH MATERIALIZED VIEW ")
}

fn object_key(statement: &str) -> Option<String> {
    let tokens = head_tokens(statement, 12);
    let first = tokens.first()?.to_ascii_uppercase();
    match first.as_str() {
        "CREATE" => create_key(&tokens),
        "ALTER" => alter_key(&tokens),
        "COMMENT" => {
            let on = position(&tokens, "ON")?;
            let is = position(&tokens, "IS")?;
            Some(format!("COMMENT {}", tokens[on + 1..is].join(" ")))
        }
        "GRANT" | "REVOKE" => Some(format!("ACL {}", statement.trim().trim_end_matches(';'))),
        "SECURITY" => {
            let is = position(&tokens, "IS")?;
            Some(format!("SECURITY LABEL {}", tokens[1..is].join(" ")))
        }
        _ => None,
    }
}

fn create_key(tokens: &[String]) -> Option<String> {
    let mut index = 1;
    if tokens
        .get(index)
        .is_some_and(|token| token.eq_ignore_ascii_case("OR"))
        && tokens
            .get(index + 1)
            .is_some_and(|token| token.eq_ignore_ascii_case("REPLACE"))
    {
        index += 2;
    }
    if tokens
        .get(index)
        .is_some_and(|token| token.eq_ignore_ascii_case("UNIQUE"))
    {
        index += 1;
    }
    let kind = tokens.get(index)?.to_ascii_uppercase();
    index += 1;
    match kind.as_str() {
        "MATERIALIZED" => {
            let name = tokens.get(index + 1)?;
            Some(format!("MATERIALIZED VIEW {name}"))
        }
        "EVENT" => {
            let name = tokens.get(index + 1)?;
            Some(format!("EVENT TRIGGER {name}"))
        }
        "USER" => {
            let grantee = tokens.get(index + 2)?;
            let server = tokens.get(index + 4)?;
            Some(format!("USER MAPPING FOR {grantee} SERVER {server}"))
        }
        "FOREIGN" => {
            let name = tokens.get(index + 1)?;
            Some(format!("FOREIGN TABLE {name}"))
        }
        "TRIGGER" => {
            let name = tokens.get(index)?;
            let on = position_from(tokens, "ON", index + 1)?;
            Some(format!("TRIGGER {name} ON {}", tokens[on + 1]))
        }
        "POLICY" => {
            let name = tokens.get(index)?;
            let on = position_from(tokens, "ON", index + 1)?;
            Some(format!("POLICY {name} ON {}", tokens[on + 1]))
        }
        "INDEX" => {
            let mut position = index;
            if tokens
                .get(position)
                .is_some_and(|token| token.eq_ignore_ascii_case("CONCURRENTLY"))
            {
                position += 1;
            }
            if tokens
                .get(position)
                .is_some_and(|token| token.eq_ignore_ascii_case("IF"))
            {
                position += 3;
            }
            Some(format!("INDEX {}", tokens.get(position)?))
        }
        "TABLE" | "VIEW" | "SEQUENCE" | "TYPE" | "DOMAIN" | "SCHEMA" | "EXTENSION"
        | "COLLATION" | "STATISTICS" | "PUBLICATION" | "SUBSCRIPTION" | "SERVER" | "FUNCTION"
        | "PROCEDURE" => {
            let mut position = index;
            if tokens
                .get(position)
                .is_some_and(|token| token.eq_ignore_ascii_case("IF"))
            {
                position += 3;
            }
            Some(format!("{kind} {}", tokens.get(position)?))
        }
        other => Some(format!(
            "{other} {}",
            tokens.get(index).cloned().unwrap_or_default()
        )),
    }
}

fn alter_key(tokens: &[String]) -> Option<String> {
    let kind = tokens.get(1)?.to_ascii_uppercase();
    let mut index = 2;
    if tokens
        .get(index)
        .is_some_and(|token| token.eq_ignore_ascii_case("ONLY"))
    {
        index += 1;
    }
    let object = tokens.get(index).cloned().unwrap_or_default();
    let rest = tokens[index + 1..].join(" ").to_ascii_uppercase();
    if let Some(position) = position_from(tokens, "CONSTRAINT", index + 1) {
        if rest.contains("ADD") {
            return Some(format!(
                "CONSTRAINT {} ON {object}",
                tokens.get(position + 1).cloned().unwrap_or_default()
            ));
        }
    }
    if rest.contains("OWNER") {
        return Some(format!("OWNER {kind} {object}"));
    }
    if kind == "SEQUENCE" && rest.contains("OWNED") {
        return Some(format!("SEQUENCE OWNER {object}"));
    }
    if rest.contains("SET") {
        return Some(if kind == "INDEX" {
            format!("STORAGE INDEX {object}")
        } else {
            format!("STORAGE {kind} {object}")
        });
    }
    if rest.contains("ENABLE") || rest.contains("DISABLE") {
        return Some(format!("STATE {kind} {object}"));
    }
    Some(format!("ALTER {kind} {object}"))
}

fn position(tokens: &[String], wanted: &str) -> Option<usize> {
    position_from(tokens, wanted, 0)
}

fn position_from(tokens: &[String], wanted: &str, start: usize) -> Option<usize> {
    tokens[start..]
        .iter()
        .position(|token| token.eq_ignore_ascii_case(wanted))
        .map(|position| position + start)
}

fn head_tokens(statement: &str, limit: usize) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut chars = statement.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '"' => {
                current.push(character);
                if in_double && chars.peek() == Some(&'"') {
                    current.push(chars.next().unwrap_or('"'));
                } else {
                    in_double = !in_double;
                }
            }
            '\'' if !in_double => {
                current.push(character);
                if in_single && chars.peek() == Some(&'\'') {
                    current.push(chars.next().unwrap_or('\''));
                } else {
                    in_single = !in_single;
                }
            }
            '(' if !in_double && !in_single => {
                depth += 1;
                current.push(character);
            }
            ')' if !in_double && !in_single => {
                depth -= 1;
                current.push(character);
            }
            character if character.is_whitespace() && depth == 0 && !in_double && !in_single => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                    if tokens.len() >= limit {
                        return tokens;
                    }
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = r#"
--
-- PostgreSQL database dump
--
SET statement_timeout = 0;
CREATE TABLE public.users (
    id integer,
    name text
);
CREATE INDEX users_name_idx ON public.users USING btree (name);
COPY public.users (id, name) FROM stdin;
1	a
\.
CREATE FUNCTION public.f(a integer) RETURNS integer
    LANGUAGE sql
    AS $function$SELECT a + 1$function$;
COMMENT ON TABLE public.users IS 'old';
"#;

    const NEW: &str = r#"
SET statement_timeout = 0;
CREATE TABLE public.users (
    id integer,
    name text,
    email text
);
CREATE TABLE public.orders (
    id integer
);
CREATE FUNCTION public.f(a integer) RETURNS integer
    LANGUAGE sql
    AS $function$SELECT a + 2$function$;
COMMENT ON TABLE public.users IS 'new';
"#;

    #[test]
    fn parser_skips_data_and_keeps_objects() {
        let objects = parse_plain_dump(OLD);
        let keys: Vec<&str> = objects.iter().map(|object| object.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "TABLE public.users",
                "INDEX users_name_idx",
                "FUNCTION public.f(a integer)",
                "COMMENT TABLE public.users"
            ]
        );
        assert!(objects.iter().all(|object| !object.sql.contains("COPY")));
    }

    #[test]
    fn parser_handles_dollar_quoted_bodies() {
        let objects = parse_plain_dump(NEW);
        let function = objects
            .iter()
            .find(|object| object.key.starts_with("FUNCTION"))
            .unwrap();
        assert!(function.sql.contains("$function$SELECT a + 2$function$"));
    }

    #[test]
    fn diff_detects_added_removed_and_changed() {
        let old = parse_plain_dump(OLD);
        let new = parse_plain_dump(NEW);
        let diff = diff_objects(&old, &new);
        assert_eq!(diff.added, ["TABLE public.orders"]);
        assert_eq!(diff.removed, ["INDEX users_name_idx"]);
        assert_eq!(
            diff.changed,
            [
                "TABLE public.users",
                "FUNCTION public.f(a integer)",
                "COMMENT TABLE public.users"
            ]
        );
        assert!(!diff.is_empty());
    }

    #[test]
    fn identical_dumps_have_no_diff() {
        let objects = parse_plain_dump(OLD);
        assert!(diff_objects(&objects, &objects).is_empty());
    }

    #[test]
    fn object_mode_emits_new_sql_and_removed_comments() {
        let old = parse_plain_dump(OLD);
        let new = parse_plain_dump(NEW);
        let diff = diff_objects(&old, &new);
        let mut out = Vec::new();
        render_diff(&mut out, &old, &new, &diff, DiffMode::Objects).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("-- added: TABLE public.orders"));
        assert!(text.contains("-- removed: INDEX users_name_idx"));
        assert!(text.contains("-- changed: FUNCTION public.f(a integer)"));
        assert!(text.contains("-- diff summary: 1 added, 1 removed, 3 changed"));
    }

    #[test]
    fn sql_mode_emits_line_diff() {
        let old = parse_plain_dump(OLD);
        let new = parse_plain_dump(NEW);
        let diff = diff_objects(&old, &new);
        let mut out = Vec::new();
        render_diff(&mut out, &old, &new, &diff, DiffMode::Sql).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("+++ TABLE public.users"));
        assert!(text.contains("+    email text"));
        assert!(text.contains("-    AS $function$SELECT a + 1$function$"));
        assert!(text.contains("+    AS $function$SELECT a + 2$function$"));
        assert!(text.contains("--- INDEX users_name_idx"));
    }

    #[test]
    fn duplicate_keys_get_suffixes() {
        let objects = parse_plain_dump("ALTER TABLE t OWNER TO a;\nALTER TABLE t OWNER TO b;");
        assert_eq!(objects[0].key, "OWNER TABLE t");
        assert_eq!(objects[1].key, "OWNER TABLE t#2");
    }

    #[test]
    fn unterminated_statement_is_kept_as_tail() {
        let objects = parse_plain_dump("CREATE TABLE t (id integer)");
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].key, "TABLE t");
    }
}
