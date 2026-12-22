//! Incremental SQL statement splitting.
//!
//! Interactive input arrives one line at a time, but a statement is only
//! complete at a semicolon that is not inside a string, a quoted identifier, a
//! dollar-quoted body or a comment. [`StatementSplitter`] keeps the scanner
//! state across lines so a multi-line statement can be accumulated.
//!
//! The splitter does not parse SQL: it only tracks enough lexical state to
//! find statement boundaries. Statements are returned verbatim, including
//! their terminating semicolon and any leading whitespace.

/// Scanner state carried between input lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum State {
    /// Ordinary SQL text.
    #[default]
    Normal,
    /// Inside a `'...'` string.
    SingleQuote,
    /// Inside an `E'...'` string, where backslash escapes the next character.
    EscapeString,
    /// Inside a `"..."` quoted identifier.
    DoubleQuote,
    /// Inside a `$tag$ ... $tag$` body; holds the opening delimiter.
    DollarQuote(String),
    /// Inside a `-- ...` comment.
    LineComment,
    /// Inside a `/* ... */` comment; holds the nesting depth.
    BlockComment(usize),
}

/// Accumulates SQL text and yields complete statements.
///
/// Feed each input line to [`StatementSplitter::feed`], execute every returned
/// statement, and call [`StatementSplitter::finish`] at end of input to obtain
/// a trailing statement that was never terminated by a semicolon.
#[derive(Clone, Debug, Default)]
pub struct StatementSplitter {
    current: String,
    state: State,
}

impl StatementSplitter {
    /// Creates an empty splitter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `input` and returns every statement completed by it.
    ///
    /// A line may complete more than one statement. Returned statements are
    /// not trimmed.
    pub fn feed(&mut self, input: &str) -> Vec<String> {
        let mut statements = Vec::new();
        let bytes = input.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let byte = bytes[i];
            match self.state {
                State::Normal => {
                    if byte == b'-' && bytes.get(i + 1) == Some(&b'-') {
                        self.current.push_str("--");
                        self.state = State::LineComment;
                        i += 2;
                    } else if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        self.current.push_str("/*");
                        self.state = State::BlockComment(1);
                        i += 2;
                    } else if byte == b'\'' {
                        self.current.push('\'');
                        if is_escape_prefix(&self.current[..self.current.len() - 1]) {
                            self.state = State::EscapeString;
                        } else {
                            self.state = State::SingleQuote;
                        }
                        i += 1;
                    } else if byte == b'"' {
                        self.current.push('"');
                        self.state = State::DoubleQuote;
                        i += 1;
                    } else if byte == b'$' {
                        if let Some(tag) = dollar_tag(&input[i..]) {
                            self.current.push_str(tag);
                            self.state = State::DollarQuote(tag.to_owned());
                            i += tag.len();
                        } else {
                            self.current.push('$');
                            i += 1;
                        }
                    } else if byte == b';' {
                        self.current.push(';');
                        statements.push(std::mem::take(&mut self.current));
                        i += 1;
                    } else {
                        let ch = next_char(&input[i..]);
                        self.current.push(ch);
                        i += ch.len_utf8();
                    }
                }
                State::SingleQuote => {
                    let ch = next_char(&input[i..]);
                    self.current.push(ch);
                    if byte == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            self.current.push('\'');
                            i += 2;
                            continue;
                        }
                        self.state = State::Normal;
                        i += 1;
                    } else {
                        i += ch.len_utf8();
                    }
                }
                State::EscapeString => {
                    let ch = next_char(&input[i..]);
                    if byte == b'\\' {
                        self.current.push('\\');
                        if let Some(next) = &input[i + 1..].chars().next() {
                            self.current.push(*next);
                            i += 1 + next.len_utf8();
                        } else {
                            i += 1;
                        }
                    } else if byte == b'\'' {
                        self.current.push('\'');
                        if bytes.get(i + 1) == Some(&b'\'') {
                            self.current.push('\'');
                            i += 2;
                            continue;
                        }
                        self.state = State::Normal;
                        i += 1;
                    } else {
                        self.current.push(ch);
                        i += ch.len_utf8();
                    }
                }
                State::DoubleQuote => {
                    let ch = next_char(&input[i..]);
                    self.current.push(ch);
                    if byte == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            self.current.push('"');
                            i += 2;
                            continue;
                        }
                        self.state = State::Normal;
                        i += 1;
                    } else {
                        i += ch.len_utf8();
                    }
                }
                State::DollarQuote(ref tag) => {
                    if byte == b'$' && input[i..].starts_with(tag.as_str()) {
                        let tag = tag.clone();
                        self.current.push_str(&tag);
                        i += tag.len();
                        self.state = State::Normal;
                    } else {
                        let ch = next_char(&input[i..]);
                        self.current.push(ch);
                        i += ch.len_utf8();
                    }
                }
                State::LineComment => {
                    let ch = next_char(&input[i..]);
                    self.current.push(ch);
                    if byte == b'\n' {
                        self.state = State::Normal;
                    }
                    i += ch.len_utf8();
                }
                State::BlockComment(depth) => {
                    if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        self.current.push_str("/*");
                        self.state = State::BlockComment(depth + 1);
                        i += 2;
                    } else if byte == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        self.current.push_str("*/");
                        i += 2;
                        if depth <= 1 {
                            self.state = State::Normal;
                        } else {
                            self.state = State::BlockComment(depth - 1);
                        }
                    } else {
                        let ch = next_char(&input[i..]);
                        self.current.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
        }
        statements
    }

    /// Returns the pending statement at end of input, if it is not blank.
    ///
    /// The scanner state is left as-is; callers normally discard the splitter
    /// afterwards.
    pub fn finish(&mut self) -> Option<String> {
        if self.current.trim().is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.current))
        }
    }

    /// Whether no statement text is pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.current.trim().is_empty()
    }

    /// The pending text, including any incomplete statement.
    #[must_use]
    pub fn pending(&self) -> &str {
        &self.current
    }
}

