//! TLS 1.3 client and server state machines over any byte stream.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_crypto::{Certificate, Sha256, Sha384, ct_eq, parse_certificate, random_array};

use crate::certificate::{
    certificate_verify_content, distinguished_name_common_names, encode_distinguished_name,
    parse_ca_bundle, verify_certificate_verify, verify_client_certificate_full,
    verify_server_certificate_full,
};
use crate::crypto_provider::{CryptoProvider, default_provider, select_cipher_suite};
use crate::error::TlsError;
use crate::handshake::{
    ALPN_POSTGRESQL, CertificateEntry, CertificateMessage, CertificateRequest, CertificateVerify,
    ClientHello, ECDSA_P256_SHA256, ED25519_SIGNATURE, EncryptedExtensions, Finished,
    KeyShareEntry, KeyUpdate, MESSAGE_CERTIFICATE, MESSAGE_CERTIFICATE_REQUEST,
    MESSAGE_CERTIFICATE_VERIFY, MESSAGE_CLIENT_HELLO, MESSAGE_ENCRYPTED_EXTENSIONS,
    MESSAGE_FINISHED, MESSAGE_KEY_UPDATE, MESSAGE_NEW_SESSION_TICKET, MESSAGE_SERVER_HELLO,
    NewSessionTicket, PskIdentity, RSA_PKCS1_SHA256, RSA_PSS_RSAE_SHA256, ServerHello,
    TLS13_VERSION, X25519_GROUP,
};
use crate::hash::HashProvider;
use crate::identity::{CertificateKey, ServerIdentity};
use crate::keyschedule::{
    KeySchedule, TrafficSecret, finished_verify_data_with, hkdf_expand_label_with,
    verify_finished_with,
};
use crate::private_key::PrivateKey;
use crate::record::{
    ContentType, MAX_CIPHERTEXT_LEN, MAX_PLAINTEXT_LEN, RecordKeys, decode_plaintext,
    encode_plaintext,
};
use crate::session::{Session, SessionCache};
use crate::x25519::{is_all_zero, x25519, x25519_base};

/// Largest handshake message accepted from the peer, in bytes.
const MAX_HANDSHAKE_MESSAGE: usize = 1 << 20;

/// Last eight bytes of a ServerHello random sent by a downgrading server.
const DOWNGRADE_SENTINEL: [u8; 8] = *b"DOWNGRD\x01";

/// The special ServerHello random that marks a HelloRetryRequest.
const HELLO_RETRY_REQUEST_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

/// Handshake message type of the synthetic `message_hash` used after a
/// HelloRetryRequest.
const MESSAGE_HASH: u8 = 254;

/// Streaming transcript hash for either supported digest.
#[derive(Clone)]
enum TranscriptState {
    Sha256(Sha256),
    Sha384(Sha384),
}

impl TranscriptState {
    fn new(hash: &dyn HashProvider) -> Self {
        match hash.hash_len() {
            48 => Self::Sha384(Sha384::new()),
            _ => Self::Sha256(Sha256::new()),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(hasher) => {
                hasher.update(data);
            }
            Self::Sha384(hasher) => {
                hasher.update(data);
            }
        }
    }

    fn finalize(self) -> Vec<u8> {
        match self {
            Self::Sha256(hasher) => hasher.finalize().to_vec(),
            Self::Sha384(hasher) => hasher.finalize().to_vec(),
        }
    }
}

/// Running transcript of the handshake messages.
#[derive(Clone)]
struct Transcript {
    hash: &'static dyn HashProvider,
    state: TranscriptState,
}

impl Transcript {
    fn new(hash: &'static dyn HashProvider) -> Self {
        Self {
            hash,
            state: TranscriptState::new(hash),
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.state.update(data);
    }

    fn hash(&self) -> Vec<u8> {
        self.state.clone().finalize()
    }

    /// Replace the transcript with the HelloRetryRequest message-hash form:
    /// `message_hash || HelloRetryRequest`, where `message_hash` is a
    /// synthetic handshake message carrying the hash of ClientHello1.
    fn rollover(&mut self, hello_retry_request: &[u8]) {
        let client_hello_hash = self.hash();
        self.state = TranscriptState::new(self.hash);
        self.update(&[MESSAGE_HASH, 0, 0, self.hash.hash_len() as u8]);
        self.update(&client_hello_hash);
        self.update(hello_retry_request);
    }
}

fn record_error(reason: impl Into<String>) -> TlsError {
    TlsError::Handshake(format!("record error: {}", reason.into()))
}

fn alert_error(payload: &[u8]) -> TlsError {
    if payload.len() != 2 {
        TlsError::Handshake("malformed alert".into())
    } else {
        TlsError::Alert(payload[1])
    }
}

fn message_length(buffer: &[u8]) -> usize {
    ((buffer[1] as usize) << 16) | ((buffer[2] as usize) << 8) | buffer[3] as usize
}

fn into_io_error(error: TlsError) -> io::Error {
    match error {
        TlsError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

fn validate_server_name(name: &str) -> Result<(), TlsError> {
    if name.is_empty() || name.len() > 255 || !name.is_ascii() {
        return Err(TlsError::Handshake(
            "server name must be 1..=255 ASCII bytes".into(),
        ));
    }
    Ok(())
}

/// How a client uses a pre-shared key during the key exchange.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PskMode {
    /// `psk_dhe_ke`: combine the PSK with an X25519 exchange.
    #[default]
    PskDheKe,
    /// `psk_ke`: use the PSK alone, without an X25519 exchange.
    PskKe,
}

impl PskMode {
    fn wire(self) -> u8 {
        match self {
            Self::PskDheKe => 1,
            Self::PskKe => 0,
        }
    }
}

/// Client-side handshake configuration.
pub struct ClientConfig<'a> {
    /// PEM CA bundle. When set, the server must authenticate with a
    /// certificate chain rooted in it.
    pub ca: Option<&'a [u8]>,
    /// Certificate chain and key the client presents when the server sends a
    /// CertificateRequest.
    pub client_identity: Option<&'a CertificateKey>,
    /// Cache for resumption sessions, shared with the server when testing.
    pub session_cache: Option<Arc<dyn SessionCache>>,
    /// DER certificate revocation list checked against the server chain.
    pub crl: Option<&'a [u8]>,
    /// Whether the server certificate's subjectAltName must match the
    /// requested server name. Set this to false to validate the chain only
    /// (`sslmode=verify-ca`); the name is still sent as SNI.
    pub verify_hostname: bool,
    /// Whether to accept a server certificate without a CA bundle.
    ///
    /// This is the encryption-only behavior of `sslmode=require` and
    /// `sslmode=prefer` when no root certificate is configured. The handshake
    /// still verifies the CertificateVerify signature with the certificate's
    /// public key, but the certificate is not chained to a trust anchor.
    pub allow_unverified_certificate: bool,
    /// Whether to offer `psk_dhe_ke` or `psk_ke` when resuming.
    pub psk_mode: PskMode,
    /// Whether the first ClientHello carries an X25519 key share. Sending no
    /// share makes the server answer with a HelloRetryRequest.
    pub send_initial_key_share: bool,
    /// Cipher-suite implementation.
    pub provider: &'static dyn CryptoProvider,
}

impl Default for ClientConfig<'_> {
    fn default() -> Self {
        Self {
            ca: None,
            client_identity: None,
            session_cache: None,
            crl: None,
            verify_hostname: true,
            allow_unverified_certificate: false,
            psk_mode: PskMode::PskDheKe,
            send_initial_key_share: true,
            provider: default_provider(),
        }
    }
}

