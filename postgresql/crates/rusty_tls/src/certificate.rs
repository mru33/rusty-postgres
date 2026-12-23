//! Certificate chain validation and CertificateVerify signatures.

use rusty_crypto::{
    Certificate, DerReader, KeyAlgorithm, Rdn, der_sequence, der_tlv, ecdsa_p256_verify,
    ed25519_verify, oid_to_string, parse_certificate, parse_certificate_pem,
};

use crate::error::TlsError;
use crate::handshake::{ECDSA_P256_SHA256, ED25519_SIGNATURE};

/// OIDs of critical extensions this implementation understands well enough
/// to accept.
const SUPPORTED_CRITICAL_EXTENSIONS: &[&str] = &[
    "2.5.29.14", // subjectKeyIdentifier
    "2.5.29.15", // keyUsage
    "2.5.29.17", // subjectAltName
    "2.5.29.19", // basicConstraints
    "2.5.29.35", // authorityKeyIdentifier
    "2.5.29.37", // extKeyUsage
];

/// Longest certificate chain followed from a leaf to a trust anchor.
const MAX_CHAIN_DEPTH: usize = 8;

fn bad_certificate() -> TlsError {
    TlsError::Alert(42)
}

fn unsupported_certificate() -> TlsError {
    TlsError::Alert(43)
}

fn unknown_ca() -> TlsError {
    TlsError::Alert(48)
}

/// Split a PEM document into complete `BEGIN`/`END` blocks.
pub(crate) fn pem_blocks(pem: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current = String::new();
    let mut inside = false;
    for line in pem.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN ") {
            inside = true;
            current.clear();
            current.push_str(line);
            current.push('\n');
        } else if line.starts_with("-----END ") {
            if inside {
                current.push_str(line);
                current.push('\n');
                blocks.push(std::mem::take(&mut current));
                inside = false;
            }
        } else if inside {
            current.push_str(line);
            current.push('\n');
        }
    }
    blocks
}

/// Parse every certificate block in a PEM document.
pub(crate) fn parse_pem_certificates(pem: &str) -> Result<Vec<Certificate>, TlsError> {
    pem_blocks(pem)
        .iter()
        .map(|block| parse_certificate_pem(block).map_err(|_| bad_certificate()))
        .collect()
}

/// Parse a CA bundle supplied by a client.
///
/// A bundle that contains no PEM certificate blocks is reported as
/// unsupported rather than as a peer error, because it is local
/// configuration rather than something the server sent.
pub(crate) fn parse_ca_bundle(ca: &[u8]) -> Result<Vec<Certificate>, TlsError> {
    let text = std::str::from_utf8(ca)
        .map_err(|_| TlsError::Unsupported("CA bundle is not UTF-8 PEM".into()))?;
    let certificates = parse_pem_certificates(text)?;
    if certificates.is_empty() {
        return Err(TlsError::Unsupported(
            "CA bundle contains no certificates".into(),
        ));
    }
    Ok(certificates)
}

fn tbs_certificate(der: &[u8]) -> Result<&[u8], TlsError> {
    let mut outer = DerReader::new(der);
    let certificate = outer.expect(0x30).map_err(|_| bad_certificate())?;
    outer.finish().map_err(|_| bad_certificate())?;
    let mut reader = DerReader::new(certificate);
    reader.expect(0x30).map_err(|_| bad_certificate())
}