/// Splits a complete SQL script into statements.
///
/// A trailing statement without a semicolon is included when it is not blank.
#[must_use]
pub fn split_statements(input: &str) -> Vec<String> {
    let mut splitter = StatementSplitter::new();
    let mut statements = splitter.feed(input);
    if let Some(tail) = splitter.finish() {
        statements.push(tail);
    }
    statements
}

fn next_char(text: &str) -> char {
    text.chars().next().unwrap_or('\0')
}

/// Recognises the `E` prefix of an escape string.
///
/// The `E` must be a standalone token prefix, not the end of an identifier or a
/// word separated by whitespace.
fn is_escape_prefix(prefix: &str) -> bool {
    let mut chars = prefix.chars().rev();
    match (chars.next(), chars.next()) {
        (Some('E' | 'e'), Some(previous)) => !(previous.is_alphanumeric() || previous == '_'),
        (Some('E' | 'e'), None) => true,
        _ => false,
    }
}

/// Returns the dollar-quote delimiter starting at `text`, if any.
///
/// The delimiter is `$$` or `$tag$` where `tag` is a SQL identifier.
fn dollar_tag(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('$')?;
    let end = rest.find('$')?;
    let tag = &rest[..end];
    let valid = tag.is_empty()
        || tag
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && tag
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if valid { Some(&text[..end + 2]) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_statement() {
        assert_eq!(split_statements("SELECT 1;"), vec!["SELECT 1;"]);
    }

    #[test]
    fn multiple_statements_on_one_line() {
        assert_eq!(
            split_statements("SELECT 1; SELECT 2;"),
            vec!["SELECT 1;", " SELECT 2;"]
        );
    }

    #[test]
    fn semicolon_in_single_quotes_is_not_a_boundary() {
        assert_eq!(
            split_statements("SELECT ';' AS semi;"),
            vec!["SELECT ';' AS semi;"]
        );
    }

    #[test]
    fn doubled_quote_stays_in_string() {
        assert_eq!(
            split_statements("SELECT 'it''s; fine';"),
            vec!["SELECT 'it''s; fine';"]
        );
    }

    #[test]
    fn double_quoted_identifier_can_contain_semicolon() {
        assert_eq!(
            split_statements("SELECT 1 AS \"a;b\";"),
            vec!["SELECT 1 AS \"a;b\";"]
        );
    }

    #[test]
    fn dollar_quoted_body_ignores_semicolons() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $body$ SELECT 1; $body$ LANGUAGE sql;";
        assert_eq!(split_statements(sql), vec![sql]);
    }

    #[test]
    fn empty_dollar_quote() {
        assert_eq!(split_statements("SELECT $$a;b$$;"), vec!["SELECT $$a;b$$;"]);
    }

    #[test]
    fn line_comment_semicolon_is_ignored() {
        assert_eq!(
            split_statements("SELECT 1 -- one; two\n;"),
            vec!["SELECT 1 -- one; two\n;"]
        );
    }

    #[test]
    fn nested_block_comments() {
        let sql = "SELECT /* outer /* inner; */ still; */ 1;";
        assert_eq!(split_statements(sql), vec![sql]);
    }

    #[test]
    fn escape_string_backslash_quote() {
        assert_eq!(
            split_statements("SELECT E'it\\'s;';"),
            vec!["SELECT E'it\\'s;';"]
        );
    }

    #[test]
    fn statement_spanning_lines() {
        let mut splitter = StatementSplitter::new();
        assert!(splitter.feed("SELECT 1,\n").is_empty());
        assert!(!splitter.is_empty());
        assert_eq!(splitter.feed(" 2;\n"), vec!["SELECT 1,\n 2;"]);
        assert!(splitter.is_empty());
    }

    #[test]
    fn finish_returns_unterminated_statement() {
        let mut splitter = StatementSplitter::new();
        assert!(splitter.feed("SELECT 1").is_empty());
        assert_eq!(splitter.finish().as_deref(), Some("SELECT 1"));
        assert!(splitter.finish().is_none());
    }

    #[test]
    fn whitespace_only_input_is_not_a_statement() {
        let mut splitter = StatementSplitter::new();
        assert!(splitter.feed("   \n").is_empty());
        assert!(splitter.finish().is_none());
    }

    #[test]
    fn dollar_tag_rejects_positional_parameter() {
        assert_eq!(dollar_tag("$1"), None);
        assert_eq!(dollar_tag("$tag$ body"), Some("$tag$"));
        assert_eq!(dollar_tag("$$ body"), Some("$$"));
    }

    #[test]
    fn escape_prefix_rules() {
        assert!(is_escape_prefix("SELECT E"));
        assert!(is_escape_prefix("=e"));
        assert!(!is_escape_prefix("SELECT "));
        assert!(!is_escape_prefix("name"));
        assert!(!is_escape_prefix("SELECT E "));
    }
}
