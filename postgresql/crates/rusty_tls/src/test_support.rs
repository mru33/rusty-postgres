//! Helpers shared by the crate's certificate and handshake tests.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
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
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];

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

fn subject_alt_name(names: &[&str]) -> Vec<u8> {
    let entries: Vec<Vec<u8>> = names
        .iter()
        .map(|name| der_tlv(0x82, name.as_bytes()))
        .collect();
    let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
    extension(OID_SAN, false, &der_sequence(&refs))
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
    let mut extensions = Vec::new();
    if let Some(names) = options.san {
        extensions.push(subject_alt_name(names));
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

    let mut tbs_parts = vec![
        der_tlv(0xa0, &der_tlv(0x02, &[2])),
        der_tlv(0x02, &[1]),
        issuer.signature_algorithm(),
        distinguished_name(options.issuer_cn),
        der_sequence(&[
            &der_tlv(0x17, options.not_before.as_bytes()),
            &der_tlv(0x17, options.not_after.as_bytes()),
        ]),
        distinguished_name(options.subject_cn),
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
