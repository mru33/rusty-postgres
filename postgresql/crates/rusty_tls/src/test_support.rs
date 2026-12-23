//! Helpers shared by the crate's certificate and handshake tests.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rusty_crypto::{
    base64_encode, der_sequence, der_tlv, ecdsa_p256_public_key, ecdsa_p256_sign,
    ed25519_public_key, ed25519_sign,
};

use crate::private_key::encode_ecdsa_signature;

/// 2025-01-01T00:00:00Z, inside the default test validity window.
pub(crate) const NOW_2025: u64 = 1_735_689_600;
/// UTCTime for 2020-01-01T00:00:00Z.
pub(crate) const TIME_2020: &str = "200101000000Z";
/// UTCTime for 2021-01-01T00:00:00Z.
pub(crate) const TIME_2021: &str = "210101000000Z";
/// UTCTime for 2029-01-01T00:00:00Z.
pub(crate) const TIME_2029: &str = "290101000000Z";
/// UTCTime for 2030-01-01T00:00:00Z.
pub(crate) const TIME_2030: &str = "300101000000Z";

const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const OID_NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x1e];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const OID_CLIENT_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02];

/// The `id-kp-serverAuth` extended key usage OID bytes.
pub(crate) const SERVER_AUTH: &[u8] = OID_SERVER_AUTH;
/// The `id-kp-clientAuth` extended key usage OID bytes.
pub(crate) const CLIENT_AUTH: &[u8] = OID_CLIENT_AUTH;
/// An OID that no implementation understands, for critical-extension tests.
pub(crate) const UNKNOWN_EXTENSION_OID: &[u8] = &[0x2a, 0x03, 0x04];

/// A deterministic signing key for tests.
#[derive(Clone, Copy)]
pub(crate) enum TestKey {
    Ed25519([u8; 32]),
    P256([u8; 32]),
}

impl TestKey {
    pub(crate) fn ed25519(seed: u8) -> Self {
        Self::Ed25519([seed; 32])
    }

    pub(crate) fn p256(private: u8) -> Self {
        Self::P256([private; 32])
    }

    fn public_key(self) -> Vec<u8> {
        match self {
            Self::Ed25519(seed) => ed25519_public_key(&seed).expect("ed25519 key").to_vec(),
            Self::P256(scalar) => ecdsa_p256_public_key(&scalar).expect("p256 key").to_vec(),
        }
    }

    fn key_algorithm_identifier(self) -> Vec<u8> {
        match self {
            Self::Ed25519(_) => der_sequence(&[&der_tlv(0x06, OID_ED25519)]),
            Self::P256(_) => der_sequence(&[
                &der_tlv(0x06, OID_EC_PUBLIC_KEY),
                &der_tlv(0x06, OID_PRIME256V1),
            ]),
        }
    }

    fn signature_algorithm(self) -> Vec<u8> {
        match self {
            Self::Ed25519(_) => der_sequence(&[&der_tlv(0x06, OID_ED25519)]),
            Self::P256(_) => der_sequence(&[&der_tlv(0x06, OID_ECDSA_SHA256)]),
        }
    }

    pub(crate) fn sign(self, message: &[u8]) -> Vec<u8> {
        match self {
            Self::Ed25519(seed) => ed25519_sign(&seed, message).expect("sign").to_vec(),
            Self::P256(scalar) => {
                let (r, s) = ecdsa_p256_sign(&scalar, message).expect("sign");
                encode_ecdsa_signature(&r, &s)
            }
        }
    }

    pub(crate) fn pkcs8_der(self) -> Vec<u8> {
        match self {
            Self::Ed25519(seed) => {
                let inner = der_tlv(0x04, &seed);
                der_sequence(&[
                    &der_tlv(0x02, &[0]),
                    &der_sequence(&[&der_tlv(0x06, OID_ED25519)]),
                    &der_tlv(0x04, &inner),
                ])
            }
            Self::P256(scalar) => {
                let ec = der_sequence(&[&der_tlv(0x02, &[1]), &der_tlv(0x04, &scalar)]);
                let algorithm = der_sequence(&[
                    &der_tlv(0x06, OID_EC_PUBLIC_KEY),
                    &der_tlv(0x06, OID_PRIME256V1),
                ]);
                der_sequence(&[&der_tlv(0x02, &[0]), &algorithm, &der_tlv(0x04, &ec)])
            }
        }
    }
}

/// Wrap DER bytes in a PEM block.
pub(crate) fn pem(label: &str, der: &[u8]) -> String {
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        base64_encode(der)
    )
}

