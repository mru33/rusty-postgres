//! TLS 1.3 record protection (RFC 8446 section 5).

use rusty_crypto::zeroize;

use crate::crypto_provider::{CryptoProvider, default_provider};
use crate::error::TlsError;
use crate::keyschedule::{IV_LEN, KEY_LEN, TrafficSecret};

/// Maximum TLSPlaintext or TLSInnerPlaintext payload length, 2^14 bytes.
pub const MAX_PLAINTEXT_LEN: usize = 1 << 14;
/// Maximum TLSCiphertext length: the plaintext limit plus 256 bytes of
/// expansion for the content type and the AEAD tag.
pub const MAX_CIPHERTEXT_LEN: usize = MAX_PLAINTEXT_LEN + 256;
/// Length of a ChaCha20-Poly1305 authentication tag.
pub const TAG_LEN: usize = 16;

const LEGACY_RECORD_VERSION: [u8; 2] = [0x03, 0x03];
const OUTER_CONTENT_TYPE: u8 = 23;

/// The content type carried by a record or inside a TLSInnerPlaintext.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentType {
    /// Middlebox-compatibility change cipher spec, ignored by TLS 1.3.
    ChangeCipherSpec,
    /// A TLS alert.
    Alert,
    /// Handshake protocol data.
    Handshake,
    /// Application data.
    ApplicationData,
}

impl ContentType {
    /// The wire value of this content type.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::ChangeCipherSpec => 20,
            Self::Alert => 21,
            Self::Handshake => 22,
            Self::ApplicationData => 23,
        }
    }

    /// Decode a wire content type, returning `None` for unknown values.
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            20 => Some(Self::ChangeCipherSpec),
            21 => Some(Self::Alert),
            22 => Some(Self::Handshake),
            23 => Some(Self::ApplicationData),
            _ => None,
        }
    }
}

fn record_error(reason: impl Into<String>) -> TlsError {
    TlsError::Handshake(format!("record error: {}", reason.into()))
}

/// Encode an unprotected record, used before keys are installed and for
/// compatibility change-cipher-spec records.
pub(crate) fn encode_plaintext(
    content_type: ContentType,
    payload: &[u8],
) -> Result<Vec<u8>, TlsError> {
    if payload.len() > MAX_PLAINTEXT_LEN {
        return Err(TlsError::RecordOverflow);
    }
    let length = payload.len() as u16;
    let mut record = Vec::with_capacity(5 + payload.len());
    record.push(content_type.as_u8());
    record.extend_from_slice(&LEGACY_RECORD_VERSION);
    record.extend_from_slice(&length.to_be_bytes());
    record.extend_from_slice(payload);
    Ok(record)
}

/// Validate and split an unprotected record.
pub(crate) fn decode_plaintext(record: &[u8]) -> Result<(ContentType, &[u8]), TlsError> {
    if record.len() < 5 {
        return Err(record_error("record shorter than its header"));
    }
    let content_type =
        ContentType::from_u8(record[0]).ok_or_else(|| record_error("unknown content type"))?;
    if record[1] != LEGACY_RECORD_VERSION[0] || record[2] > LEGACY_RECORD_VERSION[1] {
        return Err(record_error("unsupported legacy record version"));
    }
    let length = u16::from_be_bytes([record[3], record[4]]) as usize;
    if length > MAX_PLAINTEXT_LEN {
        return Err(TlsError::RecordOverflow);
    }
    if record.len() != 5 + length {
        return Err(record_error("record length does not match its header"));
    }
    Ok((content_type, &record[5..]))
}

/// AEAD state for one direction of a connection: a key, an IV and the next
/// sequence number.
///
/// Every record consumes one sequence number, so a replayed or reordered
/// record decrypts under the wrong nonce and fails authentication.
pub struct RecordKeys {
    provider: &'static dyn CryptoProvider,
    key: Vec<u8>,
    iv: Vec<u8>,
    sequence: u64,
}

impl Drop for RecordKeys {
    fn drop(&mut self) {
        zeroize(&mut self.key);
        zeroize(&mut self.iv);
    }
}

impl RecordKeys {
    /// Create record keys from raw key material for the default provider.
    pub fn new(key: &[u8; KEY_LEN], iv: &[u8; IV_LEN]) -> Result<Self, TlsError> {
        Self::with_provider(default_provider(), key, iv)
    }

