//! SCRAM-SHA-256 (RFC 5802, RFC 7677) and PostgreSQL's verifier format.
//!
//! PostgreSQL authenticates with SCRAM-SHA-256 and stores credentials as
//! `SCRAM-SHA-256$<iterations>:<salt>$<stored key>:<server key>` (base64).
//! This module implements both ends of the exchange plus that verifier format.
//!
//! # SASLprep limits
//!
//! [`saslprep`] is a deliberately small subset of RFC 4013: it maps the
//! non-ASCII space characters to a space, removes the characters that RFC 3454
//! table B.1 maps to nothing, and rejects ASCII control characters. It does
//! **not** perform the NFKC Unicode normalization that full SASLprep requires
//! (this crate has no Unicode tables) and rejects any other non-ASCII input.
//! SCRAM functions fall back to the raw password when SASLprep fails, which is
//! what PostgreSQL's libpq does, so non-ASCII passwords still interoperate.

use crate::{
    CryptoError, Sha256, Sha384, Sha512, base64_decode, base64_encode, ct_eq, hmac_sha256,
    parse_certificate, pbkdf2_hmac_sha256, zeroize,
};

/// Smallest iteration count accepted by this module.
const MIN_ITERATIONS: u32 = 1;
/// Largest iteration count accepted, to bound the work a peer can demand.
const MAX_ITERATIONS: u32 = 1_000_000;

fn invalid(reason: impl Into<String>) -> CryptoError {
    CryptoError::InvalidInput(reason.into())
}

/// Prepare a password according to a subset of SASLprep (RFC 4013).
///
/// Non-ASCII space characters are mapped to a space and the RFC 3454 B.1
/// characters are removed. ASCII control characters are prohibited. The NFKC
/// normalization step is not implemented (this crate has no Unicode tables),
/// and any other non-ASCII input is rejected. Returns
/// [`CryptoError::InvalidInput`] for prohibited or unsupported input.
pub fn saslprep(input: &str) -> Result<String, CryptoError> {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}' => out.push(' '),
            '\u{00AD}'
            | '\u{034F}'
            | '\u{1806}'
            | '\u{200B}'..='\u{200D}'
            | '\u{2060}'
            | '\u{FEFF}' => {}
            c if c.is_ascii_control() => {
                return Err(invalid("SASLprep: ASCII control characters are prohibited"));
            }
            c if c.is_ascii() => out.push(c),
            _ => {
                return Err(invalid(
                    "SASLprep: non-ASCII input needs Unicode normalization, which is unsupported",
                ));
            }
        }
    }
    Ok(out)
}

/// Apply [`saslprep`], falling back to the raw password on failure.
///
/// This mirrors PostgreSQL's libpq, which uses the original bytes when
/// SASLprep refuses the password.
pub fn prepared_password(password: &str) -> String {
    saslprep(password).unwrap_or_else(|_| password.to_string())
}

/// Validate a SCRAM nonce: non-empty printable ASCII, no commas (RFC 5802).
pub fn validate_nonce(nonce: &str) -> Result<(), CryptoError> {
    if nonce.is_empty() {
        return Err(invalid("SCRAM nonce must not be empty"));
    }
    if !nonce
        .bytes()
        .all(|b| (0x21..=0x7e).contains(&b) && b != b',')
    {
        return Err(invalid(
            "SCRAM nonce must be printable ASCII without commas",
        ));
    }
    Ok(())
}

