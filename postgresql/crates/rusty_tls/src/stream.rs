//! TLS 1.3 client and server state machines over any byte stream.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_crypto::{Certificate, Sha256, parse_certificate, random_array};

use crate::certificate::{
    certificate_verify_content, parse_ca_bundle, verify_certificate_verify,
    verify_server_certificate,
};
use crate::error::TlsError;
use crate::handshake::{
    ALPN_POSTGRESQL, CHACHA20_POLY1305_SHA256, CertificateEntry, CertificateMessage,
    CertificateVerify, ClientHello, ECDSA_P256_SHA256, ED25519_SIGNATURE, EncryptedExtensions,
    Finished, KeyShareEntry, MESSAGE_CERTIFICATE, MESSAGE_CERTIFICATE_VERIFY, MESSAGE_CLIENT_HELLO,
    MESSAGE_ENCRYPTED_EXTENSIONS, MESSAGE_FINISHED, MESSAGE_SERVER_HELLO, ServerHello,
    TLS13_VERSION, X25519_GROUP,
};
use crate::identity::ServerIdentity;
use crate::keyschedule::{KeySchedule, finished_verify_data, verify_finished};
use crate::private_key::PrivateKey;
use crate::record::{
    ContentType, MAX_CIPHERTEXT_LEN, MAX_PLAINTEXT_LEN, RecordKeys, decode_plaintext,
    encode_plaintext,
};
use crate::x25519::{is_all_zero, x25519, x25519_base};

/// Largest handshake message accepted from the peer, in bytes.
const MAX_HANDSHAKE_MESSAGE: usize = 1 << 20;

/// Last eight bytes of a ServerHello random sent by a downgrading server.
const DOWNGRADE_SENTINEL: [u8; 8] = *b"DOWNGRD\x01";

/// Running SHA-256 transcript of the handshake messages.
#[derive(Clone)]
struct Transcript(Sha256);