/// Server-side handshake configuration.
pub struct ServerConfig<'a> {
    /// Identity the server presents.
    pub identity: &'a ServerIdentity,
    /// PEM CA bundle used to verify client certificates. When set, the
    /// server sends a CertificateRequest.
    pub client_ca: Option<&'a [u8]>,
    /// Whether an empty client certificate is fatal.
    pub require_client_certificate: bool,
    /// Cache for resumption tickets.
    pub session_cache: Option<Arc<dyn SessionCache>>,
    /// DER certificate revocation list checked against the client chain.
    pub crl: Option<&'a [u8]>,
    /// Cipher-suite implementation.
    pub provider: &'static dyn CryptoProvider,
}

impl<'a> ServerConfig<'a> {
    /// Configuration for `identity` with no client authentication, no
    /// resumption and the default cipher suite.
    pub fn new(identity: &'a ServerIdentity) -> Self {
        Self {
            identity,
            client_ca: None,
            require_client_certificate: false,
            session_cache: None,
            crl: None,
            provider: default_provider(),
        }
    }
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Certificate material selected for one handshake.
struct NegotiatedCertificate {
    chain: Vec<Vec<u8>>,
    key: PrivateKey,
    scheme: u16,
}

/// Certificate chain and key loaded from a server identity.
type LoadedCertificate = (Vec<Vec<u8>>, PrivateKey);

fn load_server_certificate(
    identity: &ServerIdentity,
) -> Result<Option<LoadedCertificate>, TlsError> {
    let ServerIdentity::Certificate(material) = identity else {
        return Ok(None);
    };
    let chain = material.certificate_chain.clone();
    if chain.is_empty() {
        return Err(TlsError::Unsupported(
            "server certificate chain is empty".into(),
        ));
    }
    let leaf = parse_certificate(&chain[0])
        .map_err(|error| TlsError::Unsupported(format!("server certificate: {error}")))?;
    let key = PrivateKey::parse_pkcs8_der(&material.private_key)
        .map_err(|error| TlsError::Unsupported(format!("server private key: {error}")))?;
    let public_key = key
        .public_key()
        .map_err(|error| TlsError::Unsupported(format!("server private key: {error}")))?;
    if public_key != leaf.public_key {
        return Err(TlsError::Unsupported(
            "server certificate does not match the private key".into(),
        ));
    }
    Ok(Some((chain, key)))
}

fn negotiate_server_certificate(
    material: Option<LoadedCertificate>,
    client_schemes: &[u16],
) -> Result<Option<NegotiatedCertificate>, TlsError> {
    let Some((chain, key)) = material else {
        return Ok(None);
    };
    let scheme = key.signature_scheme();
    if !client_schemes.contains(&scheme) {
        return Err(TlsError::Alert(40));
    }
    Ok(Some(NegotiatedCertificate { chain, key, scheme }))
}

/// A TLS connection over an underlying stream.
///
/// After the handshake the stream implements [`Read`] and [`Write`] for
/// application data, or the data can be moved explicitly with
/// [`TlsStream::read_application_data`] and
/// [`TlsStream::write_application_data`].
pub struct TlsStream<S> {
    stream: S,
    provider: &'static dyn CryptoProvider,
    read_keys: Option<RecordKeys>,
    write_keys: Option<RecordKeys>,
    read_traffic: Option<TrafficSecret>,
    write_traffic: Option<TrafficSecret>,
    handshake_buffer: Vec<u8>,
    application_buffer: VecDeque<u8>,
    alpn_protocol: Option<String>,
    cipher_suite: u16,
    server_name: Option<String>,
    channel_binding_data: Option<Vec<u8>>,
    session_cache: Option<Arc<dyn SessionCache>>,
    resumption_master_secret: Option<Vec<u8>>,
    resumed: bool,
    peer_authenticated: bool,
    peer_common_name: Option<String>,
    peer_policies: Vec<String>,
    read_closed: bool,
    write_closed: bool,
}

impl<S> TlsStream<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            provider: default_provider(),
            read_keys: None,
            write_keys: None,
            read_traffic: None,
            write_traffic: None,
            handshake_buffer: Vec::new(),
            application_buffer: VecDeque::new(),
            alpn_protocol: None,
            cipher_suite: default_provider().cipher_suite(),
            server_name: None,
            channel_binding_data: None,
            session_cache: None,
            resumption_master_secret: None,
            resumed: false,
            peer_authenticated: false,
            peer_common_name: None,
            peer_policies: Vec::new(),
            read_closed: false,
            write_closed: false,
        }
    }

    /// Borrow the underlying stream.
    pub fn get_ref(&self) -> &S {
        &self.stream
    }

    /// Mutably borrow the underlying stream.
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    /// Whether the peer has closed the read side with close_notify (or the
    /// connection ended).
    pub fn is_closed(&self) -> bool {
        self.read_closed
    }

    /// Whether this endpoint has sent close_notify.
    pub fn is_write_closed(&self) -> bool {
        self.write_closed
    }

    /// The ALPN protocol negotiated during the handshake, if any.
    pub fn alpn_protocol(&self) -> Option<&str> {
        self.alpn_protocol.as_deref()
    }

    /// The SNI server name: offered by the client, or received by the server.
    pub fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }

    /// The negotiated cipher suite code point.
    pub fn cipher_suite(&self) -> u16 {
        self.cipher_suite
    }

    /// Whether the connection resumed a previous session with a PSK.
    pub fn is_resumed(&self) -> bool {
        self.resumed
    }

    /// Whether the peer authenticated with a certificate.
    pub fn peer_authenticated(&self) -> bool {
        self.peer_authenticated
    }

    /// The peer certificate common name, if a client certificate was
    /// authenticated.
    pub fn peer_common_name(&self) -> Option<&str> {
        self.peer_common_name.as_deref()
    }

    /// Certificate policy OIDs accepted during peer certificate validation.
    pub fn peer_policies(&self) -> &[String] {
        &self.peer_policies
    }

    /// Channel-binding data (`tls-server-end-point`, RFC 5929) for the
    /// server certificate, when one was presented.
    pub fn channel_binding_data(&self) -> Option<&[u8]> {
        self.channel_binding_data.as_deref()
    }
}