/// Compute the `tls-server-end-point` channel-binding data for a certificate.
///
/// RFC 5929 defines this as a hash of the DER certificate using the hash of
/// the certificate's signature algorithm, except that MD5 and SHA-1 are
/// upgraded to SHA-256. Algorithms this crate does not recognize fall back to
/// SHA-256. The result is what [`ScramClient::new_with_channel_binding`] and
/// [`ScramServer::new_with_channel_binding`] expect.
pub fn tls_server_end_point(certificate_der: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let certificate = parse_certificate(certificate_der)?;
    let digest = match certificate.signature_algorithm.as_str() {
        // MD5 and SHA-1 are deliberately not allowed by RFC 5929.
        "1.2.840.113549.1.1.12" | "1.2.840.10045.4.3.3" => Sha384::digest(certificate_der).to_vec(),
        "1.2.840.113549.1.1.13" | "1.2.840.10045.4.3.4" => Sha512::digest(certificate_der).to_vec(),
        _ => Sha256::digest(certificate_der).to_vec(),
    };
    Ok(digest)
}

fn escape_username(username: &str) -> String {
    username.replace('=', "=3D").replace(',', "=2C")
}

fn attributes(message: &str) -> Result<Vec<(char, &str)>, CryptoError> {
    let mut out = Vec::new();
    for part in message.split(',') {
        let (name, value) = part
            .split_once('=')
            .ok_or_else(|| invalid("malformed SCRAM attribute"))?;
        let mut chars = name.chars();
        let name = chars
            .next()
            .ok_or_else(|| invalid("empty SCRAM attribute name"))?;
        if chars.next().is_some() {
            return Err(invalid("SCRAM attribute names are one character"));
        }
        out.push((name, value));
    }
    Ok(out)
}

fn attribute<'a>(attrs: &[(char, &'a str)], name: char) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(attr_name, _)| *attr_name == name)
        .map(|(_, value)| *value)
}

fn require_attribute<'a>(attrs: &[(char, &'a str)], name: char) -> Result<&'a str, CryptoError> {
    attribute(attrs, name).ok_or_else(|| invalid(format!("missing SCRAM attribute '{name}'")))
}

fn validate_iterations(iterations: u32) -> Result<(), CryptoError> {
    if (MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
        Ok(())
    } else {
        Err(invalid(format!(
            "SCRAM iteration count must be between {MIN_ITERATIONS} and {MAX_ITERATIONS}"
        )))
    }
}

fn fixed_32(bytes: Vec<u8>) -> Result<[u8; 32], CryptoError> {
    if bytes.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// SCRAM-SHA-256 keys derived from a password.
///
/// The stored and server keys are zeroized when the value is dropped, and the
/// `Debug` representation redacts them.
#[derive(Clone, PartialEq, Eq)]
pub struct ScramKeys {
    /// Salt used for key derivation.
    pub salt: Vec<u8>,
    /// Iteration count used for key derivation.
    pub iterations: u32,
    /// `SHA-256(HMAC(SaltedPassword, "Client Key"))`.
    pub stored_key: [u8; 32],
    /// `HMAC(SaltedPassword, "Server Key")`.
    pub server_key: [u8; 32],
}

impl std::fmt::Debug for ScramKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScramKeys")
            .field("salt", &self.salt)
            .field("iterations", &self.iterations)
            .field("stored_key", &"<redacted>")
            .field("server_key", &"<redacted>")
            .finish()
    }
}

impl Drop for ScramKeys {
    fn drop(&mut self) {
        zeroize(&mut self.salt);
        zeroize(&mut self.stored_key);
        zeroize(&mut self.server_key);
    }
}

/// Derive the SCRAM-SHA-256 client/server keys from a password.
///
/// The password is prepared with [`prepared_password`]. Returns
/// [`CryptoError::InvalidInput`] if `iterations` is outside `1..=1_000_000`
/// or the salt is empty, and [`CryptoError::InvalidLength`] never occurs here.
pub fn scram_sha256_keys(
    password: &str,
    salt: &[u8],
    iterations: u32,
) -> Result<ScramKeys, CryptoError> {
    if salt.is_empty() {
        return Err(invalid("SCRAM salt must not be empty"));
    }
    validate_iterations(iterations)?;
    let prepared = prepared_password(password);
    let mut salted_password = pbkdf2_hmac_sha256(prepared.as_bytes(), salt, iterations, 32)?;
    let mut prepared_bytes = prepared.into_bytes();
    zeroize(&mut prepared_bytes);
    let mut client_key = hmac_sha256(&salted_password, b"Client Key");
    let stored_key = Sha256::digest(&client_key);
    let server_key = hmac_sha256(&salted_password, b"Server Key");
    zeroize(&mut salted_password);
    zeroize(&mut client_key);
    Ok(ScramKeys {
        salt: salt.to_vec(),
        iterations,
        stored_key,
        server_key,
    })
}

