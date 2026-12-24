//! X.509 v3 certificate parsing, PEM decoding and self-signature checks.
//!
//! Parsing is variable-time over public certificate data. Every malformed
//! input produces a [`CryptoError`]; nothing panics.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::der::{DerReader, DerValue, der_sequence, der_tlv};
use crate::{
    CryptoError, RsaHash, RsaPublicKey, base64_decode, base64_encode, ecdsa_p256_verify,
    ed25519_public_key, ed25519_sign, ed25519_verify,
};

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

/// Encode DER bytes as a PEM block with 64-character base64 lines.
pub fn pem_encode(label: &str, der: &[u8]) -> String {
    let encoded = base64_encode(der);
    let mut out = String::with_capacity(encoded.len() + label.len() * 2 + 32);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        for byte in chunk {
            out.push(*byte as char);
        }
        out.push('\n');
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

/// A self-signed X.509 certificate and the matching private key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfSignedCertificate {
    /// DER-encoded X.509 certificate.
    pub certificate_der: Vec<u8>,
    /// DER-encoded PKCS#8 private key.
    pub private_key_der: Vec<u8>,
}

impl SelfSignedCertificate {
    /// The certificate as a PEM block.
    pub fn certificate_pem(&self) -> String {
        pem_encode("CERTIFICATE", &self.certificate_der)
    }

    /// The private key as an unencrypted PKCS#8 PEM block.
    pub fn private_key_pem(&self) -> String {
        pem_encode("PRIVATE KEY", &self.private_key_der)
    }
}

/// Generate a self-signed Ed25519 certificate with a fresh random key.
///
/// The certificate has `common_name` as its subject, the given DNS names and
/// IP addresses in subjectAltName, and a validity window from `not_before` to
/// `not_after` (Unix seconds).
pub fn generate_self_signed_certificate(
    common_name: &str,
    dns_names: &[&str],
    ip_addresses: &[IpAddr],
    not_before: u64,
    not_after: u64,
) -> Result<SelfSignedCertificate, CryptoError> {
    let seed: [u8; 32] = crate::random_array()?;
    self_signed_certificate(
        &seed,
        common_name,
        dns_names,
        ip_addresses,
        not_before,
        not_after,
    )
}

/// Build a self-signed Ed25519 certificate from a 32-byte key seed.
///
/// This is the deterministic form of [`generate_self_signed_certificate`],
/// useful for tests and for reproducing a known key pair.
pub fn self_signed_certificate(
    seed: &[u8; 32],
    common_name: &str,
    dns_names: &[&str],
    ip_addresses: &[IpAddr],
    not_before: u64,
    not_after: u64,
) -> Result<SelfSignedCertificate, CryptoError> {
    if common_name.is_empty() {
        return Err(invalid("certificate common name must not be empty"));
    }
    if not_before > not_after {
        return Err(invalid("certificate validity window is inverted"));
    }
    let public_key = ed25519_public_key(seed)?;
    let algorithm = der_sequence(&[&der_tlv(0x06, &[0x2b, 0x65, 0x70])]);

    let serial_digest = crate::Sha256::digest(&public_key);
    let mut serial = serial_digest[..16].to_vec();
    serial[0] &= 0x7f;
    if serial[0] == 0 {
        serial[0] = 1;
    }

    let attribute = der_sequence(&[
        &der_tlv(0x06, &[0x55, 0x04, 0x03]),
        &der_tlv(0x0c, common_name.as_bytes()),
    ]);
    let name = der_sequence(&[&der_tlv(0x31, &attribute)]);
    let validity = der_sequence(&[
        &encode_certificate_time(not_before),
        &encode_certificate_time(not_after),
    ]);

    let mut key_bits = vec![0u8];
    key_bits.extend_from_slice(&public_key);
    let subject_public_key_info = der_sequence(&[&algorithm, &der_tlv(0x03, &key_bits)]);

    let mut extensions = vec![
        encode_certificate_extension(&[0x55, 0x1d, 0x13], true, &der_sequence(&[])),
        encode_certificate_extension(&[0x55, 0x1d, 0x0f], true, &der_tlv(0x03, &[0x00, 0x80])),
        encode_certificate_extension(
            &[0x55, 0x1d, 0x25],
            false,
            &der_sequence(&[
                &der_tlv(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]),
                &der_tlv(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02]),
            ]),
        ),
    ];
    let mut names = Vec::new();
    for name in dns_names {
        names.push(der_tlv(0x82, name.as_bytes()));
    }
    for address in ip_addresses {
        match address {
            IpAddr::V4(value) => names.push(der_tlv(0x87, &value.octets())),
            IpAddr::V6(value) => names.push(der_tlv(0x87, &value.octets())),
        }
    }
    if !names.is_empty() {
        let references: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        extensions.push(encode_certificate_extension(
            &[0x55, 0x1d, 0x11],
            false,
            &der_sequence(&references),
        ));
    }
    let extension_refs: Vec<&[u8]> = extensions.iter().map(Vec::as_slice).collect();
    let extensions_field = der_tlv(0xa3, &der_sequence(&extension_refs));

    let tbs_certificate = der_sequence(&[
        &der_tlv(0xa0, &der_tlv(0x02, &[2])),
        &der_tlv(0x02, &serial),
        &algorithm,
        &name,
        &validity,
        &name,
        &subject_public_key_info,
        &extensions_field,
    ]);
    let signature = ed25519_sign(seed, &tbs_certificate)?;
    let mut signature_bits = vec![0u8];
    signature_bits.extend_from_slice(&signature);
    let certificate_der = der_sequence(&[
        &tbs_certificate,
        &algorithm,
        &der_tlv(0x03, &signature_bits),
    ]);

    let inner_key = der_tlv(0x04, seed);
    let private_key_der =
        der_sequence(&[&der_tlv(0x02, &[0]), &algorithm, &der_tlv(0x04, &inner_key)]);
    Ok(SelfSignedCertificate {
        certificate_der,
        private_key_der,
    })
}

