//! Server-side startup state machine.
//!
//! The machine consumes decoded startup packets and reports the next wire
//! action. It never writes to the connection itself: the server layer applies
//! [`StartupAction`] values, which keeps policy (such as sending an
//! `ErrorResponse`) out of the codec.

use std::error::Error;
use std::fmt;
use std::io::Read;

use crate::{
    CancelKey, PgError, PgWireError, ReplicationMode, StartupRequest, parse_replication_parameters,
    read_startup, sqlstate,
};

/// Maximum number of startup parameters accepted.
pub const MAX_STARTUP_PARAMETERS: usize = 64;

/// Maximum length in bytes of one startup parameter key or value.
pub const MAX_STARTUP_PARAMETER_LEN: usize = 1024;

/// State of a startup connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupState {
    /// Waiting for the first startup packet.
    AwaitingStartup,
    /// An `SSLRequest` was declined and a startup packet is expected.
    SslRequested,
    /// TLS is being negotiated before the startup packet.
    TlsHandshake,
    /// A `GSSENCRequest` was declined and a startup packet is expected.
    GssEncRequested,
    /// A `CancelRequest` was received; the connection closes after routing.
    CancelRequested,
    /// A valid startup packet was received.
    StartupReceived,
    /// Authentication is in progress with the named mechanism.
    Authenticating {
        /// Mechanism such as `scram-sha-256` or `md5`.
        mechanism: String,
    },
    /// The connection is authenticated and ready for queries.
    Ready,
    /// The startup sequence failed and the connection must close.
    Failed,
}

/// Next wire action produced by [`StartupMachine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupAction {
    /// Reply with a single `'N'` byte (no TLS or no GSSAPI encryption).
    ReplyNoTls,
    /// Reply with a single `'S'` byte and start the TLS handshake.
    ReplyTls,
    /// Run the configured authentication exchange.
    Authenticate,
    /// Send `AuthenticationOk` followed by `ReadyForQuery`.
    SendReady,
    /// Close the connection.
    Close,
    /// Route a cancellation and close the connection without an error reply.
    Cancel {
        /// Key identifying the backend to cancel.
        key: CancelKey,
    },
}

/// Parsed `client_encoding` startup parameter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ClientEncoding {
    /// UTF-8 (`UTF8`).
    #[default]
    Utf8,
    /// `SQL_ASCII`.
    SqlAscii,
    /// Latin-1 (`LATIN1`).
    Latin1,
    /// Any other encoding name, kept as sent.
    Other(String),
}

impl ClientEncoding {
    /// Parses an encoding name, case-insensitively.
    pub fn parse(value: &str) -> Self {
        if value.eq_ignore_ascii_case("UTF8") || value.eq_ignore_ascii_case("UTF-8") {
            Self::Utf8
        } else if value.eq_ignore_ascii_case("SQL_ASCII") {
            Self::SqlAscii
        } else if value.eq_ignore_ascii_case("LATIN1") || value.eq_ignore_ascii_case("ISO-8859-1") {
            Self::Latin1
        } else {
            Self::Other(value.to_owned())
        }
    }

    /// Returns the encoding name.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Utf8 => "UTF8",
            Self::SqlAscii => "SQL_ASCII",
            Self::Latin1 => "LATIN1",
            Self::Other(value) => value,
        }
    }
}

/// Parsed `options` startup parameter.
///
/// Command-line style `-c name=value` and `--name=value` settings are
/// collected; the original text is retained in [`StartupOptions::raw`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartupOptions {
    /// Original options text.
    pub raw: String,
    /// Settings in the order they appeared.
    pub settings: Vec<(String, String)>,
    /// Last `search_path` setting, if any.
    pub search_path: Option<String>,
}

impl StartupOptions {
    /// Parses an options string, honoring PostgreSQL's backslash escaping.
    pub fn parse(raw: &str) -> Self {
        let mut settings = Vec::new();
        let tokens = split_startup_options(raw);
        let mut tokens = tokens.iter().map(String::as_str);
        while let Some(token) = tokens.next() {
            let pair = if token == "-c" {
                tokens.next()
            } else if let Some(pair) = token.strip_prefix("--") {
                Some(pair)
            } else {
                token.strip_prefix("-c")
            };
            if let Some(pair) = pair
                && let Some((name, value)) = pair.split_once('=')
            {
                settings.push((name.to_owned(), value.to_owned()));
            }
        }
        let search_path = settings
            .iter()
            .rev()
            .find(|(name, _)| name == "search_path")
            .map(|(_, value)| value.clone());
        Self {
            raw: raw.to_owned(),
            settings,
            search_path,
        }
    }
}

