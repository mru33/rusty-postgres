//! X.509 v3 certificate parsing, PEM decoding and self-signature checks.
//!
//! Parsing is variable-time over public certificate data. Every malformed
//! input produces a [`CryptoError`]; nothing panics.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::der::{DerReader, DerValue};
use crate::{CryptoError, RsaHash, RsaPublicKey, base64_decode, ecdsa_p256_verify, ed25519_verify};

/// Public key algorithm identified from the SubjectPublicKeyInfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAlgorithm {
    /// Ed25519 (`1.3.101.112`).
    Ed25519,
    /// ECDSA with the NIST P-256 curve (`id-ecPublicKey` + `prime256v1`).
    EcdsaP256,
    /// RSA (`rsaEncryption`); the key bits are a PKCS#1 `RSAPublicKey`.
    Rsa,
    /// Any other algorithm, identified by its dotted OID.
    Other(String),
}

/// One attribute of a distinguished name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rdn {
    /// Dotted-decimal attribute OID, for example `2.5.4.3` for CN.
    pub oid: String,
    /// Decoded string value.
    pub value: String,
}

/// A parsed X.509 certificate.
#[derive(Debug, Clone)]
pub struct Certificate {
    /// Certificate version as used by X.509 (`1`, `2` or `3`).
    pub version: u8,
    /// Raw serial number integer bytes (may start with a sign padding zero).
    pub serial: Vec<u8>,
    /// Dotted OID of the signature algorithm on the certificate.
    pub signature_algorithm: String,
    /// Issuer distinguished name attributes.
    pub issuer: Vec<Rdn>,
    /// Subject distinguished name attributes.
    pub subject: Vec<Rdn>,
    /// Validity start, as Unix seconds (dates before 1970 are rejected).
    pub not_before: u64,
    /// Validity end, as Unix seconds (dates before 1970 are rejected).
    pub not_after: u64,
    /// DNS names from the subjectAltName extension.
    pub san_dns: Vec<String>,
    /// IP addresses from the subjectAltName extension.
    pub san_ip: Vec<IpAddr>,
    /// Algorithm of the subject public key.
    pub key_algorithm: KeyAlgorithm,
    /// Raw subject public key bits (32 bytes for Ed25519, 65 for P-256).
    pub public_key: Vec<u8>,
    /// Raw signature value bits.
    pub signature: Vec<u8>,
    /// The raw DER encoding of the TBSCertificate, including tag and length.
    pub tbs_certificate: Vec<u8>,
}

impl Certificate {
    /// Common name of the subject, if present.
    pub fn subject_common_name(&self) -> Option<&str> {
        rdn_value(&self.subject, "2.5.4.3")
    }

    /// Common name of the issuer, if present.
    pub fn issuer_common_name(&self) -> Option<&str> {
        rdn_value(&self.issuer, "2.5.4.3")
    }

    /// True when `unix_time` lies within the validity period (inclusive).
    pub fn is_valid_at(&self, unix_time: u64) -> bool {
        self.not_before <= unix_time && unix_time <= self.not_after
    }

    /// Verify the certificate's signature with its own subject public key.
    ///
    /// Supports Ed25519 and ECDSA P-256 with SHA-256.
    pub fn verify_self_signature(&self) -> Result<(), CryptoError> {
        match (&self.key_algorithm, self.signature_algorithm.as_str()) {
            (KeyAlgorithm::Ed25519, "1.3.101.112") => {
                ed25519_verify(&self.public_key, &self.tbs_certificate, &self.signature)
            }
            (KeyAlgorithm::EcdsaP256, "1.2.840.10045.4.3.2") => {
                let (r, s) = ecdsa_signature_scalars(&self.signature)?;
                ecdsa_p256_verify(&self.public_key, &self.tbs_certificate, &r, &s)
            }
            (KeyAlgorithm::Rsa, oid) => {
                let hash = match oid {
                    "1.2.840.113549.1.1.11" => RsaHash::Sha256,
                    "1.2.840.113549.1.1.12" => RsaHash::Sha384,
                    "1.2.840.113549.1.1.13" => RsaHash::Sha512,
                    _ => {
                        return Err(invalid(
                            "unsupported certificate key or signature algorithm",
                        ));
                    }
                };
                RsaPublicKey::from_der(&self.public_key)?.verify_pkcs1(
                    hash,
                    &self.tbs_certificate,
                    &self.signature,
                )
            }
            _ => Err(invalid(
                "unsupported certificate key or signature algorithm",
            )),
        }
    }
}

