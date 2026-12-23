//! RSA signature verification (PKCS#1 v1.5 and PSS, RFC 8017).
//!
//! Only public-key operations are implemented: verification needs nothing
//! secret, so the modular exponentiation is a plain square-and-multiply over
//! the public exponent and makes no constant-time claim. Private-key signing
//! is deliberately absent.

use crate::{CryptoError, DerReader, Sha1, Sha256, Sha384, Sha512, ct_eq};

fn invalid(reason: impl Into<String>) -> CryptoError {
    CryptoError::InvalidInput(reason.into())
}

/// Hash function used by an RSA signature scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RsaHash {
    /// SHA-1, legacy only.
    Sha1,
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl RsaHash {
    fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => Sha1::digest(data).to_vec(),
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
            Self::Sha512 => Sha512::digest(data).to_vec(),
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// The DER-encoded `DigestInfo` prefix for PKCS#1 v1.5, without the digest.
    fn digest_info_prefix(self) -> &'static [u8] {
        match self {
            Self::Sha1 => &[
                0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04,
                0x14,
            ],
            Self::Sha256 => &[
                0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x01, 0x05, 0x00, 0x04, 0x20,
            ],
            Self::Sha384 => &[
                0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x02, 0x05, 0x00, 0x04, 0x30,
            ],
            Self::Sha512 => &[
                0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x03, 0x05, 0x00, 0x04, 0x40,
            ],
        }
    }
}

/// An RSA public key.
///
/// `modulus` and `exponent` are big-endian unsigned integers without leading
/// zero bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RsaPublicKey {
    modulus: Vec<u8>,
    exponent: Vec<u8>,
}

impl RsaPublicKey {
    /// Parse a PKCS#1 `RSAPublicKey ::= SEQUENCE { modulus, publicExponent }`.
    ///
    /// This is the contents of the subjectPublicKey bit string of an
    /// `rsaEncryption` SubjectPublicKeyInfo.
    pub fn from_der(der: &[u8]) -> Result<Self, CryptoError> {
        let mut outer = DerReader::new(der);
        let sequence = outer.expect(0x30)?;
        outer.finish()?;
        let mut reader = DerReader::new(sequence);
        let modulus = trim_leading_zeros(reader.expect(0x02)?);
        let exponent = trim_leading_zeros(reader.expect(0x02)?);
        reader.finish()?;
        if modulus.is_empty() || exponent.is_empty() {
            return Err(invalid("RSA key components must not be empty"));
        }
        if modulus.last().is_some_and(|byte| byte & 1 == 0) {
            return Err(invalid("RSA modulus must be odd"));
        }
        Ok(Self {
            modulus: modulus.to_vec(),
            exponent: exponent.to_vec(),
        })
    }

    /// The big-endian modulus.
    pub fn modulus(&self) -> &[u8] {
        &self.modulus
    }

    /// The big-endian public exponent.
    pub fn exponent(&self) -> &[u8] {
        &self.exponent
    }

    /// Verify a PKCS#1 v1.5 signature (RFC 8017 section 8.2.2).
    ///
    /// Returns [`CryptoError::AuthenticationFailed`] when the encoded message
    /// does not carry the expected digest, and [`CryptoError::InvalidLength`]
    /// when the signature size does not match the modulus.
    pub fn verify_pkcs1(
        &self,
        hash: RsaHash,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), CryptoError> {
        let encoded = self.public_operation(signature)?;
        let digest = hash.digest(message);
        let mut expected = hash.digest_info_prefix().to_vec();
        expected.extend_from_slice(&digest);

        // EM = 0x00 || 0x01 || 0xff.. || 0x00 || DigestInfo
        if encoded.len() < expected.len() + 11 || encoded[0] != 0x00 || encoded[1] != 0x01 {
            return Err(CryptoError::AuthenticationFailed);
        }
        let mut index = 2;
        while index < encoded.len() && encoded[index] == 0xff {
            index += 1;
        }
        // At least eight 0xff bytes are required by the standard.
        if index < 10 || index >= encoded.len() || encoded[index] != 0x00 {
            return Err(CryptoError::AuthenticationFailed);
        }
        if !ct_eq(&encoded[index + 1..], &expected) {
            return Err(CryptoError::AuthenticationFailed);
        }
        Ok(())
    }

