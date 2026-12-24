//! Connection options.

use std::path::PathBuf;
use std::time::Duration;

use crate::ClientError;

/// How the client should use TLS.
///
/// TLS is negotiated with `SSLRequest`. A server that answers `'S'` switches
/// the connection to TLS; a server that answers `'N'` stays in plaintext.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SslMode {
    /// Never ask for SSL.
    Disable,
    /// Try plaintext first and retry with SSL if the server requires it.
    Allow,
    /// Ask for SSL and continue in plaintext if the server declines.
    #[default]
    Prefer,
    /// Require SSL; fail if the server declines.
    ///
    /// If [`ClientOptions::sslrootcert`] is set, the server certificate chain
    /// is verified like `verify-ca`; without it, the channel is encrypted but
    /// the server certificate is not authenticated.
    Require,
    /// Require SSL and validate the server certificate chain.
    ///
    /// Requires [`ClientOptions::sslrootcert`]. The TLS connector's
    /// certificate validation also matches the server host name.
    VerifyCa,
    /// Require SSL, validate the chain and match the server host name.
    ///
    /// Requires [`ClientOptions::sslrootcert`].
    VerifyFull,
}

/// Reconnection retry policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum number of connection attempts; zero is treated as one.
    pub attempts: u32,
    /// Base delay between attempts.
    pub backoff: Duration,
}

impl RetryPolicy {
    /// A policy with the given attempt limit and base backoff.
    pub fn new(attempts: u32, backoff: Duration) -> Self {
        Self { attempts, backoff }
    }

    /// Exponential delay before attempt `attempt`, counted from zero.
    pub fn delay(&self, attempt: u32) -> Duration {
        self.backoff.saturating_mul(1u32 << attempt.min(16))
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            backoff: Duration::from_millis(100),
        }
    }
}

/// Parameters for [`Client::connect`](crate::Client::connect).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientOptions {
    /// Host name, IP address, or (on Unix) the path to a Unix socket.
    pub host: String,
    /// TCP port, ignored for Unix sockets.
    pub port: u16,
    /// Role name sent in the startup packet.
    pub user: String,
    /// Database name; `None` asks for a database named after the user.
    pub database: Option<String>,
    /// Password used to answer the server's authentication request.
    pub password: Option<String>,
    /// Optional `application_name` startup parameter.
    pub application_name: Option<String>,
    /// Optional `client_encoding` startup parameter.
    pub client_encoding: Option<String>,
    /// Optional `options` startup parameter, such as `-c statement_timeout=5s`.
    pub options: Option<String>,
    /// Application name used when [`Self::application_name`] is absent.
    pub fallback_application_name: Option<String>,
    /// Optional `replication` startup parameter, such as `database`.
    pub replication: Option<String>,
    /// Limit for establishing the connection and completing startup.
    pub connect_timeout: Option<Duration>,
    /// Retry policy for reconnection and pool health checks.
    pub retry: RetryPolicy,
    /// Request TCP keepalive.
    ///
    /// The standard library exposes no portable `SO_KEEPALIVE` setter and this
    /// crate has no socket-extension dependency, so the flag is carried in the
    /// options but is not applied to the socket.
    pub keepalive: bool,
    /// TLS negotiation and verification mode.
    pub sslmode: SslMode,
    /// PEM CA bundle used to authenticate the server certificate.
    pub sslrootcert: Option<PathBuf>,
    /// PEM client certificate chain.
    ///
    /// Must be set together with [`Self::sslkey`]. The current TLS connector
    /// validates the material but does not request client authentication.
    pub sslcert: Option<PathBuf>,
    /// PEM PKCS#8 client private key.
    ///
    /// Must be set together with [`Self::sslcert`].
    pub sslkey: Option<PathBuf>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 5432,
            user: default_user(),
            database: None,
            password: None,
            application_name: None,
            client_encoding: None,
            options: None,
            fallback_application_name: None,
            replication: None,
            connect_timeout: None,
            retry: RetryPolicy::default(),
            keepalive: false,
            sslmode: SslMode::Prefer,
            sslrootcert: None,
            sslcert: None,
            sslkey: None,
        }
    }
}

