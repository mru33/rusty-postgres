//! TLS 1.3 handshake message encoding and parsing (RFC 8446 section 4).

use crate::error::TlsError;

/// The TLS 1.3 protocol version, `0x0304`.
pub const TLS13_VERSION: u16 = 0x0304;
/// The legacy version field carried by TLS 1.3 handshake messages.
const LEGACY_VERSION: u16 = 0x0303;
/// The `TLS_CHACHA20_POLY1305_SHA256` cipher suite.
pub const CHACHA20_POLY1305_SHA256: u16 = 0x1303;
/// The `TLS_AES_128_GCM_SHA256` cipher suite.
pub const TLS_AES_128_GCM_SHA256: u16 = 0x1301;
/// The `TLS_AES_256_GCM_SHA384` cipher suite.
pub const TLS_AES_256_GCM_SHA384: u16 = 0x1302;
/// The `x25519` named group.
pub const X25519_GROUP: u16 = 0x001d;
/// The `ed25519` signature scheme.
pub const ED25519_SIGNATURE: u16 = 0x0807;
/// The `ecdsa_secp256r1_sha256` signature scheme.
pub const ECDSA_P256_SHA256: u16 = 0x0403;
/// The `rsa_pkcs1_sha256` signature scheme.
pub const RSA_PKCS1_SHA256: u16 = 0x0401;
/// The `rsa_pss_rsae_sha256` signature scheme.
pub const RSA_PSS_RSAE_SHA256: u16 = 0x0804;
/// The ALPN protocol identifier used by PostgreSQL.
pub const ALPN_POSTGRESQL: &str = "postgresql";

pub(crate) const MESSAGE_CLIENT_HELLO: u8 = 1;
pub(crate) const MESSAGE_SERVER_HELLO: u8 = 2;
pub(crate) const MESSAGE_NEW_SESSION_TICKET: u8 = 4;
pub(crate) const MESSAGE_ENCRYPTED_EXTENSIONS: u8 = 8;
pub(crate) const MESSAGE_CERTIFICATE: u8 = 11;
pub(crate) const MESSAGE_CERTIFICATE_REQUEST: u8 = 13;
pub(crate) const MESSAGE_CERTIFICATE_VERIFY: u8 = 15;
pub(crate) const MESSAGE_FINISHED: u8 = 20;
pub(crate) const MESSAGE_KEY_UPDATE: u8 = 24;

const EXTENSION_SERVER_NAME: u16 = 0;
const EXTENSION_SUPPORTED_GROUPS: u16 = 10;
const EXTENSION_SIGNATURE_ALGORITHMS: u16 = 13;
const EXTENSION_ALPN: u16 = 16;
const EXTENSION_PRE_SHARED_KEY: u16 = 41;
const EXTENSION_EARLY_DATA: u16 = 42;
const EXTENSION_SUPPORTED_VERSIONS: u16 = 43;
const EXTENSION_COOKIE: u16 = 44;
const EXTENSION_PSK_KEY_EXCHANGE_MODES: u16 = 45;
const EXTENSION_CERTIFICATE_AUTHORITIES: u16 = 47;
const EXTENSION_KEY_SHARE: u16 = 51;

fn decode_error(reason: impl Into<String>) -> TlsError {
    TlsError::Handshake(format!("decode error: {}", reason.into()))
}

/// A bounded reader over a handshake message body.
struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.position
    }

    fn position(&self) -> usize {
        self.position
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], TlsError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or_else(|| decode_error("length overflow"))?;
        if end > self.data.len() {
            return Err(decode_error("truncated field"));
        }
        let slice = &self.data[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, TlsError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, TlsError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, TlsError> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u24(&mut self) -> Result<usize, TlsError> {
        let bytes = self.take(3)?;
        Ok(((bytes[0] as usize) << 16) | ((bytes[1] as usize) << 8) | bytes[2] as usize)
    }

    fn vec_u8(&mut self) -> Result<&'a [u8], TlsError> {
        let length = self.u8()? as usize;
        self.take(length)
    }

    fn vec_u16(&mut self) -> Result<&'a [u8], TlsError> {
        let length = self.u16()? as usize;
        self.take(length)
    }

    fn vec_u24(&mut self) -> Result<&'a [u8], TlsError> {
        let length = self.u24()?;
        self.take(length)
    }

    fn finish(&self) -> Result<(), TlsError> {
        if self.position == self.data.len() {
            Ok(())
        } else {
            Err(decode_error("trailing bytes"))
        }
    }
}

/// A big-endian writer for handshake message fields.
#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }

    fn u16(&mut self, value: u16) -> &mut Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    fn u24(&mut self, value: usize) -> &mut Self {
        self.0.push((value >> 16) as u8);
        self.0.push((value >> 8) as u8);
        self.0.push(value as u8);
        self
    }

    fn bytes(&mut self, data: &[u8]) -> &mut Self {
        self.0.extend_from_slice(data);
        self
    }

    fn vec_u8(&mut self, data: &[u8]) -> &mut Self {
        self.u8(data.len() as u8).bytes(data)
    }

    fn vec_u16(&mut self, data: &[u8]) -> &mut Self {
        self.u16(data.len() as u16).bytes(data)
    }

    fn vec_u16_values(&mut self, values: &[u16]) -> &mut Self {
        self.u16((values.len() * 2) as u16);
        for value in values {
            self.u16(*value);
        }
        self
    }

    fn vec_u24(&mut self, data: &[u8]) -> &mut Self {
        self.u24(data.len()).bytes(data)
    }

    fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

