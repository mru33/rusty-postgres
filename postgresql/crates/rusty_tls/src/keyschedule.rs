//! The TLS 1.3 key schedule (RFC 8446 section 7.1) built on HKDF-SHA-256.

use rusty_crypto::{ct_eq, zeroize};

use crate::crypto_provider::{CryptoProvider, default_provider};
use crate::error::TlsError;
use crate::hash::{HashProvider, SHA256_PROVIDER};

/// Length of the SHA-256 transcript hash and of every SHA-256 traffic secret.
pub const HASH_LEN: usize = 32;
/// Length of a default (ChaCha20-Poly1305) traffic key.
pub const KEY_LEN: usize = 32;
/// Length of a TLS 1.3 record IV.
pub const IV_LEN: usize = 12;

/// HKDF-Expand-Label from RFC 8446 section 7.1 using SHA-256.
///
/// `secret` is the pseudorandom key, `label` the TLS label without the
/// `tls13 ` prefix, and `context` the (usually empty or a transcript hash)
/// context string.
pub fn hkdf_expand_label(
    secret: &[u8],
    label: &[u8],
    context: &[u8],
    length: usize,
) -> Result<Vec<u8>, TlsError> {
    hkdf_expand_label_with(&SHA256_PROVIDER, secret, label, context, length)
}

/// HKDF-Expand-Label with an explicit hash provider.
pub fn hkdf_expand_label_with(
    hash: &dyn HashProvider,
    secret: &[u8],
    label: &[u8],
    context: &[u8],
    length: usize,
) -> Result<Vec<u8>, TlsError> {
    if length > u16::MAX as usize {
        return Err(TlsError::Handshake(
            "HKDF output length does not fit in the TLS label".into(),
        ));
    }
    let mut full_label = Vec::with_capacity(6 + label.len());
    full_label.extend_from_slice(b"tls13 ");
    full_label.extend_from_slice(label);
    if full_label.len() > u8::MAX as usize || context.len() > u8::MAX as usize {
        return Err(TlsError::Handshake(
            "TLS label or context is too long".into(),
        ));
    }

    let mut info = Vec::with_capacity(4 + full_label.len() + context.len());
    info.extend_from_slice(&(length as u16).to_be_bytes());
    info.push(full_label.len() as u8);
    info.extend_from_slice(&full_label);
    info.push(context.len() as u8);
    info.extend_from_slice(context);

    hash.hkdf_expand(secret, &info, length)
}

/// Derive-Secret from RFC 8446 section 7.1 using SHA-256.
pub fn derive_secret(
    secret: &[u8],
    label: &[u8],
    transcript_hash: &[u8],
) -> Result<Vec<u8>, TlsError> {
    derive_secret_with(&SHA256_PROVIDER, secret, label, transcript_hash)
}

/// Derive-Secret with an explicit hash provider: expand `label` with the
/// transcript hash as context into one digest.
pub fn derive_secret_with(
    hash: &dyn HashProvider,
    secret: &[u8],
    label: &[u8],
    transcript_hash: &[u8],
) -> Result<Vec<u8>, TlsError> {
    hkdf_expand_label_with(hash, secret, label, transcript_hash, hash.hash_len())
}

/// A traffic secret together with the record key, IV and Finished key derived
/// from it.
#[derive(Clone)]
pub struct TrafficSecret {
    secret: Vec<u8>,
    key: Vec<u8>,
    iv: Vec<u8>,
    finished_key: Vec<u8>,
}

impl Drop for TrafficSecret {
    fn drop(&mut self) {
        zeroize(&mut self.secret);
        zeroize(&mut self.key);
        zeroize(&mut self.iv);
        zeroize(&mut self.finished_key);
    }
}

impl TrafficSecret {
    fn derive(
        provider: &'static dyn CryptoProvider,
        base_secret: &[u8],
        label: &[u8],
        transcript_hash: &[u8],
    ) -> Result<Self, TlsError> {
        let secret = derive_secret_with(provider.hash(), base_secret, label, transcript_hash)?;
        Self::from_secret(provider, secret)
    }

