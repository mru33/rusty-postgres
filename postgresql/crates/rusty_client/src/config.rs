//! Connection configuration from DSNs, service files and `.pgpass`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::options::SslMode;
use crate::{ClientError, ClientOptions};

impl ClientOptions {
    /// Parses a `postgres://` or `postgresql://` URL.
    ///
    /// Supported components are `user:password@host:port/database` plus the
    /// query parameters `host`, `port`, `user`, `password`, `dbname`,
    /// `application_name`, `connect_timeout`, `sslmode`, `sslrootcert`,
    /// `sslcert` and `sslkey`. Percent escapes are decoded.
    pub fn from_dsn(dsn: &str) -> Result<Self, ClientError> {
        let rest = dsn
            .strip_prefix("postgres://")
            .or_else(|| dsn.strip_prefix("postgresql://"))
            .ok_or_else(|| {
                ClientError::Protocol("DSN must start with postgres:// or postgresql://".to_owned())
            })?;

        let (authority, path_and_query) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
        let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        let (host, port) = split_host_port(hostport)?;
        let (database, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));

        let mut options = Self::default();
        if !user.is_empty() {
            options.user = percent_decode(user)?;
        }
        if !password.is_empty() {
            options.password = Some(percent_decode(password)?);
        }
        if !host.is_empty() {
            options.host = host.to_owned();
        }
        if let Some(port) = port {
            options.port = parse_port(port)?;
        }
        if !database.is_empty() {
            options.database = Some(percent_decode(database)?);
        }
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = percent_decode(value)?;
            options.apply_dsn_parameter(key, &value)?;
        }
        Ok(options)
    }

    fn apply_dsn_parameter(&mut self, key: &str, value: &str) -> Result<(), ClientError> {
        // libpq treats an empty value as "not specified".
        if value.is_empty() {
            return Ok(());
        }
        match key {
            "host" | "hostaddr" => self.host = value.to_owned(),
            "port" => self.port = parse_port(value)?,
            "user" => self.user = value.to_owned(),
            "password" => self.password = Some(value.to_owned()),
            "dbname" | "database" => self.database = Some(value.to_owned()),
            "application_name" => self.application_name = Some(value.to_owned()),
            "client_encoding" => self.client_encoding = Some(value.to_owned()),
            "options" => self.options = Some(value.to_owned()),
            "fallback_application_name" => self.fallback_application_name = Some(value.to_owned()),
            "replication" => self.replication = Some(value.to_owned()),
            "connect_timeout" => self.connect_timeout = Some(parse_timeout(value)?),
            "sslmode" => self.sslmode = parse_sslmode(value)?,
            "sslrootcert" => self.sslrootcert = Some(PathBuf::from(value)),
            "sslcert" => self.sslcert = Some(PathBuf::from(value)),
            "sslkey" => self.sslkey = Some(PathBuf::from(value)),
            "keepalives" => self.keepalive = value != "0",
            _ => {}
        }
        Ok(())
    }

    /// Parses a libpq keyword/value connection string such as
    /// `host=localhost port=5432 user=alice dbname=app`.
    ///
    /// Values may be unquoted, single-quoted or double-quoted; a backslash
    /// escapes the following character in every form. Standard `PG*`
    /// environment variables fill in anything the string does not specify, so
    /// the precedence is explicit value, then environment, then defaults.
    pub fn from_keyword_dsn(dsn: &str) -> Result<Self, ClientError> {
        Self::from_keyword_dsn_with_env(dsn, &|name| env::var(name).ok())
    }

    /// Like [`Self::from_keyword_dsn`], but reads `PG*` variables through
    /// `lookup` instead of the process environment.
    pub fn from_keyword_dsn_with_env(
        dsn: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, ClientError> {
        let mut options = Self::from_env_with(lookup)?;
        for (key, value) in parse_keyword_dsn(dsn)? {
            options.apply_dsn_parameter(&key, &value)?;
        }
        Ok(options)
    }

    /// Builds options from the standard `PG*` environment variables.
    pub fn from_env() -> Result<Self, ClientError> {
        Self::from_env_with(&|name| env::var(name).ok())
    }

    /// Like [`Self::from_env`], but reads variables through `lookup`.
    pub fn from_env_with(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, ClientError> {
        let mut options = Self::default();
        for (name, key) in ENV_PARAMETERS {
            if let Some(value) = lookup(name) {
                options.apply_dsn_parameter(key, &value)?;
            }
        }
        Ok(options)
    }

    /// Loads a service definition from `~/.pg_service.conf` or
    /// `PGSERVICEFILE`.
    pub fn from_service(name: &str) -> Result<Self, ClientError> {
        let path = env::var_os("PGSERVICEFILE")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".pg_service.conf")))
            .ok_or_else(|| {
                ClientError::Protocol(
                    "cannot locate a home directory for .pg_service.conf".to_owned(),
                )
            })?;
        Self::from_service_file(&path, name)
    }

    /// Loads service `name` from a specific service file.
    pub fn from_service_file(path: &Path, name: &str) -> Result<Self, ClientError> {
        let text = fs::read_to_string(path).map_err(ClientError::from_io)?;
        let mut options = Self::default();
        let mut in_section = false;
        let mut found = false;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                in_section = section.trim() == name;
                found |= in_section;
                continue;
            }
            if !in_section {
                continue;
            }
            let (key, value) = line.split_once('=').ok_or_else(|| {
                ClientError::Protocol(format!("invalid service file line {line:?}"))
            })?;
            options.apply_service_parameter(key.trim(), unquote(value.trim()))?;
        }
        if found {
            Ok(options)
        } else {
            Err(ClientError::Protocol(format!(
                "service {name:?} was not found in {}",
                path.display()
            )))
        }
    }

    fn apply_service_parameter(&mut self, key: &str, value: &str) -> Result<(), ClientError> {
        self.apply_dsn_parameter(key, value)
    }

    /// Looks up a password in `PGPASSFILE` or `~/.pgpass`.
    pub fn pgpass_password(&self) -> Result<Option<String>, ClientError> {
        let path = env::var_os("PGPASSFILE")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".pgpass")))
            .ok_or_else(|| {
                ClientError::Protocol("cannot locate a home directory for .pgpass".to_owned())
            })?;
        self.pgpass_password_from_file(&path)
    }

    /// Looks up a password in a specific `.pgpass` file.
    ///
    /// On Unix a file with group or world permissions is ignored, matching
    /// libpq. A missing file is not an error.
    pub fn pgpass_password_from_file(&self, path: &Path) -> Result<Option<String>, ClientError> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ClientError::from_io(error)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Ok(None);
            }
        }
        #[cfg(not(unix))]
        let _ = metadata;

        let text = fs::read_to_string(path).map_err(ClientError::from_io)?;
        let host = if self.host.starts_with('/') {
            "localhost"
        } else {
            &self.host
        };
        let database = self.database.as_deref().unwrap_or(&self.user);
        Ok(lookup_pgpass(&text, host, self.port, database, &self.user))
    }
}

