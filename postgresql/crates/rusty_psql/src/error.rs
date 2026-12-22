//! PostgreSQL-style error rendering.
//!
//! Server errors are shown as `ERROR:  message` (two spaces, like psql)
//! followed by indented `DETAIL` and `HINT` lines. Connection failures are
//! prefixed with `psql: error: connection to server ...`.

use rusty_client::{ClientError, Notice};

/// Renders a client or server error for the terminal.
#[must_use]
pub fn render_client_error(error: &ClientError) -> String {
    match error {
        ClientError::Db {
            severity,
            message,
            detail,
            hint,
            ..
        } => render_message(severity, message, detail.as_deref(), hint.as_deref()),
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

/// Renders a server notice.
#[must_use]
pub fn render_notice(notice: &Notice) -> String {
    render_message(
        &notice.severity,
        &notice.message,
        notice.detail.as_deref(),
        notice.hint.as_deref(),
    )
}

fn render_message(
    severity: &str,
    message: &str,
    detail: Option<&str>,
    hint: Option<&str>,
) -> String {
    let severity = if severity.is_empty() {
        "ERROR"
    } else {
        severity
    };
    let mut text = format!("{severity}:  {message}");
    if let Some(detail) = detail {
        text.push_str("\nDETAIL:  ");
        text.push_str(detail);
    }
    if let Some(hint) = hint {
        text.push_str("\nHINT:  ");
        text.push_str(hint);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_error_with_detail_and_hint() {
        let error = ClientError::Db {
            severity: "ERROR".to_owned(),
            code: "42P01".to_owned(),
            message: "relation \"nope\" does not exist".to_owned(),
            detail: Some("there is no such table".to_owned()),
            hint: Some("create it first".to_owned()),
        };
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
        };
        assert_eq!(
            render_client_error(&error),
            "FATAL:  password authentication failed"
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
        };
        assert_eq!(
            render_notice(&notice),
            "NOTICE:  table will be created\nDETAIL:  detail"
        );
    }
}
