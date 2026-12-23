//! Certificate chain validation and CertificateVerify signatures.

use std::net::IpAddr;

use rusty_crypto::{
    Certificate, DerReader, KeyAlgorithm, Rdn, RsaHash, RsaPublicKey, der_sequence, der_tlv,
    ecdsa_p256_verify, ed25519_verify, oid_to_string, parse_certificate, parse_certificate_pem,
};

use crate::error::TlsError;
use crate::handshake::{
    ECDSA_P256_SHA256, ED25519_SIGNATURE, RSA_PKCS1_SHA256, RSA_PSS_RSAE_SHA256,
};

/// OIDs of critical extensions this implementation understands well enough
/// to accept.
const SUPPORTED_CRITICAL_EXTENSIONS: &[&str] = &[
    "2.5.29.14", // subjectKeyIdentifier
    "2.5.29.15", // keyUsage
    "2.5.29.17", // subjectAltName
    "2.5.29.19", // basicConstraints
    "2.5.29.30", // nameConstraints
    "2.5.29.32", // certificatePolicies
    "2.5.29.33", // policyMappings
    "2.5.29.35", // authorityKeyIdentifier
    "2.5.29.36", // policyConstraints
    "2.5.29.37", // extKeyUsage
    "2.5.29.54", // inhibitAnyPolicy
];

const OID_SERVER_AUTH: &str = "1.3.6.1.5.5.7.3.1";
const OID_CLIENT_AUTH: &str = "1.3.6.1.5.5.7.3.2";
const OID_ANY_EXT_KEY_USAGE: &str = "2.5.29.37.0";
const OID_ANY_POLICY: &str = "2.5.29.32.0";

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
    subject_key_identifier: Option<Vec<u8>>,
    authority_key_identifier: Option<AuthorityKeyIdentifier>,
    certificate_policies: Option<Vec<String>>,
    policy_constraints: Option<PolicyConstraints>,
    inhibit_any_policy: Option<u32>,
    policy_mappings: Option<Vec<(String, String)>>,
    san_dns: Vec<String>,
    san_ip: Vec<IpAddr>,
    san_email: Vec<String>,
    san_uri: Vec<String>,
    san_directory: Vec<Vec<u8>>,
    has_san: bool,
    san_critical: bool,
    critical: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct BasicConstraints {
    ca: bool,
    path_len: Option<u32>,
}