/// Environment variables read by [`ClientOptions::from_env`].
const ENV_PARAMETERS: &[(&str, &str)] = &[
    ("PGHOST", "host"),
    ("PGPORT", "port"),
    ("PGUSER", "user"),
    ("PGPASSWORD", "password"),
    ("PGDATABASE", "dbname"),
    ("PGAPPNAME", "application_name"),
    ("PGOPTIONS", "options"),
    ("PGCLIENTENCODING", "client_encoding"),
    ("PGCONNECT_TIMEOUT", "connect_timeout"),
    ("PGSSLMODE", "sslmode"),
    ("PGSSLROOTCERT", "sslrootcert"),
    ("PGSSLCERT", "sslcert"),
    ("PGSSLKEY", "sslkey"),
];

/// Splits a libpq keyword/value connection string into key/value pairs.
///
/// Whitespace separates pairs; `=` separates a key from its value. Values may
/// be unquoted, single-quoted or double-quoted, and a backslash escapes the
/// next character in every form.
fn parse_keyword_dsn(dsn: &str) -> Result<Vec<(String, String)>, ClientError> {
    let bytes = dsn.as_bytes();
    let mut pairs = Vec::new();
    let mut index = 0;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            return Ok(pairs);
        }

        let key_start = index;
        while index < bytes.len() && bytes[index] != b'=' && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let key = std::str::from_utf8(&bytes[key_start..index])
            .map_err(|_| ClientError::Protocol("connection option name is not UTF-8".to_owned()))?
            .to_owned();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if key.is_empty() || index >= bytes.len() || bytes[index] != b'=' {
            return Err(ClientError::Protocol(format!(
                "invalid connection option near {:?}",
                &dsn[key_start..]
            )));
        }
        index += 1;

        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = Vec::new();
        loop {
            match bytes.get(index) {
                None => break,
                Some(b'\\') => {
                    index += 1;
                    let escaped = bytes.get(index).ok_or_else(|| {
                        ClientError::Protocol("trailing backslash in connection string".to_owned())
                    })?;
                    value.push(*escaped);
                    index += 1;
                }
                Some(&quote @ (b'\'' | b'"')) => {
                    index += 1;
                    loop {
                        let byte = *bytes.get(index).ok_or_else(|| {
                            ClientError::Protocol(
                                "unterminated quoted value in connection string".to_owned(),
                            )
                        })?;
                        index += 1;
                        match byte {
                            b'\\' => {
                                let escaped = bytes.get(index).ok_or_else(|| {
                                    ClientError::Protocol(
                                        "trailing backslash in connection string".to_owned(),
                                    )
                                })?;
                                value.push(*escaped);
                                index += 1;
                            }
                            byte if byte == quote => break,
                            byte => value.push(byte),
                        }
                    }
                }
                Some(byte) if byte.is_ascii_whitespace() => break,
                Some(byte) => {
                    value.push(*byte);
                    index += 1;
                }
            }
        }

        let value = String::from_utf8(value).map_err(|_| {
            ClientError::Protocol("connection option value is not UTF-8".to_owned())
        })?;
        pairs.push((key, value));
    }
}