impl ClientOptions {
    /// Options for `user` with otherwise default settings.
    pub fn new(user: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            ..Self::default()
        }
    }

    /// Sets the host.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Sets the TCP port.
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Sets the password.
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Sets the database name.
    pub fn with_database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    /// Sets `application_name`.
    pub fn with_application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = Some(name.into());
        self
    }

    /// Sets `client_encoding`.
    pub fn with_client_encoding(mut self, encoding: impl Into<String>) -> Self {
        self.client_encoding = Some(encoding.into());
        self
    }

    /// Sets the `options` startup parameter.
    pub fn with_options(mut self, options: impl Into<String>) -> Self {
        self.options = Some(options.into());
        self
    }

    /// Sets the fallback application name.
    pub fn with_fallback_application_name(mut self, name: impl Into<String>) -> Self {
        self.fallback_application_name = Some(name.into());
        self
    }

    /// Sets the `replication` startup parameter.
    pub fn with_replication(mut self, mode: impl Into<String>) -> Self {
        self.replication = Some(mode.into());
        self
    }

    /// Sets the connection timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Sets the reconnection retry policy.
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Requests TCP keepalive.
    pub fn with_keepalive(mut self, keepalive: bool) -> Self {
        self.keepalive = keepalive;
        self
    }

    /// Sets the TLS mode.
    pub fn with_sslmode(mut self, sslmode: SslMode) -> Self {
        self.sslmode = sslmode;
        self
    }

    /// Sets the PEM CA bundle path.
    pub fn with_sslrootcert(mut self, path: impl Into<PathBuf>) -> Self {
        self.sslrootcert = Some(path.into());
        self
    }

    /// Sets the PEM client certificate path.
    pub fn with_sslcert(mut self, path: impl Into<PathBuf>) -> Self {
        self.sslcert = Some(path.into());
        self
    }

    /// Sets the PEM client private key path.
    pub fn with_sslkey(mut self, path: impl Into<PathBuf>) -> Self {
        self.sslkey = Some(path.into());
        self
    }

    /// Startup-packet parameters resolved from the process environment.
    ///
    /// Precedence per parameter is explicit option, then `PGAPPNAME`,
    /// `PGCLIENTENCODING` or `PGOPTIONS`, then the default. A configured
    /// fallback application name is used only when no application name
    /// results.
    pub fn startup_parameters(&self) -> Result<Vec<(String, String)>, ClientError> {
        self.startup_parameters_with_env(&|name| std::env::var(name).ok())
    }

    /// Like [`Self::startup_parameters`], but reads the environment through
    /// `lookup`.
    pub fn startup_parameters_with_env(
        &self,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Vec<(String, String)>, ClientError> {
        let database = self.database.as_deref().unwrap_or(&self.user);
        let application_name = self
            .application_name
            .clone()
            .or_else(|| non_empty(lookup("PGAPPNAME")))
            .or_else(|| self.fallback_application_name.clone());
        let client_encoding = self
            .client_encoding
            .clone()
            .or_else(|| non_empty(lookup("PGCLIENTENCODING")));
        let options = self
            .options
            .clone()
            .or_else(|| non_empty(lookup("PGOPTIONS")));

        let mut parameters = Vec::new();
        push_startup(&mut parameters, "user", &self.user)?;
        push_startup(&mut parameters, "database", database)?;
        if let Some(value) = application_name {
            push_startup(&mut parameters, "application_name", &value)?;
        }
        if let Some(value) = client_encoding {
            push_startup(&mut parameters, "client_encoding", &value)?;
        }
        if let Some(value) = options {
            push_startup(&mut parameters, "options", &value)?;
        }
        if let Some(value) = self.replication.as_deref() {
            push_startup(&mut parameters, "replication", value)?;
        }
        Ok(parameters)
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

fn push_startup(
    parameters: &mut Vec<(String, String)>,
    name: &str,
    value: &str,
) -> Result<(), ClientError> {
    if name.contains('\0') || value.contains('\0') {
        return Err(ClientError::Protocol(format!(
            "startup parameter {name:?} contains a NUL byte"
        )));
    }
    parameters.push((name.to_owned(), value.to_owned()));
    Ok(())
}

/// Best-effort libpq-style default user: `PGUSER`, then the OS user.
fn default_user() -> String {
    for name in ["PGUSER", "USER", "USERNAME"] {
        if let Some(value) = std::env::var_os(name)
            && let Some(value) = value.to_str()
            && !value.is_empty()
        {
            return value.to_owned();
        }
    }
    "postgres".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_builders() {
        let options = ClientOptions::default();
        assert_eq!(options.host, "127.0.0.1");
        assert_eq!(options.port, 5432);
        assert_eq!(options.sslmode, SslMode::Prefer);
        assert!(options.database.is_none());
        assert!(options.sslrootcert.is_none());

        let options = ClientOptions::new("alice")
            .with_host("db.example")
            .with_port(6543)
            .with_password("secret")
            .with_database("app")
            .with_application_name("tests")
            .with_connect_timeout(Duration::from_secs(5))
            .with_keepalive(true)
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert("/tmp/root.pem")
            .with_sslcert("/tmp/client.pem")
            .with_sslkey("/tmp/client.key");
        assert_eq!(options.user, "alice");
        assert_eq!(options.host, "db.example");
        assert_eq!(options.port, 6543);
        assert_eq!(options.password.as_deref(), Some("secret"));
        assert_eq!(options.database.as_deref(), Some("app"));
        assert_eq!(options.application_name.as_deref(), Some("tests"));
        assert_eq!(options.connect_timeout, Some(Duration::from_secs(5)));
        assert!(options.keepalive);
        assert_eq!(options.sslmode, SslMode::VerifyFull);
        assert_eq!(
            options.sslrootcert.as_deref(),
            Some(std::path::Path::new("/tmp/root.pem"))
        );
        assert_eq!(
            options.sslcert.as_deref(),
            Some(std::path::Path::new("/tmp/client.pem"))
        );
        assert_eq!(
            options.sslkey.as_deref(),
            Some(std::path::Path::new("/tmp/client.key"))
        );
    }
}