#[derive(Clone, Debug, Default)]
struct AuthorityKeyIdentifier {
    key_identifier: Option<Vec<u8>>,
    authority_cert_serial: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PolicyConstraints {
    require_explicit_policy: Option<u32>,
    inhibit_policy_mapping: Option<u32>,
}

#[derive(Clone, Debug, Default)]
struct NameConstraints {
    permitted_dns: Vec<String>,
    excluded_dns: Vec<String>,
    permitted_ip: Vec<(Vec<u8>, Vec<u8>)>,
    excluded_ip: Vec<(Vec<u8>, Vec<u8>)>,
    permitted_email: Vec<String>,
    excluded_email: Vec<String>,
    permitted_uri: Vec<String>,
    excluded_uri: Vec<String>,
    permitted_directory: Vec<Vec<Rdn>>,
    excluded_directory: Vec<Vec<Rdn>>,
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
                "2.5.29.14" => {
                    extensions.subject_key_identifier = Some(parse_subject_key_identifier(value)?);
                }
                "2.5.29.15" => extensions.key_usage = Some(parse_key_usage(value)?),
                "2.5.29.17" => {
                    extensions.has_san = true;
                    extensions.san_critical = critical;
                    parse_general_names(
                        value,
                        &mut extensions.san_dns,
                        &mut extensions.san_ip,
                        &mut extensions.san_email,
                        &mut extensions.san_uri,
                        &mut extensions.san_directory,
                    )?;
                }
                "2.5.29.19" => {
                    extensions.basic_constraints = Some(parse_basic_constraints(value)?);
                }
                "2.5.29.30" => {
                    extensions.name_constraints = Some(parse_name_constraints(value)?);
                }
                "2.5.29.32" => {
                    extensions.certificate_policies = Some(parse_certificate_policies(value)?);
                }
                "2.5.29.33" => {
                    extensions.policy_mappings = Some(parse_policy_mappings(value)?);
                }
                "2.5.29.35" => {
                    extensions.authority_key_identifier =
                        Some(parse_authority_key_identifier(value)?);
                }
                "2.5.29.36" => {
                    extensions.policy_constraints = Some(parse_policy_constraints(value)?);
                }
                "2.5.29.37" => {
                    extensions.extended_key_usage = Some(parse_extended_key_usage(value)?);
                }
                "2.5.29.54" => {
                    extensions.inhibit_any_policy = Some(parse_integer_extension(value)?);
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

fn parse_certificate_time(tag: u8, bytes: &[u8]) -> Result<u64, TlsError> {
    match tag {
        0x17 => {
            if !bytes.ends_with(b"Z") {
                return Err(bad_certificate());
            }
            let year2 = two_digits(bytes, 0)?;
            let month = two_digits(bytes, 2)?;
            let day = two_digits(bytes, 4)?;
            let hour = two_digits(bytes, 6)?;
            let minute = two_digits(bytes, 8)?;
            let (second, expected) = if bytes.len() == 13 {
                (two_digits(bytes, 10)?, 13)
            } else {
                (0, 11)
            };
            if bytes.len() != expected {
                return Err(bad_certificate());
            }
            let year = if year2 < 50 {
                2000 + year2
            } else {
                1900 + year2
            };
            unix_seconds(year, month, day, hour, minute, second)
        }
        0x18 => {
            if !bytes.ends_with(b"Z") || bytes.len() != 15 {
                return Err(bad_certificate());
            }
            let year = four_digits(bytes, 0)?;
            let month = two_digits(bytes, 4)?;
            let day = two_digits(bytes, 6)?;
            let hour = two_digits(bytes, 8)?;
            let minute = two_digits(bytes, 10)?;
            let second = two_digits(bytes, 12)?;
            unix_seconds(year, month, day, hour, minute, second)
        }
        _ => Err(bad_certificate()),
    }
}

fn two_digits(bytes: &[u8], position: usize) -> Result<u32, TlsError> {
    let pair = bytes
        .get(position..position + 2)
        .ok_or_else(bad_certificate)?;
    if !pair.iter().all(u8::is_ascii_digit) {
        return Err(bad_certificate());
    }
    Ok(u32::from(pair[0] - b'0') * 10 + u32::from(pair[1] - b'0'))
}

fn four_digits(bytes: &[u8], position: usize) -> Result<u32, TlsError> {
    Ok(two_digits(bytes, position)? * 100 + two_digits(bytes, position + 2)?)
}

fn unix_seconds(
    year: u32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Result<u64, TlsError> {
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err(bad_certificate());
    }
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    if days < 0 {
        return Err(bad_certificate());
    }
    Ok(days as u64 * 86_400 + u64::from(hour) * 3_600 + u64::from(minute) * 60 + u64::from(second))
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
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

fn parse_subject_key_identifier(value: &[u8]) -> Result<Vec<u8>, TlsError> {
    let mut reader = DerReader::new(value);
    match reader.expect(0x04) {
        Ok(key) => {
            der(reader.finish())?;
            Ok(key.to_vec())
        }
        Err(_) => Ok(value.to_vec()),
    }
}

fn parse_authority_key_identifier(value: &[u8]) -> Result<AuthorityKeyIdentifier, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut fields = DerReader::new(sequence);
    let mut identifier = AuthorityKeyIdentifier::default();
    while !fields.is_empty() {
        match fields.peek_tag() {
            Some(0x80) => identifier.key_identifier = Some(der(fields.expect(0x80))?.to_vec()),
            Some(0x82) => {
                identifier.authority_cert_serial =
                    Some(normalize_serial(der(fields.expect(0x82))?));
            }
            _ => {
                der(fields.read())?;
            }
        }
    }
    Ok(identifier)
}

fn parse_certificate_policies(value: &[u8]) -> Result<Vec<String>, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut inner = DerReader::new(sequence);
    let mut policies = Vec::new();
    while !inner.is_empty() {
        let information = der(inner.expect(0x30))?;
        let mut fields = DerReader::new(information);
        policies.push(oid_to_string(der(fields.expect(0x06))?).map_err(|_| bad_certificate())?);
        while !fields.is_empty() {
            der(fields.read())?;
        }
    }
    Ok(policies)
}

fn parse_policy_mappings(value: &[u8]) -> Result<Vec<(String, String)>, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut inner = DerReader::new(sequence);
    let mut mappings = Vec::new();
    while !inner.is_empty() {
        let mapping = der(inner.expect(0x30))?;
        let mut fields = DerReader::new(mapping);
        let issuer = oid_to_string(der(fields.expect(0x06))?).map_err(|_| bad_certificate())?;
        let subject = oid_to_string(der(fields.expect(0x06))?).map_err(|_| bad_certificate())?;
        der(fields.finish())?;
        mappings.push((issuer, subject));
    }
    Ok(mappings)
}

fn parse_policy_constraints(value: &[u8]) -> Result<PolicyConstraints, TlsError> {
    let mut reader = DerReader::new(value);
    let sequence = der(reader.expect(0x30))?;
    der(reader.finish())?;
    let mut fields = DerReader::new(sequence);
    let mut constraints = PolicyConstraints::default();
    while !fields.is_empty() {
        match fields.peek_tag() {
            Some(0x80) => {
                constraints.require_explicit_policy = Some(parse_u32(der(fields.expect(0x80))?)?);
            }
            Some(0x81) => {
                constraints.inhibit_policy_mapping = Some(parse_u32(der(fields.expect(0x81))?)?);
            }
            _ => return Err(bad_certificate()),
        }
    }
    Ok(constraints)
}

fn parse_integer_extension(value: &[u8]) -> Result<u32, TlsError> {
    let mut reader = DerReader::new(value);
    let integer = der(reader.expect(0x02))?;
    der(reader.finish())?;
    parse_u32(integer)
}

fn parse_general_names(
    value: &[u8],
    dns: &mut Vec<String>,
    ips: &mut Vec<IpAddr>,
    emails: &mut Vec<String>,
    uris: &mut Vec<String>,
    directories: &mut Vec<Vec<u8>>,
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
            0x81 => emails.push(String::from_utf8_lossy(name.value).into_owned()),
            0x86 => uris.push(String::from_utf8_lossy(name.value).into_owned()),
            0xa4 => directories.push(name.value.to_vec()),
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
                parse_general_subtrees(raw, &mut constraints, true)?;
            }
            Some(0xa1) => {
                let raw = der(fields.expect(0xa1))?;
                parse_general_subtrees(raw, &mut constraints, false)?;
            }
            _ => return Err(bad_certificate()),
        }
    }
    Ok(constraints)
}