fn wrap(message_type: u8, body: &[u8]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u8(message_type).u24(body.len()).bytes(body);
    writer.into_inner()
}

type Extensions = Vec<(u16, Vec<u8>)>;

fn encode_extensions(extensions: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut body = Writer::new();
    for (extension_type, data) in extensions {
        body.u16(*extension_type).vec_u16(data);
    }
    let mut writer = Writer::new();
    writer.vec_u16(&body.into_inner());
    writer.into_inner()
}

fn parse_extensions(reader: &mut Reader<'_>) -> Result<Extensions, TlsError> {
    let raw = reader.vec_u16()?;
    let mut inner = Reader::new(raw);
    let mut extensions = Vec::new();
    while inner.remaining() > 0 {
        let extension_type = inner.u16()?;
        let data = inner.vec_u16()?.to_vec();
        if extensions
            .iter()
            .any(|(existing, _)| *existing == extension_type)
        {
            return Err(decode_error("duplicate extension"));
        }
        extensions.push((extension_type, data));
    }
    inner.finish()?;
    Ok(extensions)
}

fn extension(extensions: &Extensions, extension_type: u16) -> Option<&[u8]> {
    extensions
        .iter()
        .find(|(existing, _)| *existing == extension_type)
        .map(|(_, data)| data.as_slice())
}

/// One `KeyShareEntry`: a named group and its public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyShareEntry {
    /// The named group, for example [`X25519_GROUP`].
    pub group: u16,
    /// The public key for that group.
    pub key_exchange: Vec<u8>,
}

fn encode_client_key_share(entries: &[KeyShareEntry]) -> Vec<u8> {
    let mut inner = Writer::new();
    for entry in entries {
        inner.u16(entry.group).vec_u16(&entry.key_exchange);
    }
    let mut writer = Writer::new();
    writer.vec_u16(&inner.into_inner());
    writer.into_inner()
}

fn parse_client_key_share(data: &[u8]) -> Result<Vec<KeyShareEntry>, TlsError> {
    let mut reader = Reader::new(data);
    let raw = reader.vec_u16()?;
    reader.finish()?;
    let mut inner = Reader::new(raw);
    let mut entries = Vec::new();
    while inner.remaining() > 0 {
        entries.push(KeyShareEntry {
            group: inner.u16()?,
            key_exchange: inner.vec_u16()?.to_vec(),
        });
    }
    inner.finish()?;
    Ok(entries)
}

fn encode_server_key_share(entry: &KeyShareEntry) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u16(entry.group).vec_u16(&entry.key_exchange);
    writer.into_inner()
}

fn parse_server_key_share(data: &[u8]) -> Result<KeyShareEntry, TlsError> {
    let mut reader = Reader::new(data);
    let entry = KeyShareEntry {
        group: reader.u16()?,
        key_exchange: reader.vec_u16()?.to_vec(),
    };
    reader.finish()?;
    Ok(entry)
}

fn encode_server_name(name: &str) -> Vec<u8> {
    let mut entry = Writer::new();
    entry.u8(0).vec_u16(name.as_bytes());
    let entry = entry.into_inner();
    let mut writer = Writer::new();
    writer.vec_u16(&entry);
    writer.into_inner()
}

fn parse_server_name(data: &[u8]) -> Result<Option<String>, TlsError> {
    let mut reader = Reader::new(data);
    let raw = reader.vec_u16()?;
    reader.finish()?;
    let mut inner = Reader::new(raw);
    let mut name = None;
    while inner.remaining() > 0 {
        let name_type = inner.u8()?;
        let host = inner.vec_u16()?;
        if name_type == 0 && name.is_none() {
            let text =
                std::str::from_utf8(host).map_err(|_| decode_error("server name is not UTF-8"))?;
            name = Some(text.to_string());
        }
    }
    inner.finish()?;
    Ok(name)
}

fn encode_alpn(protocols: &[String]) -> Vec<u8> {
    let mut inner = Writer::new();
    for protocol in protocols {
        inner.vec_u8(protocol.as_bytes());
    }
    let mut writer = Writer::new();
    writer.vec_u16(&inner.into_inner());
    writer.into_inner()
}

fn parse_alpn(data: &[u8]) -> Result<Vec<String>, TlsError> {
    let mut reader = Reader::new(data);
    let raw = reader.vec_u16()?;
    reader.finish()?;
    let mut inner = Reader::new(raw);
    let mut protocols = Vec::new();
    while inner.remaining() > 0 {
        let name = inner.vec_u8()?;
        let text = std::str::from_utf8(name).map_err(|_| decode_error("ALPN name is not UTF-8"))?;
        protocols.push(text.to_string());
    }
    inner.finish()?;
    Ok(protocols)
}