fn distinguished_name(common_name: &str) -> Vec<u8> {
    let attribute = der_sequence(&[
        &der_tlv(0x06, OID_CN),
        &der_tlv(0x0c, common_name.as_bytes()),
    ]);
    der_sequence(&[&der_tlv(0x31, &attribute)])
}

fn subject_public_key_info(key: TestKey) -> Vec<u8> {
    let mut bits = vec![0u8];
    bits.extend_from_slice(&key.public_key());
    der_sequence(&[&key.key_algorithm_identifier(), &der_tlv(0x03, &bits)])
}

fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut body = der_tlv(0x06, oid);
    if critical {
        body.extend_from_slice(&der_tlv(0x01, &[0xff]));
    }
    body.extend_from_slice(&der_tlv(0x04, value));
    der_tlv(0x30, &body)
}

fn subject_alt_name(dns: &[&str], ips: &[&str]) -> Vec<u8> {
    let mut entries: Vec<Vec<u8>> = dns
        .iter()
        .map(|name| der_tlv(0x82, name.as_bytes()))
        .collect();
    for address in ips {
        let ip: IpAddr = address.parse().expect("test IP address");
        match ip {
            IpAddr::V4(value) => entries.push(der_tlv(0x87, &value.octets())),
            IpAddr::V6(value) => entries.push(der_tlv(0x87, &value.octets())),
        }
    }
    let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
    extension(OID_SAN, false, &der_sequence(&refs))
}

fn der_u32(value: u32) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let mut start = 0;
    while start < 3 && bytes[start] == 0 {
        start += 1;
    }
    let mut body = bytes[start..].to_vec();
    if body[0] & 0x80 != 0 {
        body.insert(0, 0);
    }
    der_tlv(0x02, &body)
}

/// The KeyUsage bits the test builder can set.
#[derive(Clone, Copy, Default)]
pub(crate) struct KeyUsageBits {
    /// `digitalSignature`.
    pub digital_signature: bool,
    /// `keyCertSign`.
    pub key_cert_sign: bool,
}

fn basic_constraints_extension(ca: bool, path_len: Option<u32>) -> Vec<u8> {
    let mut parts = Vec::new();
    if ca {
        parts.push(der_tlv(0x01, &[0xff]));
    }
    if let Some(limit) = path_len {
        parts.push(der_u32(limit));
    }
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    extension(OID_BASIC_CONSTRAINTS, true, &der_sequence(&refs))
}

fn key_usage_extension(bits: KeyUsageBits) -> Vec<u8> {
    let mut byte = 0u8;
    if bits.digital_signature {
        byte |= 0x80;
    }
    if bits.key_cert_sign {
        byte |= 0x04;
    }
    extension(OID_KEY_USAGE, true, &der_tlv(0x03, &[0, byte]))
}

fn ext_key_usage_extension(usages: &[&[u8]]) -> Vec<u8> {
    let entries: Vec<Vec<u8>> = usages.iter().map(|oid| der_tlv(0x06, oid)).collect();
    let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
    extension(OID_EXT_KEY_USAGE, false, &der_sequence(&refs))
}

fn ip_constraint(address: &str, prefix: u8) -> Vec<u8> {
    let ip: IpAddr = address.parse().expect("test IP address");
    let (mut bytes, bits) = match ip {
        IpAddr::V4(value) => (value.octets().to_vec(), 32u8),
        IpAddr::V6(value) => (value.octets().to_vec(), 128u8),
    };
    let prefix = prefix.min(bits);
    let mut mask = Vec::with_capacity(bytes.len());
    for index in 0..bytes.len() {
        let remaining = prefix.saturating_sub((index * 8) as u8);
        mask.push(if remaining >= 8 {
            0xff
        } else if remaining == 0 {
            0
        } else {
            0xffu8 << (8 - remaining)
        });
    }
    bytes.extend_from_slice(&mask);
    bytes
}

fn general_subtrees(dns: &[&str], ips: &[(&str, u8)]) -> Vec<u8> {
    let mut subtrees: Vec<Vec<u8>> = dns
        .iter()
        .map(|name| der_sequence(&[&der_tlv(0x82, name.as_bytes())]))
        .collect();
    for (address, prefix) in ips {
        subtrees.push(der_sequence(&[&der_tlv(
            0x87,
            &ip_constraint(address, *prefix),
        )]));
    }
    let refs: Vec<&[u8]> = subtrees.iter().map(Vec::as_slice).collect();
    der_sequence(&refs)
}