impl<S: Read + Write> TlsStream<S> {
    fn read_exact_stream(&mut self, buffer: &mut [u8]) -> Result<(), TlsError> {
        self.stream.read_exact(buffer)?;
        Ok(())
    }

    fn write_record(&mut self, content_type: ContentType, payload: &[u8]) -> Result<(), TlsError> {
        let record = match self.write_keys.as_mut() {
            Some(keys) => keys.encrypt(content_type, payload)?,
            None => {
                if content_type == ContentType::ApplicationData {
                    return Err(TlsError::Handshake(
                        "application data before the handshake completed".into(),
                    ));
                }
                encode_plaintext(content_type, payload)?
            }
        };
        self.stream.write_all(&record)?;
        self.stream.flush()?;
        Ok(())
    }

    fn write_handshake(&mut self, message: &[u8]) -> Result<(), TlsError> {
        for chunk in message.chunks(MAX_PLAINTEXT_LEN) {
            self.write_record(ContentType::Handshake, chunk)?;
        }
        Ok(())
    }

    fn write_alert(&mut self, description: u8, level: u8) -> Result<(), TlsError> {
        self.write_record(ContentType::Alert, &[level, description])?;
        if description == 0 {
            self.write_closed = true;
        }
        Ok(())
    }

    fn send_error_alert(&mut self, error: &TlsError) {
        if let Some(description) = error.alert_description() {
            let level = if description == 0 { 1 } else { 2 };
            let _ = self.write_alert(description, level);
        }
    }

    /// Send close_notify, ending the write side of the connection.
    ///
    /// Calling this more than once is harmless.
    pub fn close(&mut self) -> Result<(), TlsError> {
        if self.write_closed {
            return Ok(());
        }
        self.write_alert(0, 1)
    }

    fn install_read(
        &mut self,
        traffic: &TrafficSecret,
        provider: &'static dyn CryptoProvider,
    ) -> Result<(), TlsError> {
        self.read_keys = Some(RecordKeys::from_traffic_with(provider, traffic)?);
        self.read_traffic = Some(traffic.clone());
        Ok(())
    }

    fn install_write(
        &mut self,
        traffic: &TrafficSecret,
        provider: &'static dyn CryptoProvider,
    ) -> Result<(), TlsError> {
        self.write_keys = Some(RecordKeys::from_traffic_with(provider, traffic)?);
        self.write_traffic = Some(traffic.clone());
        Ok(())
    }

    fn update_read_keys(&mut self) -> Result<(), TlsError> {
        let next = self
            .read_traffic
            .as_ref()
            .ok_or_else(|| TlsError::Handshake("KeyUpdate before handshake completion".into()))?
            .next(self.provider)?;
        self.read_keys = Some(RecordKeys::from_traffic_with(self.provider, &next)?);
        self.read_traffic = Some(next);
        Ok(())
    }

    fn write_key_update(&mut self, request_update: bool) -> Result<(), TlsError> {
        if self.write_traffic.is_none() {
            return Err(TlsError::Handshake(
                "KeyUpdate before handshake completion".into(),
            ));
        }
        let raw = KeyUpdate { request_update }.encode();
        self.write_handshake(&raw)?;
        let next = self
            .write_traffic
            .as_ref()
            .ok_or_else(|| TlsError::Handshake("missing write traffic secret".into()))?
            .next(self.provider)?;
        self.write_keys = Some(RecordKeys::from_traffic_with(self.provider, &next)?);
        self.write_traffic = Some(next);
        Ok(())
    }

    /// Send a KeyUpdate and rotate the write keys.
    ///
    /// When `request_update` is true the peer is asked to rotate its write
    /// keys as well; it answers with a KeyUpdate of its own. Each direction
    /// keeps its own sequence number, which restarts at zero after the
    /// update.
    pub fn key_update(&mut self, request_update: bool) -> Result<(), TlsError> {
        self.write_key_update(request_update)
    }

    fn store_session(&mut self, ticket: &NewSessionTicket) -> Result<(), TlsError> {
        let (Some(cache), Some(server_name), Some(resumption)) = (
            &self.session_cache,
            &self.server_name,
            self.resumption_master_secret.as_ref(),
        ) else {
            return Ok(());
        };
        let hash = self.provider.hash();
        let psk = hkdf_expand_label_with(
            hash,
            resumption,
            b"resumption",
            &ticket.ticket_nonce,
            hash.hash_len(),
        )?;
        let session = Session {
            ticket: ticket.ticket.clone(),
            psk,
            cipher_suite: self.cipher_suite,
            alpn_protocol: self.alpn_protocol.clone(),
            ticket_lifetime: ticket.ticket_lifetime,
            max_early_data: ticket.max_early_data,
            channel_binding: self.channel_binding_data.clone(),
        };
        cache.put(server_name.as_bytes(), session);
        Ok(())
    }

    fn read_record(&mut self) -> Result<(ContentType, Vec<u8>), TlsError> {
        loop {
            let mut header = [0u8; 5];
            self.read_exact_stream(&mut header)?;
            let outer = ContentType::from_u8(header[0])
                .ok_or_else(|| record_error("unknown content type"))?;
            if header[1] != 0x03 || header[2] > 0x03 {
                return Err(record_error("unsupported legacy record version"));
            }
            let length = u16::from_be_bytes([header[3], header[4]]) as usize;
            let limit = if self.read_keys.is_some() {
                MAX_CIPHERTEXT_LEN
            } else {
                MAX_PLAINTEXT_LEN
            };
            if length > limit {
                return Err(TlsError::RecordOverflow);
            }
            let mut payload = vec![0u8; length];
            self.read_exact_stream(&mut payload)?;

            if outer == ContentType::ChangeCipherSpec {
                if payload != [1] {
                    return Err(record_error("malformed change_cipher_spec"));
                }
                continue;
            }

            if let Some(keys) = self.read_keys.as_mut() {
                if outer != ContentType::ApplicationData {
                    return Err(TlsError::Handshake(
                        "unprotected record after keys were installed".into(),
                    ));
                }
                let mut record = Vec::with_capacity(5 + length);
                record.extend_from_slice(&header);
                record.extend_from_slice(&payload);
                return keys.decrypt(&record);
            }

            if outer == ContentType::ApplicationData {
                return Err(TlsError::Handshake(
                    "application data before the handshake completed".into(),
                ));
            }
            let mut record = Vec::with_capacity(5 + length);
            record.extend_from_slice(&header);
            record.extend_from_slice(&payload);
            let (content_type, body) = decode_plaintext(&record)?;
            return Ok((content_type, body.to_vec()));
        }
    }