fn encode_u16_list(values: &[u16]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.vec_u16_values(values);
    writer.into_inner()
}

fn parse_u16_list(data: &[u8]) -> Result<Vec<u16>, TlsError> {
    let mut reader = Reader::new(data);
    let raw = reader.vec_u16()?;
    reader.finish()?;
    let mut inner = Reader::new(raw);
    let mut values = Vec::new();
    while inner.remaining() > 0 {
        values.push(inner.u16()?);
    }
    inner.finish()?;
    Ok(values)
}

fn encode_versions(versions: &[u16]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u8((versions.len() * 2) as u8);
    for version in versions {
        writer.u16(*version);
    }
    writer.into_inner()
}

fn parse_versions(data: &[u8]) -> Result<Vec<u16>, TlsError> {
    let mut reader = Reader::new(data);
    let raw = reader.vec_u8()?;
    reader.finish()?;
    let mut inner = Reader::new(raw);
    let mut versions = Vec::new();
    while inner.remaining() > 0 {
        versions.push(inner.u16()?);
    }
    inner.finish()?;
    Ok(versions)
}

/// A pre-shared key identity offered in a ClientHello.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PskIdentity {
    /// The opaque ticket.
    pub identity: Vec<u8>,
    /// Obfuscated ticket age in milliseconds.
    pub obfuscated_ticket_age: u32,
}

/// A ClientHello message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientHello {
    /// The 32-byte client random.
    pub random: [u8; 32],
    /// The legacy session identifier, echoed by the server.
    pub session_id: Vec<u8>,
    /// Offered cipher suites.
    pub cipher_suites: Vec<u16>,
    /// The requested server name (SNI).
    pub server_name: Option<String>,
    /// Offered ALPN protocols.
    pub alpn_protocols: Vec<String>,
    /// Supported named groups.
    pub supported_groups: Vec<u16>,
    /// Offered signature schemes.
    pub signature_algorithms: Vec<u16>,
    /// Supported protocol versions.
    pub supported_versions: Vec<u16>,
    /// Offered key shares.
    pub key_shares: Vec<KeyShareEntry>,
    /// Offered PSK key exchange modes (0 = `psk_ke`, 1 = `psk_dhe_ke`).
    pub psk_key_exchange_modes: Vec<u8>,
    /// Offered pre-shared key identities.
    pub psk_identities: Vec<PskIdentity>,
    /// PSK binders, one per identity.
    pub psk_binders: Vec<Vec<u8>>,
    /// Cookie from a HelloRetryRequest, echoed in the second ClientHello.
    pub cookie: Option<Vec<u8>>,
}

impl ClientHello {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut extensions: Extensions = Vec::new();
        if let Some(name) = &self.server_name {
            extensions.push((EXTENSION_SERVER_NAME, encode_server_name(name)));
        }
        extensions.push((
            EXTENSION_SUPPORTED_GROUPS,
            encode_u16_list(&self.supported_groups),
        ));
        extensions.push((
            EXTENSION_SIGNATURE_ALGORITHMS,
            encode_u16_list(&self.signature_algorithms),
        ));
        if !self.alpn_protocols.is_empty() {
            extensions.push((EXTENSION_ALPN, encode_alpn(&self.alpn_protocols)));
        }
        extensions.push((
            EXTENSION_SUPPORTED_VERSIONS,
            encode_versions(&self.supported_versions),
        ));
        if !self.psk_key_exchange_modes.is_empty() {
            let mut data = Writer::new();
            data.vec_u8(&self.psk_key_exchange_modes);
            extensions.push((EXTENSION_PSK_KEY_EXCHANGE_MODES, data.into_inner()));
        }
        if let Some(cookie) = &self.cookie {
            let mut data = Writer::new();
            data.vec_u16(cookie);
            extensions.push((EXTENSION_COOKIE, data.into_inner()));
        }
        if !self.key_shares.is_empty() {
            extensions.push((
                EXTENSION_KEY_SHARE,
                encode_client_key_share(&self.key_shares),
            ));
        }
        if !self.psk_identities.is_empty() {
            let mut identities = Writer::new();
            for identity in &self.psk_identities {
                identities
                    .vec_u16(&identity.identity)
                    .u32(identity.obfuscated_ticket_age);
            }
            let identities = identities.into_inner();
            let mut binders = Writer::new();
            for binder in &self.psk_binders {
                binders.vec_u8(binder);
            }
            let binders = binders.into_inner();
            let mut data = Writer::new();
            data.vec_u16(&identities).vec_u16(&binders);
            extensions.push((EXTENSION_PRE_SHARED_KEY, data.into_inner()));
        }

