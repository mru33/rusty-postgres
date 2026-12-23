//! Cursor statements and portal state.
//!
//! The SQL front end does not model `DECLARE ... CURSOR`, `FETCH`, `MOVE` or
//! `CLOSE`, so this module parses those statements from their text and keeps
//! the materialized rows of every open portal.

use std::collections::HashMap;

use rusty_planner::plan::Plan;
use rusty_types::datum::Datum;

/// One open cursor.
#[derive(Clone, Debug)]
pub struct Portal {
    /// Normalized cursor name.
    pub(crate) name: String,
    /// Planned query.
    pub(crate) plan: Plan,
    /// Materialized result rows.
    pub(crate) rows: Vec<Vec<Datum>>,
    /// Next row to return for a forward fetch.
    pub(crate) position: usize,
    /// Whether the cursor survives a commit.
    pub(crate) with_hold: bool,
    /// Whether backward fetches are allowed.
    pub(crate) scroll: bool,
}

impl Portal {
    /// Returns the cursor name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the materialized rows.
    #[must_use]
    pub fn rows(&self) -> &[Vec<Datum>] {
        &self.rows
    }

    /// Returns the next forward fetch position.
    #[must_use]
    pub fn position(&self) -> usize {
        self.position
    }

    /// Returns `true` for a `WITH HOLD` cursor.
    #[must_use]
    pub fn with_hold(&self) -> bool {
        self.with_hold
    }

    /// Returns `true` when backward fetches are allowed.
    #[must_use]
    pub fn scroll(&self) -> bool {
        self.scroll
    }
}

/// Direction of a `FETCH` or `MOVE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchDirection {
    /// `FORWARD [count|ALL]`, the default.
    Forward(Option<usize>),
    /// `BACKWARD [count|ALL]`.
    Backward(Option<usize>),
    /// `NEXT`.
    Next,
    /// `PRIOR`.
    Prior,
    /// `FIRST`.
    First,
    /// `LAST`.
    Last,
    /// `ABSOLUTE n`.
    Absolute(i64),
    /// `RELATIVE n`.
    Relative(i64),
}

/// A parsed cursor statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CursorCommand {
    /// `DECLARE name CURSOR [WITH HOLD] FOR query`.
    Declare {
        /// Cursor name.
        name: String,
        /// Whether `WITH HOLD` was written.
        with_hold: bool,
        /// Whether backward fetches are allowed (`SCROLL`, the default here).
        scroll: bool,
        /// Query text after `FOR`.
        query: String,
    },
    /// `FETCH ...` or `MOVE ...`.
    Fetch {
        /// Cursor name.
        name: String,
        /// Fetch direction.
        direction: FetchDirection,
        /// `true` for `MOVE`.
        move_only: bool,
    },
    /// `CLOSE name` or `CLOSE ALL`.
    Close {
        /// Cursor name, or `None` for `ALL`.
        name: Option<String>,
    },
}

/// Parses a cursor statement, returning `None` when `sql` is not one.
pub(crate) fn parse_cursor(sql: &str) -> Result<Option<CursorCommand>, String> {
    let text = sql.trim().trim_end_matches(';').trim();
    let upper = text.to_ascii_uppercase();
    if starts_with_word(&upper, "DECLARE") {
        return parse_declare(text).map(Some);
    }
    if starts_with_word(&upper, "FETCH") {
        return parse_fetch(text, false).map(Some);
    }
    if starts_with_word(&upper, "MOVE") {
        return parse_fetch(text, true).map(Some);
    }
    if starts_with_word(&upper, "CLOSE") {
        return parse_close(text).map(Some);
    }
    Ok(None)
}

fn starts_with_word(upper: &str, word: &str) -> bool {
    upper == word
        || upper
            .strip_prefix(word)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace()))
}

/// Finds a keyword at a word boundary and returns the byte offset after it.
fn after_keyword(text: &str, keyword: &str) -> Option<usize> {
    let upper = text.to_ascii_uppercase();
    let mut offset = 0;
    while let Some(index) = upper[offset..].find(keyword) {
        let start = offset + index;
        let end = start + keyword.len();
        let before_ok = start == 0
            || !upper.as_bytes()[start - 1].is_ascii_alphanumeric()
                && upper.as_bytes()[start - 1] != b'_';
        let after_ok = end == upper.len()
            || !upper.as_bytes()[end].is_ascii_alphanumeric() && upper.as_bytes()[end] != b'_';
        if before_ok && after_ok {
            return Some(end);
        }
        offset = end;
    }
    None
}