fn lookup_pgpass(
    contents: &str,
    host: &str,
    port: u16,
    database: &str,
    user: &str,
) -> Option<String> {
    let port = port.to_string();
    for line in contents.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(fields) = split_pgpass_line(line) else {
            continue;
        };
        if matches(&fields[0], host)
            && matches(&fields[1], &port)
            && matches(&fields[2], database)
            && matches(&fields[3], user)
        {
            return Some(fields[4].clone());
        }
    }
    None
}

fn matches(pattern: &str, value: &str) -> bool {
    pattern == "*" || pattern == value
}

fn split_pgpass_line(line: &str) -> Option<Vec<String>> {
    let mut fields = Vec::with_capacity(5);
    let mut current = String::new();
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == ':' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    if escaped {
        current.push('\\');
    }
    fields.push(current);
    (fields.len() == 5).then_some(fields)
}

fn split_host_port(hostport: &str) -> Result<(&str, Option<&str>), ClientError> {
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| ClientError::Protocol("unterminated IPv6 address in DSN".to_owned()))?;
        let port = after.strip_prefix(':');
        if after.is_empty() || port.is_some() {
            return Ok((host, port));
        }
        return Err(ClientError::Protocol(
            "invalid characters after IPv6 address in DSN".to_owned(),
        ));
    }
    if let Some((host, port)) = hostport.rsplit_once(':') {
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            if host.contains(':') {
                // Unbracketed IPv6 address; the trailing group is not a port.
                return Ok((hostport, None));
            }
            return Ok((host, Some(port)));
        }
        if !host.contains(':') && !port.is_empty() {
            return Err(ClientError::Protocol(format!(
                "invalid port {port:?} in DSN"
            )));
        }
    }
    Ok((hostport, None))
}

fn parse_port(value: &str) -> Result<u16, ClientError> {
    value.parse().map_err(|_| {
        ClientError::Protocol(format!(
            "invalid port number {value:?} in connection configuration"
        ))
    })
}

fn parse_timeout(value: &str) -> Result<Duration, ClientError> {
    value.parse::<u64>().map(Duration::from_secs).map_err(|_| {
        ClientError::Protocol(format!(
            "invalid connect_timeout {value:?}; expected seconds"
        ))
    })
}