        let mut body = Writer::new();
        body.u16(LEGACY_VERSION)
            .bytes(&self.random)
            .vec_u8(&self.session_id)
            .vec_u16_values(&self.cipher_suites)
            .vec_u8(&[0])
            .bytes(&encode_extensions(&extensions));
        wrap(MESSAGE_CLIENT_HELLO, &body.into_inner())
    }

    /// Parse a ClientHello body (the bytes after the handshake header).
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        Ok(Self::parse_with_binder_offset(body)?.0)
    }

    /// Parse a ClientHello and locate the PSK binder, if one is present.
    ///
    /// The returned offset is measured from the start of the body and points
    /// at the first binder byte; the binder is computed over the handshake
    /// message truncated there (including the 4-byte handshake header).
    pub fn parse_with_binder_offset(body: &[u8]) -> Result<(Self, Option<usize>), TlsError> {
        let mut reader = Reader::new(body);
        let legacy_version = reader.u16()?;
        if legacy_version != LEGACY_VERSION {
            return Err(TlsError::Alert(70));
        }
        let mut random = [0u8; 32];
        random.copy_from_slice(reader.take(32)?);
        let session_id = reader.vec_u8()?.to_vec();
        if session_id.len() > 32 {
            return Err(decode_error("session id is longer than 32 bytes"));
        }
        let cipher_data = reader.vec_u16()?;
        let mut cipher_reader = Reader::new(cipher_data);
        let mut cipher_suites = Vec::new();
        while cipher_reader.remaining() > 0 {
            cipher_suites.push(cipher_reader.u16()?);
        }
        let compression = reader.vec_u8()?;
        if !compression.contains(&0) {
            return Err(decode_error("null compression method is missing"));
        }
        let extensions = parse_extensions(&mut reader)?;
        reader.finish()?;

        let mut hello = Self {
            random,
            session_id,
            cipher_suites,
            server_name: None,
            alpn_protocols: Vec::new(),
            supported_groups: Vec::new(),
            signature_algorithms: Vec::new(),
            supported_versions: Vec::new(),
            key_shares: Vec::new(),
            psk_key_exchange_modes: Vec::new(),
            psk_identities: Vec::new(),
            psk_binders: Vec::new(),
            cookie: None,
        };
        for (index, (extension_type, data)) in extensions.iter().enumerate() {
            match *extension_type {
                EXTENSION_SERVER_NAME => hello.server_name = parse_server_name(data)?,
                EXTENSION_SUPPORTED_GROUPS => hello.supported_groups = parse_u16_list(data)?,
                EXTENSION_SIGNATURE_ALGORITHMS => {
                    hello.signature_algorithms = parse_u16_list(data)?;
                }
                EXTENSION_ALPN => hello.alpn_protocols = parse_alpn(data)?,
                EXTENSION_SUPPORTED_VERSIONS => hello.supported_versions = parse_versions(data)?,
                EXTENSION_KEY_SHARE => hello.key_shares = parse_client_key_share(data)?,
                EXTENSION_PSK_KEY_EXCHANGE_MODES => {
                    let mut modes = Reader::new(data);
                    hello.psk_key_exchange_modes = modes.vec_u8()?.to_vec();
                    modes.finish()?;
                }
                EXTENSION_COOKIE => {
                    let mut cookie = Reader::new(data);
                    hello.cookie = Some(cookie.vec_u16()?.to_vec());
                    cookie.finish()?;
                }
                EXTENSION_PRE_SHARED_KEY => {
                    if index + 1 != extensions.len() {
                        return Err(decode_error("pre_shared_key must be the last extension"));
                    }
                    let mut psk = Reader::new(data);
                    hello.psk_identities = parse_psk_identities(&mut psk)?;
                    hello.psk_binders = parse_psk_binders(&mut psk)?;
                    psk.finish()?;
                    if hello.psk_identities.len() != hello.psk_binders.len() {
                        return Err(decode_error("PSK identity and binder counts differ"));
                    }
                }
                _ => {}
            }
        }
        let binder_offset = if hello.psk_binders.is_empty() {
            None
        } else {
            Some(locate_binders(body)?)
        };
        Ok((hello, binder_offset))
    }
}

fn parse_psk_identities(reader: &mut Reader<'_>) -> Result<Vec<PskIdentity>, TlsError> {
    let raw = reader.vec_u16()?;
    let mut inner = Reader::new(raw);
    let mut identities = Vec::new();
    while inner.remaining() > 0 {
        identities.push(PskIdentity {
            identity: inner.vec_u16()?.to_vec(),
            obfuscated_ticket_age: inner.u32()?,
        });
    }
    inner.finish()?;
    Ok(identities)
}

fn parse_psk_binders(reader: &mut Reader<'_>) -> Result<Vec<Vec<u8>>, TlsError> {
    let raw = reader.vec_u16()?;
    let mut inner = Reader::new(raw);
    let mut binders = Vec::new();
    while inner.remaining() > 0 {
        binders.push(inner.vec_u8()?.to_vec());
    }
    inner.finish()?;
    Ok(binders)
}