    fn read_handshake_message(&mut self) -> Result<(u8, Vec<u8>, Vec<u8>), TlsError> {
        loop {
            if self.handshake_buffer.len() >= 4 {
                let length = message_length(&self.handshake_buffer);
                if length > MAX_HANDSHAKE_MESSAGE {
                    return Err(TlsError::RecordOverflow);
                }
                if self.handshake_buffer.len() >= 4 + length {
                    let raw: Vec<u8> = self.handshake_buffer.drain(..4 + length).collect();
                    return Ok((raw[0], raw[4..].to_vec(), raw));
                }
            }

            let (content_type, payload) = self.read_record()?;
            match content_type {
                ContentType::Handshake => {
                    if self.handshake_buffer.len() + payload.len() > 4 + MAX_HANDSHAKE_MESSAGE {
                        return Err(TlsError::RecordOverflow);
                    }
                    self.handshake_buffer.extend_from_slice(&payload);
                }
                ContentType::Alert => return Err(alert_error(&payload)),
                _ => {
                    return Err(TlsError::Handshake(
                        "unexpected record type during the handshake".into(),
                    ));
                }
            }
        }
    }

    fn server_handshake(&mut self, config: &ServerConfig<'_>) -> Result<(), TlsError> {
        self.provider = config.provider;
        self.session_cache = config.session_cache.clone();
        self.channel_binding_data = None;
        self.cipher_suite = config.provider.cipher_suite();
        let certificate_material = load_server_certificate(config.identity)?;
        let client_ca_certificates = match config.client_ca {
            Some(ca) => Some(parse_ca_bundle(ca)?),
            None => None,
        };

        let (message_type, body, mut raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_CLIENT_HELLO {
            return Err(TlsError::Alert(10));
        }
        let (mut hello, mut binder_offset) = ClientHello::parse_with_binder_offset(&body)?;
        self.server_name = hello.server_name.clone();
        if !hello.supported_versions.contains(&TLS13_VERSION) {
            return Err(TlsError::Alert(70));
        }
        let provider = select_cipher_suite(&hello.cipher_suites)?;
        self.provider = provider;
        self.cipher_suite = provider.cipher_suite();
        let mut transcript = Transcript::new(provider.hash());
        transcript.update(&raw);

        let mut retried = false;
        if !hello
            .key_shares
            .iter()
            .any(|share| share.group == X25519_GROUP)
        {
            if !hello.supported_groups.contains(&X25519_GROUP) {
                return Err(TlsError::Alert(40));
            }
            let retry = ServerHello {
                random: HELLO_RETRY_REQUEST_RANDOM,
                session_id: hello.session_id.clone(),
                cipher_suite: provider.cipher_suite(),
                supported_version: Some(TLS13_VERSION),
                key_share: Some(KeyShareEntry {
                    group: X25519_GROUP,
                    key_exchange: Vec::new(),
                }),
                selected_psk: None,
            };
            let retry_raw = retry.encode();
            self.write_handshake(&retry_raw)?;
            transcript.rollover(&retry_raw);

            let (message_type, body, second_raw) = self.read_handshake_message()?;
            if message_type != MESSAGE_CLIENT_HELLO {
                return Err(TlsError::Alert(10));
            }
            transcript.update(&second_raw);
            let (second, second_offset) = ClientHello::parse_with_binder_offset(&body)?;
            if second.session_id != hello.session_id {
                return Err(TlsError::Alert(47));
            }
            if !second.supported_versions.contains(&TLS13_VERSION) {
                return Err(TlsError::Alert(70));
            }
            if !second.cipher_suites.contains(&provider.cipher_suite()) {
                return Err(TlsError::Alert(40));
            }
            hello = second;
            self.server_name = hello.server_name.clone();
            raw = second_raw;
            binder_offset = second_offset;
            retried = true;
        }

        let shares: Vec<&KeyShareEntry> = hello
            .key_shares
            .iter()
            .filter(|share| share.group == X25519_GROUP)
            .collect();
        if shares.len() > 1 {
            return Err(TlsError::Alert(47));
        }
        if let Some(share) = shares.first()
            && share.key_exchange.len() != 32
        {
            return Err(TlsError::Alert(47));
        }

        let mut selected_session: Option<Session> = None;
        let mut selected_mode = PskMode::PskDheKe;
        if !retried && !hello.psk_identities.is_empty() {
            if let Some(cache) = &self.session_cache {
                if let Some(session) = cache.get(&hello.psk_identities[0].identity) {
                    if session.cipher_suite == provider.cipher_suite() {
                        let mode = if hello.psk_key_exchange_modes.contains(&1) {
                            Some(PskMode::PskDheKe)
                        } else if hello.psk_key_exchange_modes.contains(&0) {
                            Some(PskMode::PskKe)
                        } else {
                            None
                        };
                        if let Some(mode) = mode {
                            let offset = binder_offset.ok_or(TlsError::Alert(47))?;
                            let schedule = KeySchedule::with_psk_and_hash(
                                provider.hash(),
                                Some(&session.psk),
                                &[],
                            )?;
                            let finished_key = schedule.binder_finished_key()?;
                            let truncated = provider.hash().digest(&raw[..4 + offset]);
                            let expected = provider.hash().hmac(&finished_key, &truncated);
                            let binder = hello.psk_binders.first().ok_or(TlsError::Alert(47))?;
                            if !ct_eq(&expected, binder) {
                                return Err(TlsError::Alert(51));
                            }
                            selected_session = Some(session);
                            selected_mode = mode;
                        }
                    }
                }
            }
        }

        let need_dhe = selected_session.is_none() || selected_mode == PskMode::PskDheKe;
        let mut shared: Vec<u8> = vec![0u8; provider.hash().hash_len()];
        let mut public_key = Vec::new();
        if need_dhe {
            let share = shares.first().ok_or(TlsError::Alert(40))?;
            let mut peer_public = [0u8; 32];
            peer_public.copy_from_slice(&share.key_exchange);
            let private: [u8; 32] = random_array()?;
            public_key = x25519_base(&private).to_vec();
            let agreement = x25519(&private, &peer_public);
            if is_all_zero(&agreement) {
                return Err(TlsError::Alert(47));
            }
            shared = agreement.to_vec();
        }

        let psk: Option<Vec<u8>> = selected_session.as_ref().map(|session| session.psk.clone());
        let schedule = KeySchedule::with_psk_and_hash(provider.hash(), psk.as_deref(), &shared)?;

        let mut random: [u8; 32] = random_array()?;
        if random[24..].as_ref() == DOWNGRADE_SENTINEL.as_slice() {
            random[24] ^= 0x80;
        }
        let server_hello = ServerHello {
            random,
            session_id: hello.session_id.clone(),
            cipher_suite: provider.cipher_suite(),
            supported_version: Some(TLS13_VERSION),
            key_share: need_dhe.then_some(KeyShareEntry {
                group: X25519_GROUP,
                key_exchange: public_key,
            }),
            selected_psk: selected_session.as_ref().map(|_| 0u16),
        };
        let raw = server_hello.encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let handshake = schedule.handshake_secrets_with(provider, &transcript.hash())?;
        self.install_write(handshake.server(), provider)?;
        self.install_read(handshake.client(), provider)?;
        self.resumed = selected_session.is_some();

        let selected_alpn = hello
            .alpn_protocols
            .iter()
            .any(|protocol| protocol == ALPN_POSTGRESQL)
            .then(|| ALPN_POSTGRESQL.to_string());
        let extensions = EncryptedExtensions {
            alpn_protocol: selected_alpn,
        };
        self.alpn_protocol = extensions.alpn_protocol.clone();
        let raw = extensions.encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let mut client_authentication = false;
        if let Some(ca_certificates) = &client_ca_certificates {
            let mut authorities = Vec::new();
            for certificate in ca_certificates {
                authorities.push(encode_distinguished_name(&certificate.subject)?);
            }
            let request = CertificateRequest {
                request_context: Vec::new(),
                signature_algorithms: vec![ED25519_SIGNATURE, ECDSA_P256_SHA256],
                certificate_authorities: authorities,
            };
            let raw = request.encode();
            self.write_handshake(&raw)?;
            transcript.update(&raw);
            client_authentication = true;
        }

        if selected_session.is_none() {
            if let Some(certificate) =
                negotiate_server_certificate(certificate_material, &hello.signature_algorithms)?
            {
                let entries = certificate
                    .chain
                    .iter()
                    .map(|der| CertificateEntry {
                        certificate: der.clone(),
                        extensions: Vec::new(),
                    })
                    .collect();
                let raw = CertificateMessage {
                    request_context: Vec::new(),
                    entries,
                }
                .encode();
                self.write_handshake(&raw)?;
                transcript.update(&raw);

                let content = certificate_verify_content(&transcript.hash(), true);
                let signature = certificate.key.sign(&content)?;
                let raw = CertificateVerify {
                    algorithm: certificate.scheme,
                    signature,
                }
                .encode();
                self.write_handshake(&raw)?;
                transcript.update(&raw);
            }
        }

        let verify_data = finished_verify_data_with(
            provider.hash(),
            handshake.server().finished_key(),
            &transcript.hash(),
        );
        let raw = Finished::from_bytes(verify_data).encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let application = schedule.application_secrets_with(provider, &transcript.hash())?;

        if client_authentication {
            let (message_type, body, raw) = self.read_handshake_message()?;
            if message_type != MESSAGE_CERTIFICATE {
                return Err(TlsError::Alert(10));
            }
            transcript.update(&raw);
            let message = CertificateMessage::parse(&body)?;
            if message.entries.is_empty() {
                if config.require_client_certificate {
                    return Err(TlsError::Alert(116));
                }
            } else {
                let chain: Vec<Vec<u8>> = message
                    .entries
                    .into_iter()
                    .map(|entry| entry.certificate)
                    .collect();
                let ca = config.client_ca.ok_or(TlsError::Alert(42))?;
                let validated = verify_client_certificate_full(
                    &chain,
                    ca,
                    unix_seconds(SystemTime::now()),
                    config.crl,
                )?;
                let leaf = validated.leaf;
                self.peer_policies = validated.policies;
                let (message_type, body, raw) = self.read_handshake_message()?;
                if message_type != MESSAGE_CERTIFICATE_VERIFY {
                    return Err(TlsError::Alert(10));
                }
                let verify = CertificateVerify::parse(&body)?;
                let content = certificate_verify_content(&transcript.hash(), false);
                transcript.update(&raw);
                verify_certificate_verify(&leaf, verify.algorithm, &content, &verify.signature)?;
                self.peer_common_name = leaf.subject_common_name().map(str::to_owned);
                self.peer_authenticated = true;
            }
        }

        let (message_type, body, raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_FINISHED {
            return Err(TlsError::Alert(10));
        }
        let finished = Finished::parse(&body)?;
        if !verify_finished_with(
            provider.hash(),
            handshake.client().finished_key(),
            &transcript.hash(),
            &finished.verify_data,
        ) {
            return Err(TlsError::Alert(51));
        }
        transcript.update(&raw);

        let resumption = schedule.resumption_master_secret(&transcript.hash())?;
        self.resumption_master_secret = Some(resumption.clone());

        self.install_read(application.client(), provider)?;
        self.install_write(application.server(), provider)?;

        if self.session_cache.is_some() {
            self.send_session_ticket(&resumption)?;
        }
        Ok(())
    }

    fn send_session_ticket(&mut self, resumption: &[u8]) -> Result<(), TlsError> {
        let ticket: [u8; 32] = random_array()?;
        let nonce: [u8; 8] = random_array()?;
        let hash = self.provider.hash();
        let psk = hkdf_expand_label_with(hash, resumption, b"resumption", &nonce, hash.hash_len())?;
        let session = Session {
            ticket: ticket.to_vec(),
            psk,
            cipher_suite: self.cipher_suite,
            alpn_protocol: self.alpn_protocol.clone(),
            ticket_lifetime: 86_400,
            max_early_data: 0,
            channel_binding: self.channel_binding_data.clone(),
        };
        let Some(cache) = &self.session_cache else {
            return Ok(());
        };
        cache.put(&ticket, session);
        let age_add: [u8; 4] = random_array()?;
        let message = NewSessionTicket {
            ticket_lifetime: 86_400,
            ticket_age_add: u32::from_be_bytes(age_add),
            ticket_nonce: nonce.to_vec(),
            ticket: ticket.to_vec(),
            max_early_data: 0,
        };
        let raw = message.encode();
        self.write_handshake(&raw)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_client_hello(
        &self,
        server_name: &str,
        random: [u8; 32],
        session_id: [u8; 32],
        public: [u8; 32],
        session: Option<&Session>,
        mode: PskMode,
        include_key_share: bool,
    ) -> Result<ClientHello, TlsError> {
        let mut hello = ClientHello {
            random,
            session_id: session_id.to_vec(),
            cipher_suites: vec![self.provider.cipher_suite()],
            server_name: Some(server_name.to_string()),
            alpn_protocols: vec![ALPN_POSTGRESQL.to_string()],
            supported_groups: vec![X25519_GROUP],
            signature_algorithms: vec![
                ED25519_SIGNATURE,
                ECDSA_P256_SHA256,
                RSA_PSS_RSAE_SHA256,
                RSA_PKCS1_SHA256,
            ],
            supported_versions: vec![TLS13_VERSION],
            key_shares: if include_key_share {
                vec![KeyShareEntry {
                    group: X25519_GROUP,
                    key_exchange: public.to_vec(),
                }]
            } else {
                Vec::new()
            },
            psk_key_exchange_modes: if session.is_some() {
                vec![mode.wire()]
            } else {
                Vec::new()
            },
            psk_identities: session
                .map(|session| {
                    vec![PskIdentity {
                        identity: session.ticket.clone(),
                        obfuscated_ticket_age: 0,
                    }]
                })
                .unwrap_or_default(),
            psk_binders: if session.is_some() {
                vec![vec![0u8; self.provider.hash().hash_len()]]
            } else {
                Vec::new()
            },
            cookie: None,
        };

        if let Some(session) = session {
            let schedule =
                KeySchedule::with_psk_and_hash(self.provider.hash(), Some(&session.psk), &[])?;
            let finished_key = schedule.binder_finished_key()?;
            let partial = hello.encode();
            let (_, offset) = ClientHello::parse_with_binder_offset(&partial[4..])?;
            let offset = offset.ok_or(TlsError::Alert(47))?;
            let hash = self.provider.hash();
            let truncated = hash.digest(&partial[..4 + offset]);
            let binder = hash.hmac(&finished_key, &truncated);
            hello.psk_binders = vec![binder];
        }
        Ok(hello)
    }

    fn respond_to_certificate_request(
        &mut self,
        identity: Option<&CertificateKey>,
        request: &CertificateRequest,
        transcript: &mut Transcript,
    ) -> Result<(), TlsError> {
        let Some(identity) = identity else {
            let raw = CertificateMessage {
                request_context: request.request_context.clone(),
                entries: Vec::new(),
            }
            .encode();
            self.write_handshake(&raw)?;
            transcript.update(&raw);
            return Ok(());
        };
        let chain = identity.certificate_chain.clone();
        if chain.is_empty() {
            return Err(TlsError::Unsupported(
                "client certificate chain is empty".into(),
            ));
        }

        if !request.certificate_authorities.is_empty() {
            let leaf = parse_certificate(&chain[0]).map_err(|_| TlsError::Alert(42))?;
            let issuer = leaf.issuer_common_name();
            let mut acceptable = false;
            for authority in &request.certificate_authorities {
                let names = distinguished_name_common_names(authority)?;
                if names.iter().any(|name| Some(name.as_str()) == issuer) {
                    acceptable = true;
                }
            }
            if !acceptable {
                let raw = CertificateMessage {
                    request_context: request.request_context.clone(),
                    entries: Vec::new(),
                }
                .encode();
                self.write_handshake(&raw)?;
                transcript.update(&raw);
                return Ok(());
            }
        }

        let key = PrivateKey::parse_pkcs8_der(&identity.private_key)?;
        let scheme = key.signature_scheme();
        if !request.signature_algorithms.is_empty()
            && !request.signature_algorithms.contains(&scheme)
        {
            return Err(TlsError::Alert(40));
        }
        let entries = chain
            .iter()
            .map(|der| CertificateEntry {
                certificate: der.clone(),
                extensions: Vec::new(),
            })
            .collect();
        let raw = CertificateMessage {
            request_context: request.request_context.clone(),
            entries,
        }
        .encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let content = certificate_verify_content(&transcript.hash(), false);
        let signature = key.sign(&content)?;
        let raw = CertificateVerify {
            algorithm: scheme,
            signature,
        }
        .encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);
        Ok(())
    }

    fn client_handshake(
        &mut self,
        server_name: &str,
        config: &ClientConfig<'_>,
        now: u64,
    ) -> Result<(), TlsError> {
        validate_server_name(server_name)?;
        self.provider = config.provider;
        self.session_cache = config.session_cache.clone();
        self.server_name = Some(server_name.to_string());
        self.channel_binding_data = None;
        self.cipher_suite = config.provider.cipher_suite();
        if let Some(ca) = config.ca {
            parse_ca_bundle(ca)?;
        }

        let mut transcript = Transcript::new(config.provider.hash());
        let mut session = config
            .session_cache
            .as_ref()
            .and_then(|cache| cache.get(server_name.as_bytes()))
            .filter(|session| session.cipher_suite == config.provider.cipher_suite());
        let mut psk: Option<Vec<u8>> = session.as_ref().map(|session| session.psk.clone());

        let mut private: [u8; 32] = random_array()?;
        let mut public = x25519_base(&private);
        let random: [u8; 32] = random_array()?;
        let session_id: [u8; 32] = random_array()?;

        let mut hello = self.build_client_hello(
            server_name,
            random,
            session_id,
            public,
            session.as_ref(),
            config.psk_mode,
            config.send_initial_key_share,
        )?;
        let raw = hello.encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let (message_type, body, first_server_raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_SERVER_HELLO {
            return Err(TlsError::Alert(10));
        }
        let mut server_hello = ServerHello::parse(&body)?;
        let mut server_raw = first_server_raw;
        if server_hello.random == HELLO_RETRY_REQUEST_RANDOM {
            transcript.rollover(&server_raw);
            if server_hello.supported_version != Some(TLS13_VERSION) {
                return Err(TlsError::Alert(70));
            }
            if server_hello.cipher_suite != config.provider.cipher_suite() {
                return Err(TlsError::Alert(40));
            }
            if server_hello.session_id != hello.session_id {
                return Err(TlsError::Alert(47));
            }
            let requested_group = server_hello
                .key_share
                .as_ref()
                .map(|entry| entry.group)
                .ok_or(TlsError::Alert(47))?;
            if requested_group != X25519_GROUP {
                return Err(TlsError::Alert(40));
            }

            private = random_array()?;
            public = x25519_base(&private);
            session = None;
            psk = None;
            hello = self.build_client_hello(
                server_name,
                random,
                session_id,
                public,
                None,
                config.psk_mode,
                true,
            )?;
            let raw = hello.encode();
            self.write_handshake(&raw)?;
            transcript.update(&raw);

            let (message_type, body, second_server_raw) = self.read_handshake_message()?;
            if message_type != MESSAGE_SERVER_HELLO {
                return Err(TlsError::Alert(10));
            }
            server_raw = second_server_raw;
            server_hello = ServerHello::parse(&body)?;
            if server_hello.random == HELLO_RETRY_REQUEST_RANDOM {
                return Err(TlsError::Alert(47));
            }
        }
        transcript.update(&server_raw);

        if server_hello.supported_version != Some(TLS13_VERSION) {
            return Err(TlsError::Alert(70));
        }
        if server_hello.cipher_suite != config.provider.cipher_suite() {
            return Err(TlsError::Alert(40));
        }
        if server_hello.session_id != hello.session_id {
            return Err(TlsError::Alert(47));
        }
        if server_hello.random[24..].as_ref() == DOWNGRADE_SENTINEL.as_slice() {
            return Err(TlsError::Alert(70));
        }
        let resumed = server_hello.selected_psk.is_some();
        if let Some(index) = server_hello.selected_psk
            && (index != 0 || session.is_none())
        {
            return Err(TlsError::Alert(47));
        }
        if resumed {
            self.channel_binding_data = session
                .as_ref()
                .and_then(|session| session.channel_binding.clone());
        }
        let shared = match server_hello.key_share {
            Some(share) => {
                if share.group != X25519_GROUP || share.key_exchange.len() != 32 {
                    return Err(TlsError::Alert(47));
                }
                let mut peer_public = [0u8; 32];
                peer_public.copy_from_slice(&share.key_exchange);
                let agreement = x25519(&private, &peer_public);
                if is_all_zero(&agreement) {
                    return Err(TlsError::Alert(47));
                }
                agreement.to_vec()
            }
            None => {
                if !resumed {
                    return Err(TlsError::Alert(47));
                }
                vec![0u8; config.provider.hash().hash_len()]
            }
        };
        let schedule = KeySchedule::with_psk_and_hash(
            config.provider.hash(),
            if resumed { psk.as_deref() } else { None },
            &shared,
        )?;
        let handshake = schedule.handshake_secrets_with(config.provider, &transcript.hash())?;
        self.install_read(handshake.server(), config.provider)?;
        self.install_write(handshake.client(), config.provider)?;
        self.resumed = resumed;

        let (message_type, body, raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_ENCRYPTED_EXTENSIONS {
            return Err(TlsError::Alert(10));
        }
        transcript.update(&raw);
        let extensions = EncryptedExtensions::parse(&body)?;
        if let Some(protocol) = &extensions.alpn_protocol
            && !hello
                .alpn_protocols
                .iter()
                .any(|offered| offered == protocol)
        {
            return Err(TlsError::Alert(120));
        }
        self.alpn_protocol = extensions.alpn_protocol.clone();

        let (mut message_type, mut body, mut raw) = self.read_handshake_message()?;
        let mut certificate_request: Option<CertificateRequest> = None;
        if message_type == MESSAGE_CERTIFICATE_REQUEST {
            transcript.update(&raw);
            certificate_request = Some(CertificateRequest::parse(&body)?);
            (message_type, body, raw) = self.read_handshake_message()?;
        }

        let mut leaf_certificate: Option<Certificate> = None;
        if message_type == MESSAGE_CERTIFICATE {
            if resumed {
                return Err(TlsError::Alert(10));
            }
            transcript.update(&raw);
            let certificate = CertificateMessage::parse(&body)?;
            if !certificate.request_context.is_empty() {
                return Err(TlsError::Alert(42));
            }
            let chain: Vec<Vec<u8>> = certificate
                .entries
                .into_iter()
                .map(|entry| entry.certificate)
                .collect();
            let leaf_der = chain.first().ok_or(TlsError::Alert(42))?;
            self.channel_binding_data = Some(
                rusty_crypto::tls_server_end_point(leaf_der)
                    .map_err(|error| TlsError::Crypto(format!("channel binding data: {error}")))?,
            );
            let leaf = match config.ca {
                Some(ca) => {
                    let validated = verify_server_certificate_full(
                        &chain,
                        ca,
                        if config.verify_hostname {
                            Some(server_name)
                        } else {
                            None
                        },
                        now,
                        config.crl,
                    )?;
                    self.peer_policies = validated.policies;
                    validated.leaf
                }
                None if config.allow_unverified_certificate => {
                    rusty_crypto::parse_certificate(leaf_der)
                        .map_err(|error| TlsError::Crypto(format!("server certificate: {error}")))?
                }
                None => {
                    return Err(TlsError::Unsupported(
                        "server certificate received without a CA bundle".into(),
                    ));
                }
            };
            leaf_certificate = Some(leaf);

            let (verify_type, verify_body, verify_raw) = self.read_handshake_message()?;
            if verify_type != MESSAGE_CERTIFICATE_VERIFY {
                return Err(TlsError::Alert(10));
            }
            let verify = CertificateVerify::parse(&verify_body)?;
            if !hello.signature_algorithms.contains(&verify.algorithm) {
                return Err(TlsError::Alert(47));
            }
            let content = certificate_verify_content(&transcript.hash(), true);
            transcript.update(&verify_raw);
            let leaf = leaf_certificate.as_ref().ok_or(TlsError::Alert(42))?;
            verify_certificate_verify(leaf, verify.algorithm, &content, &verify.signature)?;
            self.peer_authenticated = true;

            (message_type, body, raw) = self.read_handshake_message()?;
        }

        if message_type != MESSAGE_FINISHED {
            return Err(TlsError::Alert(10));
        }
        if config.ca.is_some() && !resumed && leaf_certificate.is_none() {
            return Err(TlsError::Alert(42));
        }
        let finished = Finished::parse(&body)?;
        if !verify_finished_with(
            config.provider.hash(),
            handshake.server().finished_key(),
            &transcript.hash(),
            &finished.verify_data,
        ) {
            return Err(TlsError::Alert(51));
        }
        transcript.update(&raw);

        let application = schedule.application_secrets_with(config.provider, &transcript.hash())?;

        if let Some(request) = &certificate_request {
            self.respond_to_certificate_request(config.client_identity, request, &mut transcript)?;
        }

        let verify_data = finished_verify_data_with(
            config.provider.hash(),
            handshake.client().finished_key(),
            &transcript.hash(),
        );
        let raw = Finished::from_bytes(verify_data).encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let resumption = schedule.resumption_master_secret(&transcript.hash())?;
        self.resumption_master_secret = Some(resumption);

        self.install_write(application.client(), config.provider)?;
        self.install_read(application.server(), config.provider)?;
        Ok(())
    }

    fn process_post_handshake(&mut self, payload: &[u8]) -> Result<(), TlsError> {
        self.handshake_buffer.extend_from_slice(payload);
        loop {
            if self.handshake_buffer.len() < 4 {
                return Ok(());
            }
            let length = message_length(&self.handshake_buffer);
            if length > MAX_HANDSHAKE_MESSAGE {
                return Err(TlsError::RecordOverflow);
            }
            if self.handshake_buffer.len() < 4 + length {
                return Ok(());
            }
            let raw: Vec<u8> = self.handshake_buffer.drain(..4 + length).collect();
            let message_type = raw[0];
            let body = &raw[4..];
            match message_type {
                MESSAGE_KEY_UPDATE => {
                    let update = KeyUpdate::parse(body)?;
                    self.update_read_keys()?;
                    if update.request_update {
                        self.write_key_update(false)?;
                    }
                }
                MESSAGE_NEW_SESSION_TICKET => {
                    let ticket = NewSessionTicket::parse(body)?;
                    self.store_session(&ticket)?;
                }
                _ => return Err(TlsError::Alert(10)),
            }
        }
    }

    /// Read the next application data record.
    ///
    /// Returns an empty vector after close_notify or the end of the
    /// connection; check [`TlsStream::is_closed`] to distinguish that from an
    /// empty application data record.
    pub fn read_application_data(&mut self) -> Result<Vec<u8>, TlsError> {
        if !self.application_buffer.is_empty() {
            return Ok(self.application_buffer.drain(..).collect());
        }
        loop {
            if self.read_closed {
                return Ok(Vec::new());
            }
            let (content_type, payload) = self.read_record()?;
            match content_type {
                ContentType::ApplicationData => return Ok(payload),
                ContentType::Alert => {
                    if let TlsError::Alert(0) = alert_error(&payload) {
                        self.read_closed = true;
                        return Ok(Vec::new());
                    }
                    return Err(alert_error(&payload));
                }
                ContentType::Handshake => {
                    self.process_post_handshake(&payload)?;
                    continue;
                }
                ContentType::ChangeCipherSpec => continue,
            }
        }
    }

    /// Write application data, splitting it into records of at most 2^14
    /// bytes. An empty slice is sent as one empty application data record.
    pub fn write_application_data(&mut self, data: &[u8]) -> Result<(), TlsError> {
        if self.write_closed {
            return Err(TlsError::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TLS write side is closed",
            )));
        }
        if data.is_empty() {
            return self.write_record(ContentType::ApplicationData, &[]);
        }
        for chunk in data.chunks(MAX_PLAINTEXT_LEN) {
            self.write_record(ContentType::ApplicationData, chunk)?;
        }
        Ok(())
    }
}

impl<S: Read + Write> Read for TlsStream<S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.application_buffer.is_empty() {
                let count = buffer.len().min(self.application_buffer.len());
                let taken: Vec<u8> = self.application_buffer.drain(..count).collect();
                buffer[..count].copy_from_slice(&taken);
                return Ok(count);
            }
            let data = self.read_application_data().map_err(into_io_error)?;
            if data.is_empty() {
                if self.read_closed {
                    return Ok(0);
                }
                continue;
            }
            self.application_buffer.extend(data);
        }
    }
}