fn parse_sslmode(value: &str) -> Result<SslMode, ClientError> {
    match value.to_ascii_lowercase().as_str() {
        "disable" => Ok(SslMode::Disable),
        "allow" => Ok(SslMode::Allow),
        "prefer" => Ok(SslMode::Prefer),
        "require" => Ok(SslMode::Require),
        "verify-ca" => Ok(SslMode::VerifyCa),
        "verify-full" => Ok(SslMode::VerifyFull),
        other => Err(ClientError::Protocol(format!("unknown sslmode {other:?}"))),
    }
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        if (first == b'\'' || first == b'"') && bytes[bytes.len() - 1] == first {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn percent_decode(input: &str) -> Result<String, ClientError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3).ok_or_else(|| {
                ClientError::Protocol("truncated percent escape in DSN".to_owned())
            })?;
            let text = std::str::from_utf8(hex)
                .map_err(|_| ClientError::Protocol("invalid percent escape in DSN".to_owned()))?;
            let byte = u8::from_str_radix(text, 16)
                .map_err(|_| ClientError::Protocol("invalid percent escape in DSN".to_owned()))?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| ClientError::Protocol("DSN component is not valid UTF-8".to_owned()))
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(contents: &str, mode: u32) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "rusty_client_config_{}_{unique}.tmp",
                std::process::id()
            ));
            fs::write(&path, contents).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = mode;
            Self { path }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    #[test]
    fn parses_full_dsn() {
        let options = ClientOptions::from_dsn(
            "postgres://alice:se%20cret@localhost:6543/app?sslmode=require&application_name=cli&connect_timeout=7&keepalives=1",
        )
        .unwrap();
        assert_eq!(options.user, "alice");
        assert_eq!(options.password.as_deref(), Some("se cret"));
        assert_eq!(options.host, "localhost");
        assert_eq!(options.port, 6543);
        assert_eq!(options.database.as_deref(), Some("app"));
        assert_eq!(options.sslmode, SslMode::Require);
        assert_eq!(options.application_name.as_deref(), Some("cli"));
        assert_eq!(options.connect_timeout, Some(Duration::from_secs(7)));
        assert!(options.keepalive);
    }

    #[test]
    fn parses_dsn_query_overrides_and_ipv6() {
        let options = ClientOptions::from_dsn(
            "postgresql://[::1]:5433/db?host=/var/run/postgresql&user=bob&sslmode=verify-full",
        )
        .unwrap();
        assert_eq!(options.host, "/var/run/postgresql");
        assert_eq!(options.port, 5433);
        assert_eq!(options.user, "bob");
        assert_eq!(options.database.as_deref(), Some("db"));
        assert_eq!(options.sslmode, SslMode::VerifyFull);
    }

    #[test]
    fn rejects_invalid_dsn() {
        assert!(ClientOptions::from_dsn("mysql://alice@localhost/db").is_err());
        assert!(ClientOptions::from_dsn("postgres://alice@localhost:notaport/db").is_err());
        assert!(ClientOptions::from_dsn("postgres://alice@localhost/db?sslmode=weird").is_err());
        assert!(ClientOptions::from_dsn("postgres://alice@localhost/db?x=%zz").is_err());
    }

    #[test]
    fn parses_service_file() {
        let file = TempFile::new(
            "# comment\n\
             [other]\n\
             host=ignored\n\
             \n\
             [myapp]\n\
             host=db.example\n\
             port=6543\n\
             dbname=app\n\
             user=alice\n\
             password='secret'\n\
             sslmode=verify-full\n\
             application_name=tool\n\
             connect_timeout=3\n",
            0o600,
        );
        let options = ClientOptions::from_service_file(&file.path, "myapp").unwrap();
        assert_eq!(options.host, "db.example");
        assert_eq!(options.port, 6543);
        assert_eq!(options.database.as_deref(), Some("app"));
        assert_eq!(options.user, "alice");
        assert_eq!(options.password.as_deref(), Some("secret"));
        assert_eq!(options.sslmode, SslMode::VerifyFull);
        assert_eq!(options.application_name.as_deref(), Some("tool"));
        assert_eq!(options.connect_timeout, Some(Duration::from_secs(3)));

        assert!(ClientOptions::from_service_file(&file.path, "missing").is_err());
    }

    #[test]
    fn pgpass_matches_exact_and_wildcards() {
        let file = TempFile::new(
            "# comment\n\
             db.example:5432:app:alice:secret\n\
             *:6543:*:bob:other\n\
             escaped\\:host:5432:app:carol:pa\\:ss\n\
             malformed:line\n",
            0o600,
        );

        let options = ClientOptions {
            host: "db.example".to_owned(),
            port: 5432,
            database: Some("app".to_owned()),
            user: "alice".to_owned(),
            ..ClientOptions::default()
        };
        assert_eq!(
            options.pgpass_password_from_file(&file.path).unwrap(),
            Some("secret".to_owned())
        );

        let options = ClientOptions {
            host: "anything".to_owned(),
            port: 6543,
            database: Some("whatever".to_owned()),
            user: "bob".to_owned(),
            ..ClientOptions::default()
        };
        assert_eq!(
            options.pgpass_password_from_file(&file.path).unwrap(),
            Some("other".to_owned())
        );

        let options = ClientOptions {
            host: "escaped:host".to_owned(),
            port: 5432,
            database: Some("app".to_owned()),
            user: "carol".to_owned(),
            ..ClientOptions::default()
        };
        assert_eq!(
            options.pgpass_password_from_file(&file.path).unwrap(),
            Some("pa:ss".to_owned())
        );

        let options = ClientOptions {
            host: "db.example".to_owned(),
            port: 1,
            database: Some("app".to_owned()),
            user: "alice".to_owned(),
            ..ClientOptions::default()
        };
        assert_eq!(options.pgpass_password_from_file(&file.path).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn pgpass_is_ignored_when_permissions_are_too_open() {
        let file = TempFile::new("db.example:5432:app:alice:secret\n", 0o644);
        let options = ClientOptions {
            host: "db.example".to_owned(),
            port: 5432,
            database: Some("app".to_owned()),
            user: "alice".to_owned(),
            ..ClientOptions::default()
        };
        assert_eq!(options.pgpass_password_from_file(&file.path).unwrap(), None);

        let file = TempFile::new("db.example:5432:app:alice:secret\n", 0o600);
        assert_eq!(
            options.pgpass_password_from_file(&file.path).unwrap(),
            Some("secret".to_owned())
        );
    }

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn keyword_dsn_parses_quotes_and_escapes() {
        let options = ClientOptions::from_keyword_dsn_with_env(
            "host=db.example port=6543 user=alice dbname='my app' \
             password='se\\'cret' application_name=\"cli tool\" sslmode=require",
            &env_map(&[]),
        )
        .unwrap();
        assert_eq!(options.host, "db.example");
        assert_eq!(options.port, 6543);
        assert_eq!(options.user, "alice");
        assert_eq!(options.database.as_deref(), Some("my app"));
        assert_eq!(options.password.as_deref(), Some("se'cret"));
        assert_eq!(options.application_name.as_deref(), Some("cli tool"));
        assert_eq!(options.sslmode, SslMode::Require);
    }

    #[test]
    fn keyword_dsn_backslash_escapes_outside_quotes() {
        let options = ClientOptions::from_keyword_dsn_with_env(
            r"host=/var/run\ postgresql user=a\ b",
            &env_map(&[]),
        )
        .unwrap();
        assert_eq!(options.host, "/var/run postgresql");
        assert_eq!(options.user, "a b");
    }

    #[test]
    fn keyword_dsn_merges_environment_with_explicit_precedence() {
        let environment = env_map(&[
            ("PGHOST", "envhost"),
            ("PGPORT", "6000"),
            ("PGUSER", "envuser"),
            ("PGDATABASE", "envdb"),
            ("PGPASSWORD", "envpass"),
        ]);
        let options =
            ClientOptions::from_keyword_dsn_with_env("host=explicit user=alice", &environment)
                .unwrap();
        assert_eq!(options.host, "explicit");
        assert_eq!(options.port, 6000);
        assert_eq!(options.user, "alice");
        assert_eq!(options.database.as_deref(), Some("envdb"));
        assert_eq!(options.password.as_deref(), Some("envpass"));
    }

    #[test]
    fn keyword_dsn_empty_value_falls_back_to_environment() {
        let environment = env_map(&[("PGHOST", "envhost"), ("PGPORT", "6001")]);
        let options =
            ClientOptions::from_keyword_dsn_with_env("host='' port=''", &environment).unwrap();
        assert_eq!(options.host, "envhost");
        assert_eq!(options.port, 6001);
    }

    #[test]
    fn keyword_dsn_rejects_malformed_input() {
        for dsn in ["host", "host='unterminated", "host=trailing\\"] {
            assert!(
                ClientOptions::from_keyword_dsn_with_env(dsn, &env_map(&[])).is_err(),
                "expected an error for {dsn:?}"
            );
        }
    }

    #[test]
    fn environment_options_validate_values() {
        let options = ClientOptions::from_env_with(&env_map(&[
            ("PGHOST", "envhost"),
            ("PGPORT", "7000"),
            ("PGSSLMODE", "verify-full"),
            ("PGAPPNAME", "tool"),
        ]))
        .unwrap();
        assert_eq!(options.host, "envhost");
        assert_eq!(options.port, 7000);
        assert_eq!(options.sslmode, SslMode::VerifyFull);
        assert_eq!(options.application_name.as_deref(), Some("tool"));

        assert!(ClientOptions::from_env_with(&env_map(&[("PGPORT", "notaport")])).is_err());
    }
}