    /// Create record keys for a specific cipher provider.
    ///
    /// Returns [`TlsError::Crypto`] when `key` or `iv` does not have the
    /// provider's length.
    pub fn with_provider(
        provider: &'static dyn CryptoProvider,
        key: &[u8],
        iv: &[u8],
    ) -> Result<Self, TlsError> {
        if key.len() != provider.key_len() || iv.len() != provider.iv_len() {
            return Err(TlsError::Crypto(
                "record key material has the wrong length".into(),
            ));
        }
        Ok(Self {
            provider,
            key: key.to_vec(),
            iv: iv.to_vec(),
            sequence: 0,
        })
    }

    /// Create record keys from a traffic secret for the default provider.
    pub fn from_traffic(secret: &TrafficSecret) -> Result<Self, TlsError> {
        Self::from_traffic_with(default_provider(), secret)
    }

    /// Create record keys from a traffic secret for a specific provider.
    pub fn from_traffic_with(
        provider: &'static dyn CryptoProvider,
        secret: &TrafficSecret,
    ) -> Result<Self, TlsError> {
        Self::with_provider(provider, secret.key(), secret.iv())
    }

    /// The cipher suite these keys belong to.
    pub fn cipher_suite(&self) -> u16 {
        self.provider.cipher_suite()
    }

