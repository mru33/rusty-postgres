//! Fixed-width 256-bit integers and Montgomery modular arithmetic.
//!
//! Internal building blocks shared by the Ed25519 and P-256 implementations.
//! Values are little-endian arrays of four `u64` limbs. All modular
//! multiplication runs a fixed number of limb operations regardless of the
//! operand values.

use std::cmp::Ordering;

/// A 256-bit unsigned integer stored as four little-endian 64-bit limbs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct U256(pub [u64; 4]);

impl U256 {
    /// Zero.
    pub const ZERO: Self = Self([0, 0, 0, 0]);
    /// One.
    pub const ONE: Self = Self([1, 0, 0, 0]);
    /// Two.
    pub const TWO: Self = Self([2, 0, 0, 0]);

    /// Build from a single machine word.
    pub const fn from_u64(value: u64) -> Self {
        Self([value, 0, 0, 0])
    }

    /// Decode 32 little-endian bytes.
    pub fn from_le_bytes(bytes: &[u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        for (limb, chunk) in limbs.iter_mut().zip(bytes.chunks_exact(8)) {
            let mut word = [0u8; 8];
            word.copy_from_slice(chunk);
            *limb = u64::from_le_bytes(word);
        }
        Self(limbs)
    }

    /// Decode 32 big-endian bytes.
    pub fn from_be_bytes(bytes: &[u8; 32]) -> Self {
        let mut reversed = [0u8; 32];
        for (dst, src) in reversed.iter_mut().zip(bytes.iter().rev()) {
            *dst = *src;
        }
        Self::from_le_bytes(&reversed)
    }

    /// Encode as 32 little-endian bytes.
    pub fn to_le_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (chunk, limb) in out.chunks_exact_mut(8).zip(self.0.iter()) {
            chunk.copy_from_slice(&limb.to_le_bytes());
        }
        out
    }