/// Return the first value for `oid` in a distinguished name.
pub fn rdn_value<'a>(rdns: &'a [Rdn], oid: &str) -> Option<&'a str> {
    rdns.iter()
        .find(|rdn| rdn.oid == oid)
        .map(|rdn| rdn.value.as_str())
}

/// Parse a DER-encoded X.509 certificate.
pub fn parse_certificate(der: &[u8]) -> Result<Certificate, CryptoError> {
    let mut outer = DerReader::new(der);
    let certificate = outer.expect(0x30)?;
    outer.finish()?;

    let mut reader = DerReader::new(certificate);
    let tbs_start = reader.position();
    let tbs = reader.expect(0x30)?;
    let tbs_end = reader.position();
    let tbs_certificate = certificate
        .get(tbs_start..tbs_end)
        .ok_or_else(|| invalid("truncated TBSCertificate"))?
        .to_vec();

    let signature_algorithm = {
        let algorithm = reader.expect(0x30)?;
        parse_algorithm_identifier(algorithm)?.0
    };
    let signature_bits = reader.expect(0x03)?;
    reader.finish()?;
    let signature = bit_string_bytes(signature_bits)?.to_vec();

    let mut tbs_reader = DerReader::new(tbs);
    let version = if tbs_reader.peek_tag() == Some(0xa0) {
        let explicit = tbs_reader.expect(0xa0)?;
        let mut version_reader = DerReader::new(explicit);
        let integer = version_reader.expect(0x02)?;
        version_reader.finish()?;
        parse_version(integer)? + 1
    } else {
        1
    };

    let serial = tbs_reader.expect(0x02)?.to_vec();

    {
        let algorithm = tbs_reader.expect(0x30)?;
        parse_algorithm_identifier(algorithm)?;
    }

    let issuer = parse_name(&mut tbs_reader)?;
    let (not_before, not_after) = parse_validity(&mut tbs_reader)?;
    let subject = parse_name(&mut tbs_reader)?;
    let (key_algorithm, public_key) = parse_subject_public_key_info(&mut tbs_reader)?;

    let mut san_dns = Vec::new();
    let mut san_ip = Vec::new();
    while !tbs_reader.is_empty() {
        match tbs_reader.peek_tag() {
            Some(0x81) | Some(0x82) => {
                tbs_reader.read()?;
            }
            Some(0xa3) => {
                let extensions = tbs_reader.expect(0xa3)?;
                let mut extension_reader = DerReader::new(extensions);
                let sequence = extension_reader.expect(0x30)?;
                extension_reader.finish()?;
                parse_extensions(sequence, &mut san_dns, &mut san_ip)?;
            }
            _ => return Err(invalid("unexpected field in TBSCertificate")),
        }
    }

    Ok(Certificate {
        version,
        serial,
        signature_algorithm,
        issuer,
        subject,
        not_before,
        not_after,
        san_dns,
        san_ip,
        key_algorithm,
        public_key,
        signature,
        tbs_certificate,
    })
}

/// Parse a PEM-armoured certificate.
pub fn parse_certificate_pem(pem: &str) -> Result<Certificate, CryptoError> {
    parse_certificate(&pem_decode(pem)?)
}

/// Decode the first PEM block in `pem` to bytes.
///
/// The BEGIN and END labels must match. Base64 body lines are concatenated;
/// other text outside the block is ignored.
pub fn pem_decode(pem: &str) -> Result<Vec<u8>, CryptoError> {
    let mut body = String::new();
    let mut label: Option<String> = None;
    for line in pem.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            let name = rest
                .strip_suffix("-----")
                .ok_or_else(|| invalid("malformed PEM BEGIN line"))?;
            if label.is_some() {
                return Err(invalid("nested PEM blocks are not supported"));
            }
            label = Some(name.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("-----END ") {
            let name = rest
                .strip_suffix("-----")
                .ok_or_else(|| invalid("malformed PEM END line"))?;
            match &label {
                Some(begin) if begin == name => return base64_decode(&body),
                Some(_) => return Err(invalid("PEM BEGIN and END labels differ")),
                None => return Err(invalid("PEM END without BEGIN")),
            }
        }
        if label.is_some() {
            body.push_str(line);
        }
    }
    Err(invalid("no complete PEM block found"))
}