/// Offset of the first binder byte within a ClientHello body.
fn locate_binders(body: &[u8]) -> Result<usize, TlsError> {
    let mut reader = Reader::new(body);
    reader.u16()?;
    reader.take(32)?;
    reader.vec_u8()?;
    reader.vec_u16()?;
    reader.vec_u8()?;
    let extensions_len = reader.u16()? as usize;
    let extensions_end = reader.position() + extensions_len;
    if extensions_end > body.len() {
        return Err(decode_error("truncated extensions"));
    }
    while reader.position() < extensions_end {
        let extension_type = reader.u16()?;
        let length = reader.u16()? as usize;
        let data_start = reader.position();
        if data_start + length > extensions_end {
            return Err(decode_error("truncated extension"));
        }
        if extension_type == EXTENSION_PRE_SHARED_KEY {
            reader.vec_u16()?;
            if reader.position() > data_start + length {
                return Err(decode_error("truncated PSK identities"));
            }
            return Ok(reader.position());
        }
        reader.take(length)?;
    }
    Err(decode_error("pre_shared_key extension not found"))
}

/// A ServerHello message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerHello {
    /// The 32-byte server random.
    pub random: [u8; 32],
    /// Echo of the client's legacy session identifier.
    pub session_id: Vec<u8>,
    /// The selected cipher suite.
    pub cipher_suite: u16,
    /// The selected protocol version.
    pub supported_version: Option<u16>,
    /// The server's key share.
    pub key_share: Option<KeyShareEntry>,
    /// Index of the selected PSK identity, when the server accepted one.
    pub selected_psk: Option<u16>,
}

impl ServerHello {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut extensions: Extensions = Vec::new();
        if let Some(version) = self.supported_version {
            let mut data = Writer::new();
            data.u16(version);
            extensions.push((EXTENSION_SUPPORTED_VERSIONS, data.into_inner()));
        }
        if let Some(entry) = &self.key_share {
            extensions.push((EXTENSION_KEY_SHARE, encode_server_key_share(entry)));
        }
        if let Some(index) = self.selected_psk {
            let mut data = Writer::new();
            data.u16(index);
            extensions.push((EXTENSION_PRE_SHARED_KEY, data.into_inner()));
        }

        let mut body = Writer::new();
        body.u16(LEGACY_VERSION)
            .bytes(&self.random)
            .vec_u8(&self.session_id)
            .u16(self.cipher_suite)
            .u8(0)
            .bytes(&encode_extensions(&extensions));
        wrap(MESSAGE_SERVER_HELLO, &body.into_inner())
    }

    /// Parse a ServerHello body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        let mut reader = Reader::new(body);
        if reader.u16()? != LEGACY_VERSION {
            return Err(TlsError::Alert(70));
        }
        let mut random = [0u8; 32];
        random.copy_from_slice(reader.take(32)?);
        let session_id = reader.vec_u8()?.to_vec();
        if session_id.len() > 32 {
            return Err(decode_error("session id is longer than 32 bytes"));
        }
        let cipher_suite = reader.u16()?;
        if reader.u8()? != 0 {
            return Err(decode_error("non-null compression method"));
        }
        let extensions = parse_extensions(&mut reader)?;
        reader.finish()?;

        let supported_version = match extension(&extensions, EXTENSION_SUPPORTED_VERSIONS) {
            Some(data) => {
                let mut version_reader = Reader::new(data);
                let version = version_reader.u16()?;
                version_reader.finish()?;
                Some(version)
            }
            None => None,
        };
        let key_share = extension(&extensions, EXTENSION_KEY_SHARE)
            .map(parse_server_key_share)
            .transpose()?;
        let selected_psk = match extension(&extensions, EXTENSION_PRE_SHARED_KEY) {
            Some(data) => {
                let mut psk_reader = Reader::new(data);
                let index = psk_reader.u16()?;
                psk_reader.finish()?;
                Some(index)
            }
            None => None,
        };
        Ok(Self {
            random,
            session_id,
            cipher_suite,
            supported_version,
            key_share,
            selected_psk,
        })
    }
}

/// An EncryptedExtensions message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptedExtensions {
    /// The selected ALPN protocol, if any.
    pub alpn_protocol: Option<String>,
}

impl EncryptedExtensions {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut extensions: Extensions = Vec::new();
        if let Some(protocol) = &self.alpn_protocol {
            extensions.push((EXTENSION_ALPN, encode_alpn(std::slice::from_ref(protocol))));
        }
        let mut body = Writer::new();
        body.bytes(&encode_extensions(&extensions));
        wrap(MESSAGE_ENCRYPTED_EXTENSIONS, &body.into_inner())
    }

    /// Parse an EncryptedExtensions body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        let mut reader = Reader::new(body);
        let extensions = parse_extensions(&mut reader)?;
        reader.finish()?;
        let alpn_protocol = match extension(&extensions, EXTENSION_ALPN) {
            Some(data) => {
                let protocols = parse_alpn(data)?;
                if protocols.len() != 1 {
                    return Err(decode_error("server selected more than one ALPN protocol"));
                }
                protocols.into_iter().next()
            }
            None => None,
        };
        Ok(Self { alpn_protocol })
    }
}

/// One entry of a Certificate message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateEntry {
    /// The DER-encoded certificate.
    pub certificate: Vec<u8>,
    /// Per-certificate extensions, already encoded.
    pub extensions: Vec<u8>,
}

/// A Certificate message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateMessage {
    /// The certificate request context (empty in a server certificate).
    pub request_context: Vec<u8>,
    /// The certificate chain, leaf first.
    pub entries: Vec<CertificateEntry>,
}