/// Encode the value of a nameConstraints extension.
pub(crate) fn name_constraints_value(
    permitted_dns: &[&str],
    excluded_dns: &[&str],
    permitted_ips: &[(&str, u8)],
    excluded_ips: &[(&str, u8)],
) -> Vec<u8> {
    let mut parts = Vec::new();
    if !permitted_dns.is_empty() || !permitted_ips.is_empty() {
        parts.push(der_tlv(
            0xa0,
            &general_subtrees(permitted_dns, permitted_ips),
        ));
    }
    if !excluded_dns.is_empty() || !excluded_ips.is_empty() {
        parts.push(der_tlv(0xa1, &general_subtrees(excluded_dns, excluded_ips)));
    }
    let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    der_sequence(&refs)
}

/// Build an unsigned DER certificate revocation list.
pub(crate) fn build_crl(issuer_cn: &str, serials: &[&[u8]]) -> Vec<u8> {
    let mut tbs_parts = vec![
        der_tlv(0x02, &[1]),
        der_sequence(&[&der_tlv(0x06, OID_ECDSA_SHA256)]),
        distinguished_name(issuer_cn),
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"300101000000Z"),
    ];
    if !serials.is_empty() {
        let entries: Vec<Vec<u8>> = serials
            .iter()
            .map(|serial| der_sequence(&[&der_tlv(0x02, serial), &der_tlv(0x17, b"200101000000Z")]))
            .collect();
        let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
        tbs_parts.push(der_sequence(&refs));
    }
    let tbs_refs: Vec<&[u8]> = tbs_parts.iter().map(Vec::as_slice).collect();
    let tbs = der_sequence(&tbs_refs);
    der_sequence(&[
        &tbs,
        &der_sequence(&[&der_tlv(0x06, OID_ECDSA_SHA256)]),
        &der_tlv(0x03, &[0, 0]),
    ])
}

/// Extra X.509 fields for [`build_certificate_with`].
#[derive(Default)]
pub(crate) struct ExtraExtensions<'a> {
    /// basicConstraints `(cA, pathLenConstraint)`.
    pub basic_constraints: Option<(bool, Option<u32>)>,
    /// keyUsage bits.
    pub key_usage: Option<KeyUsageBits>,
    /// extendedKeyUsage OID bytes.
    pub extended_key_usage: Option<&'a [&'a [u8]]>,
    /// Pre-encoded nameConstraints extension value.
    pub name_constraints: Option<&'a [u8]>,
    /// iPAddress subjectAltName entries.
    pub san_ips: &'a [&'a str],
    /// Emit the subjectAltName extension twice.
    pub duplicate_san: bool,
    /// Use an empty subject distinguished name.
    pub empty_subject: bool,
    /// Override the serial number.
    pub serial: Option<&'a [u8]>,
}

/// Options for [`build_certificate`].
pub(crate) struct CertificateOptions<'a> {
    pub(crate) subject_cn: &'a str,
    pub(crate) issuer_cn: &'a str,
    pub(crate) not_before: &'a str,
    pub(crate) not_after: &'a str,
    pub(crate) san: Option<&'a [&'a str]>,
    pub(crate) critical_extension_oid: Option<&'a [u8]>,
}

impl<'a> CertificateOptions<'a> {
    pub(crate) fn new(subject_cn: &'a str, issuer_cn: &'a str) -> Self {
        Self {
            subject_cn,
            issuer_cn,
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: None,
            critical_extension_oid: None,
        }
    }
}

/// Build a DER certificate signed by `issuer` for `subject`.
pub(crate) fn build_certificate(
    subject: TestKey,
    issuer: TestKey,
    options: &CertificateOptions<'_>,
) -> Vec<u8> {
    build_certificate_with(subject, issuer, options, &ExtraExtensions::default())
}