fn parse_general_subtrees(
    value: &[u8],
    constraints: &mut NameConstraints,
    permitted: bool,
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
            0x82 => {
                let name = String::from_utf8_lossy(base.value).into_owned();
                if permitted {
                    constraints.permitted_dns.push(name);
                } else {
                    constraints.excluded_dns.push(name);
                }
            }
            0x87 => {
                let entry = parse_ip_constraint(base.value)?;
                if permitted {
                    constraints.permitted_ip.push(entry);
                } else {
                    constraints.excluded_ip.push(entry);
                }
            }
            0x81 => {
                let name = String::from_utf8_lossy(base.value).into_owned();
                if permitted {
                    constraints.permitted_email.push(name);
                } else {
                    constraints.excluded_email.push(name);
                }
            }
            0x86 => {
                let name = String::from_utf8_lossy(base.value).into_owned();
                if permitted {
                    constraints.permitted_uri.push(name);
                } else {
                    constraints.excluded_uri.push(name);
                }
            }
            0xa4 => {
                let name = parse_distinguished_name(base.value)?;
                if permitted {
                    constraints.permitted_directory.push(name);
                } else {
                    constraints.excluded_directory.push(name);
                }
            }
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

fn verify_signed_data(
    issuer: &Certificate,
    signature_algorithm: &str,
    tbs: &[u8],
    signature: &[u8],
) -> Result<(), TlsError> {
    match (&issuer.key_algorithm, signature_algorithm) {
        (KeyAlgorithm::Ed25519, "1.3.101.112") => {
            ed25519_verify(&issuer.public_key, tbs, signature).map_err(|_| bad_certificate())
        }
        (KeyAlgorithm::EcdsaP256, "1.2.840.10045.4.3.2") => {
            let (r, s) = parse_ecdsa_signature(signature).map_err(|_| bad_certificate())?;
            ecdsa_p256_verify(&issuer.public_key, tbs, &r, &s).map_err(|_| bad_certificate())
        }
        (KeyAlgorithm::Rsa, oid) => {
            let hash = match oid {
                "1.2.840.113549.1.1.11" => RsaHash::Sha256,
                "1.2.840.113549.1.1.12" => RsaHash::Sha384,
                "1.2.840.113549.1.1.13" => RsaHash::Sha512,
                _ => return Err(unsupported_certificate()),
            };
            RsaPublicKey::from_der(&issuer.public_key)
                .and_then(|key| key.verify_pkcs1(hash, tbs, signature))
                .map_err(|_| bad_certificate())
        }
        _ => Err(unsupported_certificate()),
    }
}

fn verify_certificate_signature(
    certificate: &Certificate,
    issuer: &Certificate,
) -> Result<(), TlsError> {
    verify_signed_data(
        issuer,
        &certificate.signature_algorithm,
        &certificate.tbs_certificate,
        &certificate.signature,
    )
}

struct ChainCertificate {
    certificate: Certificate,
    extensions: CertificateExtensions,
}

fn check_common(
    certificate: &Certificate,
    extensions: &CertificateExtensions,
) -> Result<(), TlsError> {
    if certificate.subject.is_empty() && !(extensions.has_san && extensions.san_critical) {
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

fn directory_within_constraint(name: &[Rdn], constraint: &[Rdn]) -> bool {
    name.len() >= constraint.len() && name[..constraint.len()] == constraint[..]
}

fn email_within_constraint(email: &str, constraint: &str) -> bool {
    let email = email.to_ascii_lowercase();
    let constraint = constraint.to_ascii_lowercase();
    if constraint.contains('@') {
        return email == constraint;
    }
    match email.rsplit_once('@') {
        Some((_, domain)) => dns_within_constraint(domain, &constraint),
        None => false,
    }
}

fn uri_host(uri: &str) -> Option<&str> {
    let rest = uri.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        Some(&rest[..end])
    } else {
        host_port.split(':').next()
    }
}

fn apply_name_constraints(
    constraints: &[&NameConstraints],
    certificate: &Certificate,
    extensions: &CertificateExtensions,
) -> Result<(), TlsError> {
    for constraint in constraints {
        if !constraint.permitted_dns.is_empty() {
            for name in &extensions.san_dns {
                if !constraint
                    .permitted_dns
                    .iter()
                    .any(|subtree| dns_within_constraint(name, subtree))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for name in &extensions.san_dns {
            if constraint
                .excluded_dns
                .iter()
                .any(|subtree| dns_within_constraint(name, subtree))
            {
                return Err(bad_certificate());
            }
        }

        if !constraint.permitted_ip.is_empty() {
            for ip in &extensions.san_ip {
                if !constraint
                    .permitted_ip
                    .iter()
                    .any(|(address, mask)| ip_within_constraint(ip, address, mask))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for ip in &extensions.san_ip {
            if constraint
                .excluded_ip
                .iter()
                .any(|(address, mask)| ip_within_constraint(ip, address, mask))
            {
                return Err(bad_certificate());
            }
        }

        if !constraint.permitted_email.is_empty() {
            for email in &extensions.san_email {
                if !constraint
                    .permitted_email
                    .iter()
                    .any(|subtree| email_within_constraint(email, subtree))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for email in &extensions.san_email {
            if constraint
                .excluded_email
                .iter()
                .any(|subtree| email_within_constraint(email, subtree))
            {
                return Err(bad_certificate());
            }
        }

        if !constraint.permitted_uri.is_empty() {
            for uri in &extensions.san_uri {
                let host = uri_host(uri).ok_or_else(bad_certificate)?;
                if !constraint
                    .permitted_uri
                    .iter()
                    .any(|subtree| dns_within_constraint(host, subtree))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for uri in &extensions.san_uri {
            if let Some(host) = uri_host(uri)
                && constraint
                    .excluded_uri
                    .iter()
                    .any(|subtree| dns_within_constraint(host, subtree))
            {
                return Err(bad_certificate());
            }
        }

        let mut directory_names = vec![certificate.subject.clone()];
        for raw in &extensions.san_directory {
            directory_names.push(parse_distinguished_name(raw)?);
        }
        if !constraint.permitted_directory.is_empty() {
            for name in &directory_names {
                if !constraint
                    .permitted_directory
                    .iter()
                    .any(|subtree| directory_within_constraint(name, subtree))
                {
                    return Err(bad_certificate());
                }
            }
        }
        for name in &directory_names {
            if constraint
                .excluded_directory
                .iter()
                .any(|subtree| directory_within_constraint(name, subtree))
            {
                return Err(bad_certificate());
            }
        }
    }
    Ok(())
}

fn process_policies(path: &[ChainCertificate]) -> Result<Vec<String>, TlsError> {
    if path.is_empty() {
        return Err(bad_certificate());
    }
    let anchor = path.last().ok_or_else(bad_certificate)?;
    let mut valid: Vec<String> = match &anchor.extensions.certificate_policies {
        Some(policies) if !policies.is_empty() => policies.clone(),
        _ => vec![OID_ANY_POLICY.to_string()],
    };
    let mut explicit_policy = anchor
        .extensions
        .policy_constraints
        .and_then(|constraints| constraints.require_explicit_policy);
    let mut inhibit_any = anchor.extensions.inhibit_any_policy;
    let mut inhibit_mapping = anchor
        .extensions
        .policy_constraints
        .and_then(|constraints| constraints.inhibit_policy_mapping);

    for entry in path.iter().rev().skip(1) {
        if let Some(mappings) = &entry.extensions.policy_mappings
            && inhibit_mapping != Some(0)
        {
            valid = valid
                .iter()
                .map(|policy| {
                    mappings
                        .iter()
                        .find(|(issuer, _)| issuer == policy)
                        .map_or_else(|| policy.clone(), |(_, subject)| subject.clone())
                })
                .collect();
        }

        if let Some(policies) = &entry.extensions.certificate_policies {
            let any_policy_allowed =
                policies.iter().any(|policy| policy == OID_ANY_POLICY) && inhibit_any != Some(0);
            if !any_policy_allowed {
                if valid.iter().any(|policy| policy == OID_ANY_POLICY) {
                    valid = policies.clone();
                } else {
                    valid.retain(|policy| policies.contains(policy));
                }
            }
        }

        if let Some(value) = entry.extensions.inhibit_any_policy {
            inhibit_any = Some(value);
        }
        if let Some(value) = entry
            .extensions
            .policy_constraints
            .and_then(|constraints| constraints.inhibit_policy_mapping)
        {
            inhibit_mapping = Some(value);
        }
        if let Some(value) = entry
            .extensions
            .policy_constraints
            .and_then(|constraints| constraints.require_explicit_policy)
        {
            explicit_policy = Some(value);
        }

        if explicit_policy == Some(0) && valid.is_empty() {
            return Err(bad_certificate());
        }
        if let Some(counter) = inhibit_any.as_mut()
            && *counter > 0
        {
            *counter -= 1;
        }
        if let Some(counter) = inhibit_mapping.as_mut()
            && *counter > 0
        {
            *counter -= 1;
        }
        if let Some(counter) = explicit_policy.as_mut()
            && *counter > 0
        {
            *counter -= 1;
        }
    }

    if explicit_policy == Some(0)
        && (valid.is_empty() || valid.iter().all(|policy| policy == OID_ANY_POLICY))
    {
        return Err(bad_certificate());
    }
    valid.sort();
    valid.dedup();
    Ok(valid)
}

fn normalize_serial(serial: &[u8]) -> Vec<u8> {
    let mut value = serial;
    while value.len() > 1 && value[0] == 0 {
        value = &value[1..];
    }
    value.to_vec()
}

/// One parsed certificate revocation list.
#[derive(Clone, Debug)]
struct ParsedCrl {
    tbs: Vec<u8>,
    issuer: Vec<Rdn>,
    this_update: u64,
    next_update: Option<u64>,
    revoked: Vec<Vec<u8>>,
    crl_number: Option<u32>,
    delta_indicator: Option<u32>,
    signature_algorithm: String,
    signature: Vec<u8>,
}

fn parse_crls(bytes: &[u8]) -> Result<Vec<ParsedCrl>, TlsError> {
    let mut outer = DerReader::new(bytes);
    let mut crls = Vec::new();
    while !outer.is_empty() {
        let value = der(outer.read())?;
        if value.tag != 0x30 {
            return Err(bad_certificate());
        }
        crls.push(parse_crl(value.value)?);
    }
    Ok(crls)
}

fn parse_crl(contents: &[u8]) -> Result<ParsedCrl, TlsError> {
    let mut reader = DerReader::new(contents);
    let tbs_start = reader.position();
    let tbs = der(reader.expect(0x30))?;
    let tbs_end = reader.position();
    let tbs_raw = contents[tbs_start..tbs_end].to_vec();

    let algorithm = der(reader.expect(0x30))?;
    let mut algorithm_reader = DerReader::new(algorithm);
    let signature_algorithm =
        oid_to_string(der(algorithm_reader.expect(0x06))?).map_err(|_| bad_certificate())?;
    while !algorithm_reader.is_empty() {
        der(algorithm_reader.read())?;
    }
    let signature_bits = der(reader.expect(0x03))?;
    der(reader.finish())?;
    let signature = match signature_bits.split_first() {
        Some((0, rest)) => rest.to_vec(),
        _ => return Err(bad_certificate()),
    };

    let mut fields = DerReader::new(tbs);
    if fields.peek_tag() == Some(0x02) {
        der(fields.read())?;
    }
    der(fields.expect(0x30))?; // signature algorithm
    let issuer_start = fields.position();
    der(fields.expect(0x30))?; // issuer
    let issuer_end = fields.position();
    let issuer = parse_distinguished_name(&tbs[issuer_start..issuer_end])?;
    let this_value = der(fields.read())?;
    let this_update = parse_certificate_time(this_value.tag, this_value.value)?;
    let next_update = if matches!(fields.peek_tag(), Some(0x17) | Some(0x18)) {
        let value = der(fields.read())?;
        Some(parse_certificate_time(value.tag, value.value)?)
    } else {
        None
    };

    let mut revoked = Vec::new();
    if fields.peek_tag() == Some(0x30) {
        let entries = der(fields.expect(0x30))?;
        let mut entry_reader = DerReader::new(entries);
        while !entry_reader.is_empty() {
            let entry = der(entry_reader.expect(0x30))?;
            let mut entry_fields = DerReader::new(entry);
            revoked.push(normalize_serial(der(entry_fields.expect(0x02))?));
        }
    }

    let mut crl_number = None;
    let mut delta_indicator = None;
    if fields.peek_tag() == Some(0xa0) {
        let raw = der(fields.expect(0xa0))?;
        let mut outer = DerReader::new(raw);
        let sequence = der(outer.expect(0x30))?;
        der(outer.finish())?;
        let mut extension_reader = DerReader::new(sequence);
        while !extension_reader.is_empty() {
            let extension = der(extension_reader.expect(0x30))?;
            let mut extension_fields = DerReader::new(extension);
            let oid = oid_to_string(der(extension_fields.expect(0x06))?)
                .map_err(|_| bad_certificate())?;
            if extension_fields.peek_tag() == Some(0x01) {
                der(extension_fields.expect(0x01))?;
            }
            let value = der(extension_fields.expect(0x04))?;
            der(extension_fields.finish())?;
            match oid.as_str() {
                "2.5.29.20" => crl_number = Some(parse_integer_extension(value)?),
                "2.5.29.27" => delta_indicator = Some(parse_integer_extension(value)?),
                _ => {}
            }
        }
    }
    der(fields.finish())?;

    Ok(ParsedCrl {
        tbs: tbs_raw,
        issuer,
        this_update,
        next_update,
        revoked,
        crl_number,
        delta_indicator,
        signature_algorithm,
        signature,
    })
}

fn check_one_crl(crl: &ParsedCrl, path: &[ChainCertificate], now: u64) -> Result<(), TlsError> {
    let issuer = path
        .iter()
        .find(|entry| entry.certificate.subject == crl.issuer)
        .ok_or_else(bad_certificate)?;
    verify_signed_data(
        &issuer.certificate,
        &crl.signature_algorithm,
        &crl.tbs,
        &crl.signature,
    )?;
    if now < crl.this_update {
        return Err(bad_certificate());
    }
    match crl.next_update {
        Some(next) if now <= next => {}
        _ => return Err(bad_certificate()),
    }
    Ok(())
}

fn check_revocation(path: &[ChainCertificate], crl_bytes: &[u8], now: u64) -> Result<(), TlsError> {
    let crls = parse_crls(crl_bytes)?;
    if crls.is_empty() {
        return Ok(());
    }
    let base = crls
        .iter()
        .find(|crl| crl.delta_indicator.is_none())
        .ok_or_else(bad_certificate)?;
    check_one_crl(base, path, now)?;
    let mut revoked = base.revoked.clone();

    for delta in crls.iter().filter(|crl| crl.delta_indicator.is_some()) {
        let matches_base = base.crl_number.is_some() && delta.delta_indicator == base.crl_number;
        if !matches_base || delta.issuer != base.issuer {
            return Err(bad_certificate());
        }
        check_one_crl(delta, path, now)?;
        revoked.extend(delta.revoked.iter().cloned());
    }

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
    now: u64,
) -> Result<Vec<String>, TlsError> {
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

    for (index, entry) in path.iter().enumerate() {
        let constraints: Vec<&NameConstraints> = path
            .iter()
            .skip(index + 1)
            .filter_map(|issuer| issuer.extensions.name_constraints.as_ref())
            .collect();
        if !constraints.is_empty() {
            apply_name_constraints(&constraints, &entry.certificate, &entry.extensions)?;
        }
    }

    if let Some(crl) = crl {
        check_revocation(path, crl, now)?;
    }
    process_policies(path)
}

/// The result of a successful path validation.
pub(crate) struct PathValidation {
    pub(crate) leaf: Certificate,
    pub(crate) policies: Vec<String>,
}

fn verify_certificate_chain(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
    server_name: Option<&str>,
    crl: Option<&[u8]>,
) -> Result<PathValidation, TlsError> {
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
        let candidates: Vec<&Certificate> = intermediates
            .iter()
            .chain(anchors.iter())
            .filter(|candidate| candidate.subject == current.issuer)
            .filter(|candidate| {
                path.iter()
                    .all(|entry| entry.certificate.public_key != candidate.public_key)
            })
            .collect();
        let mut issuer = None;
        let mut signature_failure = false;
        for candidate in candidates {
            let candidate_extensions = parse_extensions(candidate)?;
            if !authority_matches(
                &path[path.len() - 1].extensions,
                &candidate_extensions,
                candidate,
            ) {
                continue;
            }
            match verify_certificate_signature(&current, candidate) {
                Ok(()) => {
                    issuer = Some(candidate.clone());
                    break;
                }
                Err(_) => signature_failure = true,
            }
        }
        let issuer = issuer.ok_or_else(|| {
            if signature_failure {
                bad_certificate()
            } else {
                unknown_ca()
            }
        })?;
        check_validity(&issuer, now)?;
        reached_anchor = is_trust_anchor(&issuer, &anchors);
        let extensions = parse_extensions(&issuer)?;
        path.push(ChainCertificate {
            certificate: issuer.clone(),
            extensions,
        });
        current = issuer;
        depth += 1;
    }
    if !reached_anchor {
        return Err(unknown_ca());
    }

    let policies = validate_path(&path, server_name.is_some(), server_name, crl, now)?;
    Ok(PathValidation { leaf, policies })
}

fn authority_matches(
    child: &CertificateExtensions,
    issuer: &CertificateExtensions,
    issuer_certificate: &Certificate,
) -> bool {
    let Some(authority) = &child.authority_key_identifier else {
        return true;
    };
    if let Some(identifier) = &authority.key_identifier
        && let Some(subject) = &issuer.subject_key_identifier
        && identifier != subject
    {
        return false;
    }
    if let Some(serial) = &authority.authority_cert_serial
        && *serial != normalize_serial(&issuer_certificate.serial)
    {
        return false;
    }
    true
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
        .map(|validated| validated.leaf)
}

/// Like [`verify_server_certificate`] with an optional DER CRL.
#[cfg(test)]
pub(crate) fn verify_server_certificate_with_crl(
    chain: &[Vec<u8>],
    ca: &[u8],
    server_name: &str,
    now: u64,
    crl: Option<&[u8]>,
) -> Result<Certificate, TlsError> {
    verify_server_certificate_full(chain, ca, Some(server_name), now, crl)
        .map(|validated| validated.leaf)
}

/// Verify a server chain and return both the leaf and its valid policy set.
///
/// `server_name` is `None` when only the chain should be validated
/// (`sslmode=verify-ca`).
pub(crate) fn verify_server_certificate_full(
    chain: &[Vec<u8>],
    ca: &[u8],
    server_name: Option<&str>,
    now: u64,
    crl: Option<&[u8]>,
) -> Result<PathValidation, TlsError> {
    verify_certificate_chain(chain, ca, now, server_name, crl)
}

/// Verify a server chain and return its valid policy set.
#[cfg(test)]
pub(crate) fn verify_server_certificate_policies(
    chain: &[Vec<u8>],
    ca: &[u8],
    server_name: &str,
    now: u64,
    crl: Option<&[u8]>,
) -> Result<Vec<String>, TlsError> {
    verify_certificate_chain(chain, ca, now, Some(server_name), crl)
        .map(|validated| validated.policies)
}

/// Verify a client's certificate chain against a CA bundle and a validity
/// time. No hostname is checked for client certificates.
#[cfg(test)]
pub(crate) fn verify_client_certificate(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
) -> Result<Certificate, TlsError> {
    verify_certificate_chain(chain, ca, now, None, None).map(|validated| validated.leaf)
}

/// Verify a client chain and return both the leaf and its valid policy set.
pub(crate) fn verify_client_certificate_full(
    chain: &[Vec<u8>],
    ca: &[u8],
    now: u64,
    crl: Option<&[u8]>,
) -> Result<PathValidation, TlsError> {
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
        (RSA_PSS_RSAE_SHA256, KeyAlgorithm::Rsa) => RsaPublicKey::from_der(&certificate.public_key)
            .and_then(|key| key.verify_pss(RsaHash::Sha256, content, signature))
            .map_err(|_| TlsError::Alert(51)),
        (RSA_PKCS1_SHA256, KeyAlgorithm::Rsa) => RsaPublicKey::from_der(&certificate.public_key)
            .and_then(|key| key.verify_pkcs1(RsaHash::Sha256, content, signature))
            .map_err(|_| TlsError::Alert(51)),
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

/// Parse a DER-encoded distinguished name into its attributes.
fn parse_distinguished_name(der: &[u8]) -> Result<Vec<Rdn>, TlsError> {
    let mut outer = DerReader::new(der);
    let sequence = outer.expect(0x30).map_err(|_| bad_certificate())?;
    outer.finish().map_err(|_| bad_certificate())?;
    let mut reader = DerReader::new(sequence);
    let mut rdns = Vec::new();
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
            let text = if value.tag == 0x1e {
                if value.value.len() % 2 != 0 {
                    return Err(bad_certificate());
                }
                let units: Vec<u16> = value
                    .value
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                String::from_utf16(&units).map_err(|_| bad_certificate())?
            } else {
                String::from_utf8_lossy(value.value).into_owned()
            };
            rdns.push(Rdn { oid, value: text });
        }
    }
    Ok(rdns)
}

/// Extract the common names from a DER-encoded distinguished name.
pub(crate) fn distinguished_name_common_names(der: &[u8]) -> Result<Vec<String>, TlsError> {
    Ok(parse_distinguished_name(der)?
        .into_iter()
        .filter(|rdn| rdn.oid == "2.5.4.3")
        .map(|rdn| rdn.value)
        .collect())
}

#[cfg(test)]
#[path = "certificate_tests.rs"]
mod tests;