/// Build a PostgreSQL `SCRAM-SHA-256$...` verifier string.
///
/// This is the value stored in `pg_authid.rolpassword` and handed to clients
/// by the server. `iterations` should be at least 4096 in production (this
/// module accepts `1..=1_000_000` so tests can use small counts).
pub fn scram_sha256_verifier(
    password: &str,
    salt: &[u8],
    iterations: u32,
) -> Result<String, CryptoError> {
    let keys = scram_sha256_keys(password, salt, iterations)?;
    Ok(format!(
        "SCRAM-SHA-256${}:{}${}:{}",
        keys.iterations,
        base64_encode(&keys.salt),
        base64_encode(&keys.stored_key),
        base64_encode(&keys.server_key)
    ))
}

/// Parse a PostgreSQL `SCRAM-SHA-256$...` verifier.
///
/// Returns [`CryptoError::InvalidInput`] for malformed or unsupported
/// verifiers and [`CryptoError::InvalidLength`] if a key is not 32 bytes.
pub fn parse_scram_sha256_verifier(verifier: &str) -> Result<ScramKeys, CryptoError> {
    let mut parts = verifier.split('$');
    let mechanism = parts
        .next()
        .ok_or_else(|| invalid("empty SCRAM verifier"))?;
    if mechanism != "SCRAM-SHA-256" {
        return Err(invalid("unsupported SCRAM verifier mechanism"));
    }
    let params = parts
        .next()
        .ok_or_else(|| invalid("SCRAM verifier is missing parameters"))?;
    let keys_part = parts
        .next()
        .ok_or_else(|| invalid("SCRAM verifier is missing keys"))?;
    if parts.next().is_some() {
        return Err(invalid("SCRAM verifier has trailing data"));
    }
    let (iterations, salt) = params
        .split_once(':')
        .ok_or_else(|| invalid("SCRAM verifier parameters must be iterations:salt"))?;
    let iterations: u32 = iterations
        .parse()
        .map_err(|_| invalid("invalid SCRAM iteration count"))?;
    validate_iterations(iterations)?;
    let salt = base64_decode(salt)?;
    if salt.is_empty() {
        return Err(invalid("SCRAM salt must not be empty"));
    }
    let (stored, server) = keys_part
        .split_once(':')
        .ok_or_else(|| invalid("SCRAM verifier keys must be stored:server"))?;
    Ok(ScramKeys {
        salt,
        iterations,
        stored_key: fixed_32(base64_decode(stored)?)?,
        server_key: fixed_32(base64_decode(server)?)?,
    })
}

struct ClientStep {
    client_final_without_proof: String,
    proof: [u8; 32],
    server_signature: [u8; 32],
}

impl Drop for ClientStep {
    fn drop(&mut self) {
        zeroize(&mut self.proof);
        zeroize(&mut self.server_signature);
    }
}