/// OIDs of the extensions marked critical in a DER certificate.
pub(crate) fn critical_extensions(der: &[u8]) -> Result<Vec<String>, TlsError> {
    let tbs = tbs_certificate(der)?;
    let mut reader = DerReader::new(tbs);
    if reader.peek_tag() == Some(0xa0) {
        reader.read().map_err(|_| bad_certificate())?;
    }
    // serialNumber, signature, issuer, validity, subject, subjectPublicKeyInfo
    for _ in 0..6 {
        reader.read().map_err(|_| bad_certificate())?;
    }

    let mut critical = Vec::new();
    while !reader.is_empty() {
        if reader.peek_tag() != Some(0xa3) {
            reader.read().map_err(|_| bad_certificate())?;
            continue;
        }
        let extensions = reader.expect(0xa3).map_err(|_| bad_certificate())?;
        let mut outer = DerReader::new(extensions);
        let sequence = outer.expect(0x30).map_err(|_| bad_certificate())?;
        outer.finish().map_err(|_| bad_certificate())?;
        let mut extension_reader = DerReader::new(sequence);
        while !extension_reader.is_empty() {
            let extension = extension_reader
                .expect(0x30)
                .map_err(|_| bad_certificate())?;
            let mut fields = DerReader::new(extension);
            let oid = oid_to_string(fields.expect(0x06).map_err(|_| bad_certificate())?)
                .map_err(|_| bad_certificate())?;
            let is_critical = if fields.peek_tag() == Some(0x01) {
                fields
                    .expect(0x01)
                    .map_err(|_| bad_certificate())?
                    .iter()
                    .any(|byte| *byte != 0)
            } else {
                false
            };
            fields.expect(0x04).map_err(|_| bad_certificate())?;
            fields.finish().map_err(|_| bad_certificate())?;
            if is_critical {
                critical.push(oid);
            }
        }
        return Ok(critical);
    }
    Ok(critical)
}

/// Reject a certificate carrying a critical extension this implementation
/// does not understand.
pub(crate) fn check_critical_extensions(der: &[u8]) -> Result<(), TlsError> {
    for oid in critical_extensions(der)? {
        if !SUPPORTED_CRITICAL_EXTENSIONS.contains(&oid.as_str()) {
            return Err(unsupported_certificate());
        }
    }
    Ok(())
}

/// Match a DNS name against a SAN pattern.
///
/// Matching is case-insensitive and ignores a trailing dot. A wildcard is
/// honoured only as a complete leading `*.` label, matching exactly one
/// label; any other `*` is treated as a literal that cannot match.
pub(crate) fn dns_name_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if pattern.is_empty() || name.is_empty() {
        return false;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        if suffix.is_empty() {
            return false;
        }
        match name.split_once('.') {
            Some((label, rest)) => !label.is_empty() && rest == suffix,
            None => false,
        }
    } else if pattern.contains('*') {
        false
    } else {
        pattern == name
    }
}

fn check_hostname(certificate: &Certificate, server_name: &str) -> Result<(), TlsError> {
    if certificate.san_dns.is_empty() {
        return Err(bad_certificate());
    }
    if certificate
        .san_dns
        .iter()
        .any(|pattern| dns_name_matches(pattern, server_name))
    {
        Ok(())
    } else {
        Err(bad_certificate())
    }
}

fn check_validity(certificate: &Certificate, now: u64) -> Result<(), TlsError> {
    if now < certificate.not_before {
        Err(TlsError::Alert(46))
    } else if now > certificate.not_after {
        Err(TlsError::Alert(45))
    } else {
        Ok(())
    }
}

fn is_trust_anchor(certificate: &Certificate, anchors: &[Certificate]) -> bool {
    anchors.iter().any(|anchor| {
        anchor.subject == certificate.subject && anchor.public_key == certificate.public_key
    })
}

fn verify_certificate_signature(
    certificate: &Certificate,
    issuer: &Certificate,
) -> Result<(), TlsError> {
    match (
        &issuer.key_algorithm,
        certificate.signature_algorithm.as_str(),
    ) {
        (KeyAlgorithm::Ed25519, "1.3.101.112") => ed25519_verify(
            &issuer.public_key,
            &certificate.tbs_certificate,
            &certificate.signature,
        )
        .map_err(|_| bad_certificate()),
        (KeyAlgorithm::EcdsaP256, "1.2.840.10045.4.3.2") => {
            let (r, s) =
                parse_ecdsa_signature(&certificate.signature).map_err(|_| bad_certificate())?;
            ecdsa_p256_verify(&issuer.public_key, &certificate.tbs_certificate, &r, &s)
                .map_err(|_| bad_certificate())
        }
        _ => Err(unsupported_certificate()),
    }
}