    /// Verify a PSS signature with salt length equal to the hash length
    /// (RFC 8017 section 8.1.2), the parameter set used by TLS 1.3.
    pub fn verify_pss(
        &self,
        hash: RsaHash,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), CryptoError> {
        let encoded = self.public_operation(signature)?;
        let modulus_bits = bit_length(&limbs_from_be(&self.modulus));
        let em_bits = modulus_bits
            .checked_sub(1)
            .ok_or_else(|| invalid("RSA modulus is too small"))?;
        let em_len = em_bits.div_ceil(8);
        if encoded.len() < em_len {
            return Err(CryptoError::AuthenticationFailed);
        }
        let em = &encoded[encoded.len() - em_len..];

        let hash_len = hash.len();
        let salt_len = hash_len;
        if em_len < hash_len + salt_len + 2 {
            return Err(CryptoError::AuthenticationFailed);
        }
        if em[em_len - 1] != 0xbc {
            return Err(CryptoError::AuthenticationFailed);
        }
        let db_len = em_len - hash_len - 1;
        let masked_db = &em[..db_len];
        let h = &em[db_len..db_len + hash_len];

        let top_bits = 8 * em_len - em_bits;
        if top_bits > 0 && masked_db[0] >> (8 - top_bits) != 0 {
            return Err(CryptoError::AuthenticationFailed);
        }

        let db_mask = mgf1(hash, h, db_len);
        let mut db = vec![0u8; db_len];
        for ((slot, masked), mask) in db.iter_mut().zip(masked_db).zip(db_mask) {
            *slot = masked ^ mask;
        }
        if top_bits > 0 {
            db[0] &= 0xff >> top_bits;
        }

        let padding_len = db_len - salt_len - 1;
        if db[..padding_len].iter().any(|&byte| byte != 0) || db[padding_len] != 0x01 {
            return Err(CryptoError::AuthenticationFailed);
        }
        let salt = &db[db_len - salt_len..];

        let mut combined = vec![0u8; 8];
        combined.extend_from_slice(&hash.digest(message));
        combined.extend_from_slice(salt);
        let expected = hash.digest(&combined);
        if !ct_eq(&expected, h) {
            return Err(CryptoError::AuthenticationFailed);
        }
        Ok(())
    }

    /// Raw RSA public operation: `signature^exponent mod modulus`, returned as
    /// a big-endian integer of exactly `modulus.len()` bytes.
    fn public_operation(&self, signature: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let modulus = limbs_from_be(&self.modulus);
        if modulus.is_empty() {
            return Err(invalid("RSA modulus must not be empty"));
        }
        if signature.len() != self.modulus.len() {
            return Err(CryptoError::InvalidLength);
        }
        let signature = limbs_from_be(signature);
        if compare(&signature, &modulus) != std::cmp::Ordering::Less {
            return Err(invalid("RSA signature representative is out of range"));
        }
        let exponent = limbs_from_be(&self.exponent);
        let montgomery = Montgomery::new(modulus);
        let result = montgomery.pow(&signature, &exponent);
        limbs_to_be(&result, self.modulus.len())
    }
}

fn trim_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes
        .iter()
        .position(|&byte| byte != 0)
        .unwrap_or(bytes.len());
    &bytes[first..]
}

fn mgf1(hash: RsaHash, seed: &[u8], length: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(length);
    let mut counter = 0u32;
    while out.len() < length {
        let mut input = seed.to_vec();
        input.extend_from_slice(&counter.to_be_bytes());
        out.extend_from_slice(&hash.digest(&input));
        counter = counter.wrapping_add(1);
    }
    out.truncate(length);
    out
}

// ---------------------------------------------------------------------------
// Fixed-width unsigned integers and Montgomery arithmetic
// ---------------------------------------------------------------------------

/// Little-endian 64-bit limbs without high zero limbs.
type Limbs = Vec<u64>;

fn normalize(mut limbs: Limbs) -> Limbs {
    while limbs.len() > 1 && limbs.last() == Some(&0) {
        limbs.pop();
    }
    if limbs.is_empty() {
        limbs.push(0);
    }
    limbs
}

fn limbs_from_be(bytes: &[u8]) -> Limbs {
    let bytes = trim_leading_zeros(bytes);
    let mut limbs = Vec::with_capacity(bytes.len().div_ceil(8));
    let mut index = bytes.len();
    while index > 0 {
        let start = index.saturating_sub(8);
        let mut limb = 0u64;
        for &byte in &bytes[start..index] {
            limb = (limb << 8) | u64::from(byte);
        }
        limbs.push(limb);
        index = start;
    }
    normalize(limbs)
}

fn limbs_to_be(limbs: &[u64], length: usize) -> Result<Vec<u8>, CryptoError> {
    let mut out = vec![0u8; length];
    for (index, &limb) in limbs.iter().enumerate() {
        for byte_index in 0..8 {
            let byte = (limb >> (8 * byte_index)) as u8;
            let position = index * 8 + byte_index;
            if position >= length {
                if byte != 0 {
                    return Err(invalid("RSA integer does not fit the modulus"));
                }
            } else {
                out[length - 1 - position] = byte;
            }
        }
    }
    Ok(out)
}

fn bit_length(limbs: &[u64]) -> usize {
    match limbs.iter().rposition(|&limb| limb != 0) {
        None => 0,
        Some(index) => index * 64 + (64 - limbs[index].leading_zeros() as usize),
    }
}