fn parse_declare(text: &str) -> Result<CursorCommand, String> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let name = tokens
        .get(1)
        .ok_or_else(|| "DECLARE CURSOR requires a cursor name".to_owned())?;
    let cursor_at = after_keyword(text, "CURSOR")
        .ok_or_else(|| "DECLARE requires the CURSOR keyword".to_owned())?;
    let rest = &text[cursor_at..];
    let with_hold = after_keyword(rest, "HOLD").is_some() && after_keyword(rest, "WITH").is_some();
    let for_at = after_keyword(rest, "FOR")
        .ok_or_else(|| "DECLARE CURSOR requires a FOR query".to_owned())?;
    let global_for = after_keyword(text, "FOR").unwrap_or(text.len());
    let scroll = !text[..global_for]
        .to_ascii_uppercase()
        .contains("NO SCROLL");
    let query = rest[for_at..].trim().to_owned();
    if query.is_empty() {
        return Err("DECLARE CURSOR requires a query after FOR".to_owned());
    }
    Ok(CursorCommand::Declare {
        name: normalize_name(name),
        with_hold,
        scroll,
        query,
    })
}

fn parse_fetch(text: &str, move_only: bool) -> Result<CursorCommand, String> {
    let tokens: Vec<&str> = text.split_whitespace().skip(1).collect();
    if tokens.is_empty() {
        return Err("FETCH requires a cursor name".to_owned());
    }
    let (direction_tokens, name) = match tokens
        .iter()
        .position(|token| token.eq_ignore_ascii_case("FROM") || token.eq_ignore_ascii_case("IN"))
    {
        Some(index) => {
            let name = tokens
                .get(index + 1)
                .ok_or_else(|| "FETCH requires a cursor name after FROM".to_owned())?;
            (&tokens[..index], *name)
        }
        None => {
            let name = tokens[tokens.len() - 1];
            (&tokens[..tokens.len() - 1], name)
        }
    };
    let direction = parse_direction(direction_tokens)?;
    Ok(CursorCommand::Fetch {
        name: normalize_name(name),
        direction,
        move_only,
    })
}

fn parse_direction(tokens: &[&str]) -> Result<FetchDirection, String> {
    let tokens: Vec<String> = tokens
        .iter()
        .map(|token| token.to_ascii_uppercase())
        .collect();
    let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
    match tokens.as_slice() {
        [] | ["FORWARD"] => Ok(FetchDirection::Forward(Some(1))),
        ["NEXT"] => Ok(FetchDirection::Next),
        ["PRIOR"] => Ok(FetchDirection::Prior),
        ["FORWARD", "ALL"] | ["ALL"] => Ok(FetchDirection::Forward(None)),
        ["FORWARD", count] => Ok(FetchDirection::Forward(Some(parse_count(count)?))),
        ["BACKWARD"] => Ok(FetchDirection::Backward(Some(1))),
        ["BACKWARD", "ALL"] => Ok(FetchDirection::Backward(None)),
        ["BACKWARD", count] => Ok(FetchDirection::Backward(Some(parse_count(count)?))),
        ["FIRST"] => Ok(FetchDirection::First),
        ["LAST"] => Ok(FetchDirection::Last),
        ["ABSOLUTE", count] => Ok(FetchDirection::Absolute(parse_signed(count)?)),
        ["RELATIVE", count] => Ok(FetchDirection::Relative(parse_signed(count)?)),
        [count] => Ok(FetchDirection::Forward(Some(parse_count(count)?))),
        other => Err(format!("unsupported FETCH direction: {}", other.join(" "))),
    }
}

fn parse_count(token: &str) -> Result<usize, String> {
    token
        .parse::<usize>()
        .map_err(|_| format!("invalid FETCH count: {token}"))
}

fn parse_signed(token: &str) -> Result<i64, String> {
    token
        .parse::<i64>()
        .map_err(|_| format!("invalid FETCH count: {token}"))
}

fn parse_close(text: &str) -> Result<CursorCommand, String> {
    let at = after_keyword(text, "CLOSE")
        .ok_or_else(|| "CLOSE requires a cursor name or ALL".to_owned())?;
    let rest = text[at..].trim();
    if rest.is_empty() {
        return Err("CLOSE requires a cursor name or ALL".to_owned());
    }
    if rest.eq_ignore_ascii_case("ALL") {
        Ok(CursorCommand::Close { name: None })
    } else {
        Ok(CursorCommand::Close {
            name: Some(normalize_name(rest)),
        })
    }
}