    /// Encode as 32 big-endian bytes.
    pub fn to_be_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (chunk, limb) in out.chunks_exact_mut(8).zip(self.0.iter().rev()) {
            chunk.copy_from_slice(&limb.to_be_bytes());
        }
        out
    }

    /// True when every limb is zero.
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 4]
    }

    /// True when the least significant bit is set.
    pub fn is_odd(&self) -> bool {
        self.0[0] & 1 == 1
    }

    /// Bit `index` (0 is least significant), or 0 when out of range.
    pub fn bit(&self, index: usize) -> u8 {
        if index >= 256 {
            return 0;
        }
        ((self.0[index / 64] >> (index % 64)) & 1) as u8
    }

    /// Wrapping addition, returning the carry out of the top limb.
    pub fn add(&self, other: &Self) -> (Self, bool) {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let sum = self.0[i] as u128 + other.0[i] as u128 + carry;
            out[i] = sum as u64;
            carry = sum >> 64;
        }
        (Self(out), carry != 0)
    }

    /// Wrapping subtraction, returning the borrow out of the top limb.
    pub fn sub(&self, other: &Self) -> (Self, bool) {
        let mut out = [0u64; 4];
        let mut borrow = 0u64;
        for i in 0..4 {
            let (difference, borrow1) = self.0[i].overflowing_sub(other.0[i]);
            let (difference, borrow2) = difference.overflowing_sub(borrow);
            out[i] = difference;
            borrow = u64::from(borrow1 || borrow2);
        }
        (Self(out), borrow != 0)
    }

    /// Wrapping subtraction ignoring the borrow.
    pub fn wrapping_sub(&self, other: &Self) -> Self {
        self.sub(other).0
    }

    /// Logical right shift by `shift` bits (`shift` must be below 256).
    pub fn shr(&self, shift: usize) -> Self {
        if shift >= 256 {
            return Self::ZERO;
        }
        let words = shift / 64;
        let bits = shift % 64;
        let mut out = [0u64; 4];
        for i in 0..4 {
            if i + words < 4 {
                out[i] = self.0[i + words] >> bits;
                if bits > 0 && i + words + 1 < 4 {
                    out[i] |= self.0[i + words + 1] << (64 - bits);
                }
            }
        }
        Self(out)
    }

    /// Full 256x256 -> 512-bit product, as eight little-endian limbs.
    pub fn mul_wide(a: &Self, b: &Self) -> [u64; 8] {
        let mut out = [0u64; 8];
        for i in 0..4 {
            let mut carry = 0u128;
            for j in 0..4 {
                let sum = out[i + j] as u128 + (a.0[i] as u128) * (b.0[j] as u128) + carry;
                out[i + j] = sum as u64;
                carry = sum >> 64;
            }
            out[i + 4] = carry as u64;
        }
        out
    }

    /// Select `a` when `mask` is all ones and `b` when it is zero.
    pub fn select(mask: u64, a: &Self, b: &Self) -> Self {
        let mut out = [0u64; 4];
        for i in 0..4 {
            out[i] = b.0[i] ^ (mask & (a.0[i] ^ b.0[i]));
        }
        Self(out)
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        for i in (0..4).rev() {
            match self.0[i].cmp(&other.0[i]) {
                Ordering::Equal => continue,
                ordering => return ordering,
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Reduce an eight-limb value modulo `modulus` by binary long division.
///
/// `modulus` must be non-zero. Runs a fixed 512 iterations.
pub(crate) fn reduce_wide(value: &[u64; 8], modulus: &U256) -> U256 {
    let mut remainder = U256::ZERO;
    for i in (0..512).rev() {
        let bit = (value[i / 64] >> (i % 64)) & 1;
        let mut carry = bit;
        for limb in remainder.0.iter_mut() {
            let next = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = next;
        }
        let (difference, borrow) = remainder.sub(modulus);
        let take_difference = carry == 1 || !borrow;
        let mask = 0u64.wrapping_sub(u64::from(take_difference));
        remainder = U256::select(mask, &difference, &remainder);
    }
    remainder
}

/// A modulus together with the constants needed for Montgomery arithmetic.
///
/// The modulus must be odd. Values exchanged with [`Modulus::mul`] are in
/// Montgomery form (multiplied by `R = 2^256 mod m`); [`Modulus::to_mont`] and
/// [`Modulus::normalize`] convert.
#[derive(Clone, Debug)]
pub(crate) struct Modulus {
    /// The modulus itself, in normal form.
    pub m: U256,
    n0: u64,
    r2: U256,
    one: U256,
}

impl Modulus {
    /// Prepare Montgomery arithmetic for the odd modulus `m`.
    pub fn new(m: U256) -> Self {
        debug_assert!(m.is_odd(), "Montgomery modulus must be odd");
        let n0 = inverse_mod_2_64(m.0[0]).wrapping_neg();
        let mut one = U256::ONE;
        for _ in 0..256 {
            one = double_mod(&one, &m);
        }
        let mut r2 = U256::ONE;
        for _ in 0..512 {
            r2 = double_mod(&r2, &m);
        }
        Self { m, n0, r2, one }
    }

    /// Convert into Montgomery form.
    pub fn to_mont(&self, value: &U256) -> U256 {
        self.mul(value, &self.r2)
    }

    /// Convert out of Montgomery form.
    pub fn normalize(&self, value: &U256) -> U256 {
        self.mul(value, &U256::ONE)
    }

    /// Montgomery multiplication: `a * b * R^-1 mod m`.
    pub fn mul(&self, a: &U256, b: &U256) -> U256 {
        let mut t = [0u64; 9];
        t[..8].copy_from_slice(&U256::mul_wide(a, b));
        for i in 0..4 {
            let factor = t[i].wrapping_mul(self.n0);
            let mut carry = 0u128;
            for j in 0..4 {
                let sum = t[i + j] as u128 + (factor as u128) * (self.m.0[j] as u128) + carry;
                t[i + j] = sum as u64;
                carry = sum >> 64;
            }
            add_at(&mut t, i + 4, carry);
        }
        let mut result = U256([t[4], t[5], t[6], t[7]]);
        if t[8] != 0 || result >= self.m {
            result = result.wrapping_sub(&self.m);
        }
        result
    }

    /// Modular addition of two values below `m`.
    pub fn add(&self, a: &U256, b: &U256) -> U256 {
        let (sum, carry) = a.add(b);
        if carry || sum >= self.m {
            sum.wrapping_sub(&self.m)
        } else {
            sum
        }
    }

    /// Modular subtraction of two values below `m`.
    pub fn sub(&self, a: &U256, b: &U256) -> U256 {
        let (difference, borrow) = a.sub(b);
        if borrow {
            difference.add(&self.m).0
        } else {
            difference
        }
    }

    /// Modular negation.
    pub fn neg(&self, a: &U256) -> U256 {
        if a.is_zero() {
            U256::ZERO
        } else {
            self.m.wrapping_sub(a)
        }
    }

    /// Fixed-window exponentiation of a Montgomery-form base.
    ///
    /// Iterates over all 256 exponent bits and selects the result with masks,
    /// so the operation sequence does not depend on the exponent.
    pub fn pow(&self, base: &U256, exponent: &U256) -> U256 {
        let mut result = self.one;
        for i in (0..256).rev() {
            result = self.mul(&result, &result);
            let candidate = self.mul(&result, base);
            let mask = 0u64.wrapping_sub(u64::from(exponent.bit(i)));
            result = U256::select(mask, &candidate, &result);
        }
        result
    }

    /// Modular inverse by Fermat's little theorem (`m` must be prime).
    pub fn inv(&self, value: &U256) -> U256 {
        let (exponent, _) = self.m.sub(&U256::TWO);
        self.pow(value, &exponent)
    }
}

fn add_at(t: &mut [u64; 9], index: usize, value: u128) {
    let mut carry = value;
    let mut i = index;
    while carry != 0 && i < t.len() {
        let sum = t[i] as u128 + carry;
        t[i] = sum as u64;
        carry = sum >> 64;
        i += 1;
    }
}

fn double_mod(value: &U256, modulus: &U256) -> U256 {
    let (sum, carry) = value.add(value);
    if carry || &sum >= modulus {
        sum.wrapping_sub(modulus)
    } else {
        sum
    }
}

fn inverse_mod_2_64(value: u64) -> u64 {
    let mut inverse = value;
    for _ in 0..6 {
        inverse = inverse.wrapping_mul(2u64.wrapping_sub(value.wrapping_mul(inverse)));
    }
    inverse
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_product_of_max() {
        // (2^256 - 1)^2 = 2^512 - 2^257 + 1
        let max = U256([u64::MAX; 4]);
        let product = U256::mul_wide(&max, &max);
        assert_eq!(product[0], 1);
        assert_eq!(&product[1..4], &[0, 0, 0]);
        assert_eq!(product[4], 0xffff_ffff_ffff_fffe);
        for limb in &product[5..] {
            assert_eq!(*limb, u64::MAX);
        }
    }

    #[test]
    fn montgomery_roundtrip() {
        let modulus = Modulus::new(U256::from_u64(97));
        let value = U256::from_u64(42);
        let mont = modulus.to_mont(&value);
        assert_eq!(modulus.normalize(&mont), value);
        let product = modulus.mul(&mont, &modulus.to_mont(&U256::from_u64(5)));
        assert_eq!(modulus.normalize(&product), U256::from_u64(16));
    }

    #[test]
    fn reduce_wide_matches_remainder() {
        let modulus = U256::from_u64(1000);
        let value = [123_456_789u64, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(reduce_wide(&value, &modulus), U256::from_u64(789));
    }
}