/// Verify a server's certificate chain against a CA bundle, its hostname and
/// a validity time.
///
/// Returns the parsed leaf certificate. Intermediates may be supplied after
/// the leaf in `chain`; `ca` is a PEM bundle of trust anchors.
pub(crate) fn verify_server_certificate(
    chain: &[Vec<u8>],
    ca: &[u8],
    server_name: &str,
    now: u64,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, Some(server_name))
}

/// Verify a client's certificate chain against a CA bundle and a validity
/// time. No hostname is checked for client certificates.
pub(crate) fn verify_client_certificate(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, None)
}

fn verify_certificate_chain(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
    server_name: Option<&str>,
) -> Result<Certificate, TlsError> {
    let leaf_der = chain.first().ok_or_else(bad_certificate)?;
    let leaf = parse_certificate(leaf_der).map_err(|_| bad_certificate())?;
    check_critical_extensions(leaf_der)?;
    check_validity(&leaf, now)?;
    if let Some(server_name) = server_name {
        check_hostname(&leaf, server_name)?;
    }

    let anchors = parse_ca_bundle(ca)?;
    let mut intermediates = Vec::new();
    for der in &chain[1..] {
        let certificate = parse_certificate(der).map_err(|_| bad_certificate())?;
        check_critical_extensions(der)?;
        intermediates.push(certificate);
    }

    let mut current = leaf.clone();
    for _ in 0..MAX_CHAIN_DEPTH {
        if is_trust_anchor(&current, &anchors) {
            return Ok(leaf);
        }
        let issuer = intermediates
            .iter()
            .find(|candidate| candidate.subject == current.issuer)
            .or_else(|| {
                anchors
                    .iter()
                    .find(|candidate| candidate.subject == current.issuer)
            })
            .ok_or_else(unknown_ca)?;
        check_validity(issuer, now)?;
        verify_certificate_signature(&current, issuer)?;
        if is_trust_anchor(issuer, &anchors) {
            return Ok(leaf);
        }
        current = issuer.clone();
    }
    Err(unknown_ca())
}

fn parse_der_integer(value: &[u8]) -> Result<[u8; 32], TlsError> {
    let first = *value.first().ok_or_else(bad_certificate)?;
    if first & 0x80 != 0 {
        return Err(bad_certificate());
    }
    let bytes = if value.len() > 1 && first == 0 {
        if value[1] & 0x80 == 0 {
            return Err(bad_certificate());
        }
        &value[1..]
    } else {
        value
    };
    if bytes.len() > 32 {
        return Err(bad_certificate());
    }
    let mut out = [0u8; 32];
    out[32 - bytes.len()..].copy_from_slice(bytes);
    Ok(out)
}

/// Parse a DER ECDSA-Sig-Value into 32-byte big-endian scalars.
pub(crate) fn parse_ecdsa_signature(der: &[u8]) -> Result<([u8; 32], [u8; 32]), TlsError> {
    let mut reader = DerReader::new(der);
    let sequence = reader.expect(0x30).map_err(|_| bad_certificate())?;
    reader.finish().map_err(|_| bad_certificate())?;
    let mut values = DerReader::new(sequence);
    let r = parse_der_integer(values.expect(0x02).map_err(|_| bad_certificate())?)?;
    let s = parse_der_integer(values.expect(0x02).map_err(|_| bad_certificate())?)?;
    values.finish().map_err(|_| bad_certificate())?;
    Ok((r, s))
}

/// The bytes covered by a TLS 1.3 CertificateVerify signature.
pub(crate) fn certificate_verify_content(transcript_hash: &[u8; 32], server: bool) -> Vec<u8> {
    let context = if server {
        "TLS 1.3, server CertificateVerify"
    } else {
        "TLS 1.3, client CertificateVerify"
    };
    let mut content = vec![0x20; 64];
    content.extend_from_slice(context.as_bytes());
    content.push(0);
    content.extend_from_slice(transcript_hash);
    content
}

