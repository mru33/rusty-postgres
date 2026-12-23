//! Hostile-input tests for the TLS record layer: truncation, bad MACs,
//! oversized lengths, replayed/reordered records and forbidden inner types.

use rusty_tls::{
    CHACHA20_POLY1305_PROVIDER, ContentType, CryptoProvider, MAX_CIPHERTEXT_LEN, MAX_PLAINTEXT_LEN,
    RecordKeys, TlsError,
};

fn pair() -> (RecordKeys, RecordKeys) {
    let key = [0x42u8; 32];
    let iv = [0x24u8; 12];
    (
        RecordKeys::new(&key, &iv).expect("sender"),
        RecordKeys::new(&key, &iv).expect("receiver"),
    )
}

fn is_record_error(error: &TlsError) -> bool {
    matches!(error, TlsError::Handshake(_) | TlsError::Crypto(_))
}

#[test]
fn truncated_records_are_rejected() {
    let (mut sender, mut receiver) = pair();
    let record = sender
        .encrypt(ContentType::ApplicationData, b"hello record layer")
        .expect("encrypt");
    for length in 0..record.len() {
        assert!(
            receiver.decrypt(&record[..length]).is_err(),
            "accepted a record truncated to {length} bytes"
        );
    }
    // The intact record still decrypts, so the rejections were not a broken key.
    assert!(receiver.decrypt(&record).is_ok());
}

#[test]
fn bad_mac_is_rejected() {
    let (mut sender, mut receiver) = pair();
    let mut record = sender
        .encrypt(ContentType::ApplicationData, b"authentic")
        .expect("encrypt");
    let last = record.len() - 1;
    record[last] ^= 0x01;
    assert!(matches!(
        receiver.decrypt(&record),
        Err(TlsError::Crypto(_))
    ));
}

#[test]
fn tampered_ciphertext_is_rejected() {
    let (mut sender, mut receiver) = pair();
    let mut record = sender
        .encrypt(ContentType::ApplicationData, b"authentic")
        .expect("encrypt");
    record[7] ^= 0x80;
    assert!(receiver.decrypt(&record).is_err());
}

#[test]
fn oversized_length_is_rejected() {
    let (_, mut receiver) = pair();
    let mut header = vec![23u8, 0x03, 0x03];
    header.extend_from_slice(&((MAX_CIPHERTEXT_LEN + 1) as u16).to_be_bytes());
    header.extend(std::iter::repeat_n(0u8, 64));
    assert!(matches!(
        receiver.decrypt(&header),
        Err(TlsError::RecordOverflow)
    ));
}

#[test]
fn length_mismatch_is_rejected() {
    let (mut sender, mut receiver) = pair();
    let mut record = sender
        .encrypt(ContentType::ApplicationData, b"data")
        .expect("encrypt");
    // Claim one byte more than was sent.
    let length = u16::from_be_bytes([record[3], record[4]]) + 1;
    record[3..5].copy_from_slice(&length.to_be_bytes());
    assert!(is_record_error(&receiver.decrypt(&record).unwrap_err()));
}

#[test]
fn wrong_outer_type_and_version_are_rejected() {
    let (mut sender, mut receiver) = pair();
    let record = sender
        .encrypt(ContentType::ApplicationData, b"data")
        .expect("encrypt");

    let mut wrong_type = record.clone();
    wrong_type[0] = ContentType::Handshake.as_u8();
    assert!(is_record_error(&receiver.decrypt(&wrong_type).unwrap_err()));

    let mut wrong_version = record.clone();
    wrong_version[1] = 0x03;
    wrong_version[2] = 0x01;
    assert!(is_record_error(
        &receiver.decrypt(&wrong_version).unwrap_err()
    ));
}

#[test]
fn replayed_record_is_rejected() {
    let (mut sender, mut receiver) = pair();
    let record = sender
        .encrypt(ContentType::ApplicationData, b"once")
        .expect("encrypt");
    assert!(receiver.decrypt(&record).is_ok());
    // The sequence number advanced, so the same bytes no longer authenticate.
    assert!(receiver.decrypt(&record).is_err());
}

#[test]
fn reordered_records_are_rejected() {
    let (mut sender, mut receiver) = pair();
    let first = sender
        .encrypt(ContentType::ApplicationData, b"first")
        .expect("encrypt");
    let second = sender
        .encrypt(ContentType::ApplicationData, b"second")
        .expect("encrypt");
    assert!(receiver.decrypt(&second).is_err());
    assert!(receiver.decrypt(&first).is_ok());
}

#[test]
fn oversized_plaintext_is_rejected_before_encryption() {
    let (mut sender, _) = pair();
    let oversized = vec![0u8; MAX_PLAINTEXT_LEN + 1];
    assert!(matches!(
        sender.encrypt(ContentType::ApplicationData, &oversized),
        Err(TlsError::RecordOverflow)
    ));
}

#[test]
fn encrypted_change_cipher_spec_is_rejected() {
    // Renegotiation-style CCS after the handshake must not be accepted inside
    // an encrypted record (RFC 8446 section 5).
    let key = [0x42u8; 32];
    let iv = [0x24u8; 12];
    let header = [23u8, 0x03, 0x03, 0, 17];
    let inner = [ContentType::ChangeCipherSpec.as_u8()];
    let ciphertext = CHACHA20_POLY1305_PROVIDER
        .seal(&key, &iv, &header, &inner)
        .expect("seal");
    let mut record = header.to_vec();
    record.extend_from_slice(&ciphertext);
    let mut receiver = RecordKeys::new(&key, &iv).expect("receiver");
    assert!(is_record_error(&receiver.decrypt(&record).unwrap_err()));
}

#[test]
fn empty_inner_plaintext_is_rejected() {
    let key = [0x42u8; 32];
    let iv = [0x24u8; 12];
    let header = [23u8, 0x03, 0x03, 0, 16];
    let ciphertext = CHACHA20_POLY1305_PROVIDER
        .seal(&key, &iv, &header, &[])
        .expect("seal");
    let mut record = header.to_vec();
    record.extend_from_slice(&ciphertext);
    let mut receiver = RecordKeys::new(&key, &iv).expect("receiver");
    assert!(is_record_error(&receiver.decrypt(&record).unwrap_err()));
}

#[test]
fn unknown_inner_content_type_is_rejected() {
    let key = [0x42u8; 32];
    let iv = [0x24u8; 12];
    let header = [23u8, 0x03, 0x03, 0, 17];
    let ciphertext = CHACHA20_POLY1305_PROVIDER
        .seal(&key, &iv, &header, &[0xfe])
        .expect("seal");
    let mut record = header.to_vec();
    record.extend_from_slice(&ciphertext);
    let mut receiver = RecordKeys::new(&key, &iv).expect("receiver");
    assert!(is_record_error(&receiver.decrypt(&record).unwrap_err()));
}
