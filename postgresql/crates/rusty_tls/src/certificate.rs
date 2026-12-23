//! Certificate chain validation and CertificateVerify signatures.

use std::net::IpAddr;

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
    "2.5.29.30", // nameConstraints
    "2.5.29.35", // authorityKeyIdentifier
    "2.5.29.37", // extKeyUsage
];

const OID_SERVER_AUTH: &str = "1.3.6.1.5.5.7.3.1";
const OID_CLIENT_AUTH: &str = "1.3.6.1.5.5.7.3.2";
const OID_ANY_EXT_KEY_USAGE: &str = "2.5.29.37.0";

/// KeyUsage bit for `digitalSignature`.
const KEY_USAGE_DIGITAL_SIGNATURE: u16 = 1 << 0;
/// KeyUsage bit for `keyCertSign`.
const KEY_USAGE_KEY_CERT_SIGN: u16 = 1 << 5;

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

fn der<T>(value: Result<T, rusty_crypto::CryptoError>) -> Result<T, TlsError> {
    value.map_err(|_| bad_certificate())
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

/// Parsed X.509 extensions relevant to path validation.
#[derive(Clone, Debug, Default)]
struct CertificateExtensions {
    basic_constraints: Option<BasicConstraints>,
    key_usage: Option<u16>,
    extended_key_usage: Option<Vec<String>>,
    name_constraints: Option<NameConstraints>,
    san_dns: Vec<String>,
    san_ip: Vec<IpAddr>,
    critical: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct BasicConstraints {
    ca: bool,
    path_len: Option<u32>,
}

#[derive(Clone, Debug, Default)]
struct NameConstraints {
    permitted_dns: Vec<String>,
    excluded_dns: Vec<String>,
    permitted_ip: Vec<(Vec<u8>, Vec<u8>)>,
    excluded_ip: Vec<(Vec<u8>, Vec<u8>)>,
}

fn parse_extensions(certificate: &Certificate) -> Result<CertificateExtensions, TlsError> {
    let mut outer = DerReader::new(&certificate.tbs_certificate);
    let tbs = der(outer.expect(0x30))?;
    der(outer.finish())?;
    let mut reader = DerReader::new(tbs);
    if reader.peek_tag() == Some(0xa0) {
        der(reader.read())?;
    }
    // serialNumber, signature, issuer, validity, subject, subjectPublicKeyInfo
    for _ in 0..6 {
        der(reader.read())?;
    }

    let mut extensions = CertificateExtensions::default();
    let mut seen: Vec<String> = Vec::new();
    while !reader.is_empty() {
        if reader.peek_tag() != Some(0xa3) {
            der(reader.read())?;
            continue;
        }
        let raw = der(reader.expect(0xa3))?;
        let mut outer = DerReader::new(raw);
        let sequence = der(outer.expect(0x30))?;
        der(outer.finish())?;
        let mut extension_reader = DerReader::new(sequence);
        while !extension_reader.is_empty() {
            let extension = der(extension_reader.expect(0x30))?;
            let mut fields = DerReader::new(extension);
            let oid = oid_to_string(der(fields.expect(0x06))?).map_err(|_| bad_certificate())?;
            if seen.iter().any(|existing| existing == &oid) {
                return Err(bad_certificate());
            }
            seen.push(oid.clone());
            let critical = if fields.peek_tag() == Some(0x01) {
                der(fields.expect(0x01))?.iter().any(|byte| *byte != 0)
            } else {
                false
            };
            let value = der(fields.expect(0x04))?;
            der(fields.finish())?;
            if critical {
                extensions.critical.push(oid.clone());
            }
            match oid.as_str() {
                "2.5.29.15" => extensions.key_usage = Some(parse_key_usage(value)?),
                "2.5.29.17" => {
                    parse_general_names(value, &mut extensions.san_dns, &mut extensions.san_ip)?
                }
                "2.5.29.19" => {
                    extensions.basic_constraints = Some(parse_basic_constraints(value)?);
                }
                "2.5.29.30" => {
                    extensions.name_constraints = Some(parse_name_constraints(value)?);
                }
                "2.5.29.37" => {
                    extensions.extended_key_usage = Some(parse_extended_key_usage(value)?);
                }
                _ => {}
            }
        }
    }
    for oid in &extensions.critical {
        if !SUPPORTED_CRITICAL_EXTENSIONS.contains(&oid.as_str()) {
            return Err(unsupported_certificate());
        }
    }
    Ok(extensions)
}

fn parse_basic_constraints(value: &[u8]) -> Result<BasicConstraints, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut fields = DerReader::new(sequence);
    let ca = if fields.peek_tag() == Some(0x01) {
        der(fields.expect(0x01))?.iter().any(|byte| *byte != 0)
    } else {
        false
    };
    let path_len = if fields.peek_tag() == Some(0x02) {
        Some(parse_u32(der(fields.expect(0x02))?)?)
    } else {
        None
    };
    der(fields.finish())?;
    Ok(BasicConstraints { ca, path_len })
}

fn parse_u32(value: &[u8]) -> Result<u32, TlsError> {
    let first = *value.first().ok_or_else(bad_certificate)?;
    if first & 0x80 != 0 {
        return Err(bad_certificate());
    }
    let bytes = if value.len() > 1 && first == 0 {
        &value[1..]
    } else {
        value
    };
    if bytes.len() > 4 {
        return Err(bad_certificate());
    }
    let mut out = 0u32;
    for byte in bytes {
        out = (out << 8) | u32::from(*byte);
    }
    Ok(out)
}

fn parse_key_usage(value: &[u8]) -> Result<u16, TlsError> {
    let mut reader = DerReader::new(value);
    let bits_value = der(reader.expect(0x03))?;
    der(reader.finish())?;
    let (unused, bits) = bits_value.split_first().ok_or_else(bad_certificate)?;
    if *unused > 7 {
        return Err(bad_certificate());
    }
    let mut mask = 0u16;
    for (byte_index, byte) in bits.iter().enumerate() {
        for bit in 0..8 {
            if byte & (0x80 >> bit) != 0 {
                let index = byte_index * 8 + bit;
                if index < 16 {
                    mask |= 1 << index;
                }
            }
        }
    }
    Ok(mask)
}

fn parse_extended_key_usage(value: &[u8]) -> Result<Vec<String>, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut inner = DerReader::new(sequence);
    let mut usages = Vec::new();
    while !inner.is_empty() {
        usages.push(oid_to_string(der(inner.expect(0x06))?).map_err(|_| bad_certificate())?);
    }
    Ok(usages)
}