fn compare(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let a = normalize(a.to_vec());
    let b = normalize(b.to_vec());
    for index in (0..a.len().max(b.len())).rev() {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// `a - b` for `a >= b`, returning exactly `a.len()` limbs.
fn subtract(a: &[u64], b: &[u64]) -> Limbs {
    let mut out = vec![0u64; a.len()];
    let mut borrow = 0u64;
    for index in 0..a.len() {
        let (difference, borrow1) = a[index].overflowing_sub(b.get(index).copied().unwrap_or(0));
        let (difference, borrow2) = difference.overflowing_sub(borrow);
        out[index] = difference;
        borrow = u64::from(borrow1 || borrow2);
    }
    normalize(out)
}

/// `2*x mod n` for `x < n`.
fn double_mod(x: &[u64], n: &[u64]) -> Limbs {
    let mut out = vec![0u64; n.len()];
    let mut carry = 0u64;
    for (index, slot) in out.iter_mut().enumerate() {
        let value = x.get(index).copied().unwrap_or(0);
        *slot = (value << 1) | carry;
        carry = value >> 63;
    }
    if carry != 0 || compare(&out, n) != std::cmp::Ordering::Less {
        subtract(&out, n)
    } else {
        normalize(out)
    }
}

/// Inverse of an odd number modulo `2^64` (Newton iteration).
fn inverse_mod_2_64(value: u64) -> u64 {
    let mut inverse = value;
    for _ in 0..6 {
        inverse = inverse.wrapping_mul(2u64.wrapping_sub(value.wrapping_mul(inverse)));
    }
    inverse
}

struct Montgomery {
    n: Limbs,
    n0: u64,
    r2: Limbs,
    k: usize,
}

impl Montgomery {
    fn new(n: Limbs) -> Self {
        let k = n.len();
        let n0 = inverse_mod_2_64(n[0]).wrapping_neg();
        // R mod n, then square it, by repeated doubling.
        let mut r = vec![0u64; k];
        r[0] = 1;
        for _ in 0..(64 * k) {
            r = double_mod(&r, &n);
        }
        let mut r2 = r;
        for _ in 0..(64 * k) {
            r2 = double_mod(&r2, &n);
        }
        Self { n, n0, r2, k }
    }

    fn mul(&self, a: &[u64], b: &[u64]) -> Limbs {
        let k = self.k;
        let mut t = vec![0u64; 2 * k + 1];
        for i in 0..k {
            let mut carry = 0u128;
            for j in 0..k {
                let sum = t[i + j] as u128 + a[i] as u128 * b[j] as u128 + carry;
                t[i + j] = sum as u64;
                carry = sum >> 64;
            }
            t[i + k] = carry as u64;
        }
        for i in 0..k {
            let m = t[i].wrapping_mul(self.n0);
            let mut carry = 0u128;
            for j in 0..k {
                let sum = t[i + j] as u128 + m as u128 * self.n[j] as u128 + carry;
                t[i + j] = sum as u64;
                carry = sum >> 64;
            }
            let mut index = i + k;
            while carry != 0 {
                let sum = t[index] as u128 + carry;
                t[index] = sum as u64;
                carry = sum >> 64;
                index += 1;
            }
        }
        // REDC can produce a value in [n, 2n) with a set bit above k limbs, so
        // keep the extra limb until after the conditional subtraction.
        let mut result = normalize(t[k..2 * k + 1].to_vec());
        if compare(&result, &self.n) != std::cmp::Ordering::Less {
            result = subtract(&result, &self.n);
        }
        result
    }

    fn to_montgomery(&self, value: &[u64]) -> Limbs {
        self.mul(value, &self.r2)
    }

    fn reduce(&self, value: &[u64]) -> Limbs {
        let mut one = vec![0u64; self.k];
        one[0] = 1;
        self.mul(value, &one)
    }

    fn pow(&self, base: &[u64], exponent: &[u64]) -> Limbs {
        let base = self.to_montgomery(base);
        let mut one = vec![0u64; self.k];
        one[0] = 1;
        let mut result = self.to_montgomery(&one);
        let bits = bit_length(exponent);
        for bit in (0..bits).rev() {
            result = self.mul(&result, &result);
            if (exponent[bit / 64] >> (bit % 64)) & 1 == 1 {
                result = self.mul(&result, &base);
            }
        }
        self.reduce(&result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn montgomery_matches_small_modular_exponentiation() {
        // 4^13 mod 497 = 445, a classic worked example.
        let montgomery = Montgomery::new(vec![497]);
        assert_eq!(montgomery.pow(&[4], &[13]), vec![445]);
    }

    #[test]
    fn limb_encoding_roundtrips() {
        let value: Vec<u8> = (0..33).map(|index| index as u8 + 1).collect();
        let limbs = limbs_from_be(&value);
        assert_eq!(limbs_to_be(&limbs, value.len()).unwrap(), value);
    }

    #[test]
    fn parsing_rejects_even_modulus() {
        // SEQUENCE { INTEGER 4, INTEGER 3 }
        let der = [0x30, 0x06, 0x02, 0x01, 0x04, 0x02, 0x01, 0x03];
        assert!(RsaPublicKey::from_der(&der).is_err());
    }
}
