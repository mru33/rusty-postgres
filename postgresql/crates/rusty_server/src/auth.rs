//! Host-based authentication, SCRAM-SHA-256 and the password methods.
//!
//! The rule table follows `pg_hba.conf`: the first matching `local`, `host`,
//! `hostssl` or `hostnossl` line decides the method for a connection.
//! `scram-sha-256` is the default for TCP connections; `trust` is the default
//! for Unix sockets and loopback when no rule table is present.
//!
//! Passwords are never stored in the clear. `initdb` writes SCRAM-SHA-256
//! verifiers into the catalog snapshot, and the server verifies them with
//! [`rusty_crypto`]. The cleartext and MD5 methods are kept for explicitly
//! configured legacy policies: cleartext can be checked against a SCRAM
//! verifier (the supplied password is run through the same KDF), while MD5
//! needs a legacy `md5...` verifier. MD5 is insecure and must not be used for
//! new deployments.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::IpAddr;

use rusty_crypto::{
    Md5, ScramServer, base64_encode, ct_eq, hex_encode, random_array, scram_sha256_keys,
    scram_sha256_verifier,
};
use rusty_pgwire::{
    DEFAULT_MAX_MESSAGE_LEN, FrontendMessage, PasswordMode, authentication_cleartext_password,
    authentication_md5_password, authentication_sasl, authentication_sasl_continue,
    authentication_sasl_final, read_frontend_message_with,
};

use crate::error::{DbError, sqlstate};

/// The authentication method a rule selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthMethod {
    /// Accept the connection without a password.
    Trust,
    /// SCRAM-SHA-256 (the recommended method).
    ScramSha256,
    /// Cleartext password, sent over the wire in the clear.
    Password,
    /// Legacy MD5 challenge-response.
    Md5,
    /// TLS client-certificate authentication.
    Cert,
}

impl AuthMethod {
    fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "trust" => Some(Self::Trust),
            "scram-sha-256" => Some(Self::ScramSha256),
            "password" => Some(Self::Password),
            "md5" => Some(Self::Md5),
            "cert" => Some(Self::Cert),
            _ => None,
        }
    }
}

/// The connection type of an HBA rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HbaKind {
    Local,
    Host,
    HostSsl,
    HostNoSsl,
}

/// How an HBA rule matches a peer address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddressMatch {
    All,
    SameHost,
    Cidr(Cidr),
}

/// A network prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cidr {
    network: u128,
    bits: u8,
    is_v6: bool,
}

impl Cidr {
    fn parse(text: &str) -> Option<Self> {
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address, Some(bits)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().ok()?;
        let (raw, max_bits, is_v6) = match address {
            IpAddr::V4(address) => (u128::from(u32::from(address)), 32, false),
            IpAddr::V6(address) => (u128::from(address), 128, true),
        };
        let bits = match bits {
            Some(bits) => bits.parse::<u8>().ok()?,
            None => max_bits,
        };
        if bits > max_bits {
            return None;
        }
        Some(Self {
            network: raw & prefix_mask(bits, is_v6),
            bits,
            is_v6,
        })
    }

    fn contains(self, address: IpAddr) -> bool {
        let (raw, is_v6) = match address {
            IpAddr::V4(address) => (u128::from(u32::from(address)), false),
            IpAddr::V6(address) => (u128::from(address), true),
        };
        if is_v6 != self.is_v6 {
            return false;
        }
        raw & prefix_mask(self.bits, self.is_v6) == self.network
    }
}

/// Returns the mask of a network prefix, sized for its address family.
fn prefix_mask(bits: u8, is_v6: bool) -> u128 {
    if bits == 0 {
        0
    } else if is_v6 {
        u128::MAX << (128 - u32::from(bits))
    } else {
        u128::from(u32::MAX << (32 - u32::from(bits)))
    }
}

/// One parsed HBA rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HbaRule {
    kind: HbaKind,
    database: String,
    user: String,
    address: AddressMatch,
    method: AuthMethod,
}

/// Authentication rules and the stored password verifiers.
#[derive(Clone, Debug, Default)]
pub(crate) struct AuthConfig {
    /// Rules in file order; the first match wins.
    pub rules: Vec<HbaRule>,
    /// Role name to stored verifier.
    pub credentials: BTreeMap<String, String>,
}