/// Verify a CertificateVerify signature with the certificate's public key.
pub(crate) fn verify_certificate_verify(
    certificate: &Certificate,
    scheme: u16,
    content: &[u8],
    signature: &[u8],
) -> Result<(), TlsError> {
    match (scheme, &certificate.key_algorithm) {
        (ED25519_SIGNATURE, KeyAlgorithm::Ed25519) => {
            ed25519_verify(&certificate.public_key, content, signature)
                .map_err(|_| TlsError::Alert(51))
        }
        (ECDSA_P256_SHA256, KeyAlgorithm::EcdsaP256) => {
            let (r, s) = parse_ecdsa_signature(signature).map_err(|_| TlsError::Alert(51))?;
            ecdsa_p256_verify(&certificate.public_key, content, &r, &s)
                .map_err(|_| TlsError::Alert(51))
        }
        _ => Err(TlsError::Alert(47)),
    }
}

fn encode_oid(dotted: &str) -> Result<Vec<u8>, TlsError> {
    let parts: Vec<u64> = dotted
        .split('.')
        .map(|part| part.parse::<u64>())
        .collect::<Result<_, _>>()
        .map_err(|_| bad_certificate())?;
    if parts.len() < 2 || parts[0] > 2 || (parts[0] < 2 && parts[1] >= 40) {
        return Err(bad_certificate());
    }
    let mut body = Vec::new();
    push_base128(&mut body, parts[0] * 40 + parts[1]);
    for part in &parts[2..] {
        push_base128(&mut body, *part);
    }
    Ok(der_tlv(0x06, &body))
}

fn push_base128(out: &mut Vec<u8>, mut value: u64) {
    let mut buffer = [0u8; 10];
    let mut length = 0;
    loop {
        buffer[length] = (value & 0x7f) as u8;
        length += 1;
        value >>= 7;
        if value == 0 {
            break;
        }
    }
    for index in (0..length).rev() {
        let mut byte = buffer[index];
        if index != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

/// Encode distinguished name attributes as a DER Name.
pub(crate) fn encode_distinguished_name(rdns: &[Rdn]) -> Result<Vec<u8>, TlsError> {
    let mut sets = Vec::new();
    for rdn in rdns {
        let oid = encode_oid(&rdn.oid)?;
        let attribute = der_sequence(&[&oid, &der_tlv(0x0c, rdn.value.as_bytes())]);
        sets.push(der_tlv(0x31, &attribute));
    }
    let refs: Vec<&[u8]> = sets.iter().map(Vec::as_slice).collect();
    Ok(der_sequence(&refs))
}

/// Extract the common names from a DER-encoded distinguished name.
pub(crate) fn distinguished_name_common_names(der: &[u8]) -> Result<Vec<String>, TlsError> {
    let mut outer = DerReader::new(der);
    let sequence = outer.expect(0x30).map_err(|_| bad_certificate())?;
    outer.finish().map_err(|_| bad_certificate())?;
    let mut reader = DerReader::new(sequence);
    let mut names = Vec::new();
    while !reader.is_empty() {
        let set = reader.expect(0x31).map_err(|_| bad_certificate())?;
        let mut set_reader = DerReader::new(set);
        while !set_reader.is_empty() {
            let attribute = set_reader.expect(0x30).map_err(|_| bad_certificate())?;
            let mut attribute_reader = DerReader::new(attribute);
            let oid = oid_to_string(
                attribute_reader
                    .expect(0x06)
                    .map_err(|_| bad_certificate())?,
            )
            .map_err(|_| bad_certificate())?;
            let value = attribute_reader.read().map_err(|_| bad_certificate())?;
            if oid == "2.5.4.3" {
                names.push(String::from_utf8_lossy(value.value).into_owned());
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
#[path = "certificate_tests.rs"]
mod tests;