fn parse_version(value: &[u8]) -> Result<u8, CryptoError> {
    match value {
        [0] => Ok(0),
        [1] => Ok(1),
        [2] => Ok(2),
        _ => Err(invalid("unsupported certificate version")),
    }
}

fn parse_algorithm_identifier(value: &[u8]) -> Result<(String, Option<DerValue<'_>>), CryptoError> {
    let mut reader = DerReader::new(value);
    let oid = oid_to_string(reader.expect(0x06)?)?;
    let parameters = reader.read_optional()?;
    reader.finish()?;
    Ok((oid, parameters))
}

fn parse_name(reader: &mut DerReader<'_>) -> Result<Vec<Rdn>, CryptoError> {
    let name = reader.expect(0x30)?;
    let mut name_reader = DerReader::new(name);
    let mut rdns = Vec::new();
    while !name_reader.is_empty() {
        let set = name_reader.expect(0x31)?;
        let mut set_reader = DerReader::new(set);
        while !set_reader.is_empty() {
            let attribute = set_reader.expect(0x30)?;
            let mut attribute_reader = DerReader::new(attribute);
            let oid = oid_to_string(attribute_reader.expect(0x06)?)?;
            let value = attribute_reader.read()?;
            attribute_reader.finish()?;
            rdns.push(Rdn {
                oid,
                value: decode_directory_string(value)?,
            });
        }
    }
    Ok(rdns)
}

fn decode_directory_string(value: DerValue<'_>) -> Result<String, CryptoError> {
    match value.tag {
        0x0c => String::from_utf8(value.value.to_vec()).map_err(|_| CryptoError::Utf8),
        0x13 | 0x14 | 0x16 => Ok(value.value.iter().map(|byte| *byte as char).collect()),
        0x1e => {
            if value.value.len() % 2 != 0 {
                return Err(invalid("odd-length BMPString"));
            }
            let units: Vec<u16> = value
                .value
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16(&units).map_err(|_| CryptoError::Utf8)
        }
        _ => Err(invalid("unsupported directory string encoding")),
    }
}

fn parse_validity(reader: &mut DerReader<'_>) -> Result<(u64, u64), CryptoError> {
    let validity = reader.expect(0x30)?;
    let mut validity_reader = DerReader::new(validity);
    let not_before = parse_time(validity_reader.read()?)?;
    let not_after = parse_time(validity_reader.read()?)?;
    validity_reader.finish()?;
    Ok((not_before, not_after))
}

fn parse_time(value: DerValue<'_>) -> Result<u64, CryptoError> {
    match value.tag {
        0x17 => parse_utc_time(value.value),
        0x18 => parse_generalized_time(value.value),
        _ => Err(invalid(
            "certificate time must be UTCTime or GeneralizedTime",
        )),
    }
}

fn parse_utc_time(bytes: &[u8]) -> Result<u64, CryptoError> {
    if !bytes.ends_with(b"Z") {
        return Err(invalid("certificate time must be in UTC (Z)"));
    }
    let year2 = two_digits(bytes, 0)?;
    let month = two_digits(bytes, 2)?;
    let day = two_digits(bytes, 4)?;
    let hour = two_digits(bytes, 6)?;
    let minute = two_digits(bytes, 8)?;
    let (second, expected_len) = if bytes.len() == 13 {
        (two_digits(bytes, 10)?, 13)
    } else {
        (0, 11)
    };
    if bytes.len() != expected_len {
        return Err(invalid("malformed UTCTime"));
    }
    let year = if year2 < 50 {
        2000 + year2
    } else {
        1900 + year2
    };
    unix_seconds(year, month, day, hour, minute, second)
}

fn parse_generalized_time(bytes: &[u8]) -> Result<u64, CryptoError> {
    if !bytes.ends_with(b"Z") || bytes.len() != 15 {
        return Err(invalid("malformed GeneralizedTime"));
    }
    let year = four_digits(bytes, 0)?;
    let month = two_digits(bytes, 4)?;
    let day = two_digits(bytes, 6)?;
    let hour = two_digits(bytes, 8)?;
    let minute = two_digits(bytes, 10)?;
    let second = two_digits(bytes, 12)?;
    unix_seconds(year, month, day, hour, minute, second)
}