impl<S: Read + Write> Write for TlsStream<S> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.write_application_data(buffer).map_err(into_io_error)?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Accepts TLS connections on the server side.
pub struct TlsAcceptor;

impl TlsAcceptor {
    /// Run the server side of a TLS 1.3 handshake over `stream`.
    ///
    /// A [`ServerIdentity::Certificate`] sends the configured chain and signs
    /// the transcript with its Ed25519 or ECDSA P-256 private key. A
    /// [`ServerIdentity::Anonymous`] skips authentication.
    pub fn accept<S: Read + Write>(
        stream: S,
        identity: &ServerIdentity,
    ) -> Result<TlsStream<S>, TlsError> {
        Self::accept_with_config(stream, &ServerConfig::new(identity))
    }

    /// Run the server handshake with client authentication, resumption and
    /// cipher-suite settings from `config`.
    pub fn accept_with_config<S: Read + Write>(
        stream: S,
        config: &ServerConfig<'_>,
    ) -> Result<TlsStream<S>, TlsError> {
        let mut tls = TlsStream::new(stream);
        match tls.server_handshake(config) {
            Ok(()) => Ok(tls),
            Err(error) => {
                tls.send_error_alert(&error);
                Err(error)
            }
        }
    }
}

/// Starts TLS connections on the client side.
pub struct TlsConnector;

