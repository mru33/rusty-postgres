//! SCRAM-SHA-256 client (RFC 5802, RFC 7677).
//!
//! Channel binding is not implemented: only the `SCRAM-SHA-256`
//! mechanism is offered, never `SCRAM-SHA-256-PLUS`, and the GS2 header is
//! `n,,` (no channel binding). `-PLUS` support (for example
//! `tls-server-end-point` over TLS) uses the same message flow with a different
//! GS2 header and channel-binding input.
//!
//! PostgreSQL takes the user name from the startup packet, so the SCRAM
//! client-first message carries an empty `n=` attribute, matching libpq.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{base64, constant_time_eq, hmac::hmac_sha256, pbkdf2::pbkdf2_hmac_sha256, sha256};

/// The only SASL mechanism this client implements.
pub(crate) const MECHANISM: &str = "SCRAM-SHA-256";

/// Upper bound on the PBKDF2 iteration count accepted from a server.
///
/// The count is chosen by the server and drives client CPU time, so a hostile
/// server must not be able to make the client spin for minutes.
const MAX_ITERATIONS: u32 = 1_000_000;

/// Why a SCRAM exchange failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScramError {
    /// The server sent a syntactically invalid message.
    Protocol(&'static str),
    /// The server reported an error with an `e=` attribute.
    ServerError(String),
    /// The server's final signature did not match the expected value.
    ServerSignatureMismatch,
}

impl fmt::Display for ScramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(reason) => write!(f, "invalid SCRAM message: {reason}"),
            Self::ServerError(message) => write!(f, "server rejected SCRAM exchange: {message}"),
            Self::ServerSignatureMismatch => {
                f.write_str("server signature did not match; aborting authentication")
            }
        }
    }
}

/// Client state for one SCRAM-SHA-256 exchange.
pub(crate) struct ScramClient {
    password: String,
    nonce: String,
    client_first_bare: String,
    server_signature: Option<[u8; 32]>,
}

impl ScramClient {
    /// Creates a client with a freshly generated nonce.
    pub(crate) fn new(password: &str) -> Self {
        Self::with_nonce(password, generate_nonce())
    }

    /// Creates a client with an explicit nonce, used by tests.
    pub(crate) fn with_nonce(password: &str, nonce: impl Into<String>) -> Self {
        let nonce = nonce.into();
        Self {
            password: password.to_owned(),
            client_first_bare: format!("n=,r={nonce}"),
            nonce,
            server_signature: None,
        }
    }

    /// The SASL initial response: GS2 header `n,,` plus the client-first message.
    pub(crate) fn client_first(&self) -> String {
        format!("n,,{}", self.client_first_bare)
    }

    /// Consumes the server-first message and returns the client-final message.
    pub(crate) fn client_final(&mut self, server_first: &str) -> Result<String, ScramError> {
        if field(server_first, 'm').is_some() {
            return Err(ScramError::Protocol(
                "unsupported mandatory SCRAM extension",
            ));
        }

        let server_nonce = field(server_first, 'r')
            .ok_or(ScramError::Protocol("server-first message has no nonce"))?;
        if server_nonce.len() <= self.nonce.len() || !server_nonce.starts_with(&self.nonce) {
            return Err(ScramError::Protocol(
                "server nonce does not extend the client nonce",
            ));
        }

        let salt = field(server_first, 's')
            .ok_or(ScramError::Protocol("server-first message has no salt"))
            .and_then(|encoded| {
                base64::decode(encoded)
                    .ok_or(ScramError::Protocol("server salt is not valid base64"))
            })?;
        if salt.is_empty() {
            return Err(ScramError::Protocol("server salt is empty"));
        }

        let iterations = field(server_first, 'i')
            .ok_or(ScramError::Protocol(
                "server-first message has no iteration count",
            ))
            .and_then(|value| {
                value
                    .parse::<u32>()
                    .map_err(|_| ScramError::Protocol("server iteration count is not a number"))
            })?;
        if iterations == 0 || iterations > MAX_ITERATIONS {
            return Err(ScramError::Protocol(
                "server iteration count is out of range",
            ));
        }

        let salted_password = pbkdf2_hmac_sha256(self.password.as_bytes(), &salt, iterations, 32);
        let client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = sha256::digest(&client_key);

        let client_final_without_proof = format!("c=biws,r={server_nonce}");
        let auth_message = format!(
            "{},{},{}",
            self.client_first_bare, server_first, client_final_without_proof
        );

        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut proof = [0u8; 32];
        for ((out, key), signature) in proof.iter_mut().zip(client_key).zip(client_signature) {
            *out = key ^ signature;
        }

        let server_key = hmac_sha256(&salted_password, b"Server Key");
        self.server_signature = Some(hmac_sha256(&server_key, auth_message.as_bytes()));

        Ok(format!(
            "{client_final_without_proof},p={}",
            base64::encode(&proof)
        ))
    }

    /// Verifies the server-final message, aborting on a signature mismatch.
    pub(crate) fn verify_server_final(&self, server_final: &str) -> Result<(), ScramError> {
        if let Some(error) = field(server_final, 'e') {
            return Err(ScramError::ServerError(error.to_owned()));
        }

        let verifier = field(server_final, 'v')
            .ok_or(ScramError::Protocol("server-final message has no verifier"))?;
        let verifier = base64::decode(verifier)
            .ok_or(ScramError::Protocol("server verifier is not valid base64"))?;
        let expected = self
            .server_signature
            .ok_or(ScramError::Protocol("no server signature was computed"))?;

        if constant_time_eq(&verifier, &expected) {
            Ok(())
        } else {
            Err(ScramError::ServerSignatureMismatch)
        }
    }
}

