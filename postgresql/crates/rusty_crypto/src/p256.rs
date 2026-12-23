//! ECDSA over NIST P-256 with SHA-256 and deterministic nonces (RFC 6979).
//!
//! Points use Jacobian coordinates over the prime field `p`, with Montgomery
//! arithmetic from the crate's internal Montgomery arithmetic for field and
//! scalar operations.
//!
//! # Constant-time behaviour
//!
//! Modular multiplication, inversion and scalar arithmetic mod `n` are
//! fixed-loop Montgomery operations. Point doubling and addition handle the
//! exceptional cases (point at infinity, equal or opposite points) by
//! computing both candidates and selecting with masks, and scalar
//! multiplication uses a fixed 4-bit window that always scans all 16
//! precomputed table entries, so scalar bits never influence branches or
//! memory indices. This is a source-level construction that has not been
//! validated against a formal side-channel model, and the ordinary integer
//! arithmetic on field elements is not hardened beyond what the CPU provides.
//! Signature verification processes public data and makes no constant-time
//! claim.

use std::sync::OnceLock;

use crate::bigint::{Modulus, U256, reduce_wide};
use crate::{CryptoError, Sha256, ct_eq, hmac_sha256};

/// `p = 2^256 - 2^224 + 2^192 + 2^96 - 1`.
const P: U256 = U256([
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
]);

/// Group order `n`.
const N: U256 = U256([
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
]);

fn hex_u256(text: &str) -> U256 {
    let bytes = text.as_bytes();
    debug_assert_eq!(bytes.len(), 64);
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.chunks(2).enumerate() {
        if i >= 32 || chunk.len() != 2 {
            break;
        }
        out[i] = (hex_nibble(chunk[0]) << 4) | hex_nibble(chunk[1]);
    }
    U256::from_be_bytes(&out)
}

fn hex_nibble(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

/// A Jacobian point in Montgomery form (`x/X/Z^2`, `y = Y/Z^3`).
#[derive(Clone, Copy, Debug)]
struct Point {
    x: U256,
    y: U256,
    z: U256,
}

struct Curve {
    field: Modulus,
    order: Modulus,
    a: U256,
    b: U256,
    one: U256,
    three: U256,
    g: Point,
}

fn curve() -> &'static Curve {
    static CURVE: OnceLock<Curve> = OnceLock::new();
    CURVE.get_or_init(Curve::new)
}

impl Curve {
    fn new() -> Self {
        let field = Modulus::new(P);
        let order = Modulus::new(N);
        let one = field.to_mont(&U256::ONE);
        let a = field.neg(&field.to_mont(&U256::from_u64(3)));
        let b = field.to_mont(&hex_u256(
            "5AC635D8AA3A93E7B3EBBD55769886BC651D06B0CC53B0F63BCE3C3E27D2604B",
        ));
        let gx = field.to_mont(&hex_u256(
            "6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296",
        ));
        let gy = field.to_mont(&hex_u256(
            "4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5",
        ));
        let g = Point {
            x: gx,
            y: gy,
            z: one,
        };
        let three = field.to_mont(&U256::from_u64(3));
        Self {
            field,
            order,
            a,
            b,
            one,
            three,
            g,
        }
    }

    fn infinity(&self) -> Point {
        Point {
            x: self.one,
            y: self.one,
            z: U256::ZERO,
        }
    }

    fn is_infinity(&self, p: &Point) -> bool {
        p.z.is_zero()
    }