impl AuthConfig {
    /// Selects the method for a connection, or `None` when no rule matches.
    pub(crate) fn method(
        &self,
        local: bool,
        address: Option<IpAddr>,
        tls: bool,
        database: &str,
        user: &str,
    ) -> Option<AuthMethod> {
        if self.rules.is_empty() {
            return if local || address.is_some_and(|address| address.is_loopback()) {
                Some(AuthMethod::Trust)
            } else if tls {
                Some(AuthMethod::ScramSha256)
            } else {
                None
            };
        }
        for rule in &self.rules {
            let kind_matches = if local {
                rule.kind == HbaKind::Local
            } else {
                match rule.kind {
                    HbaKind::Host => true,
                    HbaKind::HostSsl => tls,
                    HbaKind::HostNoSsl => !tls,
                    HbaKind::Local => false,
                }
            };
            if !kind_matches {
                continue;
            }
            if !matches_name(&rule.database, database, user) {
                continue;
            }
            if !matches_name(&rule.user, user, user) {
                continue;
            }
            let address_matches = match rule.address {
                AddressMatch::All => true,
                AddressMatch::SameHost => address.is_some_and(|address| address.is_loopback()),
                AddressMatch::Cidr(cidr) => address.is_some_and(|address| cidr.contains(address)),
            };
            if address_matches {
                return Some(rule.method);
            }
        }
        None
    }
}

fn matches_name(pattern: &str, value: &str, user: &str) -> bool {
    match pattern {
        "all" => true,
        "sameuser" => value == user,
        other => other == value,
    }
}

/// Parses a `pg_hba.conf`-style file.
///
/// # Errors
///
/// Returns a [`DbError`] for a malformed rule or an unknown authentication
/// method.
pub(crate) fn parse_hba(text: &str) -> Result<Vec<HbaRule>, DbError> {
    let mut rules = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let kind = match fields.first().map(|field| field.to_ascii_lowercase()) {
            Some(kind) => match kind.as_str() {
                "local" => HbaKind::Local,
                "host" => HbaKind::Host,
                "hostssl" => HbaKind::HostSsl,
                "hostnossl" => HbaKind::HostNoSsl,
                other => {
                    return Err(hba_error(
                        number,
                        &format!("unknown connection type {other}"),
                    ));
                }
            },
            None => continue,
        };
        let (database, user, address, method) = if kind == HbaKind::Local {
            if fields.len() < 4 {
                return Err(hba_error(number, "expected TYPE DATABASE USER METHOD"));
            }
            (fields[1], fields[2], AddressMatch::All, fields[3])
        } else {
            if fields.len() < 5 {
                return Err(hba_error(
                    number,
                    "expected TYPE DATABASE USER ADDRESS METHOD",
                ));
            }
            let address = match fields[3].to_ascii_lowercase().as_str() {
                "all" => AddressMatch::All,
                "samehost" => AddressMatch::SameHost,
                other => AddressMatch::Cidr(
                    Cidr::parse(other)
                        .ok_or_else(|| hba_error(number, "invalid address or CIDR mask"))?,
                ),
            };
            (fields[1], fields[2], address, fields[4])
        };
        let method = AuthMethod::parse(method)
            .ok_or_else(|| hba_error(number, &format!("unknown authentication method {method}")))?;
        rules.push(HbaRule {
            kind,
            database: database.to_owned(),
            user: user.to_owned(),
            address,
            method,
        });
    }
    Ok(rules)
}

fn hba_error(line: usize, reason: &str) -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        format!("invalid pg_hba.conf line {}: {reason}", line + 1),
    )
}

/// Runs the authentication exchange for one connection.
///
/// Sends the challenge messages but not the final `AuthenticationOk`, which
/// the caller sends once this returns successfully.
///
/// # Errors
///
/// Returns `28P01` for bad credentials (including an unknown user, with the
/// same message), `28000` when no rule accepts the connection, and `08P01`
/// for malformed SASL messages.
pub(crate) struct ConnectionContext {
    pub(crate) local: bool,
    pub(crate) address: Option<IpAddr>,
    pub(crate) tls: bool,
    pub(crate) peer_authenticated: bool,
    pub(crate) peer_common_name: Option<String>,
}