/// Finds the first `key=value` attribute in a comma-separated SCRAM message.
fn field(message: &str, key: char) -> Option<&str> {
    message.split(',').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name.len() == 1 && name.starts_with(key)).then_some(value)
    })
}

/// Generates a client nonce.
///
/// On Unix this reads `/dev/urandom`. Elsewhere (or if that fails) it mixes the
/// wall clock, the process id and a counter and hashes them. The fallback is
/// best effort; the nonce only has to make replay of a recorded exchange
/// infeasible, and SCRAM's security does not rest on it alone.
fn generate_nonce() -> String {
    #[cfg(unix)]
    {
        use std::io::Read;

        if let Ok(mut source) = std::fs::File::open("/dev/urandom") {
            let mut bytes = [0u8; 18];
            if source.read_exact(&mut bytes).is_ok() {
                return base64::encode(&bytes);
            }
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut seed = Vec::new();
    seed.extend_from_slice(&now.as_nanos().to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let digest = sha256::digest(&seed);
    base64::encode(&digest[..18])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: &[u8] = b"SCRAM test salt";
    const ITERATIONS: u32 = 4096;

    /// Server side of the exchange, implemented with this crate's primitives.
    fn server_verify(client_first: &str, server_first: &str, client_final: &str) -> [u8; 32] {
        let bare = client_first
            .strip_prefix("n,,")
            .expect("GS2 header without channel binding");
        let without_proof = client_final.rsplit_once(",p=").expect("client proof").0;
        let auth_message = format!("{bare},{server_first},{without_proof}");

        let salted = pbkdf2_hmac_sha256(b"pencil", SALT, ITERATIONS, 32);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256::digest(&client_key);
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());

        let proof = base64::decode(client_final.rsplit_once(",p=").unwrap().1).unwrap();
        let mut recovered = [0u8; 32];
        for ((out, proof), signature) in recovered.iter_mut().zip(proof).zip(client_signature) {
            *out = proof ^ signature;
        }
        assert_eq!(recovered, client_key, "client proof must verify");

        let server_key = hmac_sha256(&salted, b"Server Key");
        hmac_sha256(&server_key, auth_message.as_bytes())
    }

    #[test]
    fn full_exchange_succeeds() {
        let mut client = ScramClient::with_nonce("pencil", "fyko+d2lbbFgONRv9qkxdawL");
        let client_first = client.client_first();
        assert_eq!(client_first, "n,,n=,r=fyko+d2lbbFgONRv9qkxdawL");

        let server_first = format!(
            "r=fyko+d2lbbFgONRv9qkxdawLHo+Vgk7qvUOKUwuWLIWg4l/9SraGMHEE,s={},i={ITERATIONS}",
            base64::encode(SALT)
        );
        let client_final = client.client_final(&server_first).unwrap();
        assert!(
            client_final.starts_with(
                "c=biws,r=fyko+d2lbbFgONRv9qkxdawLHo+Vgk7qvUOKUwuWLIWg4l/9SraGMHEE,p="
            )
        );

        let server_signature = server_verify(&client_first, &server_first, &client_final);
        let server_final = format!("v={}", base64::encode(&server_signature));
        client.verify_server_final(&server_final).unwrap();
    }

    #[test]
    fn wrong_server_signature_is_rejected() {
        let mut client = ScramClient::with_nonce("pencil", "nonce");
        let server_first = format!("r=nonceSERVER,s={},i=4096", base64::encode(SALT));
        client.client_final(&server_first).unwrap();

        let wrong = format!("v={}", base64::encode(&[0u8; 32]));
        assert_eq!(
            client.verify_server_final(&wrong),
            Err(ScramError::ServerSignatureMismatch)
        );
    }

    #[test]
    fn server_error_attribute_is_reported() {
        let client = ScramClient::with_nonce("pencil", "nonce");
        assert_eq!(
            client.verify_server_final("e=invalid-proof"),
            Err(ScramError::ServerError("invalid-proof".to_owned()))
        );
    }

    #[test]
    fn nonce_must_extend_client_nonce() {
        let mut client = ScramClient::with_nonce("pencil", "clientnonce");
        let server_first = format!("r=other,s={},i=4096", base64::encode(SALT));
        assert_eq!(
            client.client_final(&server_first),
            Err(ScramError::Protocol(
                "server nonce does not extend the client nonce"
            ))
        );
    }

    #[test]
    fn malformed_server_first_is_rejected() {
        let mut client = ScramClient::with_nonce("pencil", "nonce");
        for message in [
            "s=c2FsdA==,i=4096".to_owned(),
            "r=nonceX,i=4096".to_owned(),
            "r=nonceX,s=%%%,i=4096".to_owned(),
            format!("r=nonceX,s={},i=0", base64::encode(SALT)),
            format!("r=nonceX,s={},i=4096,m=ext", base64::encode(SALT)),
        ] {
            assert!(
                matches!(client.client_final(&message), Err(ScramError::Protocol(_))),
                "expected {message:?} to be rejected"
            );
        }
    }

    #[test]
    fn generated_nonces_differ() {
        assert_ne!(generate_nonce(), generate_nonce());
    }
}