    pub(crate) fn from_secret(
        provider: &'static dyn CryptoProvider,
        secret: Vec<u8>,
    ) -> Result<Self, TlsError> {
        let hash = provider.hash();
        if secret.len() != hash.hash_len() {
            return Err(TlsError::Crypto(
                "traffic secret has the wrong length".into(),
            ));
        }
        let key = hkdf_expand_label_with(hash, &secret, b"key", b"", provider.key_len())?;
        let iv = hkdf_expand_label_with(hash, &secret, b"iv", b"", provider.iv_len())?;
        let finished_key =
            hkdf_expand_label_with(hash, &secret, b"finished", b"", hash.hash_len())?;
        Ok(Self {
            secret,
            key,
            iv,
            finished_key,
        })
    }

    /// The next generation of this secret after a KeyUpdate.
    pub(crate) fn next(&self, provider: &'static dyn CryptoProvider) -> Result<Self, TlsError> {
        let hash = provider.hash();
        let secret =
            hkdf_expand_label_with(hash, &self.secret, b"traffic upd", b"", hash.hash_len())?;
        Self::from_secret(provider, secret)
    }

    /// The raw traffic secret.
    pub fn secret(&self) -> &[u8] {
        &self.secret
    }

    /// The record key for this suite.
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// The record IV, XORed with the sequence number for every record.
    pub fn iv(&self) -> &[u8] {
        &self.iv
    }

    /// The key used to compute Finished verify data.
    pub fn finished_key(&self) -> &[u8] {
        &self.finished_key
    }
}

/// Handshake traffic secrets for both directions.
#[derive(Clone)]
pub struct HandshakeSecrets {
    client: TrafficSecret,
    server: TrafficSecret,
}

impl HandshakeSecrets {
    /// The client's handshake traffic secret (`c hs traffic`).
    pub fn client(&self) -> &TrafficSecret {
        &self.client
    }

    /// The server's handshake traffic secret (`s hs traffic`).
    pub fn server(&self) -> &TrafficSecret {
        &self.server
    }
}

/// Application traffic secrets for both directions plus the exporter secret.
#[derive(Clone)]
pub struct ApplicationSecrets {
    client: TrafficSecret,
    server: TrafficSecret,
    exporter_master_secret: Vec<u8>,
}

impl Drop for ApplicationSecrets {
    fn drop(&mut self) {
        zeroize(&mut self.exporter_master_secret);
    }
}

impl ApplicationSecrets {
    /// `client_application_traffic_secret_0` and its derived key material.
    pub fn client(&self) -> &TrafficSecret {
        &self.client
    }

    /// `server_application_traffic_secret_0` and its derived key material.
    pub fn server(&self) -> &TrafficSecret {
        &self.server
    }

    /// The exporter master secret (`exp master`).
    pub fn exporter_master_secret(&self) -> &[u8] {
        &self.exporter_master_secret
    }
}

/// The three stages of the TLS 1.3 key schedule.
///
/// The early secret folds in an optional pre-shared key, the handshake secret
/// mixes in the (EC)DHE shared secret, and the master secret is independent of
/// the handshake transcript. Every stage uses the hash of the negotiated
/// cipher suite.
#[derive(Clone)]
pub struct KeySchedule {
    hash: &'static dyn HashProvider,
    early_secret: Vec<u8>,
    handshake_secret: Vec<u8>,
    master_secret: Vec<u8>,
}

impl Drop for KeySchedule {
    fn drop(&mut self) {
        zeroize(&mut self.early_secret);
        zeroize(&mut self.handshake_secret);
        zeroize(&mut self.master_secret);
    }
}

impl KeySchedule {
    /// Run Extract for the early, handshake and master stages without a PSK,
    /// using SHA-256.
    ///
    /// `shared_secret` is the X25519 output. It must not be all zeros; callers
    /// check that before calling.
    pub fn new(shared_secret: &[u8]) -> Result<Self, TlsError> {
        Self::with_psk(None, shared_secret)
    }

    /// Run Extract for the early, handshake and master stages without a PSK,
    /// using SHA-256.
    pub fn with_psk(psk: Option<&[u8]>, shared_secret: &[u8]) -> Result<Self, TlsError> {
        Self::with_psk_and_hash(&SHA256_PROVIDER, psk, shared_secret)
    }