/// Build a DER certificate with additional X.509 fields.
pub(crate) fn build_certificate_with(
    subject: TestKey,
    issuer: TestKey,
    options: &CertificateOptions<'_>,
    extra: &ExtraExtensions<'_>,
) -> Vec<u8> {
    let empty: [&str; 0] = [];
    let dns = options.san.unwrap_or(&empty);
    let mut extensions = Vec::new();
    if options.san.is_some() || !extra.san_ips.is_empty() {
        extensions.push(subject_alt_name(dns, extra.san_ips));
    }
    if extra.duplicate_san {
        extensions.push(subject_alt_name(dns, extra.san_ips));
    }
    if let Some((ca, path_len)) = extra.basic_constraints {
        extensions.push(basic_constraints_extension(ca, path_len));
    }
    if let Some(bits) = extra.key_usage {
        extensions.push(key_usage_extension(bits));
    }
    if let Some(usages) = extra.extended_key_usage {
        extensions.push(ext_key_usage_extension(usages));
    }
    if let Some(value) = extra.name_constraints {
        extensions.push(extension(OID_NAME_CONSTRAINTS, true, value));
    }
    if let Some(oid) = options.critical_extension_oid {
        extensions.push(extension(oid, true, &der_tlv(0x05, &[])));
    }
    let extensions_field = if extensions.is_empty() {
        Vec::new()
    } else {
        let refs: Vec<&[u8]> = extensions.iter().map(Vec::as_slice).collect();
        der_tlv(0xa3, &der_sequence(&refs))
    };

    let subject_name = if extra.empty_subject {
        der_sequence(&[])
    } else {
        distinguished_name(options.subject_cn)
    };
    let mut tbs_parts = vec![
        der_tlv(0xa0, &der_tlv(0x02, &[2])),
        der_tlv(0x02, extra.serial.unwrap_or(&[1])),
        issuer.signature_algorithm(),
        distinguished_name(options.issuer_cn),
        der_sequence(&[
            &der_tlv(0x17, options.not_before.as_bytes()),
            &der_tlv(0x17, options.not_after.as_bytes()),
        ]),
        subject_name,
        subject_public_key_info(subject),
    ];
    if !extensions_field.is_empty() {
        tbs_parts.push(extensions_field);
    }
    let tbs_refs: Vec<&[u8]> = tbs_parts.iter().map(Vec::as_slice).collect();
    let tbs = der_sequence(&tbs_refs);

    let signature = issuer.sign(&tbs);
    let mut signature_bits = vec![0u8];
    signature_bits.extend_from_slice(&signature);
    der_sequence(&[
        &tbs,
        &issuer.signature_algorithm(),
        &der_tlv(0x03, &signature_bits),
    ])
}

/// Build a self-signed CA certificate.
pub(crate) fn build_ca(key: TestKey, common_name: &str) -> Vec<u8> {
    build_certificate(
        key,
        key,
        &CertificateOptions {
            subject_cn: common_name,
            issuer_cn: common_name,
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: None,
            critical_extension_oid: None,
        },
    )
}

/// Build a server leaf certificate for `hostname`.
pub(crate) fn build_leaf(
    key: TestKey,
    issuer: TestKey,
    issuer_cn: &str,
    hostname: &str,
) -> Vec<u8> {
    let names = [hostname];
    build_certificate(
        key,
        issuer,
        &CertificateOptions {
            subject_cn: hostname,
            issuer_cn,
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: Some(&names),
            critical_extension_oid: None,
        },
    )
}

/// One in-memory end of a blocking duplex pipe.
pub(crate) struct MemoryEnd {
    shared: Arc<Shared>,
    side: Side,
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    to_client: VecDeque<u8>,
    to_server: VecDeque<u8>,
    client_closed: bool,
    server_closed: bool,
}

#[derive(Clone, Copy)]
enum Side {
    Client,
    Server,
}

/// Create a connected pair of in-memory stream ends.
pub(crate) fn memory_pair() -> (MemoryEnd, MemoryEnd) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        ready: Condvar::new(),
    });
    (
        MemoryEnd {
            shared: Arc::clone(&shared),
            side: Side::Client,
        },
        MemoryEnd {
            shared,
            side: Side::Server,
        },
    )
}

fn drain(queue: &mut VecDeque<u8>, buffer: &mut [u8]) -> usize {
    let count = buffer.len().min(queue.len());
    for (slot, byte) in buffer[..count].iter_mut().zip(queue.drain(..count)) {
        *slot = byte;
    }
    count
}

impl Read for MemoryEnd {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut state = self.shared.state.lock().expect("pipe lock");
        loop {
            let count = match self.side {
                Side::Client => drain(&mut state.to_client, buffer),
                Side::Server => drain(&mut state.to_server, buffer),
            };
            if count > 0 {
                return Ok(count);
            }
            let peer_closed = match self.side {
                Side::Client => state.server_closed,
                Side::Server => state.client_closed,
            };
            if peer_closed {
                return Ok(0);
            }
            let (next, timeout) = self
                .shared
                .ready
                .wait_timeout(state, Duration::from_secs(10))
                .expect("pipe wait");
            if timeout.timed_out() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe timed out"));
            }
            state = next;
        }
    }
}

impl Write for MemoryEnd {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let mut state = self.shared.state.lock().expect("pipe lock");
        match self.side {
            Side::Client => state.to_server.extend(buffer),
            Side::Server => state.to_client.extend(buffer),
        }
        self.shared.ready.notify_all();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for MemoryEnd {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().expect("pipe lock");
        match self.side {
            Side::Client => state.client_closed = true,
            Side::Server => state.server_closed = true,
        }
        self.shared.ready.notify_all();
    }
}