fn split_startup_options(raw: &str) -> Vec<String> {
    let mut chars = raw.chars().peekable();
    let mut tokens = Vec::new();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| is_option_space(*c)) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut token = String::new();
        while let Some(&ch) = chars.peek() {
            if is_option_space(ch) {
                break;
            }
            chars.next();
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    token.push(escaped);
                }
            } else {
                token.push(ch);
            }
        }
        tokens.push(token);
    }
    tokens
}

fn is_option_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// Validated startup parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupParams {
    /// Protocol version requested by the client.
    pub protocol_version: i32,
    /// Required user name.
    pub user: String,
    /// Database name; defaults to [`StartupParams::user`].
    pub database: String,
    /// Optional application name.
    pub application_name: Option<String>,
    /// Client encoding, defaulting to UTF-8.
    pub client_encoding: ClientEncoding,
    /// Optional command-line style options.
    pub options: Option<StartupOptions>,
    /// Optional replication mode.
    pub replication: Option<ReplicationMode>,
    /// Parameters not interpreted by this codec, kept in arrival order.
    pub extra: Vec<(String, String)>,
    /// Protocol-level options (`_pq_.`-prefixed) the server did not
    /// recognize, in arrival order.
    pub unrecognized_protocol_options: Vec<String>,
}

impl StartupParams {
    /// Validates and interprets startup parameters.
    ///
    /// `user` is required, `database` defaults to the user, and unknown
    /// parameters are kept in [`StartupParams::extra`].
    ///
    /// # Errors
    ///
    /// Returns [`StartupError::ProtocolViolation`] for empty keys, too many
    /// parameters, or parameters that are too large. Invalid replication
    /// values produce [`StartupError::InvalidReplication`], and a missing or
    /// empty user produces [`StartupError::InvalidAuthorization`].
    pub fn from_parameters(parameters: &[(String, String)]) -> Result<Self, StartupError> {
        if parameters.len() > MAX_STARTUP_PARAMETERS {
            return Err(StartupError::ProtocolViolation(
                "too many startup parameters",
            ));
        }
        for (key, value) in parameters {
            if key.is_empty() {
                return Err(StartupError::ProtocolViolation(
                    "empty startup parameter name",
                ));
            }
            if key.len() > MAX_STARTUP_PARAMETER_LEN || value.len() > MAX_STARTUP_PARAMETER_LEN {
                return Err(StartupError::ProtocolViolation(
                    "startup parameter exceeds the size limit",
                ));
            }
        }

        let replication =
            parse_replication_parameters(parameters).map_err(StartupError::invalid_replication)?;
        let get = |name: &str| {
            parameters
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };

        let user = get("user")
            .filter(|user| !user.is_empty())
            .ok_or(StartupError::InvalidAuthorization("user is required"))?
            .to_owned();
        let database = get("database")
            .filter(|database| !database.is_empty())
            .unwrap_or(&user)
            .to_owned();
        let application_name = get("application_name").map(str::to_owned);
        let client_encoding = get("client_encoding")
            .map(ClientEncoding::parse)
            .unwrap_or_default();
        let options = get("options").map(StartupOptions::parse);
        let mut extra = Vec::new();
        for (key, value) in parameters {
            if !matches!(
                key.as_str(),
                "user"
                    | "database"
                    | "application_name"
                    | "client_encoding"
                    | "options"
                    | "replication"
            ) {
                extra.push((key.clone(), value.clone()));
            }
        }

        Ok(Self {
            protocol_version: crate::PROTOCOL_VERSION_3_0,
            user,
            database,
            application_name,
            client_encoding,
            options,
            replication,
            extra,
            unrecognized_protocol_options: Vec::new(),
        })
    }
}