impl CertificateMessage {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut list = Writer::new();
        for entry in &self.entries {
            list.vec_u24(&entry.certificate).vec_u16(&entry.extensions);
        }
        let list = list.into_inner();
        let mut body = Writer::new();
        body.vec_u8(&self.request_context).vec_u24(&list);
        wrap(MESSAGE_CERTIFICATE, &body.into_inner())
    }

    /// Parse a Certificate body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        let mut reader = Reader::new(body);
        let request_context = reader.vec_u8()?.to_vec();
        let list = reader.vec_u24()?;
        reader.finish()?;
        let mut list_reader = Reader::new(list);
        let mut entries = Vec::new();
        while list_reader.remaining() > 0 {
            entries.push(CertificateEntry {
                certificate: list_reader.vec_u24()?.to_vec(),
                extensions: list_reader.vec_u16()?.to_vec(),
            });
        }
        list_reader.finish()?;
        Ok(Self {
            request_context,
            entries,
        })
    }
}

/// A CertificateVerify message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateVerify {
    /// The signature scheme.
    pub algorithm: u16,
    /// The signature bytes.
    pub signature: Vec<u8>,
}

impl CertificateVerify {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Writer::new();
        body.u16(self.algorithm).vec_u16(&self.signature);
        wrap(MESSAGE_CERTIFICATE_VERIFY, &body.into_inner())
    }

    /// Parse a CertificateVerify body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        let mut reader = Reader::new(body);
        let algorithm = reader.u16()?;
        let signature = reader.vec_u16()?.to_vec();
        reader.finish()?;
        Ok(Self {
            algorithm,
            signature,
        })
    }
}

/// A Finished message carrying verify data of the negotiated hash length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    /// The HMAC over the transcript hash.
    pub verify_data: Vec<u8>,
}

impl Finished {
    /// Build a Finished message for SHA-256 verify data.
    pub fn new(verify_data: [u8; 32]) -> Self {
        Self {
            verify_data: verify_data.to_vec(),
        }
    }

    /// Build a Finished message from verify data of any supported length.
    pub fn from_bytes(verify_data: Vec<u8>) -> Self {
        Self { verify_data }
    }

    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Writer::new();
        body.bytes(&self.verify_data);
        wrap(MESSAGE_FINISHED, &body.into_inner())
    }

    /// Parse a Finished body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        if body.len() != 32 && body.len() != 48 {
            return Err(decode_error("Finished verify data must be 32 or 48 bytes"));
        }
        Ok(Self {
            verify_data: body.to_vec(),
        })
    }
}

/// A CertificateRequest message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateRequest {
    /// Opaque request context, echoed by the client.
    pub request_context: Vec<u8>,
    /// Signature schemes the server accepts.
    pub signature_algorithms: Vec<u16>,
    /// DER-encoded distinguished names of acceptable CAs.
    pub certificate_authorities: Vec<Vec<u8>>,
}

impl CertificateRequest {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let mut extensions: Extensions = Vec::new();
        if !self.signature_algorithms.is_empty() {
            extensions.push((
                EXTENSION_SIGNATURE_ALGORITHMS,
                encode_u16_list(&self.signature_algorithms),
            ));
        }
        if !self.certificate_authorities.is_empty() {
            let mut authorities = Writer::new();
            for authority in &self.certificate_authorities {
                authorities.vec_u16(authority);
            }
            let authorities = authorities.into_inner();
            let mut data = Writer::new();
            data.vec_u16(&authorities);
            extensions.push((EXTENSION_CERTIFICATE_AUTHORITIES, data.into_inner()));
        }
        let mut body = Writer::new();
        body.vec_u8(&self.request_context)
            .bytes(&encode_extensions(&extensions));
        wrap(MESSAGE_CERTIFICATE_REQUEST, &body.into_inner())
    }

    /// Parse a CertificateRequest body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        let mut reader = Reader::new(body);
        let request_context = reader.vec_u8()?.to_vec();
        let extensions = parse_extensions(&mut reader)?;
        reader.finish()?;
        let mut request = Self {
            request_context,
            signature_algorithms: Vec::new(),
            certificate_authorities: Vec::new(),
        };
        for (extension_type, data) in &extensions {
            match *extension_type {
                EXTENSION_SIGNATURE_ALGORITHMS => {
                    request.signature_algorithms = parse_u16_list(data)?;
                }
                EXTENSION_CERTIFICATE_AUTHORITIES => {
                    request.certificate_authorities = parse_u16_prefixed_list(data)?;
                }
                _ => {}
            }
        }
        Ok(request)
    }
}

fn parse_u16_prefixed_list(data: &[u8]) -> Result<Vec<Vec<u8>>, TlsError> {
    let mut reader = Reader::new(data);
    let raw = reader.vec_u16()?;
    reader.finish()?;
    let mut inner = Reader::new(raw);
    let mut values = Vec::new();
    while inner.remaining() > 0 {
        values.push(inner.vec_u16()?.to_vec());
    }
    inner.finish()?;
    Ok(values)
}