impl TlsConnector {
    /// Run the client side of a TLS 1.3 handshake over `stream`.
    ///
    /// `server_name` is sent as SNI and checked against the certificate's
    /// subjectAltName DNS entries. `ca` is a PEM bundle of trusted
    /// certificates: when it is `Some`, the server must authenticate with a
    /// certificate chain rooted in that bundle. When it is `None`, the server
    /// must use anonymous mode.
    pub fn connect<S: Read + Write>(
        stream: S,
        server_name: &str,
        ca: Option<&[u8]>,
    ) -> Result<TlsStream<S>, TlsError> {
        let config = ClientConfig {
            ca,
            ..ClientConfig::default()
        };
        Self::connect_with_config_at(stream, server_name, &config, SystemTime::now())
    }

    /// Like [`TlsConnector::connect`], with an explicit clock for certificate
    /// validity checks.
    pub fn connect_at<S: Read + Write>(
        stream: S,
        server_name: &str,
        ca: Option<&[u8]>,
        now: SystemTime,
    ) -> Result<TlsStream<S>, TlsError> {
        let config = ClientConfig {
            ca,
            ..ClientConfig::default()
        };
        Self::connect_with_config_at(stream, server_name, &config, now)
    }

    /// Run the client handshake with client authentication, resumption and
    /// cipher-suite settings from `config`.
    pub fn connect_with_config<S: Read + Write>(
        stream: S,
        server_name: &str,
        config: &ClientConfig<'_>,
    ) -> Result<TlsStream<S>, TlsError> {
        Self::connect_with_config_at(stream, server_name, config, SystemTime::now())
    }

    /// Like [`TlsConnector::connect_with_config`], with an explicit clock for
    /// certificate validity checks.
    pub fn connect_with_config_at<S: Read + Write>(
        stream: S,
        server_name: &str,
        config: &ClientConfig<'_>,
        now: SystemTime,
    ) -> Result<TlsStream<S>, TlsError> {
        let mut tls = TlsStream::new(stream);
        match tls.client_handshake(server_name, config, unix_seconds(now)) {
            Ok(()) => Ok(tls),
            Err(error) => {
                tls.send_error_alert(&error);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