fn compute_client(
    password: &str,
    client_first_bare: &str,
    server_first: &str,
    cbind_input: &[u8],
) -> Result<ClientStep, CryptoError> {
    let first_attrs = attributes(client_first_bare)?;
    let client_nonce = require_attribute(&first_attrs, 'r')?;
    validate_nonce(client_nonce)?;

    let attrs = attributes(server_first)?;
    if attrs.iter().any(|(name, _)| *name == 'm') {
        return Err(invalid("unsupported mandatory SCRAM extension"));
    }
    let nonce = require_attribute(&attrs, 'r')?;
    if nonce.len() <= client_nonce.len() || !nonce.starts_with(client_nonce) {
        return Err(invalid("server nonce does not extend the client nonce"));
    }
    let salt = base64_decode(require_attribute(&attrs, 's')?)?;
    if salt.is_empty() {
        return Err(invalid("SCRAM salt must not be empty"));
    }
    let iterations: u32 = require_attribute(&attrs, 'i')?
        .parse()
        .map_err(|_| invalid("invalid SCRAM iteration count"))?;
    validate_iterations(iterations)?;

    let prepared = prepared_password(password);
    let mut salted_password = pbkdf2_hmac_sha256(prepared.as_bytes(), &salt, iterations, 32)?;
    let mut prepared_bytes = prepared.into_bytes();
    zeroize(&mut prepared_bytes);
    let mut client_key = hmac_sha256(&salted_password, b"Client Key");
    let stored_key = Sha256::digest(&client_key);
    let server_key = hmac_sha256(&salted_password, b"Server Key");
    zeroize(&mut salted_password);

    let client_final_without_proof = format!("c={},r={nonce}", base64_encode(cbind_input));
    let auth_message = format!("{client_first_bare},{server_first},{client_final_without_proof}");
    let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut proof = [0u8; 32];
    for ((proof_byte, key_byte), signature_byte) in proof
        .iter_mut()
        .zip(client_key.iter())
        .zip(client_signature.iter())
    {
        *proof_byte = key_byte ^ signature_byte;
    }
    let server_signature = hmac_sha256(&server_key, auth_message.as_bytes());
    zeroize(&mut client_key);

    Ok(ClientStep {
        client_final_without_proof,
        proof,
        server_signature,
    })
}

/// Client side of a SCRAM-SHA-256 exchange.
///
/// ```no_run
/// use rusty_crypto::ScramClient;
/// let mut client = ScramClient::new("user", "secret", "clientnonce").unwrap();
/// let first = client.client_first();
/// // send `first`, receive `server_first`, then:
/// // client.handle_server_first(&server_first).unwrap();
/// // let final_message = client.client_final().unwrap();
/// // client.verify_server_final(&server_final).unwrap();
/// ```
pub struct ScramClient {
    password: String,
    client_first_bare: String,
    gs2_header: String,
    channel_binding: Option<Vec<u8>>,
    step: Option<ClientStep>,
}

impl Drop for ScramClient {
    fn drop(&mut self) {
        let mut password = std::mem::take(&mut self.password).into_bytes();
        zeroize(&mut password);
    }
}

impl ScramClient {
    /// Start a client exchange without channel binding.
    ///
    /// `client_nonce` must be unique per connection, printable ASCII without
    /// commas (see [`validate_nonce`]). It should contain randomness; use
    /// [`random_bytes`](crate::random_bytes) and base64 for that.
    pub fn new(username: &str, password: &str, client_nonce: &str) -> Result<Self, CryptoError> {
        Self::new_with_channel_binding(username, password, client_nonce, None)
    }

    /// Start a client exchange, optionally using `tls-server-end-point`
    /// channel binding (RFC 5929).
    ///
    /// `channel_binding` is the hash of the server certificate, as returned by
    /// [`tls_server_end_point`]. When it is `Some`, the GS2 header is
    /// `p=tls-server-end-point,,` and the binding data is mixed into the
    /// client-final `c=` attribute, which ties the authentication exchange to
    /// the TLS connection the client actually sees.
    pub fn new_with_channel_binding(
        username: &str,
        password: &str,
        client_nonce: &str,
        channel_binding: Option<&[u8]>,
    ) -> Result<Self, CryptoError> {
        validate_nonce(client_nonce)?;
        if username.contains('\0') {
            return Err(invalid("SCRAM username must not contain NUL"));
        }
        let gs2_header = if channel_binding.is_some() {
            "p=tls-server-end-point,,"
        } else {
            "n,,"
        };
        Ok(Self {
            password: password.to_string(),
            client_first_bare: format!("n={},r={}", escape_username(username), client_nonce),
            gs2_header: gs2_header.to_string(),
            channel_binding: channel_binding.map(<[u8]>::to_vec),
            step: None,
        })
    }