/// A KeyUpdate message (RFC 8446 section 4.6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyUpdate {
    /// Whether the peer is asked to update its sending keys too.
    pub request_update: bool,
}

impl KeyUpdate {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        wrap(MESSAGE_KEY_UPDATE, &[u8::from(self.request_update)])
    }

    /// Parse a KeyUpdate body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        match body {
            [value @ (0 | 1)] => Ok(Self {
                request_update: *value == 1,
            }),
            _ => Err(decode_error("invalid KeyUpdate request value")),
        }
    }
}

/// A NewSessionTicket message (RFC 8446 section 4.6.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSessionTicket {
    /// Ticket lifetime in seconds.
    pub ticket_lifetime: u32,
    /// Value added to the ticket age before sending it.
    pub ticket_age_add: u32,
    /// Per-ticket nonce used to derive the PSK.
    pub ticket_nonce: Vec<u8>,
    /// The opaque ticket.
    pub ticket: Vec<u8>,
    /// Maximum amount of 0-RTT data, zero when early data is not allowed.
    pub max_early_data: u32,
}

impl NewSessionTicket {
    /// Encode the message, including its handshake header.
    pub fn encode(&self) -> Vec<u8> {
        let extensions = encode_extensions(&[(
            EXTENSION_EARLY_DATA,
            self.max_early_data.to_be_bytes().to_vec(),
        )]);
        let mut body = Writer::new();
        body.u32(self.ticket_lifetime)
            .u32(self.ticket_age_add)
            .vec_u8(&self.ticket_nonce)
            .vec_u16(&self.ticket)
            .bytes(&extensions);
        wrap(MESSAGE_NEW_SESSION_TICKET, &body.into_inner())
    }