    /// Run Extract for the early, handshake and master stages.
    ///
    /// `psk` is the resumption pre-shared key, or `None` for a full handshake.
    /// `shared_secret` is the (EC)DHE output, or a zero string of the hash
    /// length when the connection uses `psk_ke` without (EC)DHE.
    pub fn with_psk_and_hash(
        hash: &'static dyn HashProvider,
        psk: Option<&[u8]>,
        shared_secret: &[u8],
    ) -> Result<Self, TlsError> {
        let zero_psk = vec![0u8; hash.hash_len()];
        let psk = psk.unwrap_or(&zero_psk);
        let empty_hash = hash.digest(b"");
        let early_secret = hash.hkdf_extract(&[], psk);
        let derived = derive_secret_with(hash, &early_secret, b"derived", &empty_hash)?;
        let handshake_secret = hash.hkdf_extract(&derived, shared_secret);
        let derived = derive_secret_with(hash, &handshake_secret, b"derived", &empty_hash)?;
        let master_secret = hash.hkdf_extract(&derived, &vec![0u8; hash.hash_len()]);
        Ok(Self {
            hash,
            early_secret,
            handshake_secret,
            master_secret,
        })
    }

    /// The hash provider used by this schedule.
    pub fn hash(&self) -> &'static dyn HashProvider {
        self.hash
    }

    /// The early secret, `HKDF-Extract(0, PSK)`.
    pub fn early_secret(&self) -> &[u8] {
        &self.early_secret
    }

    /// The handshake secret.
    pub fn handshake_secret(&self) -> &[u8] {
        &self.handshake_secret
    }

    /// The master secret.
    pub fn master_secret(&self) -> &[u8] {
        &self.master_secret
    }

    /// The resumption binder key (`res binder`) from the early secret.
    pub fn binder_key(&self) -> Result<Vec<u8>, TlsError> {
        let empty_hash = self.hash.digest(b"");
        derive_secret_with(self.hash, &self.early_secret, b"res binder", &empty_hash)
    }

    /// The Finished key used to authenticate a PSK binder.
    pub fn binder_finished_key(&self) -> Result<Vec<u8>, TlsError> {
        let binder_key = self.binder_key()?;
        hkdf_expand_label_with(
            self.hash,
            &binder_key,
            b"finished",
            b"",
            self.hash.hash_len(),
        )
    }

    /// The resumption master secret, derived from the transcript through the
    /// client's Finished.
    pub fn resumption_master_secret(&self, transcript_hash: &[u8]) -> Result<Vec<u8>, TlsError> {
        derive_secret_with(
            self.hash,
            &self.master_secret,
            b"res master",
            transcript_hash,
        )
    }

    /// Derive `c hs traffic` and `s hs traffic` using SHA-256.
    pub fn handshake_secrets(&self, transcript_hash: &[u8]) -> Result<HandshakeSecrets, TlsError> {
        self.handshake_secrets_with(default_provider(), transcript_hash)
    }

    /// Derive `c hs traffic` and `s hs traffic` for a cipher provider.
    pub fn handshake_secrets_with(
        &self,
        provider: &'static dyn CryptoProvider,
        transcript_hash: &[u8],
    ) -> Result<HandshakeSecrets, TlsError> {
        Ok(HandshakeSecrets {
            client: TrafficSecret::derive(
                provider,
                &self.handshake_secret,
                b"c hs traffic",
                transcript_hash,
            )?,
            server: TrafficSecret::derive(
                provider,
                &self.handshake_secret,
                b"s hs traffic",
                transcript_hash,
            )?,
        })
    }

    /// Derive the application traffic secrets using SHA-256.
    pub fn application_secrets(
        &self,
        transcript_hash: &[u8],
    ) -> Result<ApplicationSecrets, TlsError> {
        self.application_secrets_with(default_provider(), transcript_hash)
    }

    /// Derive the application traffic secrets for a cipher provider.
    pub fn application_secrets_with(
        &self,
        provider: &'static dyn CryptoProvider,
        transcript_hash: &[u8],
    ) -> Result<ApplicationSecrets, TlsError> {
        Ok(ApplicationSecrets {
            client: TrafficSecret::derive(
                provider,
                &self.master_secret,
                b"c ap traffic",
                transcript_hash,
            )?,
            server: TrafficSecret::derive(
                provider,
                &self.master_secret,
                b"s ap traffic",
                transcript_hash,
            )?,
            exporter_master_secret: derive_secret_with(
                provider.hash(),
                &self.master_secret,
                b"exp master",
                transcript_hash,
            )?,
        })
    }
}

