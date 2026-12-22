//! Connection-string parsing.
//!
//! Two forms are understood:
//!
//! - URLs: `postgres://user:pass@host:port/db?sslmode=disable`
//! - keyword/value DSNs: `host=localhost port=5432 user=alice password='s e c'`
//!
//! Passwords are never included in [`Debug`] or [`Display`] output.

use std::collections::BTreeMap;
use std::fmt;

use rusty_client::{ClientOptions, SslMode};

use crate::BenchError;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 5432;
const DEFAULT_USER: &str = "postgres";

/// A parsed PostgreSQL connection string.
#[derive(Clone, PartialEq, Eq)]
pub struct Dsn {
    /// Host name, IP address, or a Unix-domain socket path.
    pub host: String,
    /// TCP port (ignored for Unix-domain sockets).
    pub port: u16,
    /// Role name.
    pub user: String,
    /// Password, if one was supplied.
    pub password: Option<String>,
    /// Database name, if one was supplied.
    pub database: Option<String>,
    /// Additional `key=value` parameters (for example `sslmode`).
    pub params: BTreeMap<String, String>,
}

impl Default for Dsn {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            user: DEFAULT_USER.to_owned(),
            password: None,
            database: None,
            params: BTreeMap::new(),
        }
    }
}

impl Dsn {
    /// Parses a URL or keyword/value connection string.
    ///
    /// An empty string, a bad port, or an unterminated quoted value is a
    /// [`BenchError::Parse`] error. Error messages never echo the input, so a
    /// password cannot leak through them.
    pub fn parse(input: &str) -> Result<Self, BenchError> {
        let input = input.trim();
        if input.is_empty() {
            return Err(BenchError::Parse("empty connection string".to_owned()));
        }
        if input.starts_with("postgres://") || input.starts_with("postgresql://") {
            Self::parse_url(input)
        } else {
            Self::parse_keywords(input)
        }
    }

    fn parse_url(input: &str) -> Result<Self, BenchError> {
        let rest = input
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(input);
        let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => (userinfo, hostport),
            None => ("", authority),
        };

        let (user, password) = match userinfo.split_once(':') {
            Some((user, password)) => (user, non_empty(password)),
            None => (userinfo, None),
        };
        let (host, port) = parse_host_port(hostport)?;

        let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
        let database = non_empty(path).map(str::to_owned);

        let mut params = BTreeMap::new();
        let mut password = password.map(str::to_owned);
        if !query.is_empty() {
            for pair in query.split('&').filter(|pair| !pair.is_empty()) {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                if key == "password" {
                    password = non_empty(value).map(str::to_owned);
                } else if key == "dbname" || key == "database" {
                    // Handled below through the database field.
                    params.insert("dbname".to_owned(), value.to_owned());
                } else {
                    params.insert(key.to_owned(), value.to_owned());
                }
            }
        }
        let database = database.or_else(|| params.remove("dbname"));