fn two_digits(bytes: &[u8], position: usize) -> Result<u32, CryptoError> {
    let pair = bytes
        .get(position..position + 2)
        .ok_or_else(|| invalid("truncated certificate time"))?;
    if !pair.iter().all(u8::is_ascii_digit) {
        return Err(invalid("non-digit in certificate time"));
    }
    Ok(u32::from(pair[0] - b'0') * 10 + u32::from(pair[1] - b'0'))
}

fn four_digits(bytes: &[u8], position: usize) -> Result<u32, CryptoError> {
    Ok(two_digits(bytes, position)? * 100 + two_digits(bytes, position + 2)?)
}

fn unix_seconds(
    year: u32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Result<u64, CryptoError> {
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err(invalid("certificate time field out of range"));
    }
    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    if days < 0 {
        return Err(invalid("certificate date precedes the Unix epoch"));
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

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_subject_public_key_info(
    reader: &mut DerReader<'_>,
) -> Result<(KeyAlgorithm, Vec<u8>), CryptoError> {
    let spki = reader.expect(0x30)?;
    let mut spki_reader = DerReader::new(spki);
    let algorithm = spki_reader.expect(0x30)?;
    let (oid, parameters) = parse_algorithm_identifier(algorithm)?;
    let key_bits = spki_reader.expect(0x03)?;
    spki_reader.finish()?;
    let key = bit_string_bytes(key_bits)?.to_vec();

    let algorithm = if oid == "1.3.101.112" {
        KeyAlgorithm::Ed25519
    } else if oid == "1.2.840.10045.2.1" && parameter_oid_is(&parameters, "1.2.840.10045.3.1.7") {
        KeyAlgorithm::EcdsaP256
    } else if oid == "1.2.840.113549.1.1.1" {
        KeyAlgorithm::Rsa
    } else {
        KeyAlgorithm::Other(oid)
    };
    Ok((algorithm, key))
}

fn parameter_oid_is(parameters: &Option<DerValue<'_>>, expected: &str) -> bool {
    match parameters {
        Some(value) if value.tag == 0x06 => oid_to_string(value.value)
            .map(|oid| oid == expected)
            .unwrap_or(false),
        _ => false,
    }
}

fn parse_extensions(
    sequence: &[u8],
    san_dns: &mut Vec<String>,
    san_ip: &mut Vec<IpAddr>,
) -> Result<(), CryptoError> {
    let mut reader = DerReader::new(sequence);
    while !reader.is_empty() {
        let extension = reader.expect(0x30)?;
        let mut extension_reader = DerReader::new(extension);
        let oid = oid_to_string(extension_reader.expect(0x06)?)?;
        if extension_reader.peek_tag() == Some(0x01) {
            extension_reader.expect(0x01)?;
        }
        let value = extension_reader.expect(0x04)?;
        extension_reader.finish()?;
        if oid == "2.5.29.17" {
            parse_subject_alt_name(value, san_dns, san_ip)?;
        }
    }
    Ok(())
}

fn parse_subject_alt_name(
    value: &[u8],
    dns: &mut Vec<String>,
    ip: &mut Vec<IpAddr>,
) -> Result<(), CryptoError> {
    let mut reader = DerReader::new(value);
    let sequence = reader.expect(0x30)?;
    reader.finish()?;
    let mut names = DerReader::new(sequence);
    while !names.is_empty() {
        let name = names.read()?;
        match name.tag {
            0x82 => dns.push(
                std::str::from_utf8(name.value)
                    .map_err(|_| CryptoError::Utf8)?
                    .to_string(),
            ),
            0x87 => match name.value.len() {
                4 => {
                    let mut bytes = [0u8; 4];
                    bytes.copy_from_slice(name.value);
                    ip.push(IpAddr::V4(Ipv4Addr::from(bytes)));
                }
                16 => {
                    let mut bytes = [0u8; 16];
                    bytes.copy_from_slice(name.value);
                    ip.push(IpAddr::V6(Ipv6Addr::from(bytes)));
                }
                _ => return Err(invalid("invalid IP address in subjectAltName")),
            },
            _ => {}
        }
    }
    Ok(())
}

fn bit_string_bytes(value: &[u8]) -> Result<&[u8], CryptoError> {
    match value.split_first() {
        Some((0, rest)) => Ok(rest),
        Some(_) => Err(invalid("BIT STRING with unused bits is unsupported here")),
        None => Err(invalid("empty BIT STRING")),
    }
}

fn ecdsa_signature_scalars(der: &[u8]) -> Result<([u8; 32], [u8; 32]), CryptoError> {
    let mut reader = DerReader::new(der);
    let sequence = reader.expect(0x30)?;
    reader.finish()?;
    let mut sequence_reader = DerReader::new(sequence);
    let r = parse_der_integer(sequence_reader.expect(0x02)?)?;
    let s = parse_der_integer(sequence_reader.expect(0x02)?)?;
    sequence_reader.finish()?;
    Ok((r, s))
}

fn parse_der_integer(value: &[u8]) -> Result<[u8; 32], CryptoError> {
    let first = *value
        .first()
        .ok_or_else(|| invalid("empty ECDSA integer"))?;
    if first & 0x80 != 0 {
        return Err(invalid("negative ECDSA integer"));
    }
    let bytes = if value.len() > 1 && first == 0 && value[1] & 0x80 == 0 {
        return Err(invalid("non-minimal ECDSA integer"));
    } else if value.len() > 1 && first == 0 {
        &value[1..]
    } else {
        value
    };
    if bytes.len() > 32 {
        return Err(invalid("ECDSA integer does not fit in 32 bytes"));
    }
    let mut out = [0u8; 32];
    out[32 - bytes.len()..].copy_from_slice(bytes);
    Ok(out)
}

/// Decode an OID value (without tag and length) to dotted-decimal form.
pub fn oid_to_string(bytes: &[u8]) -> Result<String, CryptoError> {
    if bytes.is_empty() {
        return Err(invalid("empty OID"));
    }
    let mut components = Vec::new();
    let mut value: u64 = 0;
    let mut pending = false;
    for byte in bytes {
        value = value
            .checked_mul(128)
            .and_then(|v| v.checked_add(u64::from(byte & 0x7f)))
            .ok_or_else(|| invalid("OID component overflow"))?;
        pending = byte & 0x80 != 0;
        if !pending {
            components.push(value);
            value = 0;
        }
    }
    if pending || components.is_empty() {
        return Err(invalid("truncated OID"));
    }
    let first = components[0];
    let (arc0, arc1) = if first < 40 {
        (0, first)
    } else if first < 80 {
        (1, first - 40)
    } else {
        (2, first - 80)
    };
    let mut out = format!("{arc0}.{arc1}");
    for component in &components[1..] {
        out.push('.');
        out.push_str(&component.to_string());
    }
    Ok(out)
}

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_time_parsing() {
        assert_eq!(parse_utc_time(b"261222225422Z").unwrap(), 1_797_980_062);
        // Without seconds, and with the 1950/2049 two-digit-year pivot.
        assert_eq!(parse_utc_time(b"2612222254Z").unwrap(), 1_797_980_040);
        assert_eq!(parse_utc_time(b"491231235959Z").unwrap(), 2_524_607_999);
        // 1950 is before the Unix epoch and cannot be represented.
        assert!(parse_utc_time(b"500101000000Z").is_err());
        assert!(parse_utc_time(b"261222225422").is_err());
        assert!(parse_utc_time(b"261322225422Z").is_err());
        assert!(parse_utc_time(b"26122222542aZ").is_err());
    }

    #[test]
    fn generalized_time_parsing() {
        assert_eq!(
            parse_generalized_time(b"20261222225422Z").unwrap(),
            1_797_980_062
        );
        assert_eq!(parse_generalized_time(b"19700101000000Z").unwrap(), 0);
        assert_eq!(
            parse_generalized_time(b"20240229000000Z").unwrap(),
            1_709_164_800
        );
        assert!(parse_generalized_time(b"20230229000000Z").is_err());
        assert!(parse_generalized_time(b"20261222225422").is_err());
        assert!(parse_generalized_time(b"2026122222542Z").is_err());
        assert!(
            parse_time(DerValue {
                tag: 0x17,
                value: b"261222225422Z"
            })
            .is_ok()
        );
        assert!(
            parse_time(DerValue {
                tag: 0x04,
                value: b""
            })
            .is_err()
        );
    }

    #[test]
    fn leap_years_and_month_lengths() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2023));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2023, 2), 28);
        assert_eq!(days_in_month(2024, 4), 30);
        assert_eq!(days_in_month(2024, 12), 31);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10_957);
    }
}