fn parse_general_names(
    value: &[u8],
    dns: &mut Vec<String>,
    ips: &mut Vec<IpAddr>,
) -> Result<(), TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut names = DerReader::new(sequence);
    while !names.is_empty() {
        let name = der(names.read())?;
        match name.tag {
            0x82 => dns.push(String::from_utf8_lossy(name.value).into_owned()),
            0x87 => match name.value.len() {
                4 => {
                    let mut bytes = [0u8; 4];
                    bytes.copy_from_slice(name.value);
                    ips.push(IpAddr::from(bytes));
                }
                16 => {
                    let mut bytes = [0u8; 16];
                    bytes.copy_from_slice(name.value);
                    ips.push(IpAddr::from(bytes));
                }
                _ => return Err(bad_certificate()),
            },
            _ => {}
        }
    }
    Ok(())
}

fn parse_name_constraints(value: &[u8]) -> Result<NameConstraints, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut fields = DerReader::new(sequence);
    let mut constraints = NameConstraints::default();
    while !fields.is_empty() {
        match fields.peek_tag() {
            Some(0xa0) => {
                let raw = der(fields.expect(0xa0))?;
                parse_general_subtrees(
                    raw,
                    &mut constraints.permitted_dns,
                    &mut constraints.permitted_ip,
                )?;
            }
            Some(0xa1) => {
                let raw = der(fields.expect(0xa1))?;
                parse_general_subtrees(
                    raw,
                    &mut constraints.excluded_dns,
                    &mut constraints.excluded_ip,
                )?;
            }
            _ => return Err(bad_certificate()),
        }
    }
    Ok(constraints)
}