    /// The full client-first message, including the GS2 header.
    pub fn client_first(&self) -> String {
        format!("{}{}", self.gs2_header, self.client_first_bare)
    }

    /// The client-first message without the GS2 header.
    pub fn client_first_bare(&self) -> &str {
        &self.client_first_bare
    }

    /// Process the server-first message and derive the proof.
    ///
    /// Returns [`CryptoError::InvalidInput`] for a malformed message or a
    /// nonce that does not extend the client nonce.
    pub fn handle_server_first(&mut self, server_first: &str) -> Result<(), CryptoError> {
        let mut cbind_input = self.gs2_header.as_bytes().to_vec();
        if let Some(binding) = &self.channel_binding {
            cbind_input.extend_from_slice(binding);
        }
        self.step = Some(compute_client(
            &self.password,
            &self.client_first_bare,
            server_first,
            &cbind_input,
        )?);
        Ok(())
    }

    /// The client-final message, including the base64 proof.
    ///
    /// Returns [`CryptoError::InvalidInput`] if [`Self::handle_server_first`]
    /// has not run.
    pub fn client_final(&self) -> Result<String, CryptoError> {
        let step = self
            .step
            .as_ref()
            .ok_or_else(|| invalid("server-first message not handled yet"))?;
        Ok(format!(
            "{},p={}",
            step.client_final_without_proof,
            base64_encode(&step.proof)
        ))
    }

    /// Verify the server-final message (its `v=` signature).
    ///
    /// Returns [`CryptoError::AuthenticationFailed`] on a bad signature and
    /// [`CryptoError::InvalidInput`] for a malformed message or a server `e=`
    /// error.
    pub fn verify_server_final(&self, server_final: &str) -> Result<(), CryptoError> {
        let step = self
            .step
            .as_ref()
            .ok_or_else(|| invalid("server-first message not handled yet"))?;
        let attrs = attributes(server_final)?;
        if let Some(error) = attribute(&attrs, 'e') {
            return Err(invalid(format!("server reported SCRAM error: {error}")));
        }
        let signature = base64_decode(require_attribute(&attrs, 'v')?)?;
        if !ct_eq(&signature, &step.server_signature) {
            return Err(CryptoError::AuthenticationFailed);
        }
        Ok(())
    }
}

/// Server side of a SCRAM-SHA-256 exchange.
///
/// ```no_run
/// use rusty_crypto::{ScramServer, scram_sha256_verifier};
/// let verifier = scram_sha256_verifier("secret", b"0123456789abcdef", 4096).unwrap();
/// let mut server = ScramServer::new(&verifier, "servernonce").unwrap();
/// // let server_first = server.handle_client_first(&client_first).unwrap();
/// // let server_final = server.handle_client_final(&client_final).unwrap();
/// ```
pub struct ScramServer {
    keys: ScramKeys,
    server_nonce: String,
    client_first_bare: Option<String>,
    server_first: Option<String>,
    full_nonce: Option<String>,
    channel_binding: Option<Vec<u8>>,
    cbind_input: Option<Vec<u8>>,
}

impl ScramServer {
    /// Start a server exchange from a stored verifier and a server nonce.
    ///
    /// `server_nonce` follows the same rules as the client nonce. Returns
    /// [`CryptoError::InvalidInput`] for a malformed verifier or nonce.
    pub fn new(verifier: &str, server_nonce: &str) -> Result<Self, CryptoError> {
        Self::new_with_channel_binding(verifier, server_nonce, None)
    }