fn encode_certificate_extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut body = der_tlv(0x06, oid);
    if critical {
        body.extend_from_slice(&der_tlv(0x01, &[0xff]));
    }
    body.extend_from_slice(&der_tlv(0x04, value));
    der_tlv(0x30, &body)
}

fn encode_certificate_time(unix_time: u64) -> Vec<u8> {
    let days = (unix_time / 86_400) as i64;
    let seconds_of_day = unix_time % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    if (1950..=2049).contains(&year) {
        let text = format!(
            "{:02}{:02}{:02}{:02}{:02}{:02}Z",
            year % 100,
            month,
            day,
            hour,
            minute,
            second
        );
        der_tlv(0x17, text.as_bytes())
    } else {
        let text = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}Z",
            year, month, day, hour, minute, second
        );
        der_tlv(0x18, text.as_bytes())
    }
}

/// Convert days since 1970-01-01 to a proleptic Gregorian date (Howard
/// Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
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

    #[test]
    fn civil_date_conversion_roundtrips() {
        for (days, year, month, day) in [
            (0i64, 1970i64, 1u32, 1u32),
            (10_957, 2000, 1, 1),
            (11_016, 2000, 2, 29),
            (20_454, 2026, 1, 1),
            (29_220, 2050, 1, 1),
        ] {
            assert_eq!(civil_from_days(days), (year, month, day));
            assert_eq!(
                days_from_civil(year, i64::from(month), i64::from(day)),
                days
            );
        }
    }

    #[test]
    fn self_signed_certificate_parses_and_verifies() {
        let ips = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ];
        let generated = self_signed_certificate(
            &[7u8; 32],
            "localhost",
            &["localhost", "alt.example"],
            &ips,
            1_735_689_600,
            2_051_222_400,
        )
        .expect("certificate");
        let parsed = parse_certificate(&generated.certificate_der).expect("parse certificate");
        assert_eq!(parsed.version, 3);
        assert_eq!(parsed.subject_common_name(), Some("localhost"));
        assert_eq!(parsed.issuer, parsed.subject);
        assert_eq!(parsed.signature_algorithm, "1.3.101.112");
        assert_eq!(parsed.san_dns, vec!["localhost", "alt.example"]);
        assert!(parsed.san_ip.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(parsed.san_ip.contains(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert_eq!(parsed.not_before, 1_735_689_600);
        assert_eq!(parsed.not_after, 2_051_222_400);
        parsed.verify_self_signature().expect("self signature");

        let pem = generated.certificate_pem();
        assert!(pem.starts_with("-----BEGIN CERTIFICATE-----\n"));
        let from_pem = parse_certificate_pem(&pem).expect("parse PEM");
        assert_eq!(from_pem.public_key, parsed.public_key);
        let key_pem = generated.private_key_pem();
        assert!(key_pem.starts_with("-----BEGIN PRIVATE KEY-----\n"));
        assert_eq!(
            pem_decode(&key_pem).expect("decode key"),
            generated.private_key_der
        );

        let binding = crate::tls_server_end_point(&generated.certificate_der).expect("binding");
        assert_eq!(binding, crate::Sha256::digest(&generated.certificate_der));
    }

    #[test]
    fn generated_self_signed_certificate_uses_a_random_key() {
        let first = generate_self_signed_certificate(
            "localhost",
            &["localhost"],
            &[],
            1_735_689_600,
            2_051_222_400,
        )
        .expect("first");
        let second = generate_self_signed_certificate(
            "localhost",
            &["localhost"],
            &[],
            1_735_689_600,
            2_051_222_400,
        )
        .expect("second");
        assert_ne!(first.certificate_der, second.certificate_der);
        assert_ne!(first.private_key_der, second.private_key_der);
    }

    #[test]
    fn self_signed_certificate_validates_arguments() {
        assert!(self_signed_certificate(&[1u8; 32], "", &[], &[], 0, 1).is_err());
        assert!(self_signed_certificate(&[1u8; 32], "localhost", &[], &[], 2, 1).is_err());
    }

    #[test]
    fn pem_encode_wraps_at_64_columns() {
        let der: Vec<u8> = (0..100u8).collect();
        let pem = pem_encode("CERTIFICATE", &der);
        assert!(
            pem.lines()
                .filter(|line| !line.starts_with("-----"))
                .all(|line| line.len() <= 64)
        );
        assert_eq!(pem_decode(&pem).expect("decode"), der);
    }
}