pub(crate) fn authenticate<S: Read + Write>(
    stream: &mut S,
    config: &AuthConfig,
    connection: &ConnectionContext,
    channel_binding: Option<&[u8]>,
    database: &str,
    user: &str,
) -> Result<(), DbError> {
    let method = config
        .method(
            connection.local,
            connection.address,
            connection.tls,
            database,
            user,
        )
        .ok_or_else(|| {
            DbError::new(
                "28000",
                format!(
                    "no pg_hba.conf entry for host \"{}\", user \"{user}\", database \"{database}\", {}",
                    connection
                        .address
                        .map_or_else(|| "local".to_owned(), |address| address.to_string()),
                    if connection.tls {
                        "SSL encryption"
                    } else {
                        "no encryption"
                    }
                ),
            )
        })?;
    match method {
        AuthMethod::Trust => Ok(()),
        AuthMethod::ScramSha256 => scram(stream, config, user, channel_binding),
        AuthMethod::Password => cleartext(stream, config, user),
        AuthMethod::Md5 => md5(stream, config, user),
        AuthMethod::Cert => cert_authenticate(connection, user),
    }
}

fn scram<S: Read + Write>(
    stream: &mut S,
    config: &AuthConfig,
    user: &str,
    channel_binding: Option<&[u8]>,
) -> Result<(), DbError> {
    let known = config.credentials.get(user);
    let verifier = match known {
        Some(verifier) => verifier.clone(),
        None => scram_sha256_verifier("invalid-password", b"rusty-dummy-salt", 4096)
            .map_err(internal)?,
    };
    let nonce = base64_encode(&random_array::<18>().map_err(internal)?);
    let mut server = ScramServer::new_with_channel_binding(&verifier, &nonce, channel_binding)
        .map_err(internal)?;

    let mechanisms: &[&str] = if channel_binding.is_some() {
        &["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]
    } else {
        &["SCRAM-SHA-256"]
    };
    send(stream, &authentication_sasl(mechanisms))?;
    let message =
        read_frontend_message_with(stream, DEFAULT_MAX_MESSAGE_LEN, PasswordMode::SaslInitial)
            .map_err(protocol)?;
    let (mechanism, data) = match message {
        FrontendMessage::SaslInitialResponse { mechanism, data } => (mechanism, data),
        _ => return Err(sasl_error("expected SASL initial response")),
    };
    let supported = mechanism == "SCRAM-SHA-256"
        || (mechanism == "SCRAM-SHA-256-PLUS" && channel_binding.is_some());
    if !supported {
        return Err(sasl_error(&format!(
            "unsupported SASL mechanism {mechanism}"
        )));
    }
    let client_first = std::str::from_utf8(&data)
        .map_err(|_| sasl_error("SASL initial response is not valid UTF-8"))?;
    let server_first = server
        .handle_client_first(client_first)
        .map_err(scram_error)?;
    send(
        stream,
        &authentication_sasl_continue(server_first.as_bytes()),
    )?;

    let message =
        read_frontend_message_with(stream, DEFAULT_MAX_MESSAGE_LEN, PasswordMode::SaslResponse)
            .map_err(protocol)?;
    let data = match message {
        FrontendMessage::SaslResponse(data) => data,
        FrontendMessage::PasswordMessage(data) => data,
        _ => return Err(sasl_error("expected SASL response")),
    };
    let client_final =
        std::str::from_utf8(&data).map_err(|_| sasl_error("SASL response is not valid UTF-8"))?;
    let server_final = server
        .handle_client_final(client_final)
        .map_err(scram_error)?;
    send(stream, &authentication_sasl_final(server_final.as_bytes()))?;

    if known.is_none() {
        return Err(authentication_failed(user));
    }
    Ok(())
}

fn cleartext<S: Read + Write>(
    stream: &mut S,
    config: &AuthConfig,
    user: &str,
) -> Result<(), DbError> {
    send(stream, &authentication_cleartext_password())?;
    let password = read_password(stream)?;
    let verifier = config.credentials.get(user);
    let valid = match verifier {
        Some(verifier) => verify_cleartext(verifier, &password),
        None => false,
    };
    if valid {
        Ok(())
    } else {
        Err(authentication_failed(user))
    }
}

fn verify_cleartext(verifier: &str, password: &str) -> bool {
    let Ok(keys) = rusty_crypto::parse_scram_sha256_verifier(verifier) else {
        return false;
    };
    match scram_sha256_keys(password, &keys.salt, keys.iterations) {
        Ok(candidate) => ct_eq(&candidate.stored_key, &keys.stored_key),
        Err(_) => false,
    }
}

fn md5<S: Read + Write>(stream: &mut S, config: &AuthConfig, user: &str) -> Result<(), DbError> {
    let salt = random_array::<4>().map_err(internal)?;
    send(stream, &authentication_md5_password(salt))?;
    let response = read_password(stream)?;
    let verifier = config.credentials.get(user);
    let valid = match verifier.and_then(|verifier| verifier.strip_prefix("md5")) {
        Some(inner) if inner.len() == 32 => {
            let mut hasher = Md5::new();
            hasher.update(inner.as_bytes());
            hasher.update(&salt);
            let expected = format!("md5{}", hex_encode(&hasher.finalize()));
            ct_eq(response.as_bytes(), expected.as_bytes())
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(authentication_failed(user))
    }
}

fn read_password<S: Read + Write>(stream: &mut S) -> Result<String, DbError> {
    let message =
        read_frontend_message_with(stream, DEFAULT_MAX_MESSAGE_LEN, PasswordMode::Password)
            .map_err(protocol)?;
    let FrontendMessage::PasswordMessage(payload) = message else {
        return Err(sasl_error("expected a password message"));
    };
    let payload = match payload.split_last() {
        Some((0, rest)) => rest,
        _ => &payload,
    };
    String::from_utf8(payload.to_vec()).map_err(|_| sasl_error("password is not valid UTF-8"))
}

fn send<S: Write>(stream: &mut S, bytes: &[u8]) -> Result<(), DbError> {
    stream.write_all(bytes).map_err(io_error)?;
    stream.flush().map_err(io_error)
}

fn cert_authenticate(connection: &ConnectionContext, user: &str) -> Result<(), DbError> {
    if !connection.tls {
        return Err(DbError::new(
            sqlstate::INVALID_AUTHORIZATION_SPECIFICATION,
            "certificate authentication is only allowed over TLS connections",
        ));
    }
    if !connection.peer_authenticated {
        return Err(DbError::new(
            "28000",
            format!("client certificate is required for cert authentication for user \"{user}\""),
        ));
    }
    let Some(common_name) = connection.peer_common_name.as_deref() else {
        return Err(DbError::new(
            "28000",
            format!("client certificate has no common name for user \"{user}\""),
        ));
    };
    if common_name != user {
        return Err(DbError::new(
            "28000",
            format!(
                "certificate authentication failed for user \"{user}\": common name \"{common_name}\" does not match"
            ),
        ));
    }
    Ok(())
}

fn authentication_failed(user: &str) -> DbError {
    DbError::new(
        "28P01",
        format!("password authentication failed for user \"{user}\""),
    )
}

fn sasl_error(message: &str) -> DbError {
    DbError::new(sqlstate::PROTOCOL_VIOLATION, message)
}

fn scram_error(error: rusty_crypto::CryptoError) -> DbError {
    match error {
        rusty_crypto::CryptoError::AuthenticationFailed => {
            DbError::new("28P01", "password authentication failed")
        }
        other => sasl_error(&other.to_string()),
    }
}

fn protocol(error: rusty_pgwire::PgWireError) -> DbError {
    DbError::protocol_violation(error.to_string())
}

fn internal(error: impl std::fmt::Display) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, error.to_string())
}

