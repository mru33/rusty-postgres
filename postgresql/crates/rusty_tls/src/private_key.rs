//! PKCS#8 private keys and the signatures used in CertificateVerify.

use rusty_crypto::{
    DerReader, der_sequence, der_tlv, ecdsa_p256_public_key, ecdsa_p256_sign, ed25519_public_key,
    ed25519_sign, oid_to_string, zeroize,
};

use crate::error::TlsError;
use crate::handshake::{ECDSA_P256_SHA256, ED25519_SIGNATURE};

const OID_ED25519: &str = "1.3.101.112";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_PRIME256V1: &str = "1.2.840.10045.3.1.7";

/// A private key usable for the CertificateVerify signature.
#[derive(Clone)]
pub(crate) enum PrivateKey {
    Ed25519([u8; 32]),
    EcdsaP256([u8; 32]),
}

impl Drop for PrivateKey {
    fn drop(&mut self) {
        match self {
            Self::Ed25519(bytes) | Self::EcdsaP256(bytes) => zeroize(bytes),
        }
    }
}

impl PrivateKey {
    /// Parse a DER-encoded PKCS#8 private key for Ed25519 or ECDSA P-256.
    pub(crate) fn parse_pkcs8_der(der: &[u8]) -> Result<Self, TlsError> {
        let mut outer = DerReader::new(der);
        let pkcs8 = outer.expect(0x30)?;
        outer.finish()?;

        let mut reader = DerReader::new(pkcs8);
        let version = reader.expect(0x02)?;
        if version != [0] {
            return Err(TlsError::Handshake("unsupported PKCS#8 version".into()));
        }
        let algorithm = reader.expect(0x30)?;
        let key_data = reader.expect(0x04)?;
        reader.finish()?;

        let mut algorithm_reader = DerReader::new(algorithm);
        let oid = oid_to_string(algorithm_reader.expect(0x06)?)?;
        match oid.as_str() {
            OID_ED25519 => {
                if algorithm_reader.read_optional()?.is_some() {
                    return Err(TlsError::Handshake(
                        "Ed25519 PKCS#8 parameters must be absent".into(),
                    ));
                }
                algorithm_reader.finish()?;
                let mut key_reader = DerReader::new(key_data);
                let seed = key_reader.expect(0x04)?;
                key_reader.finish()?;
                if seed.len() != 32 {
                    return Err(TlsError::Handshake(
                        "Ed25519 private key must be 32 bytes".into(),
                    ));
                }
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(seed);
                Ok(Self::Ed25519(bytes))
            }
            OID_EC_PUBLIC_KEY => {
                let parameters = algorithm_reader
                    .read_optional()?
                    .ok_or_else(|| TlsError::Handshake("missing EC parameters".into()))?;
                if parameters.tag != 0x06 || oid_to_string(parameters.value)? != OID_PRIME256V1 {
                    return Err(TlsError::Unsupported(
                        "only the P-256 curve is supported".into(),
                    ));
                }
                algorithm_reader.finish()?;

                let mut ec_reader = DerReader::new(key_data);
                let ec_private = ec_reader.expect(0x30)?;
                ec_reader.finish()?;
                let mut inner = DerReader::new(ec_private);
                let ec_version = inner.expect(0x02)?;
                if ec_version != [1] {
                    return Err(TlsError::Handshake(
                        "unsupported EC private key version".into(),
                    ));
                }
                let scalar = inner.expect(0x04)?;
                if scalar.len() != 32 {
                    return Err(TlsError::Handshake(
                        "P-256 private key must be 32 bytes".into(),
                    ));
                }
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(scalar);
                while !inner.is_empty() {
                    inner.read()?;
                }
                Ok(Self::EcdsaP256(bytes))
            }
            _ => Err(TlsError::Unsupported(format!(
                "unsupported private key algorithm {oid}"
            ))),
        }
    }

    /// The TLS signature scheme this key produces.
    pub(crate) fn signature_scheme(&self) -> u16 {
        match self {
            Self::Ed25519(_) => ED25519_SIGNATURE,
            Self::EcdsaP256(_) => ECDSA_P256_SHA256,
        }
    }

    /// The SubjectPublicKeyInfo subjectPublicKey bits for this key.
    pub(crate) fn public_key(&self) -> Result<Vec<u8>, TlsError> {
        match self {
            Self::Ed25519(seed) => Ok(ed25519_public_key(seed)?.to_vec()),
            Self::EcdsaP256(scalar) => Ok(ecdsa_p256_public_key(scalar)?.to_vec()),
        }
    }

    /// Sign `message`, returning the wire-format signature for the key's
    /// scheme.
    pub(crate) fn sign(&self, message: &[u8]) -> Result<Vec<u8>, TlsError> {
        match self {
            Self::Ed25519(seed) => Ok(ed25519_sign(seed, message)?.to_vec()),
            Self::EcdsaP256(scalar) => {
                let (r, s) = ecdsa_p256_sign(scalar, message)?;
                Ok(encode_ecdsa_signature(&r, &s))
            }
        }
    }
}

fn encode_der_integer(value: &[u8; 32]) -> Vec<u8> {
    let mut start = 0;
    while start < 31 && value[start] == 0 {
        start += 1;
    }
    let mut bytes = value[start..].to_vec();
    if bytes[0] & 0x80 != 0 {
        bytes.insert(0, 0);
    }
    der_tlv(0x02, &bytes)
}

/// Encode `(r, s)` as a DER ECDSA-Sig-Value.
pub(crate) fn encode_ecdsa_signature(r: &[u8; 32], s: &[u8; 32]) -> Vec<u8> {
    let r = encode_der_integer(r);
    let s = encode_der_integer(s);
    der_sequence(&[&r, &s])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certificate::parse_ecdsa_signature;

    #[test]
    fn ecdsa_signature_roundtrip() {
        let mut r = [0u8; 32];
        r[31] = 0x80;
        let mut s = [0u8; 32];
        s[0] = 0x01;
        let encoded = encode_ecdsa_signature(&r, &s);
        assert_eq!(parse_ecdsa_signature(&encoded).unwrap(), (r, s));
    }

    #[test]
    fn ed25519_pkcs8_roundtrip() {
        let seed = [7u8; 32];
        let inner = der_tlv(0x04, &seed);
        let algorithm = der_sequence(&[&der_tlv(0x06, &[0x2b, 0x65, 0x70])]);
        let pkcs8 = der_sequence(&[&der_tlv(0x02, &[0]), &algorithm, &der_tlv(0x04, &inner)]);
        let key = PrivateKey::parse_pkcs8_der(&pkcs8).expect("parse");
        assert_eq!(key.signature_scheme(), ED25519_SIGNATURE);
        assert_eq!(key.public_key().unwrap().len(), 32);
        let signature = key.sign(b"message").unwrap();
        assert_eq!(signature.len(), 64);
    }

    #[test]
    fn rejects_malformed_pkcs8() {
        assert!(PrivateKey::parse_pkcs8_der(&[0x30, 0x00]).is_err());
    }
}