        Ok(Self {
            host,
            port,
            user: if user.is_empty() {
                DEFAULT_USER.to_owned()
            } else {
                user.to_owned()
            },
            password,
            database,
            params,
        })
    }

    fn parse_keywords(input: &str) -> Result<Self, BenchError> {
        let mut dsn = Self::default();
        for token in tokenize(input)? {
            let (key, value) = token.split_once('=').ok_or_else(|| {
                BenchError::Parse(format!(
                    "expected key=value in connection string, found {token:?}"
                ))
            })?;
            match key {
                "host" | "hostaddr" => dsn.host = value.to_owned(),
                "port" => dsn.port = parse_port(value)?,
                "user" => dsn.user = value.to_owned(),
                "password" => dsn.password = non_empty(value).map(str::to_owned),
                "dbname" | "database" => {
                    dsn.database = non_empty(value).map(str::to_owned);
                }
                other => {
                    dsn.params.insert(other.to_owned(), value.to_owned());
                }
            }
        }
        Ok(dsn)
    }

    /// Converts this DSN into [`ClientOptions`].
    ///
    /// `sslmode` and `connect_timeout` are honoured when present. Unknown
    /// parameters are ignored.
    pub fn to_client_options(&self) -> ClientOptions {
        let mut options = ClientOptions::new(&self.user)
            .with_host(&self.host)
            .with_port(self.port);
        if let Some(database) = &self.database {
            options = options.with_database(database);
        }
        if let Some(password) = &self.password {
            options = options.with_password(password);
        }
        if let Some(application_name) = self.params.get("application_name") {
            options = options.with_application_name(application_name);
        }
        if let Some(timeout) = self
            .params
            .get("connect_timeout")
            .and_then(|value| value.parse::<u64>().ok())
        {
            options = options.with_connect_timeout(std::time::Duration::from_secs(timeout));
        }
        options = options.with_sslmode(match self.params.get("sslmode").map(String::as_str) {
            Some("disable") => SslMode::Disable,
            Some("require") => SslMode::Require,
            _ => SslMode::Prefer,
        });
        options
    }

    /// A log-safe rendering without the password.
    pub fn display_safe(&self) -> String {
        format!("{self}")
    }
}

impl fmt::Debug for Dsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dsn")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("database", &self.database)
            .field("params", &self.params)
            .finish()
    }
}

impl fmt::Display for Dsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "postgres://{}@{}:{}", self.user, self.host, self.port)?;
        if let Some(database) = &self.database {
            write!(f, "/{database}")?;
        }
        Ok(())
    }
}

fn non_empty(value: &str) -> Option<&str> {
    if value.is_empty() { None } else { Some(value) }
}

fn parse_port(value: &str) -> Result<u16, BenchError> {
    value
        .parse::<u16>()
        .map_err(|_| BenchError::Parse(format!("invalid port {value:?}")))
}

fn parse_host_port(hostport: &str) -> Result<(String, u16), BenchError> {
    if hostport.is_empty() {
        return Ok((DEFAULT_HOST.to_owned(), DEFAULT_PORT));
    }

    // Bracketed IPv6 literal, optionally followed by :port.
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| BenchError::Parse("unterminated IPv6 address".to_owned()))?;
        let port = match tail.strip_prefix(':') {
            Some(port) if !port.is_empty() => parse_port(port)?,
            _ => DEFAULT_PORT,
        };
        return Ok((host.to_owned(), port));
    }

    match hostport.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Ok((
            host.to_owned(),
            if port.is_empty() {
                DEFAULT_PORT
            } else {
                parse_port(port)?
            },
        )),
        Some((_, _)) => Err(BenchError::Parse(
            "empty host in connection string".to_owned(),
        )),
        None => Ok((hostport.to_owned(), DEFAULT_PORT)),
    }
}