    /// Parse a NewSessionTicket body.
    pub fn parse(body: &[u8]) -> Result<Self, TlsError> {
        let mut reader = Reader::new(body);
        let ticket_lifetime = reader.u32()?;
        let ticket_age_add = reader.u32()?;
        let ticket_nonce = reader.vec_u8()?.to_vec();
        let ticket = reader.vec_u16()?.to_vec();
        let extensions = parse_extensions(&mut reader)?;
        reader.finish()?;
        let max_early_data = match extension(&extensions, EXTENSION_EARLY_DATA) {
            Some(data) => {
                let mut early = Reader::new(data);
                let maximum = early.u32()?;
                early.finish()?;
                maximum
            }
            None => 0,
        };
        Ok(Self {
            ticket_lifetime,
            ticket_age_add,
            ticket_nonce,
            ticket,
            max_early_data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_client_hello() -> ClientHello {
        ClientHello {
            random: [7u8; 32],
            session_id: vec![1; 32],
            cipher_suites: vec![CHACHA20_POLY1305_SHA256],
            server_name: Some("db.example".into()),
            alpn_protocols: vec![ALPN_POSTGRESQL.into()],
            supported_groups: vec![X25519_GROUP],
            signature_algorithms: vec![ED25519_SIGNATURE, ECDSA_P256_SHA256],
            supported_versions: vec![TLS13_VERSION],
            key_shares: vec![KeyShareEntry {
                group: X25519_GROUP,
                key_exchange: vec![9; 32],
            }],
            psk_key_exchange_modes: Vec::new(),
            psk_identities: Vec::new(),
            psk_binders: Vec::new(),
            cookie: None,
        }
    }

    #[test]
    fn client_hello_roundtrip() {
        let hello = sample_client_hello();
        let encoded = hello.encode();
        assert_eq!(encoded[0], MESSAGE_CLIENT_HELLO);
        let body = &encoded[4..];
        assert_eq!(ClientHello::parse(body).expect("parse"), hello);
    }

    #[test]
    fn client_hello_rejects_bad_legacy_version() {
        let hello = sample_client_hello();
        let mut encoded = hello.encode();
        encoded[4] = 0x03;
        encoded[5] = 0x01;
        assert!(matches!(
            ClientHello::parse(&encoded[4..]),
            Err(TlsError::Alert(70))
        ));
    }

    #[test]
    fn client_hello_rejects_duplicate_extensions() {
        let extensions = vec![
            (
                EXTENSION_SUPPORTED_VERSIONS,
                encode_versions(&[TLS13_VERSION]),
            ),
            (
                EXTENSION_SUPPORTED_VERSIONS,
                encode_versions(&[TLS13_VERSION]),
            ),
        ];
        let mut body = Writer::new();
        body.u16(LEGACY_VERSION)
            .bytes(&[0u8; 32])
            .vec_u8(&[])
            .vec_u16_values(&[CHACHA20_POLY1305_SHA256])
            .vec_u8(&[0])
            .bytes(&encode_extensions(&extensions));
        assert!(ClientHello::parse(&body.into_inner()).is_err());
    }

    #[test]
    fn client_hello_rejects_truncated_extension() {
        let hello = sample_client_hello();
        let encoded = hello.encode();
        let truncated = &encoded[..encoded.len() - 5];
        assert!(ClientHello::parse(&truncated[4..]).is_err());
    }

    #[test]
    fn server_hello_roundtrip() {
        let hello = ServerHello {
            random: [3u8; 32],
            session_id: vec![5; 8],
            cipher_suite: CHACHA20_POLY1305_SHA256,
            supported_version: Some(TLS13_VERSION),
            key_share: Some(KeyShareEntry {
                group: X25519_GROUP,
                key_exchange: vec![2; 32],
            }),
            selected_psk: None,
        };
        let encoded = hello.encode();
        assert_eq!(encoded[0], MESSAGE_SERVER_HELLO);
        assert_eq!(ServerHello::parse(&encoded[4..]).expect("parse"), hello);
    }

    #[test]
    fn encrypted_extensions_roundtrip() {
        let message = EncryptedExtensions {
            alpn_protocol: Some(ALPN_POSTGRESQL.into()),
        };
        let encoded = message.encode();
        assert_eq!(
            EncryptedExtensions::parse(&encoded[4..]).expect("parse"),
            message
        );

        let empty = EncryptedExtensions {
            alpn_protocol: None,
        };
        let encoded = empty.encode();
        assert_eq!(
            EncryptedExtensions::parse(&encoded[4..]).expect("parse"),
            empty
        );
    }

    #[test]
    fn certificate_roundtrip() {
        let message = CertificateMessage {
            request_context: Vec::new(),
            entries: vec![
                CertificateEntry {
                    certificate: vec![0x30, 0x82, 0x01, 0x00],
                    extensions: Vec::new(),
                },
                CertificateEntry {
                    certificate: vec![0x30, 0x00],
                    extensions: vec![0, 0],
                },
            ],
        };
        let encoded = message.encode();
        assert_eq!(
            CertificateMessage::parse(&encoded[4..]).expect("parse"),
            message
        );
    }

    #[test]
    fn certificate_verify_roundtrip() {
        let message = CertificateVerify {
            algorithm: ED25519_SIGNATURE,
            signature: vec![0xaa; 64],
        };
        let encoded = message.encode();
        assert_eq!(
            CertificateVerify::parse(&encoded[4..]).expect("parse"),
            message
        );
    }

    #[test]
    fn finished_roundtrip() {
        let message = Finished::new([42u8; 32]);
        let encoded = message.encode();
        assert_eq!(Finished::parse(&encoded[4..]).expect("parse"), message);
    }

    #[test]
    fn finished_rejects_wrong_length() {
        assert!(Finished::parse(&[0u8; 31]).is_err());
        assert!(Finished::parse(&[0u8; 33]).is_err());
    }

    #[test]
    fn reader_rejects_length_overflow() {
        let mut reader = Reader::new(&[0xff, 0xff, 0xff]);
        assert!(reader.vec_u24().is_err());
    }

    #[test]
    fn client_hello_psk_roundtrip() {
        let mut hello = sample_client_hello();
        hello.psk_key_exchange_modes = vec![1];
        hello.psk_identities = vec![PskIdentity {
            identity: vec![3; 32],
            obfuscated_ticket_age: 7,
        }];
        hello.psk_binders = vec![vec![4; 32]];
        let encoded = hello.encode();
        let (parsed, binder_offset) =
            ClientHello::parse_with_binder_offset(&encoded[4..]).expect("parse");
        assert_eq!(parsed, hello);
        assert_eq!(binder_offset, Some(encoded.len() - 4 - 2 - 1 - 32));
    }

    #[test]
    fn server_hello_selected_psk_roundtrip() {
        let hello = ServerHello {
            random: [1u8; 32],
            session_id: vec![2; 4],
            cipher_suite: CHACHA20_POLY1305_SHA256,
            supported_version: Some(TLS13_VERSION),
            key_share: None,
            selected_psk: Some(0),
        };
        let encoded = hello.encode();
        assert_eq!(ServerHello::parse(&encoded[4..]).expect("parse"), hello);
    }

    #[test]
    fn certificate_request_roundtrip() {
        let message = CertificateRequest {
            request_context: vec![1, 2],
            signature_algorithms: vec![ED25519_SIGNATURE, ECDSA_P256_SHA256],
            certificate_authorities: vec![vec![0x30, 0x00], vec![0x30, 0x01, 0x00]],
        };
        let encoded = message.encode();
        assert_eq!(
            CertificateRequest::parse(&encoded[4..]).expect("parse"),
            message
        );
    }

    #[test]
    fn key_update_roundtrip() {
        for request_update in [false, true] {
            let message = KeyUpdate { request_update };
            let encoded = message.encode();
            assert_eq!(KeyUpdate::parse(&encoded[4..]).expect("parse"), message);
        }
        assert!(KeyUpdate::parse(&[2]).is_err());
    }

    #[test]
    fn new_session_ticket_roundtrip() {
        let message = NewSessionTicket {
            ticket_lifetime: 3600,
            ticket_age_add: 42,
            ticket_nonce: vec![1, 2],
            ticket: vec![3; 16],
            max_early_data: 1024,
        };
        let encoded = message.encode();
        assert_eq!(
            NewSessionTicket::parse(&encoded[4..]).expect("parse"),
            message
        );
    }
}