    /// Start a server exchange that can accept `tls-server-end-point`
    /// channel binding.
    ///
    /// `channel_binding` is the hash of this server's certificate, as returned
    /// by [`tls_server_end_point`]. When it is `Some`, a client that supports
    /// channel binding must send the matching `p=tls-server-end-point` GS2
    /// header, and a client that sends `y` (claiming the server does not
    /// support it) is rejected as a downgrade.
    pub fn new_with_channel_binding(
        verifier: &str,
        server_nonce: &str,
        channel_binding: Option<&[u8]>,
    ) -> Result<Self, CryptoError> {
        Self::from_keys_with_channel_binding(
            parse_scram_sha256_verifier(verifier)?,
            server_nonce,
            channel_binding,
        )
    }

    /// Start a server exchange from already-derived [`ScramKeys`].
    pub fn from_keys(keys: ScramKeys, server_nonce: &str) -> Result<Self, CryptoError> {
        Self::from_keys_with_channel_binding(keys, server_nonce, None)
    }

    /// Start a server exchange from [`ScramKeys`] with optional channel
    /// binding data; see [`Self::new_with_channel_binding`].
    pub fn from_keys_with_channel_binding(
        keys: ScramKeys,
        server_nonce: &str,
        channel_binding: Option<&[u8]>,
    ) -> Result<Self, CryptoError> {
        validate_nonce(server_nonce)?;
        Ok(Self {
            keys,
            server_nonce: server_nonce.to_string(),
            client_first_bare: None,
            server_first: None,
            full_nonce: None,
            channel_binding: channel_binding.map(<[u8]>::to_vec),
            cbind_input: None,
        })
    }

    /// Process the client-first message and return the server-first message.
    ///
    /// The `n`, `y` and `p=tls-server-end-point` GS2 channel-binding flags
    /// are accepted when no authorization identity is present. A `p=` flag
    /// requires that this server was created with channel binding data, and
    /// `y` is rejected in that case because it signals a downgrade.
    pub fn handle_client_first(&mut self, client_first: &str) -> Result<String, CryptoError> {
        let mut parts = client_first.splitn(3, ',');
        let flag = parts
            .next()
            .ok_or_else(|| invalid("malformed SCRAM client-first message"))?;
        let authzid = parts
            .next()
            .ok_or_else(|| invalid("malformed SCRAM client-first message"))?;
        let bare = parts
            .next()
            .ok_or_else(|| invalid("malformed SCRAM client-first message"))?;
        if !authzid.is_empty() {
            return Err(invalid("SCRAM authorization identity is not supported"));
        }

        let mut cbind_input = format!("{flag},{authzid},").into_bytes();
        match flag {
            "n" => {}
            "y" => {
                if self.channel_binding.is_some() {
                    return Err(invalid(
                        "SCRAM client claims the server has no channel binding",
                    ));
                }
            }
            "p=tls-server-end-point" => {
                let binding = self.channel_binding.as_ref().ok_or_else(|| {
                    invalid("SCRAM channel binding is not available on this server")
                })?;
                cbind_input.extend_from_slice(binding);
            }
            _ if flag.starts_with("p=") => {
                return Err(invalid("unsupported SCRAM channel-binding type"));
            }
            _ => return Err(invalid("unsupported SCRAM GS2 channel-binding flag")),
        }

        let attrs = attributes(bare)?;
        if attrs.iter().any(|(name, _)| *name == 'm') {
            return Err(invalid("unsupported mandatory SCRAM extension"));
        }
        require_attribute(&attrs, 'n')?;
        let client_nonce = require_attribute(&attrs, 'r')?;
        validate_nonce(client_nonce)?;

        let full_nonce = format!("{client_nonce}{}", self.server_nonce);
        let server_first = format!(
            "r={full_nonce},s={},i={}",
            base64_encode(&self.keys.salt),
            self.keys.iterations
        );
        self.client_first_bare = Some(bare.to_string());
        self.server_first = Some(server_first.clone());
        self.full_nonce = Some(full_nonce);
        self.cbind_input = Some(cbind_input);
        Ok(server_first)
    }

