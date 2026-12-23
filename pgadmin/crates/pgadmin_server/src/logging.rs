//! One-line structured request logging.
//!
//! Each record is a compact JSON object with `ts` (Unix seconds), `method`,
//! `path` (never the query string), `status`, `duration_ms`, `request_id` and
//! `user` when a session is present. Query text, request bodies, passwords and
//! cookie values are never logged.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::http::Request;
use crate::json::Value;

#[derive(Clone)]
enum Sink {
    Stderr,
    Buffer(Arc<Mutex<Vec<u8>>>),
    Disabled,
}

/// Writes structured request records.
#[derive(Clone)]
pub struct RequestLog {
    sink: Sink,
}

impl RequestLog {
    /// Logs to standard error.
    pub fn stderr() -> Self {
        Self { sink: Sink::Stderr }
    }

    /// Logs into an in-memory buffer, returning the shared buffer for tests.
    pub fn buffer() -> (Self, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                sink: Sink::Buffer(Arc::clone(&buffer)),
            },
            buffer,
        )
    }

    /// Discards records.
    pub fn disabled() -> Self {
        Self {
            sink: Sink::Disabled,
        }
    }

    /// Records one completed request.
    pub fn record(&self, request: &Request, status: u16, duration: Duration) {
        let line = self.line(request, status, duration);
        match &self.sink {
            Sink::Stderr => {
                let _ = writeln!(std::io::stderr().lock(), "{line}");
            }
            Sink::Buffer(buffer) => {
                if let Ok(mut guard) = buffer.lock() {
                    let _ = writeln!(guard, "{line}");
                }
            }
            Sink::Disabled => {}
        }
    }

    /// Builds the JSON record without writing it.
    pub fn line(&self, request: &Request, status: u16, duration: Duration) -> String {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_secs())
            .unwrap_or(0);
        let mut fields = vec![
            ("ts".to_owned(), Value::from(timestamp)),
            ("method".to_owned(), Value::from(request.method.as_str())),
            ("path".to_owned(), Value::from(request.path.as_str())),
            ("status".to_owned(), Value::from(u64::from(status))),
            (
                "duration_ms".to_owned(),
                Value::from(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
            ),
            (
                "request_id".to_owned(),
                Value::from(request.request_id.as_str()),
            ),
        ];
        if let Some(user) = request
            .session
            .as_ref()
            .map(|session| session.user.as_str())
        {
            fields.push(("user".to_owned(), Value::from(user)));
        }
        Value::object(fields).to_json()
    }
}

impl std::fmt::Debug for RequestLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sink = match &self.sink {
            Sink::Stderr => "stderr",
            Sink::Buffer(_) => "buffer",
            Sink::Disabled => "disabled",
        };
        f.debug_struct("RequestLog").field("sink", &sink).finish()
    }
}

impl Default for RequestLog {
    fn default() -> Self {
        Self::stderr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_line_redacts_query_cookie_and_body() {
        let raw = b"POST /api/query?token=query-secret HTTP/1.1\r\nHost: x\r\nCookie: pgadmin_session=cookie-secret\r\nContent-Length: 16\r\n\r\n{\"password\":\"x\"}";
        let mut request = Request::parse(raw).expect("request");
        request.request_id = "req-123".to_owned();
        let sessions = crate::session::SessionStore::with_default_ttl();
        request.session = Some(sessions.create_for(1, "alice", crate::users::Role::Admin, 0));

        let log = RequestLog::disabled();
        let line = log.line(&request, 400, Duration::from_millis(12));
        assert!(!line.contains("query-secret"), "{line}");
        assert!(!line.contains("cookie-secret"), "{line}");
        assert!(!line.contains("password"), "{line}");
        assert!(!line.contains('?'), "{line}");
        assert!(line.contains("\"path\":\"/api/query\""));
        assert!(line.contains("\"user\":\"alice\""));
        assert!(line.contains("\"request_id\":\"req-123\""));
        assert!(line.contains("\"status\":400"));
        assert!(line.contains("\"duration_ms\":12"));
        assert!(!line.contains('\n'));
    }
}