/// Folds a cursor name like an unquoted SQL identifier.
fn normalize_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        trimmed[1..trimmed.len() - 1].replace("\"\"", "\"")
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Moves a portal and returns the rows the move passed over.
///
/// `position` is the index of the next row a forward fetch returns, so it
/// runs from `0` (before the first row) to `len` (after the last row).
pub(crate) fn move_portal(
    portal: &mut Portal,
    direction: FetchDirection,
) -> Result<Vec<Vec<Datum>>, String> {
    let len = portal.rows.len();
    match direction {
        FetchDirection::Forward(count) => match count {
            Some(0) => Ok(current_row(portal)),
            Some(count) => {
                let end = portal.position.saturating_add(count).min(len);
                let rows = portal.rows[portal.position..end].to_vec();
                portal.position = end;
                Ok(rows)
            }
            None => {
                let rows = portal.rows[portal.position..].to_vec();
                portal.position = len;
                Ok(rows)
            }
        },
        FetchDirection::Backward(count) => match count {
            Some(0) => Ok(current_row(portal)),
            Some(count) => {
                let start = portal.position.saturating_sub(count);
                let mut rows: Vec<Vec<Datum>> = portal.rows[start..portal.position].to_vec();
                rows.reverse();
                portal.position = start;
                Ok(rows)
            }
            None => {
                let mut rows: Vec<Vec<Datum>> = portal.rows[..portal.position].to_vec();
                rows.reverse();
                portal.position = 0;
                Ok(rows)
            }
        },
        FetchDirection::Next => move_portal(portal, FetchDirection::Forward(Some(1))),
        FetchDirection::Prior => move_portal(portal, FetchDirection::Backward(Some(1))),
        FetchDirection::First => move_portal(portal, FetchDirection::Absolute(1)),
        FetchDirection::Last => move_portal(portal, FetchDirection::Absolute(-1)),
        FetchDirection::Absolute(target) => {
            if target == 0 {
                portal.position = 0;
                return Ok(Vec::new());
            }
            let index = absolute_position(target, len);
            if index >= len {
                portal.position = len;
                return Ok(Vec::new());
            }
            portal.position = index;
            move_portal(portal, FetchDirection::Forward(Some(1)))
        }
        FetchDirection::Relative(offset) => {
            if offset == 0 {
                return Ok(current_row(portal));
            }
            let base = i64::try_from(portal.position).unwrap_or(i64::MAX);
            let target = base.saturating_add(offset);
            if target <= 0 {
                portal.position = 0;
                return Ok(Vec::new());
            }
            let index = usize::try_from(target - 1).unwrap_or(len);
            if index >= len {
                portal.position = len;
                return Ok(Vec::new());
            }
            portal.position = index;
            move_portal(portal, FetchDirection::Forward(Some(1)))
        }
    }
}

/// Returns the row a portal is positioned on, if any.
fn current_row(portal: &Portal) -> Vec<Vec<Datum>> {
    if portal.position == 0 || portal.position > portal.rows.len() {
        return Vec::new();
    }
    vec![portal.rows[portal.position - 1].clone()]
}

/// Converts a 1-based (or negative, from the end) absolute position to an
/// index.
fn absolute_position(target: i64, len: usize) -> usize {
    if target > 0 {
        usize::try_from(target - 1).unwrap_or(len).min(len)
    } else if target < 0 {
        let from_end = usize::try_from(-target).unwrap_or(len);
        len.saturating_sub(from_end)
    } else {
        0
    }
}

/// Returns `true` when a fetch direction moves toward earlier rows.
pub(crate) fn is_backward(direction: FetchDirection) -> bool {
    match direction {
        FetchDirection::Backward(_) | FetchDirection::Prior | FetchDirection::Last => true,
        FetchDirection::Absolute(target) => target < 0,
        FetchDirection::Relative(offset) => offset < 0,
        FetchDirection::Forward(_) | FetchDirection::Next | FetchDirection::First => false,
    }
}

/// Drops non-held portals after a commit and keeps only the remaining rows of
/// held ones, returning how many portals were closed.
pub(crate) fn close_after_commit(portals: &mut HashMap<String, Portal>) -> usize {
    let before = portals.len();
    let mut held = HashMap::new();
    for (name, portal) in portals.drain() {
        if portal.with_hold {
            let mut portal = portal;
            portal.rows = portal
                .rows
                .split_off(portal.position.min(portal.rows.len()));
            portal.position = 0;
            held.insert(name, portal);
        }
    }
    *portals = held;
    before - portals.len()
}

/// Returns the approximate heap size of a datum.
pub(crate) fn datum_size(datum: &Datum) -> usize {
    const SLOT: usize = std::mem::size_of::<Datum>();
    SLOT + match datum {
        Datum::Null => 0,
        Datum::Text(value) | Datum::Json(value) | Datum::Jsonb(value) => value.len(),
        Datum::Bytea(value) => value.len(),
        Datum::Array(items) => items.iter().map(datum_size).sum(),
        _ => 0,
    }
}

/// Returns the approximate heap size of materialized rows.
pub(crate) fn rows_size(rows: &[Vec<Datum>]) -> usize {
    rows.iter()
        .map(|row| {
            std::mem::size_of::<Vec<Datum>>()
                + row
                    .iter()
                    .map(datum_size)
                    .fold(0usize, usize::saturating_add)
        })
        .fold(0usize, usize::saturating_add)
}