impl Transcript {
    fn new() -> Self {
        Self(Sha256::new())
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn hash(&self) -> [u8; 32] {
        self.0.clone().finalize()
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
    read_keys: Option<RecordKeys>,
    write_keys: Option<RecordKeys>,
    handshake_buffer: Vec<u8>,
    application_buffer: VecDeque<u8>,
    alpn_protocol: Option<String>,
    read_closed: bool,
    write_closed: bool,
}

impl<S> TlsStream<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            read_keys: None,
            write_keys: None,
            handshake_buffer: Vec::new(),
            application_buffer: VecDeque::new(),
            alpn_protocol: None,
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

    fn server_handshake(&mut self, identity: &ServerIdentity) -> Result<(), TlsError> {
        let certificate_material = load_server_certificate(identity)?;
        let mut transcript = Transcript::new();
        let (message_type, body, raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_CLIENT_HELLO {
            return Err(TlsError::Alert(10));
        }
        transcript.update(&raw);
        let hello = ClientHello::parse(&body)?;

        if !hello.supported_versions.contains(&TLS13_VERSION) {
            return Err(TlsError::Alert(70));
        }
        if !hello.cipher_suites.contains(&CHACHA20_POLY1305_SHA256) {
            return Err(TlsError::Alert(40));
        }
        let shares: Vec<&KeyShareEntry> = hello
            .key_shares
            .iter()
            .filter(|share| share.group == X25519_GROUP)
            .collect();
        if shares.len() != 1 {
            return Err(TlsError::Alert(47));
        }
        let client_key = &shares[0].key_exchange;
        if client_key.len() != 32 {
            return Err(TlsError::Alert(47));
        }
        let mut peer_public = [0u8; 32];
        peer_public.copy_from_slice(client_key);
        let certificate =
            negotiate_server_certificate(certificate_material, &hello.signature_algorithms)?;

        let private: [u8; 32] = random_array()?;
        let public = x25519_base(&private);
        let shared = x25519(&private, &peer_public);
        if is_all_zero(&shared) {
            return Err(TlsError::Alert(47));
        }
        let mut random: [u8; 32] = random_array()?;
        if random[24..].as_ref() == DOWNGRADE_SENTINEL.as_slice() {
            random[24] ^= 0x80;
        }

        let server_hello = ServerHello {
            random,
            session_id: hello.session_id.clone(),
            cipher_suite: CHACHA20_POLY1305_SHA256,
            supported_version: Some(TLS13_VERSION),
            key_share: Some(KeyShareEntry {
                group: X25519_GROUP,
                key_exchange: public.to_vec(),
            }),
        };
        let raw = server_hello.encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let schedule = KeySchedule::new(&shared)?;
        let handshake = schedule.handshake_secrets(&transcript.hash())?;
        self.write_keys = Some(RecordKeys::from_traffic(handshake.server())?);
        self.read_keys = Some(RecordKeys::from_traffic(handshake.client())?);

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

        if let Some(certificate) = &certificate {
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

        let verify_data =
            finished_verify_data(handshake.server().finished_key(), &transcript.hash());
        let raw = Finished::new(verify_data).encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let application = schedule.application_secrets(&transcript.hash())?;

        let (message_type, body, _raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_FINISHED {
            return Err(TlsError::Alert(10));
        }
        let finished = Finished::parse(&body)?;
        if !verify_finished(
            handshake.client().finished_key(),
            &transcript.hash(),
            &finished.verify_data,
        ) {
            return Err(TlsError::Alert(51));
        }

        self.read_keys = Some(RecordKeys::from_traffic(application.client())?);
        self.write_keys = Some(RecordKeys::from_traffic(application.server())?);
        Ok(())
    }

    fn client_handshake(
        &mut self,
        server_name: &str,
        ca: Option<&[u8]>,
        now: u64,
    ) -> Result<(), TlsError> {
        validate_server_name(server_name)?;
        if let Some(ca) = ca {
            parse_ca_bundle(ca)?;
        }
        let mut transcript = Transcript::new();

        let private: [u8; 32] = random_array()?;
        let public = x25519_base(&private);
        let random: [u8; 32] = random_array()?;
        let session_id: [u8; 32] = random_array()?;
        let hello = ClientHello {
            random,
            session_id: session_id.to_vec(),
            cipher_suites: vec![CHACHA20_POLY1305_SHA256],
            server_name: Some(server_name.to_string()),
            alpn_protocols: vec![ALPN_POSTGRESQL.to_string()],
            supported_groups: vec![X25519_GROUP],
            signature_algorithms: vec![ED25519_SIGNATURE, ECDSA_P256_SHA256],
            supported_versions: vec![TLS13_VERSION],
            key_shares: vec![KeyShareEntry {
                group: X25519_GROUP,
                key_exchange: public.to_vec(),
            }],
        };
        let raw = hello.encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        let (message_type, body, raw) = self.read_handshake_message()?;
        if message_type != MESSAGE_SERVER_HELLO {
            return Err(TlsError::Alert(10));
        }
        transcript.update(&raw);
        let server_hello = ServerHello::parse(&body)?;
        if server_hello.supported_version != Some(TLS13_VERSION) {
            return Err(TlsError::Alert(70));
        }
        if server_hello.cipher_suite != CHACHA20_POLY1305_SHA256 {
            return Err(TlsError::Alert(40));
        }
        if server_hello.session_id != hello.session_id {
            return Err(TlsError::Alert(47));
        }
        if server_hello.random[24..].as_ref() == DOWNGRADE_SENTINEL.as_slice() {
            return Err(TlsError::Alert(70));
        }
        let key_share = server_hello.key_share.ok_or(TlsError::Alert(47))?;
        if key_share.group != X25519_GROUP || key_share.key_exchange.len() != 32 {
            return Err(TlsError::Alert(47));
        }
        let mut peer_public = [0u8; 32];
        peer_public.copy_from_slice(&key_share.key_exchange);
        let shared = x25519(&private, &peer_public);
        if is_all_zero(&shared) {
            return Err(TlsError::Alert(47));
        }

        let schedule = KeySchedule::new(&shared)?;
        let handshake = schedule.handshake_secrets(&transcript.hash())?;
        self.read_keys = Some(RecordKeys::from_traffic(handshake.server())?);
        self.write_keys = Some(RecordKeys::from_traffic(handshake.client())?);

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
        let mut leaf_certificate: Option<Certificate> = None;
        if message_type == MESSAGE_CERTIFICATE {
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
            let ca = ca.ok_or_else(|| {
                TlsError::Unsupported("server certificate received without a CA bundle".into())
            })?;
            leaf_certificate = Some(verify_server_certificate(&chain, ca, server_name, now)?);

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

            (message_type, body, raw) = self.read_handshake_message()?;
        }

        if message_type != MESSAGE_FINISHED {
            return Err(TlsError::Alert(10));
        }
        if ca.is_some() && leaf_certificate.is_none() {
            return Err(TlsError::Alert(42));
        }
        let finished = Finished::parse(&body)?;
        if !verify_finished(
            handshake.server().finished_key(),
            &transcript.hash(),
            &finished.verify_data,
        ) {
            return Err(TlsError::Alert(51));
        }
        transcript.update(&raw);

        let application = schedule.application_secrets(&transcript.hash())?;
        let verify_data =
            finished_verify_data(handshake.client().finished_key(), &transcript.hash());
        let raw = Finished::new(verify_data).encode();
        self.write_handshake(&raw)?;
        transcript.update(&raw);

        self.write_keys = Some(RecordKeys::from_traffic(application.client())?);
        self.read_keys = Some(RecordKeys::from_traffic(application.server())?);
        Ok(())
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
                    return Err(TlsError::Unsupported(
                        "post-handshake handshake messages".into(),
                    ));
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
        let mut tls = TlsStream::new(stream);
        match tls.server_handshake(identity) {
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
        Self::connect_at(stream, server_name, ca, SystemTime::now())
    }

    /// Like [`TlsConnector::connect`], with an explicit clock for certificate
    /// validity checks.
    pub fn connect_at<S: Read + Write>(
        stream: S,
        server_name: &str,
        ca: Option<&[u8]>,
        now: SystemTime,
    ) -> Result<TlsStream<S>, TlsError> {
        let mut tls = TlsStream::new(stream);
        match tls.client_handshake(server_name, ca, unix_seconds(now)) {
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