/// Splits a keyword/value DSN, honouring single quotes and backslash escapes.
fn tokenize(input: &str) -> Result<Vec<String>, BenchError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quoted = false;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                quoted = !quoted;
                in_token = true;
            }
            '\\' if quoted => match chars.next() {
                Some(escaped) => current.push(escaped),
                None => {
                    return Err(BenchError::Parse(
                        "trailing backslash in quoted value".to_owned(),
                    ));
                }
            },
            ch if ch.is_whitespace() && !quoted => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            ch => {
                current.push(ch);
                in_token = true;
            }
        }
    }

    if quoted {
        return Err(BenchError::Parse(
            "unterminated quoted value in connection string".to_owned(),
        ));
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_url_with_everything() {
        let dsn = Dsn::parse("postgres://alice:secret@db.example:6543/app").unwrap();
        assert_eq!(dsn.host, "db.example");
        assert_eq!(dsn.port, 6543);
        assert_eq!(dsn.user, "alice");
        assert_eq!(dsn.password.as_deref(), Some("secret"));
        assert_eq!(dsn.database.as_deref(), Some("app"));
    }

    #[test]
    fn parses_url_without_password_or_database() {
        let dsn = Dsn::parse("postgresql://bob@localhost").unwrap();
        assert_eq!(dsn.user, "bob");
        assert_eq!(dsn.host, "localhost");
        assert_eq!(dsn.port, 5432);
        assert!(dsn.password.is_none());
        assert!(dsn.database.is_none());
    }

    #[test]
    fn parses_url_defaults() {
        let dsn = Dsn::parse("postgres://").unwrap();
        assert_eq!(dsn.host, DEFAULT_HOST);
        assert_eq!(dsn.port, DEFAULT_PORT);
        assert_eq!(dsn.user, DEFAULT_USER);
    }

    #[test]
    fn parses_bracketed_ipv6() {
        let dsn = Dsn::parse("postgres://alice@[::1]:6543/app").unwrap();
        assert_eq!(dsn.host, "::1");
        assert_eq!(dsn.port, 6543);
    }

    #[test]
    fn parses_url_query_parameters() {
        let dsn = Dsn::parse("postgres://alice@localhost/app?sslmode=disable&password=hidden&x=1")
            .unwrap();
        assert_eq!(
            dsn.params.get("sslmode").map(String::as_str),
            Some("disable")
        );
        assert_eq!(dsn.params.get("x").map(String::as_str), Some("1"));
        assert_eq!(dsn.password.as_deref(), Some("hidden"));
        assert!(!dsn.params.contains_key("password"));
    }

    #[test]
    fn parses_keyword_dsn() {
        let dsn =
            Dsn::parse("host=localhost port=6543 user=alice password=secret dbname=app").unwrap();
        assert_eq!(dsn.host, "localhost");
        assert_eq!(dsn.port, 6543);
        assert_eq!(dsn.user, "alice");
        assert_eq!(dsn.password.as_deref(), Some("secret"));
        assert_eq!(dsn.database.as_deref(), Some("app"));
    }

    #[test]
    fn parses_quoted_keyword_value() {
        let dsn = Dsn::parse("host='my host' password='a b\\'c' user=u").unwrap();
        assert_eq!(dsn.host, "my host");
        assert_eq!(dsn.password.as_deref(), Some("a b'c"));
    }

    #[test]
    fn debug_hides_password() {
        let dsn = Dsn::parse("postgres://alice:supersecret@localhost/app").unwrap();
        let debug = format!("{dsn:?}");
        assert!(!debug.contains("supersecret"));
        assert!(debug.contains("***"));
        assert!(debug.contains("alice"));
    }

    #[test]
    fn display_hides_password() {
        let dsn = Dsn::parse("postgres://alice:supersecret@localhost/app").unwrap();
        let display = dsn.to_string();
        assert!(!display.contains("supersecret"));
        assert_eq!(display, "postgres://alice@localhost:5432/app");
        assert_eq!(dsn.display_safe(), display);
    }

    #[test]
    fn rejects_empty_and_bad_port() {
        assert!(matches!(Dsn::parse("   "), Err(BenchError::Parse(_))));
        assert!(matches!(
            Dsn::parse("postgres://localhost:notaport/db"),
            Err(BenchError::Parse(_))
        ));
        assert!(matches!(
            Dsn::parse("host=localhost port=70000"),
            Err(BenchError::Parse(_))
        ));
    }

    #[test]
    fn rejects_unterminated_quote() {
        assert!(matches!(
            Dsn::parse("host='localhost"),
            Err(BenchError::Parse(_))
        ));
    }

    #[test]
    fn converts_to_client_options() {
        let dsn = Dsn::parse(
            "postgres://alice:secret@db.example:6543/app?sslmode=disable&connect_timeout=5",
        )
        .unwrap();
        let options = dsn.to_client_options();
        assert_eq!(options.user, "alice");
        assert_eq!(options.host, "db.example");
        assert_eq!(options.port, 6543);
        assert_eq!(options.database.as_deref(), Some("app"));
        assert_eq!(options.password.as_deref(), Some("secret"));
        assert_eq!(options.sslmode, SslMode::Disable);
        assert_eq!(
            options.connect_timeout,
            Some(std::time::Duration::from_secs(5))
        );
    }
}