    fn double(&self, p: &Point) -> Point {
        // The formula yields Z = 0 (the point at infinity) when the input is
        // infinity or has Y = 0, so no branches are needed.
        let f = &self.field;
        let delta = f.mul(&p.z, &p.z);
        let gamma = f.mul(&p.y, &p.y);
        let beta = f.mul(&p.x, &gamma);
        let alpha = f.mul(
            &f.mul(&f.sub(&p.x, &delta), &f.add(&p.x, &delta)),
            &self.three,
        );
        let x3 = f.sub(&f.mul(&alpha, &alpha), &times8(f, &beta));
        let z3 = f.sub(
            &f.sub(&f.mul(&f.add(&p.y, &p.z), &f.add(&p.y, &p.z)), &gamma),
            &delta,
        );
        let y3 = f.sub(
            &f.mul(&alpha, &f.sub(&times4(f, &beta), &x3)),
            &times8(f, &f.mul(&gamma, &gamma)),
        );
        Point {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn add(&self, p: &Point, q: &Point) -> Point {
        let f = &self.field;
        let z1z1 = f.mul(&p.z, &p.z);
        let z2z2 = f.mul(&q.z, &q.z);
        let u1 = f.mul(&p.x, &z2z2);
        let u2 = f.mul(&q.x, &z1z1);
        let s1 = f.mul(&f.mul(&p.y, &q.z), &z2z2);
        let s2 = f.mul(&f.mul(&q.y, &p.z), &z1z1);
        let h = f.sub(&u2, &u1);
        let r = f.add(&f.sub(&s2, &s1), &f.sub(&s2, &s1));

        let two_h = f.add(&h, &h);
        let i = f.mul(&two_h, &two_h);
        let j = f.mul(&h, &i);
        let v = f.mul(&u1, &i);
        let x3 = f.sub(&f.sub(&f.mul(&r, &r), &j), &f.add(&v, &v));
        let y3 = f.sub(
            &f.mul(&r, &f.sub(&v, &x3)),
            &f.add(&f.mul(&s1, &j), &f.mul(&s1, &j)),
        );
        let z3 = f.mul(
            &f.sub(
                &f.sub(&f.mul(&f.add(&p.z, &q.z), &f.add(&p.z, &q.z)), &z1z1),
                &z2z2,
            ),
            &h,
        );

        let mut result = Point {
            x: x3,
            y: y3,
            z: z3,
        };
        // P + P degenerates to infinity in the addition formula; double instead.
        let same_point = is_zero_mask(&h) & is_zero_mask(&r);
        let doubled = self.double(p);
        result = Self::select(same_point, &doubled, &result);
        // P + O = P and O + Q = Q, selected rather than branched.
        result = Self::select(is_zero_mask(&q.z), p, &result);
        result = Self::select(is_zero_mask(&p.z), q, &result);
        result
    }

    fn select(mask: u64, a: &Point, b: &Point) -> Point {
        Point {
            x: U256::select(mask, &a.x, &b.x),
            y: U256::select(mask, &a.y, &b.y),
            z: U256::select(mask, &a.z, &b.z),
        }
    }

    fn scalar_mul(&self, point: &Point, scalar: &U256) -> Point {
        // Fixed 4-bit window: all 16 table entries are always scanned, so the
        // scalar only ever reaches memory through a mask.
        let mut table = [self.infinity(); 16];
        table[1] = *point;
        for i in 2..16 {
            table[i] = self.add(&table[i - 1], point);
        }
        let mut acc = self.infinity();
        for window in (0..64).rev() {
            for _ in 0..4 {
                acc = self.double(&acc);
            }
            let nibble = (scalar.0[window / 16] >> (4 * (window % 16))) & 0xf;
            let mut selected = self.infinity();
            for (index, entry) in table.iter().enumerate() {
                selected = Self::select(eq_mask(nibble, index as u64), entry, &selected);
            }
            acc = self.add(&acc, &selected);
        }
        acc
    }

    fn to_affine(&self, point: &Point) -> (U256, U256) {
        let z_inv = self.field.inv(&point.z);
        let z_inv2 = self.field.mul(&z_inv, &z_inv);
        let z_inv3 = self.field.mul(&z_inv2, &z_inv);
        (
            self.field.mul(&point.x, &z_inv2),
            self.field.mul(&point.y, &z_inv3),
        )
    }

    fn is_on_curve(&self, x: &U256, y: &U256) -> bool {
        // x and y are Montgomery-form field elements.
        let f = &self.field;
        let left = f.mul(y, y);
        let right = f.add(&f.add(&f.mul(&f.mul(x, x), x), &f.mul(&self.a, x)), &self.b);
        left == right
    }

    fn decode_public_key(&self, bytes: &[u8]) -> Result<Point, CryptoError> {
        if bytes.len() != 65 {
            return Err(CryptoError::InvalidLength);
        }
        if bytes[0] != 0x04 {
            return Err(CryptoError::InvalidInput(
                "P-256 public key must use the uncompressed SEC1 form".into(),
            ));
        }
        let mut x_bytes = [0u8; 32];
        x_bytes.copy_from_slice(&bytes[1..33]);
        let mut y_bytes = [0u8; 32];
        y_bytes.copy_from_slice(&bytes[33..65]);
        let x_normal = U256::from_be_bytes(&x_bytes);
        let y_normal = U256::from_be_bytes(&y_bytes);
        if x_normal >= self.field.m || y_normal >= self.field.m {
            return Err(CryptoError::InvalidInput(
                "P-256 public key coordinate is not reduced".into(),
            ));
        }
        let x = self.field.to_mont(&x_normal);
        let y = self.field.to_mont(&y_normal);
        if !self.is_on_curve(&x, &y) {
            return Err(CryptoError::InvalidInput(
                "P-256 public key is not on the curve".into(),
            ));
        }
        Ok(Point { x, y, z: self.one })
    }

    fn encode_public_key(&self, point: &Point) -> [u8; 65] {
        let (x, y) = self.to_affine(point);
        let mut out = [0u8; 65];
        out[0] = 0x04;
        out[1..33].copy_from_slice(&self.field.normalize(&x).to_be_bytes());
        out[33..].copy_from_slice(&self.field.normalize(&y).to_be_bytes());
        out
    }
}

fn times4(field: &Modulus, value: &U256) -> U256 {
    let doubled = field.add(value, value);
    field.add(&doubled, &doubled)
}

fn times8(field: &Modulus, value: &U256) -> U256 {
    let four = times4(field, value);
    field.add(&four, &four)
}

/// All-ones mask when `value` is zero, all-zeros otherwise.
fn is_zero_mask(value: &U256) -> u64 {
    let or = value.0[0] | value.0[1] | value.0[2] | value.0[3];
    let nonzero = (or | or.wrapping_neg()) >> 63;
    nonzero.wrapping_sub(1)
}

/// All-ones mask when `a == b`, all-zeros otherwise.
fn eq_mask(a: u64, b: u64) -> u64 {
    let difference = a ^ b;
    let nonzero = (difference | difference.wrapping_neg()) >> 63;
    nonzero.wrapping_sub(1)
}

fn reduce_scalar(value: &U256, order: &Modulus) -> U256 {
    let limbs = [value.0[0], value.0[1], value.0[2], value.0[3], 0, 0, 0, 0];
    reduce_wide(&limbs, &order.m)
}

/// Deterministic nonce generator from RFC 6979 (HMAC-SHA-256).
struct Rfc6979 {
    key: [u8; 32],
    v: [u8; 32],
    order: U256,
}

impl Rfc6979 {
    fn new(private_key: &U256, z: &U256, order: U256) -> Self {
        let x = private_key.to_be_bytes();
        let z = z.to_be_bytes();
        let mut v = [0x01u8; 32];
        let mut key = [0x00u8; 32];

        let mut input = Vec::with_capacity(32 + 1 + 32 + 32);
        input.extend_from_slice(&v);
        input.push(0x00);
        input.extend_from_slice(&x);
        input.extend_from_slice(&z);
        key = hmac_sha256(&key, &input);
        v = hmac_sha256(&key, &v);

        let mut input = Vec::with_capacity(32 + 1 + 32 + 32);
        input.extend_from_slice(&v);
        input.push(0x01);
        input.extend_from_slice(&x);
        input.extend_from_slice(&z);
        key = hmac_sha256(&key, &input);
        v = hmac_sha256(&key, &v);

        Self { key, v, order }
    }

    fn next(&mut self) -> U256 {
        loop {
            self.v = hmac_sha256(&self.key, &self.v);
            let candidate = U256::from_be_bytes(&self.v);
            if !candidate.is_zero() && candidate < self.order {
                return candidate;
            }
            let mut input = Vec::with_capacity(33);
            input.extend_from_slice(&self.v);
            input.push(0x00);
            self.key = hmac_sha256(&self.key, &input);
            self.v = hmac_sha256(&self.key, &self.v);
        }
    }
}

/// Derive the 65-byte uncompressed P-256 public key from a 32-byte private key.
///
/// Returns [`CryptoError::InvalidLength`] for a wrong-sized key and
/// [`CryptoError::InvalidInput`] when the scalar is zero or not below `n`.
pub fn ecdsa_p256_public_key(private_key: &[u8]) -> Result<[u8; 65], CryptoError> {
    if private_key.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut key_bytes = [0u8; 32];
    key_bytes.copy_from_slice(private_key);
    let d = U256::from_be_bytes(&key_bytes);
    let curve = curve();
    if d.is_zero() || d >= curve.order.m {
        return Err(CryptoError::InvalidInput(
            "P-256 private key must be in 1..n-1".into(),
        ));
    }
    let point = curve.scalar_mul(&curve.g, &d);
    Ok(curve.encode_public_key(&point))
}

/// Sign `message` with ECDSA P-256/SHA-256 using an RFC 6979 nonce.
///
/// Returns `(r, s)` as 32-byte big-endian scalars. `private_key` must be a
/// 32-byte scalar in `1..n-1`.
pub fn ecdsa_p256_sign(
    private_key: &[u8],
    message: &[u8],
) -> Result<([u8; 32], [u8; 32]), CryptoError> {
    if private_key.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut key_bytes = [0u8; 32];
    key_bytes.copy_from_slice(private_key);
    let d = U256::from_be_bytes(&key_bytes);
    let curve = curve();
    if d.is_zero() || d >= curve.order.m {
        return Err(CryptoError::InvalidInput(
            "P-256 private key must be in 1..n-1".into(),
        ));
    }

    let hash = Sha256::digest(message);
    let z = reduce_scalar(&U256::from_be_bytes(&hash), &curve.order);
    let mut nonces = Rfc6979::new(&d, &z, curve.order.m);
    loop {
        let k = nonces.next();
        let point = curve.scalar_mul(&curve.g, &k);
        let (x, _) = curve.to_affine(&point);
        let r = reduce_scalar(&curve.field.normalize(&x), &curve.order);
        if r.is_zero() {
            continue;
        }
        let k_inv = curve.order.inv(&curve.order.to_mont(&k));
        let rd = curve
            .order
            .mul(&curve.order.to_mont(&r), &curve.order.to_mont(&d));
        let sum = curve.order.add(&rd, &curve.order.to_mont(&z));
        let s = curve.order.normalize(&curve.order.mul(&k_inv, &sum));
        if s.is_zero() {
            continue;
        }
        return Ok((r.to_be_bytes(), s.to_be_bytes()));
    }
}

/// Verify an ECDSA P-256/SHA-256 signature.
///
/// `public_key` is the 65-byte uncompressed SEC1 encoding; `r` and `s` are
/// 32-byte big-endian scalars. Returns
/// [`CryptoError::InvalidLength`] for wrong-sized inputs,
/// [`CryptoError::InvalidInput`] for out-of-range scalars or an invalid point,
/// and [`CryptoError::AuthenticationFailed`] when the signature is wrong.
pub fn ecdsa_p256_verify(
    public_key: &[u8],
    message: &[u8],
    r: &[u8],
    s: &[u8],
) -> Result<(), CryptoError> {
    if r.len() != 32 || s.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let curve = curve();
    let q = curve.decode_public_key(public_key)?;

    let mut r_bytes = [0u8; 32];
    r_bytes.copy_from_slice(r);
    let mut s_bytes = [0u8; 32];
    s_bytes.copy_from_slice(s);
    let r = U256::from_be_bytes(&r_bytes);
    let s = U256::from_be_bytes(&s_bytes);
    if r.is_zero() || r >= curve.order.m || s.is_zero() || s >= curve.order.m {
        return Err(CryptoError::InvalidInput(
            "ECDSA r and s must be in 1..n-1".into(),
        ));
    }

    let e = reduce_scalar(&U256::from_be_bytes(&Sha256::digest(message)), &curve.order);
    let w = curve.order.inv(&curve.order.to_mont(&s));
    let u1 = curve
        .order
        .normalize(&curve.order.mul(&curve.order.to_mont(&e), &w));
    let u2 = curve
        .order
        .normalize(&curve.order.mul(&curve.order.to_mont(&r), &w));

    let p1 = curve.scalar_mul(&curve.g, &u1);
    let p2 = curve.scalar_mul(&q, &u2);
    let sum = curve.add(&p1, &p2);
    if curve.is_infinity(&sum) {
        return Err(CryptoError::AuthenticationFailed);
    }
    let (x, _) = curve.to_affine(&sum);
    let r_prime = reduce_scalar(&curve.field.normalize(&x), &curve.order);
    if ct_eq(&r_prime.to_be_bytes(), &r.to_be_bytes()) {
        Ok(())
    } else {
        Err(CryptoError::AuthenticationFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_same_point(curve: &Curve, a: &Point, b: &Point) {
        assert_eq!(curve.to_affine(a), curve.to_affine(b));
    }

    fn reference_scalar_mul(curve: &Curve, point: &Point, scalar: &U256) -> Point {
        let mut acc = curve.infinity();
        for i in (0..256).rev() {
            acc = curve.double(&acc);
            if scalar.bit(i) == 1 {
                acc = curve.add(&acc, point);
            }
        }
        acc
    }

    #[test]
    fn windowed_scalar_multiplication_matches_double_and_add() {
        let curve = curve();
        let scalars = [
            U256::ONE,
            U256::TWO,
            U256::from_u64(15),
            U256::from_u64(16),
            U256::from_u64(17),
            U256::from_u64(0xdead_beef),
            U256::from_u64(u64::from(u32::MAX)),
            U256([u64::MAX; 4]),
        ];
        for scalar in scalars {
            let windowed = curve.scalar_mul(&curve.g, &scalar);
            let reference = reference_scalar_mul(curve, &curve.g, &scalar);
            assert_same_point(curve, &windowed, &reference);
        }
    }

    #[test]
    fn point_addition_handles_special_cases() {
        let curve = curve();
        let g = curve.g;
        let infinity = curve.infinity();
        assert_same_point(curve, &curve.add(&g, &infinity), &g);
        assert_same_point(curve, &curve.add(&infinity, &g), &g);
        assert_same_point(curve, &curve.add(&g, &g), &curve.double(&g));
        let mut minus_g = g;
        minus_g.y = curve.field.neg(&g.y);
        assert!(curve.is_infinity(&curve.add(&g, &minus_g)));
        assert!(curve.is_infinity(&curve.double(&infinity)));
        let mut y_zero = g;
        y_zero.y = U256::ZERO;
        assert!(curve.is_infinity(&curve.double(&y_zero)));
    }
}