fn io_error(error: std::io::Error) -> DbError {
    DbError::new(sqlstate::CONNECTION_EXCEPTION, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::{AuthConfig, AuthMethod, Cidr, parse_hba};

    fn address(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn default_policy_trusts_local_and_challenges_remote() {
        let config = AuthConfig::default();
        assert_eq!(
            config.method(true, None, false, "postgres", "postgres"),
            Some(AuthMethod::Trust)
        );
        assert_eq!(
            config.method(
                false,
                Some(address("127.0.0.1")),
                false,
                "postgres",
                "postgres"
            ),
            Some(AuthMethod::Trust)
        );
        assert_eq!(
            config.method(
                false,
                Some(address("10.0.0.5")),
                true,
                "postgres",
                "postgres"
            ),
            Some(AuthMethod::ScramSha256)
        );
        assert_eq!(
            config.method(
                false,
                Some(address("10.0.0.5")),
                false,
                "postgres",
                "postgres"
            ),
            None,
            "remote plaintext is refused without an explicit HBA rule"
        );
    }

    #[test]
    fn rules_are_matched_in_order() {
        let rules = parse_hba(
            "local all all trust\n\
             host all all 127.0.0.1/32 scram-sha-256\n\
             hostssl all all 10.0.0.0/8 md5\n",
        )
        .unwrap();
        let config = AuthConfig {
            rules,
            credentials: Default::default(),
        };
        assert_eq!(
            config.method(true, None, false, "postgres", "postgres"),
            Some(AuthMethod::Trust)
        );
        assert_eq!(
            config.method(
                false,
                Some(address("127.0.0.1")),
                false,
                "postgres",
                "postgres"
            ),
            Some(AuthMethod::ScramSha256)
        );
        assert_eq!(
            config.method(
                false,
                Some(address("10.1.2.3")),
                true,
                "postgres",
                "postgres"
            ),
            Some(AuthMethod::Md5)
        );
        assert_eq!(
            config.method(
                false,
                Some(address("10.1.2.3")),
                false,
                "postgres",
                "postgres"
            ),
            None,
            "hostssl does not match a plaintext connection"
        );
    }

    #[test]
    fn cidr_matching_handles_both_families() {
        let v4 = Cidr::parse("192.168.0.0/16").unwrap();
        assert!(v4.contains(address("192.168.4.5")));
        assert!(!v4.contains(address("10.0.0.1")));
        let v6 = Cidr::parse("::1/128").unwrap();
        assert!(v6.contains(address("::1")));
        assert!(!v6.contains(address("127.0.0.1")));
        assert!(Cidr::parse("192.168.0.0/33").is_none());
    }

    #[test]
    fn malformed_rules_are_reported() {
        assert!(parse_hba("host all all 127.0.0.1/32").is_err());
        assert!(parse_hba("host all all 127.0.0.1/32 no-such-method").is_err());
        assert!(parse_hba("nonsense all all trust").is_err());
    }

    #[test]
    fn cert_method_is_parsed_and_requires_tls_cert() {
        let rules = parse_hba("hostssl all all 127.0.0.1/32 cert\n").unwrap();
        let config = AuthConfig {
            rules,
            credentials: Default::default(),
        };
        assert_eq!(
            config.method(false, Some(address("127.0.0.1")), true, "postgres", "postgres"),
            Some(AuthMethod::Cert)
        );
        // cert over plaintext hostssl rule does not match (hostssl requires tls)
        assert_eq!(
            config.method(false, Some(address("127.0.0.1")), false, "postgres", "postgres"),
            None
        );

        let ctx = super::ConnectionContext {
            local: false,
            address: Some(address("127.0.0.1")),
            tls: true,
            peer_authenticated: true,
            peer_common_name: Some("postgres".to_owned()),
        };
        assert!(super::cert_authenticate(&ctx, "postgres").is_ok());

        let bad_cn = super::ConnectionContext {
            local: false,
            address: Some(address("127.0.0.1")),
            tls: true,
            peer_authenticated: true,
            peer_common_name: Some("other".to_owned()),
        };
        assert!(super::cert_authenticate(&bad_cn, "postgres").is_err());

        let no_cert = super::ConnectionContext {
            local: false,
            address: Some(address("127.0.0.1")),
            tls: true,
            peer_authenticated: false,
            peer_common_name: None,
        };
        assert!(super::cert_authenticate(&no_cert, "postgres").is_err());
    }
}