    /// Verify the client-final message and return the server-final message.
    ///
    /// Returns [`CryptoError::AuthenticationFailed`] if the proof is wrong and
    /// [`CryptoError::InvalidInput`] for malformed messages, nonce mismatches
    /// or channel-binding mismatches.
    pub fn handle_client_final(&mut self, client_final: &str) -> Result<String, CryptoError> {
        let (without_proof, proof_b64) = client_final
            .rsplit_once(",p=")
            .ok_or_else(|| invalid("client-final message has no proof"))?;
        let proof = base64_decode(proof_b64)?;
        if proof.len() != 32 {
            return Err(CryptoError::InvalidLength);
        }
        let attrs = attributes(without_proof)?;
        let nonce = require_attribute(&attrs, 'r')?;
        if Some(nonce) != self.full_nonce.as_deref() {
            return Err(invalid("client nonce does not match the exchange nonce"));
        }
        let channel = require_attribute(&attrs, 'c')?;
        let expected_channel = base64_encode(
            self.cbind_input
                .as_ref()
                .ok_or_else(|| invalid("client-first message not handled yet"))?,
        );
        if channel != expected_channel {
            return Err(invalid("SCRAM channel-binding data mismatch"));
        }

        let client_first_bare = self
            .client_first_bare
            .as_deref()
            .ok_or_else(|| invalid("client-first message not handled yet"))?;
        let server_first = self
            .server_first
            .as_deref()
            .ok_or_else(|| invalid("client-first message not handled yet"))?;
        let auth_message = format!("{client_first_bare},{server_first},{without_proof}");

        let client_signature = hmac_sha256(&self.keys.stored_key, auth_message.as_bytes());
        let mut client_key = [0u8; 32];
        for ((key_byte, proof_byte), signature_byte) in client_key
            .iter_mut()
            .zip(proof.iter())
            .zip(client_signature.iter())
        {
            *key_byte = proof_byte ^ signature_byte;
        }
        let stored_key = Sha256::digest(&client_key);
        zeroize(&mut client_key);
        if !ct_eq(&stored_key, &self.keys.stored_key) {
            return Err(CryptoError::AuthenticationFailed);
        }

        let server_signature = hmac_sha256(&self.keys.server_key, auth_message.as_bytes());
        Ok(format!("v={}", base64_encode(&server_signature)))
    }
}

/// One-shot client helper for SCRAM-SHA-256.
///
/// Computes the client-final message (with proof) and verifies the
/// server-final message. `client_first_bare` is the client-first message
/// without the GS2 header (`n,,`). Returns the client-final message.
///
/// Returns [`CryptoError::AuthenticationFailed`] if the server signature does
/// not verify.
pub fn scram_sha256_client(
    password: &str,
    client_first_bare: &str,
    server_first: &str,
    server_final: &str,
) -> Result<String, CryptoError> {
    let step = compute_client(password, client_first_bare, server_first, b"n,,")?;
    let attrs = attributes(server_final)?;
    if let Some(error) = attribute(&attrs, 'e') {
        return Err(invalid(format!("server reported SCRAM error: {error}")));
    }
    let signature = base64_decode(require_attribute(&attrs, 'v')?)?;
    if !ct_eq(&signature, &step.server_signature) {
        return Err(CryptoError::AuthenticationFailed);
    }
    Ok(format!(
        "{},p={}",
        step.client_final_without_proof,
        base64_encode(&step.proof)
    ))
}

/// One-shot server helper for SCRAM-SHA-256.
///
/// Takes a stored verifier, a fresh server nonce, and the client's two
/// messages, and returns `(server_first, server_final)`. The client proof is
/// verified before a server-final message is produced.
pub fn scram_sha256_server(
    verifier: &str,
    server_nonce: &str,
    client_first: &str,
    client_final: &str,
) -> Result<(String, String), CryptoError> {
    let mut server = ScramServer::new(verifier, server_nonce)?;
    let server_first = server.handle_client_first(client_first)?;
    let server_final = server.handle_client_final(client_final)?;
    Ok((server_first, server_final))
}