/// A startup failure that maps to a SQLSTATE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupError {
    /// The user name is missing or invalid (`28000`).
    InvalidAuthorization(&'static str),
    /// The startup packet is malformed (`08P01`).
    ProtocolViolation(&'static str),
    /// The replication startup parameter is invalid (`22023`).
    InvalidReplication(String),
    /// The server has no connection slots left (`53300`).
    TooManyConnections,
}

impl StartupError {
    /// Creates an error for an invalid replication startup value.
    pub fn invalid_replication(value: &str) -> Self {
        Self::InvalidReplication(format!(
            "invalid value for parameter \"replication\": \"{value}\""
        ))
    }

    /// Returns the SQLSTATE code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidAuthorization(_) => sqlstate::INVALID_AUTHORIZATION,
            Self::ProtocolViolation(_) => sqlstate::PROTOCOL_VIOLATION,
            Self::InvalidReplication(_) => sqlstate::INVALID_PARAMETER_VALUE,
            Self::TooManyConnections => sqlstate::TOO_MANY_CONNECTIONS,
        }
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidAuthorization(message) | Self::ProtocolViolation(message) => message,
            Self::InvalidReplication(message) => message,
            Self::TooManyConnections => "sorry, too many clients already",
        }
    }

    /// Converts this failure into a fatal [`PgError`] for the client.
    pub fn to_pg_error(&self) -> PgError {
        let error =
            PgError::new(self.code(), self.message()).with_severity(crate::ErrorSeverity::Fatal);
        if matches!(self, Self::InvalidReplication(_)) {
            error.with_hint("Valid values are: \"false\", 0, \"true\", 1, \"database\".")
        } else {
            error
        }
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl Error for StartupError {}

impl From<PgWireError> for StartupError {
    fn from(error: PgWireError) -> Self {
        match error {
            PgWireError::InvalidUtf8 => {
                Self::ProtocolViolation("invalid UTF-8 in startup parameter")
            }
            PgWireError::Protocol(reason) => Self::ProtocolViolation(reason),
            PgWireError::TooLarge { .. } => {
                Self::ProtocolViolation("startup packet exceeds the size limit")
            }
            PgWireError::Io(_) => Self::ProtocolViolation("could not read startup packet"),
        }
    }
}

/// Drives the startup sequence one packet at a time.
#[derive(Clone, Debug)]
pub struct StartupMachine {
    state: StartupState,
    tls_available: bool,
    params: Option<StartupParams>,
    cancel_key: Option<CancelKey>,
    protocol_version: Option<i32>,
}

impl StartupMachine {
    /// Creates a machine that does not offer TLS.
    pub fn new() -> Self {
        Self::with_tls(false)
    }

    /// Creates a machine that offers TLS when `tls_available` is true.
    pub fn with_tls(tls_available: bool) -> Self {
        Self {
            state: StartupState::AwaitingStartup,
            tls_available,
            params: None,
            cancel_key: None,
            protocol_version: None,
        }
    }

    /// Returns the current state.
    pub fn state(&self) -> &StartupState {
        &self.state
    }

    /// Returns the validated parameters after a successful startup packet.
    pub fn params(&self) -> Option<&StartupParams> {
        self.params.as_ref()
    }

    /// Returns the cancellation key after a `CancelRequest`.
    pub fn cancel_key(&self) -> Option<CancelKey> {
        self.cancel_key
    }

    /// Returns the protocol version requested by the client, if a startup
    /// packet has been received.
    pub fn protocol_version(&self) -> Option<i32> {
        self.protocol_version
    }

    /// Consumes one decoded startup packet and returns the next action.
    ///
    /// # Errors
    ///
    /// Returns a [`StartupError`] for an unexpected packet, invalid
    /// parameters, or a missing user. The state becomes
    /// [`StartupState::Failed`] on every error.
    pub fn handle(&mut self, request: StartupRequest) -> Result<StartupAction, StartupError> {
        if !self.accepts_startup_packet() {
            self.state = StartupState::Failed;
            return Err(StartupError::ProtocolViolation(
                "unexpected message in the startup sequence",
            ));
        }
        match request {
            StartupRequest::Ssl => {
                if self.tls_available {
                    self.state = StartupState::TlsHandshake;
                    Ok(StartupAction::ReplyTls)
                } else {
                    self.state = StartupState::SslRequested;
                    Ok(StartupAction::ReplyNoTls)
                }
            }
            StartupRequest::GssEnc => {
                self.state = StartupState::GssEncRequested;
                Ok(StartupAction::ReplyNoTls)
            }
            StartupRequest::Cancel {
                process_id,
                secret_key,
            } => {
                let key = CancelKey::new(process_id, secret_key);
                self.state = StartupState::CancelRequested;
                self.cancel_key = Some(key);
                Ok(StartupAction::Cancel { key })
            }
            StartupRequest::Startup {
                protocol_version,
                parameters,
            } => {
                if (protocol_version >> 16) != 3 {
                    self.state = StartupState::Failed;
                    return Err(StartupError::ProtocolViolation(
                        "unsupported frontend protocol major version",
                    ));
                }
                let mut params = match StartupParams::from_parameters(&parameters) {
                    Ok(params) => params,
                    Err(error) => {
                        self.state = StartupState::Failed;
                        return Err(error);
                    }
                };
                params.protocol_version = protocol_version;
                let unrecognized: Vec<String> = parameters
                    .iter()
                    .filter(|(key, _)| key.starts_with("_pq_."))
                    .map(|(key, _)| key.clone())
                    .collect();
                params.unrecognized_protocol_options = unrecognized;
                self.protocol_version = Some(protocol_version);
                self.params = Some(params);
                self.state = StartupState::StartupReceived;
                Ok(StartupAction::Authenticate)
            }
        }
    }

    /// Reads one startup packet from `reader` and handles it.
    ///
    /// # Errors
    ///
    /// Returns a [`StartupError`] for I/O failures, malformed packets,
    /// invalid UTF-8, invalid parameters, or a missing user.
    pub fn read_and_handle<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> Result<StartupAction, StartupError> {
        match read_startup(reader) {
            Ok(request) => self.handle(request),
            Err(error) => {
                self.state = StartupState::Failed;
                Err(StartupError::from(error))
            }
        }
    }

    /// Marks the TLS handshake as complete and returns to waiting for a
    /// startup packet.
    ///
    /// # Errors
    ///
    /// Returns [`StartupError::ProtocolViolation`] unless the state is
    /// [`StartupState::TlsHandshake`].
    pub fn tls_handshake_complete(&mut self) -> Result<(), StartupError> {
        if self.state != StartupState::TlsHandshake {
            return Err(StartupError::ProtocolViolation(
                "TLS handshake is not in progress",
            ));
        }
        self.state = StartupState::AwaitingStartup;
        Ok(())
    }

    /// Enters [`StartupState::Authenticating`] with `mechanism`.
    ///
    /// # Errors
    ///
    /// Returns [`StartupError::ProtocolViolation`] unless a startup packet
    /// has been received.
    pub fn begin_authentication(
        &mut self,
        mechanism: impl Into<String>,
    ) -> Result<(), StartupError> {
        if self.state != StartupState::StartupReceived {
            return Err(StartupError::ProtocolViolation(
                "authentication cannot start in the current state",
            ));
        }
        self.state = StartupState::Authenticating {
            mechanism: mechanism.into(),
        };
        Ok(())
    }

    /// Marks authentication as complete and returns
    /// [`StartupAction::SendReady`].
    ///
    /// # Errors
    ///
    /// Returns [`StartupError::ProtocolViolation`] unless the state is
    /// [`StartupState::StartupReceived`] or
    /// [`StartupState::Authenticating`].
    pub fn authentication_complete(&mut self) -> Result<StartupAction, StartupError> {
        if !matches!(
            self.state,
            StartupState::StartupReceived | StartupState::Authenticating { .. }
        ) {
            return Err(StartupError::ProtocolViolation(
                "authentication cannot complete in the current state",
            ));
        }
        self.state = StartupState::Ready;
        Ok(StartupAction::SendReady)
    }

    /// Marks the connection failed and returns [`StartupAction::Close`].
    pub fn fail(&mut self) -> StartupAction {
        self.state = StartupState::Failed;
        StartupAction::Close
    }

    fn accepts_startup_packet(&self) -> bool {
        matches!(
            self.state,
            StartupState::AwaitingStartup
                | StartupState::SslRequested
                | StartupState::GssEncRequested
        )
    }
}

impl Default for StartupMachine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup(parameters: &[(&str, &str)]) -> StartupRequest {
        StartupRequest::Startup {
            protocol_version: crate::PROTOCOL_VERSION_3_0,
            parameters: parameters
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn packet(body: &[u8]) -> Vec<u8> {
        let len = 8 + body.len();
        let mut out = Vec::new();
        out.extend_from_slice(&(len as i32).to_be_bytes());
        out.extend_from_slice(&crate::PROTOCOL_VERSION_3_0.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn initial_state_is_awaiting_startup() {
        let machine = StartupMachine::new();
        assert_eq!(machine.state(), &StartupState::AwaitingStartup);
        assert_eq!(
            StartupMachine::default().state(),
            &StartupState::AwaitingStartup
        );
        assert!(machine.params().is_none());
        assert!(machine.cancel_key().is_none());
    }

    #[test]
    fn ssl_declined_then_startup() {
        let mut machine = StartupMachine::new();
        assert_eq!(
            machine.handle(StartupRequest::Ssl).unwrap(),
            StartupAction::ReplyNoTls
        );
        assert_eq!(machine.state(), &StartupState::SslRequested);
        assert_eq!(
            machine.handle(startup(&[("user", "alice")])).unwrap(),
            StartupAction::Authenticate
        );
        assert_eq!(machine.state(), &StartupState::StartupReceived);
    }

    #[test]
    fn ssl_accepted_starts_tls_handshake() {
        let mut machine = StartupMachine::with_tls(true);
        assert_eq!(
            machine.handle(StartupRequest::Ssl).unwrap(),
            StartupAction::ReplyTls
        );
        assert_eq!(machine.state(), &StartupState::TlsHandshake);
        machine.tls_handshake_complete().unwrap();
        assert_eq!(machine.state(), &StartupState::AwaitingStartup);
    }

    #[test]
    fn startup_is_rejected_during_tls_handshake() {
        let mut machine = StartupMachine::with_tls(true);
        machine.handle(StartupRequest::Ssl).unwrap();
        assert!(matches!(
            machine.handle(startup(&[("user", "alice")])),
            Err(StartupError::ProtocolViolation(_))
        ));
        assert_eq!(machine.state(), &StartupState::Failed);
    }

    #[test]
    fn gssenc_declined_then_startup() {
        let mut machine = StartupMachine::new();
        assert_eq!(
            machine.handle(StartupRequest::GssEnc).unwrap(),
            StartupAction::ReplyNoTls
        );
        assert_eq!(machine.state(), &StartupState::GssEncRequested);
        assert_eq!(
            machine.handle(startup(&[("user", "alice")])).unwrap(),
            StartupAction::Authenticate
        );
        assert_eq!(machine.state(), &StartupState::StartupReceived);
    }

    #[test]
    fn cancel_request_routes_key() {
        let mut machine = StartupMachine::new();
        let action = machine
            .handle(StartupRequest::Cancel {
                process_id: 7,
                secret_key: 9,
            })
            .unwrap();
        assert_eq!(
            action,
            StartupAction::Cancel {
                key: CancelKey::new(7, 9)
            }
        );
        assert_eq!(machine.state(), &StartupState::CancelRequested);
        assert_eq!(machine.cancel_key(), Some(CancelKey::new(7, 9)));
    }

    #[test]
    fn cancel_never_produces_an_error_action() {
        let mut machine = StartupMachine::new();
        let action = machine
            .handle(StartupRequest::Cancel {
                process_id: 1,
                secret_key: 2,
            })
            .unwrap();
        assert!(!matches!(action, StartupAction::Close));
        assert!(machine.params().is_none());
    }

    #[test]
    fn missing_user_is_invalid_authorization() {
        let mut machine = StartupMachine::new();
        let error = machine.handle(startup(&[("database", "db")])).unwrap_err();
        assert_eq!(error.code(), "28000");
        assert!(matches!(error, StartupError::InvalidAuthorization(_)));
        assert_eq!(machine.state(), &StartupState::Failed);
    }

    #[test]
    fn database_defaults_to_user() {
        let mut machine = StartupMachine::new();
        machine.handle(startup(&[("user", "alice")])).unwrap();
        assert_eq!(machine.params().unwrap().database, "alice");
    }

    #[test]
    fn duplicate_parameters_use_the_last_value() {
        let mut machine = StartupMachine::new();
        machine
            .handle(startup(&[("user", "alice"), ("user", "bob")]))
            .unwrap();
        assert_eq!(machine.params().unwrap().user, "bob");
    }

    #[test]
    fn too_many_parameters_are_rejected() {
        let mut parameters = vec![("user".to_owned(), "alice".to_owned())];
        for index in 0..MAX_STARTUP_PARAMETERS {
            parameters.push((format!("k{index}"), "v".to_owned()));
        }
        assert_eq!(parameters.len(), MAX_STARTUP_PARAMETERS + 1);
        let error = StartupParams::from_parameters(&parameters).unwrap_err();
        assert!(matches!(error, StartupError::ProtocolViolation(_)));
    }

    #[test]
    fn oversized_parameter_is_rejected() {
        let parameters = vec![
            ("user".to_owned(), "alice".to_owned()),
            ("big".to_owned(), "x".repeat(MAX_STARTUP_PARAMETER_LEN + 1)),
        ];
        let error = StartupParams::from_parameters(&parameters).unwrap_err();
        assert!(matches!(error, StartupError::ProtocolViolation(_)));
    }

    #[test]
    fn typed_startup_parameters() {
        let mut machine = StartupMachine::new();
        machine
            .handle(startup(&[
                ("user", "alice"),
                ("database", "app"),
                ("application_name", "psql"),
                ("client_encoding", "LATIN1"),
                ("options", "-c search_path=app --statement_timeout=5s"),
                ("replication", "database"),
                ("unknown", "kept"),
            ]))
            .unwrap();
        let params = machine.params().unwrap();
        assert_eq!(params.user, "alice");
        assert_eq!(params.database, "app");
        assert_eq!(params.application_name.as_deref(), Some("psql"));
        assert_eq!(params.client_encoding, ClientEncoding::Latin1);
        let options = params.options.as_ref().unwrap();
        assert_eq!(options.search_path.as_deref(), Some("app"));
        assert_eq!(
            options.settings,
            vec![
                ("search_path".to_owned(), "app".to_owned()),
                ("statement_timeout".to_owned(), "5s".to_owned()),
            ]
        );
        assert_eq!(params.replication, Some(ReplicationMode::Database));
        assert_eq!(
            params.extra,
            vec![("unknown".to_owned(), "kept".to_owned())]
        );
    }

    #[test]
    fn startup_options_preserve_escaped_values() {
        let raw =
            r"-c my.setting=hello\ world -c search_path=public,\ pg_catalog -c my.slashes=a\\b";
        let bytes = crate::encode_startup(&[("user", "alice"), ("options", raw)]);
        let mut machine = StartupMachine::new();
        assert_eq!(
            machine.read_and_handle(&mut bytes.as_slice()).unwrap(),
            StartupAction::Authenticate
        );
        let options = machine.params().unwrap().options.as_ref().unwrap();
        assert_eq!(options.raw, raw);
        assert_eq!(options.search_path.as_deref(), Some("public, pg_catalog"));
        assert_eq!(
            options.settings,
            vec![
                ("my.setting".to_owned(), "hello world".to_owned()),
                ("search_path".to_owned(), "public, pg_catalog".to_owned()),
                ("my.slashes".to_owned(), r"a\b".to_owned()),
            ]
        );
    }

    #[test]
    fn startup_options_follow_postgres_token_boundaries() {
        let raw = "-cmy.setting=a\\ b\u{b}--my.slashes=a\\\\b\t-cmy.unicode=café\u{a0}fin -cmy.trailing=abc\\";
        let options = StartupOptions::parse(raw);
        assert_eq!(
            options.settings,
            vec![
                ("my.setting".to_owned(), "a b".to_owned()),
                ("my.slashes".to_owned(), r"a\b".to_owned()),
                ("my.unicode".to_owned(), "café\u{a0}fin".to_owned()),
                ("my.trailing".to_owned(), "abc".to_owned()),
            ]
        );
    }

    #[test]
    fn invalid_replication_value_is_rejected() {
        let mut machine = StartupMachine::new();
        let error = machine
            .handle(startup(&[("user", "alice"), ("replication", "maybe")]))
            .unwrap_err();
        assert!(matches!(error, StartupError::InvalidReplication(_)));
        assert_eq!(error.code(), "22023");
        assert_eq!(
            error.message(),
            "invalid value for parameter \"replication\": \"maybe\""
        );
        assert_eq!(
            error.to_pg_error().hint.as_deref(),
            Some("Valid values are: \"false\", 0, \"true\", 1, \"database\".")
        );
        assert_eq!(machine.state(), &StartupState::Failed);
    }

    #[test]
    fn replication_is_checked_in_order_before_missing_user() {
        let error = StartupParams::from_parameters(&[
            ("replication".into(), "bad".into()),
            ("replication".into(), "true".into()),
        ])
        .unwrap_err();
        assert_eq!(error.code(), "22023");
        assert!(error.message().contains("\"bad\""));
    }

    #[test]
    fn invalid_utf8_parameter_value_is_a_protocol_violation() {
        let bytes = packet(b"user\0\xff\0");
        let mut machine = StartupMachine::new();
        let error = machine.read_and_handle(&mut bytes.as_slice()).unwrap_err();
        assert_eq!(error.code(), "08P01");
        assert!(matches!(error, StartupError::ProtocolViolation(_)));
        assert_eq!(machine.state(), &StartupState::Failed);
    }

    #[test]
    fn read_and_handle_valid_startup() {
        let bytes = crate::encode_startup(&[("user", "alice")]);
        let mut machine = StartupMachine::new();
        assert_eq!(
            machine.read_and_handle(&mut bytes.as_slice()).unwrap(),
            StartupAction::Authenticate
        );
        assert_eq!(machine.params().unwrap().user, "alice");
    }

    #[test]
    fn authentication_state_transitions() {
        let mut machine = StartupMachine::new();
        machine.handle(startup(&[("user", "alice")])).unwrap();
        machine.begin_authentication("scram-sha-256").unwrap();
        assert_eq!(
            machine.state(),
            &StartupState::Authenticating {
                mechanism: "scram-sha-256".to_owned()
            }
        );
        assert_eq!(
            machine.authentication_complete().unwrap(),
            StartupAction::SendReady
        );
        assert_eq!(machine.state(), &StartupState::Ready);
    }

    #[test]
    fn authentication_complete_without_exchange() {
        let mut machine = StartupMachine::new();
        machine.handle(startup(&[("user", "alice")])).unwrap();
        assert_eq!(
            machine.authentication_complete().unwrap(),
            StartupAction::SendReady
        );
        assert_eq!(machine.state(), &StartupState::Ready);
    }

    #[test]
    fn message_after_ready_is_rejected() {
        let mut machine = StartupMachine::new();
        machine.handle(startup(&[("user", "alice")])).unwrap();
        machine.authentication_complete().unwrap();
        assert!(matches!(
            machine.handle(StartupRequest::Ssl),
            Err(StartupError::ProtocolViolation(_))
        ));
        assert_eq!(machine.state(), &StartupState::Failed);
    }

    #[test]
    fn fail_action_closes() {
        let mut machine = StartupMachine::new();
        assert_eq!(machine.fail(), StartupAction::Close);
        assert_eq!(machine.state(), &StartupState::Failed);
    }

    #[test]
    fn startup_error_codes_and_conversion() {
        assert_eq!(StartupError::InvalidAuthorization("bad").code(), "28000");
        assert_eq!(StartupError::ProtocolViolation("bad").code(), "08P01");
        assert_eq!(StartupError::TooManyConnections.code(), "53300");
        let error = StartupError::TooManyConnections;
        assert_eq!(error.message(), "sorry, too many clients already");
        let pg_error = error.to_pg_error();
        assert_eq!(pg_error.code, "53300");
        assert_eq!(pg_error.severity, crate::ErrorSeverity::Fatal);
        assert_eq!(error.to_string(), "53300: sorry, too many clients already");
    }

    #[test]
    fn protocol_v3_2_startup_is_accepted() {
        let mut machine = StartupMachine::new();
        let request = StartupRequest::Startup {
            protocol_version: crate::PROTOCOL_VERSION_3_2,
            parameters: vec![("user".to_owned(), "alice".to_owned())],
        };
        assert_eq!(
            machine.handle(request).unwrap(),
            StartupAction::Authenticate
        );
        let params = machine.params().unwrap();
        assert_eq!(params.protocol_version, crate::PROTOCOL_VERSION_3_2);
        assert_eq!(
            machine.protocol_version(),
            Some(crate::PROTOCOL_VERSION_3_2)
        );
    }

    #[test]
    fn unrecognized_protocol_options_are_recorded() {
        let mut machine = StartupMachine::new();
        machine
            .handle(StartupRequest::Startup {
                protocol_version: crate::PROTOCOL_VERSION_3_0,
                parameters: vec![
                    ("user".to_owned(), "alice".to_owned()),
                    ("_pq_.foo".to_owned(), "bar".to_owned()),
                ],
            })
            .unwrap();
        assert_eq!(
            machine.params().unwrap().unrecognized_protocol_options,
            vec!["_pq_.foo".to_owned()]
        );
    }
}