    /// The next sequence number to be used, starting at zero.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    fn nonce(&self) -> Vec<u8> {
        let mut nonce = self.iv.clone();
        let offset = nonce.len() - 8;
        for (slot, byte) in nonce[offset..].iter_mut().zip(self.sequence.to_be_bytes()) {
            *slot ^= byte;
        }
        nonce
    }

    fn check_sequence(&self) -> Result<(), TlsError> {
        if self.sequence == u64::MAX {
            return Err(TlsError::Crypto("record sequence number exhausted".into()));
        }
        Ok(())
    }

    /// Protect `plaintext` as a TLSCiphertext carrying `content_type`.
    ///
    /// Returns [`TlsError::RecordOverflow`] when the plaintext exceeds 2^14
    /// bytes.
    pub fn encrypt(
        &mut self,
        content_type: ContentType,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        if plaintext.len() > MAX_PLAINTEXT_LEN {
            return Err(TlsError::RecordOverflow);
        }
        self.check_sequence()?;

        let mut inner = Vec::with_capacity(plaintext.len() + 1);
        inner.extend_from_slice(plaintext);
        inner.push(content_type.as_u8());

        let length = inner.len() + TAG_LEN;
        let mut header = [
            OUTER_CONTENT_TYPE,
            LEGACY_RECORD_VERSION[0],
            LEGACY_RECORD_VERSION[1],
            0,
            0,
        ];
        header[3..].copy_from_slice(&(length as u16).to_be_bytes());

        let nonce = self.nonce();
        let ciphertext = self.provider.seal(&self.key, &nonce, &header, &inner)?;
        let mut record = Vec::with_capacity(5 + ciphertext.len());
        record.extend_from_slice(&header);
        record.extend_from_slice(&ciphertext);
        self.sequence += 1;
        Ok(record)
    }

    /// Authenticate and decrypt one TLSCiphertext, returning its inner content
    /// type and plaintext.
    ///
    /// Returns [`TlsError::RecordOverflow`] for records above the size limit,
    /// [`TlsError::Crypto`] when authentication fails, and a
    /// [`TlsError::Handshake`] error for malformed framing.
    pub fn decrypt(&mut self, record: &[u8]) -> Result<(ContentType, Vec<u8>), TlsError> {
        if record.len() < 5 + 1 + TAG_LEN {
            return Err(record_error("ciphertext record is too short"));
        }
        if record[0] != OUTER_CONTENT_TYPE {
            return Err(record_error("outer content type is not application_data"));
        }
        if record[1] != LEGACY_RECORD_VERSION[0] || record[2] != LEGACY_RECORD_VERSION[1] {
            return Err(record_error("unsupported legacy record version"));
        }
        let length = u16::from_be_bytes([record[3], record[4]]) as usize;
        if length > MAX_CIPHERTEXT_LEN {
            return Err(TlsError::RecordOverflow);
        }
        if record.len() != 5 + length {
            return Err(record_error("record length does not match its header"));
        }
        self.check_sequence()?;

        let nonce = self.nonce();
        let mut inner = self
            .provider
            .open(&self.key, &nonce, &record[..5], &record[5..])?;

        while inner.last() == Some(&0) {
            inner.pop();
        }
        let content_type = inner
            .pop()
            .ok_or_else(|| record_error("inner plaintext is empty"))?;
        if inner.len() > MAX_PLAINTEXT_LEN {
            return Err(TlsError::RecordOverflow);
        }
        let content_type = ContentType::from_u8(content_type)
            .ok_or_else(|| record_error("unknown inner content type"))?;
        if content_type == ContentType::ChangeCipherSpec {
            return Err(record_error("change_cipher_spec must not be encrypted"));
        }
        self.sequence += 1;
        Ok((content_type, inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto_provider::{
        AES_128_GCM_PROVIDER, AES_256_GCM_PROVIDER, CHACHA20_POLY1305_PROVIDER, CryptoProvider,
    };

    fn keys() -> RecordKeys {
        RecordKeys::new(&[0x11; KEY_LEN], &[0x22; IV_LEN]).expect("valid key")
    }

    #[test]
    fn content_type_roundtrip() {
        for content_type in [
            ContentType::ChangeCipherSpec,
            ContentType::Alert,
            ContentType::Handshake,
            ContentType::ApplicationData,
        ] {
            assert_eq!(
                ContentType::from_u8(content_type.as_u8()),
                Some(content_type)
            );
        }
        assert_eq!(ContentType::from_u8(0), None);
        assert_eq!(ContentType::from_u8(24), None);
    }

    #[test]
    fn plaintext_record_roundtrip() {
        let record = encode_plaintext(ContentType::Handshake, b"hello").expect("encode");
        let (content_type, payload) = decode_plaintext(&record).expect("decode");
        assert_eq!(content_type, ContentType::Handshake);
        assert_eq!(payload, b"hello");
    }

    #[test]
    fn plaintext_record_rejects_length_mismatch() {
        let mut record = encode_plaintext(ContentType::Alert, &[2, 40]).expect("encode");
        record[4] += 1;
        assert!(decode_plaintext(&record).is_err());
    }

    #[test]
    fn record_roundtrip() {
        let mut sender = keys();
        let mut receiver = keys();
        let record = sender
            .encrypt(ContentType::ApplicationData, b"the quick brown fox")
            .expect("encrypt");
        let (content_type, plaintext) = receiver.decrypt(&record).expect("decrypt");
        assert_eq!(content_type, ContentType::ApplicationData);
        assert_eq!(plaintext, b"the quick brown fox");
        assert_eq!(sender.sequence(), 1);
        assert_eq!(receiver.sequence(), 1);
    }

    #[test]
    fn empty_application_data_roundtrip() {
        let mut sender = keys();
        let mut receiver = keys();
        let record = sender
            .encrypt(ContentType::ApplicationData, b"")
            .expect("encrypt");
        assert_eq!(record.len(), 5 + 1 + TAG_LEN);
        let (content_type, plaintext) = receiver.decrypt(&record).expect("decrypt");
        assert_eq!(content_type, ContentType::ApplicationData);
        assert!(plaintext.is_empty());
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let mut sender = keys();
        let mut receiver = keys();
        let mut record = sender
            .encrypt(ContentType::Handshake, b"payload")
            .expect("encrypt");
        let last = record.len() - 1;
        record[last] ^= 0x01;
        assert!(matches!(
            receiver.decrypt(&record),
            Err(TlsError::Crypto(_))
        ));
        assert_eq!(receiver.sequence(), 0);
    }

    #[test]
    fn tampered_header_is_rejected() {
        let mut sender = keys();
        let mut receiver = keys();
        let mut record = sender
            .encrypt(ContentType::ApplicationData, b"payload")
            .expect("encrypt");
        record[3] ^= 0x01;
        assert!(receiver.decrypt(&record).is_err());
    }

    #[test]
    fn replayed_record_is_rejected() {
        let mut sender = keys();
        let mut receiver = keys();
        let record = sender
            .encrypt(ContentType::ApplicationData, b"once")
            .expect("encrypt");
        assert_eq!(receiver.decrypt(&record).expect("first").1, b"once");
        assert!(matches!(
            receiver.decrypt(&record),
            Err(TlsError::Crypto(_))
        ));
    }

    #[test]
    fn reordered_records_are_rejected() {
        let mut sender = keys();
        let mut receiver = keys();
        let first = sender
            .encrypt(ContentType::ApplicationData, b"first")
            .expect("encrypt");
        let second = sender
            .encrypt(ContentType::ApplicationData, b"second")
            .expect("encrypt");
        assert!(matches!(
            receiver.decrypt(&second),
            Err(TlsError::Crypto(_))
        ));
        assert_eq!(receiver.decrypt(&first).expect("first").1, b"first");
    }

    #[test]
    fn oversized_plaintext_is_rejected() {
        let mut sender = keys();
        let oversized = vec![0u8; MAX_PLAINTEXT_LEN + 1];
        assert!(matches!(
            sender.encrypt(ContentType::ApplicationData, &oversized),
            Err(TlsError::RecordOverflow)
        ));
        assert_eq!(sender.sequence(), 0);
    }

    #[test]
    fn oversized_ciphertext_is_rejected() {
        let mut receiver = keys();
        let mut record = vec![OUTER_CONTENT_TYPE, 0x03, 0x03, 0, 0];
        record[3..].copy_from_slice(&((MAX_CIPHERTEXT_LEN + 1) as u16).to_be_bytes());
        record.resize(5 + MAX_CIPHERTEXT_LEN + 1, 0);
        assert!(matches!(
            receiver.decrypt(&record),
            Err(TlsError::RecordOverflow)
        ));
    }

    #[test]
    fn padding_is_stripped() {
        let mut receiver = keys();
        let mut inner = b"data".to_vec();
        inner.push(ContentType::ApplicationData.as_u8());
        inner.extend_from_slice(&[0, 0, 0]);
        let length = inner.len() + TAG_LEN;
        let header = [
            OUTER_CONTENT_TYPE,
            0x03,
            0x03,
            (length >> 8) as u8,
            length as u8,
        ];
        let nonce = [0x22u8; IV_LEN];
        let ciphertext = CHACHA20_POLY1305_PROVIDER
            .seal(&[0x11; KEY_LEN], &nonce, &header, &inner)
            .expect("encrypt");
        let mut record = header.to_vec();
        record.extend_from_slice(&ciphertext);
        let (content_type, plaintext) = receiver.decrypt(&record).expect("decrypt");
        assert_eq!(content_type, ContentType::ApplicationData);
        assert_eq!(plaintext, b"data");
    }

    #[test]
    fn all_zero_inner_plaintext_is_rejected() {
        let mut receiver = keys();
        let inner = [0u8; 4];
        let length = inner.len() + TAG_LEN;
        let header = [
            OUTER_CONTENT_TYPE,
            0x03,
            0x03,
            (length >> 8) as u8,
            length as u8,
        ];
        let nonce = [0x22u8; IV_LEN];
        let ciphertext = CHACHA20_POLY1305_PROVIDER
            .seal(&[0x11; KEY_LEN], &nonce, &header, &inner)
            .expect("encrypt");
        let mut record = header.to_vec();
        record.extend_from_slice(&ciphertext);
        assert!(receiver.decrypt(&record).is_err());
    }

    #[test]
    fn key_update_makes_old_records_unreadable() {
        let traffic = TrafficSecret::from_secret(
            crate::crypto_provider::default_provider(),
            [5u8; 32].to_vec(),
        )
        .expect("traffic");
        let mut sender = RecordKeys::from_traffic(&traffic).expect("keys");
        let record = sender
            .encrypt(ContentType::ApplicationData, b"before update")
            .expect("encrypt");
        let next = traffic
            .next(crate::crypto_provider::default_provider())
            .expect("next secret");
        let mut receiver = RecordKeys::from_traffic(&next).expect("new keys");
        assert!(receiver.decrypt(&record).is_err());
    }

    #[test]
    fn aes_gcm_record_roundtrip_and_tamper_rejection() {
        for provider in [
            &AES_128_GCM_PROVIDER as &dyn CryptoProvider,
            &AES_256_GCM_PROVIDER as &dyn CryptoProvider,
        ] {
            let key = vec![0x33; provider.key_len()];
            let iv = vec![0x44; provider.iv_len()];
            let mut sender = RecordKeys::with_provider(provider, &key, &iv).expect("keys");
            let mut receiver = RecordKeys::with_provider(provider, &key, &iv).expect("keys");
            let record = sender
                .encrypt(ContentType::ApplicationData, b"aes payload")
                .expect("encrypt");
            let (content_type, plaintext) = receiver.decrypt(&record).expect("decrypt");
            assert_eq!(content_type, ContentType::ApplicationData);
            assert_eq!(plaintext, b"aes payload");

            let mut tampered = record;
            let last = tampered.len() - 1;
            tampered[last] ^= 0x01;
            let mut fresh = RecordKeys::with_provider(provider, &key, &iv).expect("keys");
            assert!(fresh.decrypt(&tampered).is_err());
        }
    }
}
