//! Arithmetic in the prime field GF(2^255 - 19).
//!
//! Field elements use five 51-bit limbs in little-endian order. Limbs are
//! allowed to be slightly larger than 2^51 between operations; every operation
//! reduces the result again. Addition, subtraction, multiplication and
//! inversion all run in time independent of the limb values.

const MASK: u64 = (1 << 51) - 1;
const MASK_WIDE: u128 = MASK as u128;

/// An element of GF(2^255 - 19).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FieldElement([u64; 5]);

impl FieldElement {
    pub(crate) const ZERO: Self = Self([0, 0, 0, 0, 0]);
    pub(crate) const ONE: Self = Self([1, 0, 0, 0, 0]);

    /// Load a field element from 32 little-endian bytes.
    ///
    /// The most significant bit of the last byte is ignored, as RFC 7748
    /// requires for curve points and scalars.
    pub(crate) fn from_bytes(bytes: &[u8; 32]) -> Self {
        let load = |offset: usize| -> u64 {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[offset..offset + 8]);
            u64::from_le_bytes(word)
        };
        Self([
            load(0) & MASK,
            (load(6) >> 3) & MASK,
            (load(12) >> 6) & MASK,
            (load(19) >> 1) & MASK,
            (load(24) >> 12) & MASK,
        ])
    }

    /// Serialize to 32 little-endian bytes, fully reduced modulo the prime.
    pub(crate) fn to_bytes(self) -> [u8; 32] {
        let limbs = self.canonical();
        let mut out = [0u8; 32];
        let mut accumulator: u128 = 0;
        let mut bits = 0u32;
        let mut index = 0usize;
        for limb in limbs {
            accumulator |= (limb as u128) << bits;
            bits += 51;
            while bits >= 8 {
                out[index] = accumulator as u8;
                index += 1;
                accumulator >>= 8;
                bits -= 8;
            }
        }
        if index < out.len() {
            out[index] = accumulator as u8;
        }
        out
    }

    /// Bring the limbs into canonical range `[0, p)`.
    fn canonical(self) -> [u64; 5] {
        let mut h = [
            self.0[0] as u128,
            self.0[1] as u128,
            self.0[2] as u128,
            self.0[3] as u128,
            self.0[4] as u128,
        ];
        for _ in 0..4 {
            for i in 0..4 {
                let carry = h[i] >> 51;
                h[i + 1] += carry;
                h[i] &= MASK_WIDE;
            }
            let carry = h[4] >> 51;
            h[4] &= MASK_WIDE;
            h[0] += carry * 19;
        }
        // Conditional subtraction of p: q is 1 exactly when h >= p.
        let mut q = (h[0] + 19) >> 51;
        for limb in &h[1..] {
            q = (limb + q) >> 51;
        }
        h[0] += 19 * q;
        for i in 0..4 {
            let carry = h[i] >> 51;
            h[i + 1] += carry;
            h[i] &= MASK_WIDE;
        }
        h[4] &= MASK_WIDE;
        [
            h[0] as u64,
            h[1] as u64,
            h[2] as u64,
            h[3] as u64,
            h[4] as u64,
        ]
    }

    fn from_wide(h: [u128; 5]) -> Self {
        let mut h = h;
        for _ in 0..3 {
            for i in 0..4 {
                let carry = h[i] >> 51;
                h[i + 1] += carry;
                h[i] &= MASK_WIDE;
            }
            let carry = h[4] >> 51;
            h[4] &= MASK_WIDE;
            h[0] += carry * 19;
        }
        Self([
            h[0] as u64,
            h[1] as u64,
            h[2] as u64,
            h[3] as u64,
            h[4] as u64,
        ])
    }

    pub(crate) fn add(self, other: Self) -> Self {
        let mut h = [0u128; 5];
        for (index, slot) in h.iter_mut().enumerate() {
            *slot = self.0[index] as u128 + other.0[index] as u128;
        }
        Self::from_wide(h)
    }

    pub(crate) fn sub(self, other: Self) -> Self {
        // Add 2p before subtracting so every limb stays non-negative.
        let h = [
            self.0[0] as u128 + 0x000F_FFFF_FFFF_FFDA - other.0[0] as u128,
            self.0[1] as u128 + 0x000F_FFFF_FFFF_FFFE - other.0[1] as u128,
            self.0[2] as u128 + 0x000F_FFFF_FFFF_FFFE - other.0[2] as u128,
            self.0[3] as u128 + 0x000F_FFFF_FFFF_FFFE - other.0[3] as u128,
            self.0[4] as u128 + 0x000F_FFFF_FFFF_FFFE - other.0[4] as u128,
        ];
        Self::from_wide(h)
    }

    pub(crate) fn mul(self, other: Self) -> Self {
        let f = self.0.map(u128::from);
        let g = other.0.map(u128::from);
        let h = [
            f[0] * g[0] + 19 * (f[1] * g[4] + f[2] * g[3] + f[3] * g[2] + f[4] * g[1]),
            f[0] * g[1] + f[1] * g[0] + 19 * (f[2] * g[4] + f[3] * g[3] + f[4] * g[2]),
            f[0] * g[2] + f[1] * g[1] + f[2] * g[0] + 19 * (f[3] * g[4] + f[4] * g[3]),
            f[0] * g[3] + f[1] * g[2] + f[2] * g[1] + f[3] * g[0] + 19 * (f[4] * g[4]),
            f[0] * g[4] + f[1] * g[3] + f[2] * g[2] + f[3] * g[1] + f[4] * g[0],
        ];
        Self::from_wide(h)
    }

    pub(crate) fn square(self) -> Self {
        self.mul(self)
    }

    pub(crate) fn mul_small(self, scalar: u64) -> Self {
        let scalar = scalar as u128;
        let mut h = [0u128; 5];
        for (index, slot) in h.iter_mut().enumerate() {
            *slot = self.0[index] as u128 * scalar;
        }
        Self::from_wide(h)
    }

    fn pow(self, exponent: &[u8; 32]) -> Self {
        let mut result = Self::ONE;
        for byte in exponent.iter().rev() {
            for bit in (0..8).rev() {
                result = result.square();
                if (byte >> bit) & 1 == 1 {
                    result = result.mul(self);
                }
            }
        }
        result
    }

    pub(crate) fn invert(self) -> Self {
        // p - 2 = 2^255 - 21.
        let mut exponent = [0xffu8; 32];
        exponent[0] = 0xeb;
        exponent[31] = 0x7f;
        self.pow(&exponent)
    }

    /// Swap `a` and `b` when `swap` is 1, leave them when it is 0, without
    /// branching on `swap`.
    pub(crate) fn conditional_swap(a: &mut Self, b: &mut Self, swap: u64) {
        let mask = 0u64.wrapping_sub(swap);
        for index in 0..5 {
            let difference = mask & (a.0[index] ^ b.0[index]);
            a.0[index] ^= difference;
            b.0[index] ^= difference;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(value: u64) -> FieldElement {
        FieldElement([value, 0, 0, 0, 0])
    }

    #[test]
    fn byte_roundtrip() {
        let mut bytes = [0u8; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let element = FieldElement::from_bytes(&bytes);
        let mut expected = bytes;
        expected[31] &= 0x7f;
        assert_eq!(element.to_bytes(), expected);
    }

    #[test]
    fn p_is_zero() {
        // p = 2^255 - 19 encoded as bytes.
        let mut bytes = [0xffu8; 32];
        bytes[0] = 0xed;
        bytes[31] = 0x7f;
        let element = FieldElement::from_bytes(&bytes);
        assert_eq!(element.to_bytes(), [0u8; 32]);
    }

    #[test]
    fn one_roundtrip() {
        let mut bytes = [0u8; 32];
        bytes[0] = 1;
        assert_eq!(FieldElement::from_bytes(&bytes).to_bytes(), bytes);
    }

    #[test]
    fn add_and_sub_are_inverse() {
        let a = element(123_456_789);
        let b = element(987_654_321);
        assert_eq!((a.add(b)).sub(b).to_bytes(), a.to_bytes());
        assert_eq!((a.sub(b)).add(b).to_bytes(), a.to_bytes());
    }

    #[test]
    fn multiplication_identity() {
        let a = element(0x1234_5678_9abc);
        assert_eq!(a.mul(FieldElement::ONE).to_bytes(), a.to_bytes());
        assert_eq!(a.mul(FieldElement::ZERO).to_bytes(), [0u8; 32]);
    }

    #[test]
    fn inversion_roundtrip() {
        let a = element(1_000_003);
        assert_eq!(a.mul(a.invert()).to_bytes(), FieldElement::ONE.to_bytes());
    }

    #[test]
    fn subtraction_wraps_modulo_p() {
        let result = FieldElement::ZERO.sub(FieldElement::ONE);
        let mut expected = [0xffu8; 32];
        expected[0] = 0xec;
        expected[31] = 0x7f;
        assert_eq!(result.to_bytes(), expected);
    }

    #[test]
    fn conditional_swap_respects_flag() {
        let a = element(7);
        let b = element(9);
        let (mut x, mut y) = (a, b);
        FieldElement::conditional_swap(&mut x, &mut y, 0);
        assert_eq!((x.to_bytes(), y.to_bytes()), (a.to_bytes(), b.to_bytes()));
        FieldElement::conditional_swap(&mut x, &mut y, 1);
        assert_eq!((x.to_bytes(), y.to_bytes()), (b.to_bytes(), a.to_bytes()));
    }
}
