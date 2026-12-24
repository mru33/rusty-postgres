//! PostgreSQL-style error rendering.
//!
//! Server errors are shown as `ERROR:  message` (two spaces, like psql)
//! followed by indented `DETAIL` and `HINT` lines. Connection failures are
//! prefixed with `psql: error: connection to server ...`.
//!
//! [`render_client_error_with`] implements psql's `VERBOSITY` settings
//! (`default`, `terse`, `verbose`, `sqlstate`) and prints the `LINE n:` query
//! excerpt with a caret when the server reports an error position.

use rusty_client::{ClientError, Notice};

/// Default verbosity used when `VERBOSITY` is not set.
pub const DEFAULT_VERBOSITY: &str = "default";

/// Renders a client or server error for the terminal.
#[must_use]
pub fn render_client_error(error: &ClientError) -> String {
    render_client_error_with(error, None, DEFAULT_VERBOSITY)
}

/// Renders a client or server error for the terminal at the given verbosity.
///
/// `query` is the SQL text the error came from; it is used to render the
/// `LINE n:` excerpt and caret for errors that carry a character position.
#[must_use]
pub fn render_client_error_with(
    error: &ClientError,
    query: Option<&str>,
    verbosity: &str,
) -> String {
    match error {
        ClientError::Db {
            severity,
            code,
            message,
            detail,
            hint,
            position,
            context,
            location,
        } => render_message(
            MessageParts {
                severity,
                code,
                message,
                detail: detail.as_deref(),
                hint: hint.as_deref(),
                position: *position,
                context: context.as_deref(),
                location: location.as_deref(),
            },
            query,
            verbosity,
        ),
        other => other.to_string(),
    }
}

/// Renders a connection failure in psql's style.
#[must_use]
pub fn render_connection_error(host: &str, port: u16, error: &ClientError) -> String {
    let cause = match error {
        ClientError::Db {
            severity, message, ..
        } => format!("{severity}:  {message}"),
        other => other.to_string(),
    };
    format!("psql: error: connection to server at \"{host}\", port {port} failed: {cause}")
}

/// Renders a server notice using the default verbosity.
#[must_use]
pub fn render_notice(notice: &Notice) -> String {
    render_notice_with(notice, None, DEFAULT_VERBOSITY)
}

/// Renders a server notice at the given verbosity.
#[must_use]
pub fn render_notice_with(notice: &Notice, query: Option<&str>, verbosity: &str) -> String {
    render_message(
        MessageParts {
            severity: &notice.severity,
            code: &notice.code,
            message: &notice.message,
            detail: notice.detail.as_deref(),
            hint: notice.hint.as_deref(),
            position: notice.position,
            context: notice.context.as_deref(),
            location: notice.location.as_deref(),
        },
        query,
        verbosity,
    )
}

struct MessageParts<'a> {
    severity: &'a str,
    code: &'a str,
    message: &'a str,
    detail: Option<&'a str>,
    hint: Option<&'a str>,
    position: Option<i32>,
    context: Option<&'a str>,
    location: Option<&'a str>,
}

fn render_message(parts: MessageParts<'_>, query: Option<&str>, verbosity: &str) -> String {
    let severity = if parts.severity.is_empty() {
        "ERROR"
    } else {
        parts.severity
    };
    let verbosity = normalize_verbosity(verbosity);
    let mut text = match verbosity {
        "sqlstate" => format!("{severity}:  {}", parts.code),
        "terse" => format!("{severity}:  {}", parts.message),
        "verbose" => {
            if parts.code.is_empty() {
                format!("{severity}:  {}", parts.message)
            } else {
                format!("{severity}:  {}: {}", parts.code, parts.message)
            }
        }
        _ => format!("{severity}:  {}", parts.message),
    };
    if matches!(verbosity, "terse" | "sqlstate") {
        return text;
    }
    if let (Some(position), Some(query)) = (parts.position, query) {
        if let Some(pointer) = format_line_pointer(query, position) {
            text.push('\n');
            text.push_str(&pointer);
        }
    }
    if let Some(detail) = parts.detail {
        text.push_str("\nDETAIL:  ");
        text.push_str(detail);
    }
    if let Some(hint) = parts.hint {
        text.push_str("\nHINT:  ");
        text.push_str(hint);
    }
    if let Some(context) = parts.context {
        text.push_str("\nCONTEXT:  ");
        text.push_str(context);
    }
    if verbosity == "verbose" {
        if let Some(location) = parts.location {
            text.push_str("\nLOCATION:  ");
            text.push_str(location);
        }
    }
    text
}

/// Normalises a `VERBOSITY` variable value.
///
/// Unknown values behave like `default`, matching psql's lenient handling of
/// the variable.
#[must_use]
pub fn normalize_verbosity(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "terse" => "terse",
        "verbose" => "verbose",
        "sqlstate" => "sqlstate",
        _ => "default",
    }
}