fn parse_general_subtrees(
    value: &[u8],
    dns: &mut Vec<String>,
    ips: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<(), TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut subtrees = DerReader::new(sequence);
    while !subtrees.is_empty() {
        let subtree = der(subtrees.expect(0x30))?;
        let mut fields = DerReader::new(subtree);
        let base = der(fields.read())?;
        match base.tag {
            0x82 => dns.push(String::from_utf8_lossy(base.value).into_owned()),
            0x87 => ips.push(parse_ip_constraint(base.value)?),
            _ => {}
        }
        while !fields.is_empty() {
            der(fields.read())?;
        }
    }
    Ok(())
}

fn parse_ip_constraint(value: &[u8]) -> Result<(Vec<u8>, Vec<u8>), TlsError> {
    match value.len() {
        8 => Ok((value[..4].to_vec(), value[4..].to_vec())),
        32 => Ok((value[..16].to_vec(), value[16..].to_vec())),
        _ => Err(bad_certificate()),
    }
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

fn dns_within_constraint(name: &str, constraint: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let constraint = constraint.trim_end_matches('.').to_ascii_lowercase();
    let constraint = constraint.strip_prefix('.').unwrap_or(&constraint);
    if constraint.is_empty() {
        return true;
    }
    name == constraint || name.ends_with(&format!(".{constraint}"))
}

fn ip_within_constraint(ip: &IpAddr, address: &[u8], mask: &[u8]) -> bool {
    let bytes: Vec<u8> = match ip {
        IpAddr::V4(value) => value.octets().to_vec(),
        IpAddr::V6(value) => value.octets().to_vec(),
    };
    bytes.len() == address.len()
        && bytes
            .iter()
            .zip(address)
            .zip(mask)
            .all(|((value, base), mask)| value & mask == base & mask)
}

fn check_server_name(
    extensions: &CertificateExtensions,
    server_name: &str,
) -> Result<(), TlsError> {
    if let Ok(address) = server_name.parse::<IpAddr>() {
        if extensions.san_ip.contains(&address) {
            Ok(())
        } else {
            Err(bad_certificate())
        }
    } else {
        if extensions.san_dns.is_empty() {
            return Err(bad_certificate());
        }
        if extensions
            .san_dns
            .iter()
            .any(|pattern| dns_name_matches(pattern, server_name))
        {
            Ok(())
        } else {
            Err(bad_certificate())
        }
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

struct ChainCertificate {
    certificate: Certificate,
    extensions: CertificateExtensions,
}

fn check_common(
    certificate: &Certificate,
    extensions: &CertificateExtensions,
) -> Result<(), TlsError> {
    if certificate.subject.is_empty() {
        return Err(bad_certificate());
    }
    if extensions
        .critical
        .iter()
        .any(|oid| !SUPPORTED_CRITICAL_EXTENSIONS.contains(&oid.as_str()))
    {
        return Err(unsupported_certificate());
    }
    Ok(())
}

fn check_leaf(
    certificate: &Certificate,
    extensions: &CertificateExtensions,
    is_anchor: bool,
    server: bool,
) -> Result<(), TlsError> {
    check_common(certificate, extensions)?;
    if let Some(constraints) = &extensions.basic_constraints
        && constraints.ca
        && !is_anchor
    {
        return Err(bad_certificate());
    }
    if let Some(usage) = extensions.key_usage
        && usage & KEY_USAGE_DIGITAL_SIGNATURE == 0
    {
        return Err(bad_certificate());
    }
    if let Some(usages) = &extensions.extended_key_usage {
        let required = if server {
            OID_SERVER_AUTH
        } else {
            OID_CLIENT_AUTH
        };
        if !usages.iter().any(|usage| usage == required)
            && !usages.iter().any(|usage| usage == OID_ANY_EXT_KEY_USAGE)
        {
            return Err(bad_certificate());
        }
    }
    Ok(())
}

fn apply_name_constraints(
    constraints: &[&NameConstraints],
    dns: &[String],
    ips: &[IpAddr],
) -> Result<(), TlsError> {
    for constraint in constraints {
        if !constraint.permitted_dns.is_empty() {
            for name in dns {
                if !constraint
                    .permitted_dns
                    .iter()
                    .any(|subtree| dns_within_constraint(name, subtree))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for name in dns {
            if constraint
                .excluded_dns
                .iter()
                .any(|subtree| dns_within_constraint(name, subtree))
            {
                return Err(bad_certificate());
            }
        }
        if !constraint.permitted_ip.is_empty() {
            for ip in ips {
                if !constraint
                    .permitted_ip
                    .iter()
                    .any(|(address, mask)| ip_within_constraint(ip, address, mask))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for ip in ips {
            if constraint
                .excluded_ip
                .iter()
                .any(|(address, mask)| ip_within_constraint(ip, address, mask))
            {
                return Err(bad_certificate());
            }
        }
    }
    Ok(())
}

fn normalize_serial(serial: &[u8]) -> Vec<u8> {
    let mut value = serial;
    while value.len() > 1 && value[0] == 0 {
        value = &value[1..];
    }
    value.to_vec()
}

/// Parse the revoked serial numbers from a DER certificate revocation list.
///
/// Only the serial numbers are extracted; the CRL signature is not checked.
/// OCSP is not implemented.
pub(crate) fn parse_crl_serials(der_bytes: &[u8]) -> Result<Vec<Vec<u8>>, TlsError> {
    let mut outer = DerReader::new(der_bytes);
    let certificate_list = der(outer.expect(0x30))?;
    der(outer.finish())?;
    let mut reader = DerReader::new(certificate_list);
    let tbs_cert_list = der(reader.expect(0x30))?;
    der(reader.expect(0x30))?;
    der(reader.expect(0x03))?;
    der(reader.finish())?;

    let mut tbs = DerReader::new(tbs_cert_list);
    if tbs.peek_tag() == Some(0x02) {
        der(tbs.read())?;
    }
    der(tbs.expect(0x30))?; // signature
    der(tbs.expect(0x30))?; // issuer
    der(tbs.read())?; // thisUpdate
    if matches!(tbs.peek_tag(), Some(0x17) | Some(0x18)) {
        der(tbs.read())?; // nextUpdate
    }
    let mut serials = Vec::new();
    if tbs.peek_tag() == Some(0x30) {
        let revoked = der(tbs.expect(0x30))?;
        let mut entries = DerReader::new(revoked);
        while !entries.is_empty() {
            let entry = der(entries.expect(0x30))?;
            let mut fields = DerReader::new(entry);
            serials.push(normalize_serial(der(fields.expect(0x02))?));
        }
    }
    Ok(serials)
}

fn check_revocation(path: &[ChainCertificate], crl: &[u8]) -> Result<(), TlsError> {
    let revoked = parse_crl_serials(crl)?;
    for entry in path {
        let serial = normalize_serial(&entry.certificate.serial);
        if revoked.contains(&serial) {
            return Err(TlsError::Alert(44));
        }
    }
    Ok(())
}

fn validate_path(
    path: &[ChainCertificate],
    server: bool,
    server_name: Option<&str>,
    crl: Option<&[u8]>,
) -> Result<(), TlsError> {
    let leaf = path.first().ok_or_else(bad_certificate)?;
    let leaf_is_anchor = path.len() == 1;
    check_leaf(&leaf.certificate, &leaf.extensions, leaf_is_anchor, server)?;
    if let Some(server_name) = server_name {
        check_server_name(&leaf.extensions, server_name)?;
    }

    for (index, entry) in path.iter().enumerate().skip(1) {
        check_common(&entry.certificate, &entry.extensions)?;
        let is_anchor = index + 1 == path.len();
        if !is_anchor
            && !entry
                .extensions
                .basic_constraints
                .is_some_and(|constraints| constraints.ca)
        {
            return Err(bad_certificate());
        }
        if let Some(usage) = entry.extensions.key_usage
            && usage & KEY_USAGE_KEY_CERT_SIGN == 0
        {
            return Err(bad_certificate());
        }
        if let Some(limit) = entry
            .extensions
            .basic_constraints
            .and_then(|constraints| constraints.path_len)
        {
            let intermediates_below = index - 1;
            if intermediates_below > limit as usize {
                return Err(bad_certificate());
            }
        }
    }

    let constraints: Vec<&NameConstraints> = path
        .iter()
        .skip(1)
        .filter_map(|entry| entry.extensions.name_constraints.as_ref())
        .collect();
    apply_name_constraints(
        &constraints,
        &leaf.extensions.san_dns,
        &leaf.extensions.san_ip,
    )?;

    if let Some(crl) = crl {
        check_revocation(path, crl)?;
    }
    Ok(())
}

fn verify_certificate_chain(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
    server_name: Option<&str>,
    crl: Option<&[u8]>,
) -> Result<Certificate, TlsError> {
    let leaf_der = chain.first().ok_or_else(bad_certificate)?;
    let leaf = parse_certificate(leaf_der).map_err(|_| bad_certificate())?;
    check_validity(&leaf, now)?;
    let leaf_extensions = parse_extensions(&leaf)?;

    let anchors = parse_ca_bundle(ca)?;
    let mut intermediates = Vec::new();
    for der_bytes in &chain[1..] {
        let certificate = parse_certificate(der_bytes).map_err(|_| bad_certificate())?;
        let extensions = parse_extensions(&certificate)?;
        check_common(&certificate, &extensions)?;
        intermediates.push(certificate);
    }

    let mut path = vec![ChainCertificate {
        certificate: leaf.clone(),
        extensions: leaf_extensions,
    }];
    let mut current = leaf.clone();
    let mut reached_anchor = is_trust_anchor(&current, &anchors);
    let mut depth = 0;
    while !reached_anchor && depth < MAX_CHAIN_DEPTH {
        let issuer = intermediates
            .iter()
            .find(|candidate| candidate.subject == current.issuer)
            .or_else(|| {
                anchors
                    .iter()
                    .find(|candidate| candidate.subject == current.issuer)
            })
            .ok_or_else(unknown_ca)?;
        verify_certificate_signature(&current, issuer)?;
        check_validity(issuer, now)?;
        reached_anchor = is_trust_anchor(issuer, &anchors);
        let extensions = parse_extensions(issuer)?;
        path.push(ChainCertificate {
            certificate: issuer.clone(),
            extensions,
        });
        current = issuer.clone();
        depth += 1;
    }
    if !reached_anchor {
        return Err(unknown_ca());
    }

    validate_path(&path, server_name.is_some(), server_name, crl)?;
    Ok(leaf)
}

/// Verify a server's certificate chain against a CA bundle, its hostname and
/// a validity time.
#[cfg(test)]
pub(crate) fn verify_server_certificate(
    chain: &[Vec<u8>],
    ca: &[u8],
    server_name: &str,
    now: u64,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, Some(server_name), None)
}

/// Like [`verify_server_certificate`] with an optional DER CRL.
pub(crate) fn verify_server_certificate_with_crl(
    chain: &[Vec<u8>],
    ca: &[u8],
    server_name: &str,
    now: u64,
    crl: Option<&[u8]>,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, Some(server_name), crl)
}

/// Verify a client's certificate chain against a CA bundle and a validity
/// time. No hostname is checked for client certificates.
#[cfg(test)]
pub(crate) fn verify_client_certificate(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, None, None)
}

/// Like [`verify_client_certificate`] with an optional DER CRL.
pub(crate) fn verify_client_certificate_with_crl(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
    crl: Option<&[u8]>,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, None, crl)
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
pub(crate) fn certificate_verify_content(transcript_hash: &[u8], server: bool) -> Vec<u8> {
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