/// Compute SHA-256 Finished verify data: HMAC over the transcript hash with
/// the Finished key.
pub fn finished_verify_data(
    finished_key: &[u8; HASH_LEN],
    transcript_hash: &[u8; HASH_LEN],
) -> [u8; HASH_LEN] {
    let bytes = SHA256_PROVIDER.hmac(finished_key, transcript_hash);
    let mut out = [0u8; HASH_LEN];
    out.copy_from_slice(&bytes);
    out
}

/// Compute Finished verify data with an explicit hash provider.
pub fn finished_verify_data_with(
    hash: &dyn HashProvider,
    finished_key: &[u8],
    transcript_hash: &[u8],
) -> Vec<u8> {
    hash.hmac(finished_key, transcript_hash)
}

/// Verify SHA-256 Finished verify data in constant time.
pub fn verify_finished(
    finished_key: &[u8; HASH_LEN],
    transcript_hash: &[u8; HASH_LEN],
    verify_data: &[u8],
) -> bool {
    let expected = finished_verify_data(finished_key, transcript_hash);
    ct_eq(&expected, verify_data)
}

/// Verify Finished verify data with an explicit hash provider in constant
/// time.
pub fn verify_finished_with(
    hash: &dyn HashProvider,
    finished_key: &[u8],
    transcript_hash: &[u8],
    verify_data: &[u8],
) -> bool {
    let expected = finished_verify_data_with(hash, finished_key, transcript_hash);
    ct_eq(&expected, verify_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_crypto::Sha256;
    use rusty_crypto::hex_decode;

    fn hex32(text: &str) -> [u8; 32] {
        let bytes = hex_decode(text).expect("valid hex");
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        out
    }

    // RFC 8448 section 3: early secret for a zero PSK.
    #[test]
    fn rfc8448_early_secret() {
        let schedule = KeySchedule::new(&[0u8; 32]).expect("schedule");
        assert_eq!(
            schedule.early_secret().to_vec(),
            hex32("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a").to_vec()
        );
    }

    // RFC 8448 section 3: Derive-Secret(early, "derived", "").
    #[test]
    fn rfc8448_derived_secret() {
        let empty_hash = Sha256::digest(b"");
        let early = hex32("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a");
        assert_eq!(
            derive_secret(&early, b"derived", &empty_hash)
                .expect("derive")
                .to_vec(),
            hex32("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba").to_vec()
        );
    }

    // RFC 8448 section 3: handshake and master secrets for the recorded ECDHE
    // input. Both are independent of the cipher suite.
    #[test]
    fn rfc8448_handshake_and_master_secrets() {
        let shared = hex32("8bd4054fb55b9d63fdfbacf9f04b9f0d35e6d63f537563efd46272900f89492d");
        let schedule = KeySchedule::new(&shared).expect("schedule");
        assert_eq!(
            schedule.handshake_secret().to_vec(),
            hex32("1dc826e93606aa6fdc0aadc12f741b01046aa6b99f691ed221a9f0ca043fbeac").to_vec()
        );
        assert_eq!(
            schedule.master_secret().to_vec(),
            hex32("18df06843d13a08bf2a449844c5f8a478001bc4d4c627984d5a41da8d0402919").to_vec()
        );
    }

    // RFC 8448 section 3: server handshake traffic secret and Finished key.
    #[test]
    fn rfc8448_server_handshake_traffic_and_finished_key() {
        let shared = hex32("8bd4054fb55b9d63fdfbacf9f04b9f0d35e6d63f537563efd46272900f89492d");
        let transcript = hex32("860c06edc07858ee8e78f0e7428c58edd6b43f2ca3e6e95f02ed063cf0e1cad8");
        let schedule = KeySchedule::new(&shared).expect("schedule");
        let secrets = schedule.handshake_secrets(&transcript).expect("secrets");
        assert_eq!(
            secrets.server().secret().to_vec(),
            hex32("b67b7d690cc16c4e75e54213cb2d37b4e9c912bcded9105d42befd59d391ad38").to_vec()
        );
        assert_eq!(
            secrets.server().finished_key().to_vec(),
            hex32("008d3b66f816ea559f96b537e885c31fc068bf492c652f01f288a1d8cdc19fc8").to_vec()
        );
        assert_ne!(secrets.client().secret(), secrets.server().secret());
    }

    #[test]
    fn expand_label_lengths() {
        let secret = [7u8; 32];
        assert_eq!(
            hkdf_expand_label(&secret, b"key", b"", 32).unwrap().len(),
            32
        );
        assert_eq!(
            hkdf_expand_label(&secret, b"iv", b"", 12).unwrap().len(),
            12
        );
        assert_ne!(
            hkdf_expand_label(&secret, b"key", b"", 32).unwrap(),
            hkdf_expand_label(&secret, b"iv", b"", 32).unwrap()
        );
    }

    #[test]
    fn application_secrets_are_distinct() {
        let shared = [3u8; 32];
        let transcript = [4u8; 32];
        let schedule = KeySchedule::new(&shared).expect("schedule");
        let secrets = schedule.application_secrets(&transcript).expect("secrets");
        assert_ne!(secrets.client().secret(), secrets.server().secret());
        assert_ne!(secrets.client().key(), secrets.server().key());
        assert_ne!(secrets.client().iv(), secrets.server().iv());
        assert_eq!(secrets.exporter_master_secret().len(), HASH_LEN);
    }

    #[test]
    fn finished_verification_accepts_only_matching_data() {
        let finished_key = [9u8; 32];
        let transcript = [11u8; 32];
        let verify = finished_verify_data(&finished_key, &transcript);
        assert!(verify_finished(&finished_key, &transcript, &verify));

        let mut tampered = verify;
        tampered[0] ^= 1;
        assert!(!verify_finished(&finished_key, &transcript, &tampered));
        assert!(!verify_finished(&finished_key, &[12u8; 32], &verify));
        assert!(!verify_finished(&finished_key, &transcript, &verify[..31]));
    }

    #[test]
    fn schedule_is_deterministic() {
        let schedule = KeySchedule::new(&[1u8; 32]).expect("schedule");
        let other = KeySchedule::new(&[1u8; 32]).expect("schedule");
        assert_eq!(schedule.handshake_secret(), other.handshake_secret());
        assert_eq!(schedule.master_secret(), other.master_secret());
        let different = KeySchedule::new(&[2u8; 32]).expect("schedule");
        assert_ne!(schedule.handshake_secret(), different.handshake_secret());
        assert_ne!(schedule.master_secret(), different.master_secret());
    }

    #[test]
    fn sha384_traffic_secret_lengths() {
        let provider = &crate::crypto_provider::AES_256_GCM_PROVIDER;
        let schedule =
            KeySchedule::with_psk_and_hash(provider.hash(), None, &[0u8; 48]).expect("schedule");
        assert_eq!(schedule.handshake_secret().len(), 48);
        let secrets = schedule
            .handshake_secrets_with(provider, &[1u8; 48])
            .expect("secrets");
        assert_eq!(secrets.server().secret().len(), 48);
        assert_eq!(secrets.server().key().len(), 32);
        assert_eq!(secrets.server().iv().len(), 12);
        assert_eq!(secrets.server().finished_key().len(), 48);
    }

    #[test]
    fn sha384_schedule_differs_from_sha256() {
        let sha256 = KeySchedule::with_psk_and_hash(&SHA256_PROVIDER, None, &[0u8; 32])
            .expect("sha256 schedule");
        let sha384 =
            KeySchedule::with_psk_and_hash(&crate::hash::SHA384_PROVIDER, None, &[0u8; 48])
                .expect("sha384 schedule");
        assert_ne!(sha256.handshake_secret(), sha384.handshake_secret());
        assert_ne!(sha256.master_secret(), sha384.master_secret());
    }
}