/// Builds psql's `LINE n: ...` excerpt and caret for a 1-based character
/// position in `query`.
#[must_use]
pub fn format_line_pointer(query: &str, position: i32) -> Option<String> {
    if position <= 0 {
        return None;
    }
    let chars: Vec<char> = query.chars().collect();
    let target = (position as usize) - 1;
    if target > chars.len() {
        return None;
    }
    let mut line_start = 0usize;
    let mut line_number = 1usize;
    for (index, ch) in chars.iter().enumerate() {
        if index == target {
            break;
        }
        if *ch == '\n' {
            line_start = index + 1;
            line_number += 1;
        }
    }
    let line_end = chars[line_start..]
        .iter()
        .position(|ch| *ch == '\n')
        .map_or(chars.len(), |offset| line_start + offset);
    let line_text: String = chars[line_start..line_end].iter().collect();
    let prefix = format!("LINE {line_number}: ");
    let column = target.saturating_sub(line_start);
    let caret_indent = " ".repeat(prefix.chars().count() + column);
    Some(format!("{prefix}{line_text}\n{caret_indent}^"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_error() -> ClientError {
        ClientError::Db {
            severity: "ERROR".to_owned(),
            code: "42P01".to_owned(),
            message: "relation \"nope\" does not exist".to_owned(),
            detail: Some("there is no such table".to_owned()),
            hint: Some("create it first".to_owned()),
            position: None,
            context: None,
            location: None,
        }
    }

    #[test]
    fn server_error_with_detail_and_hint() {
        let error = db_error();
        assert_eq!(
            render_client_error(&error),
            "ERROR:  relation \"nope\" does not exist\n\
             DETAIL:  there is no such table\n\
             HINT:  create it first"
        );
    }

    #[test]
    fn server_error_without_detail() {
        let error = ClientError::Db {
            severity: "FATAL".to_owned(),
            code: "28P01".to_owned(),
            message: "password authentication failed".to_owned(),
            detail: None,
            hint: None,
            position: None,
            context: None,
            location: None,
        };
        assert_eq!(
            render_client_error(&error),
            "FATAL:  password authentication failed"
        );
    }

    #[test]
    fn verbosity_modes_match_psql() {
        let error = ClientError::Db {
            severity: "ERROR".to_owned(),
            code: "42P01".to_owned(),
            message: "relation \"nope\" does not exist".to_owned(),
            detail: None,
            hint: None,
            position: None,
            context: None,
            location: Some("parserOpenTable, parse_relation.c:1498".to_owned()),
        };
        assert_eq!(
            render_client_error_with(&error, None, "terse"),
            "ERROR:  relation \"nope\" does not exist"
        );
        assert_eq!(
            render_client_error_with(&error, None, "sqlstate"),
            "ERROR:  42P01"
        );
        assert_eq!(
            render_client_error_with(&error, None, "verbose"),
            "ERROR:  42P01: relation \"nope\" does not exist\n\
             LOCATION:  parserOpenTable, parse_relation.c:1498"
        );
        assert_eq!(
            render_client_error_with(&error, None, "unknown"),
            "ERROR:  relation \"nope\" does not exist"
        );
    }

    #[test]
    fn error_position_renders_line_and_caret() {
        let error = ClientError::Db {
            severity: "ERROR".to_owned(),
            code: "42P01".to_owned(),
            message: "relation \"missing_tbl\" does not exist".to_owned(),
            detail: None,
            hint: None,
            position: Some(15),
            context: None,
            location: None,
        };
        assert_eq!(
            render_client_error_with(&error, Some("SELECT * FROM missing_tbl"), "default"),
            "ERROR:  relation \"missing_tbl\" does not exist\n\
             LINE 1: SELECT * FROM missing_tbl\n\
             \x20                     ^"
        );
        let multiline = format_line_pointer("SELECT 1;\nSELECT * FROM missing_tbl", 25)
            .expect("pointer on second line");
        assert_eq!(
            multiline,
            "LINE 2: SELECT * FROM missing_tbl\n\
             \x20                     ^"
        );
    }

    #[test]
    fn context_is_printed_and_verbose_adds_location() {
        let error = ClientError::Db {
            severity: "ERROR".to_owned(),
            code: "P0001".to_owned(),
            message: "oops".to_owned(),
            detail: Some("det".to_owned()),
            hint: Some("hint".to_owned()),
            position: None,
            context: Some("PL/pgSQL function inline_code_block line 1 at RAISE".to_owned()),
            location: Some("exec_stmt_raise, pl_exec.c:3925".to_owned()),
        };
        assert_eq!(
            render_client_error(&error),
            "ERROR:  oops\nDETAIL:  det\nHINT:  hint\n\
             CONTEXT:  PL/pgSQL function inline_code_block line 1 at RAISE"
        );
        assert!(
            render_client_error_with(&error, None, "verbose")
                .ends_with("LOCATION:  exec_stmt_raise, pl_exec.c:3925")
        );
    }

    #[test]
    fn connection_error_mentions_host_and_port() {
        let error = ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "Connection refused",
        ));
        let text = render_connection_error("127.0.0.1", 5432, &error);
        assert!(
            text.starts_with(
                "psql: error: connection to server at \"127.0.0.1\", port 5432 failed:"
            )
        );
        assert!(text.contains("Connection refused"));
    }

    #[test]
    fn connection_error_uses_server_severity() {
        let error = ClientError::Db {
            severity: "FATAL".to_owned(),
            code: "3D000".to_owned(),
            message: "database \"nope\" does not exist".to_owned(),
            detail: None,
            hint: None,
            position: None,
            context: None,
            location: None,
        };
        assert_eq!(
            render_connection_error("db", 5432, &error),
            "psql: error: connection to server at \"db\", port 5432 failed: \
             FATAL:  database \"nope\" does not exist"
        );
    }

    #[test]
    fn non_database_errors_use_their_display() {
        assert_eq!(
            render_client_error(&ClientError::Unsupported("COPY".to_owned())),
            "unsupported: COPY"
        );
    }

    #[test]
    fn notices_have_detail_and_hint() {
        let notice = Notice {
            severity: "NOTICE".to_owned(),
            code: "00000".to_owned(),
            message: "table will be created".to_owned(),
            detail: Some("detail".to_owned()),
            hint: None,
            position: None,
            context: None,
            location: None,
        };
        assert_eq!(
            render_notice(&notice),
            "NOTICE:  table will be created\nDETAIL:  detail"
        );
        assert_eq!(
            render_notice_with(&notice, None, "terse"),
            "NOTICE:  table will be created"
        );
    }
}
