//! Ed25519 signatures (RFC 8032).
//!
//! The implementation uses the twisted Edwards curve
//! `-x^2 + y^2 = 1 + d x^2 y^2` over `2^255 - 19` with extended coordinates,
//! field arithmetic from the crate's internal Montgomery arithmetic and
//! SHA-512.
//!
//! # Constant-time behaviour
//!
//! Field and scalar arithmetic use fixed-loop Montgomery operations, inversion
//! is a fixed square-and-multiply-always exponentiation, and scalar
//! multiplication performs every double/add for all 256 bits, selecting the
//! result with masks. Point decoding, encoding and signature verification are
//! variable-time: they process public data only. Secret seeds and derived
//! scalars are ordinary stack values; callers that need them erased should use
//! [`zeroize`](crate::zeroize).

use std::sync::OnceLock;

use crate::bigint::{Modulus, U256, reduce_wide};
use crate::{CryptoError, Sha512, ct_eq};

/// `p = 2^255 - 19`.
const P: U256 = U256([
    0xffff_ffff_ffff_ffed,
    u64::MAX,
    u64::MAX,
    0x7fff_ffff_ffff_ffff,
]);

/// `L = 2^252 + 27742317777372353535851937790883648493`, the group order.
const L: U256 = U256([
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
]);

/// Base point x coordinate.
const BASE_X: [u8; 32] = [
    0x1a, 0xd5, 0x25, 0x8f, 0x60, 0x2d, 0x56, 0xc9, 0xb2, 0xa7, 0x25, 0x95, 0x60, 0xc7, 0x2c, 0x69,
    0x5c, 0xdc, 0xd6, 0xfd, 0x31, 0xe2, 0xa4, 0xc0, 0xfe, 0x53, 0x6e, 0xcd, 0xd3, 0x36, 0x69, 0x21,
];

/// Base point y coordinate (`4/5 mod p`).
const BASE_Y: [u8; 32] = [
    0x58, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
    0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
];

/// A point in extended Edwards coordinates (`x = X/Z`, `y = Y/Z`, `T = XY/Z`).
#[derive(Clone, Copy, Debug)]
struct Point {
    x: U256,
    y: U256,
    z: U256,
    t: U256,
}

/// Precomputed curve constants.
struct Curve {
    field: Modulus,
    order: Modulus,
    one: U256,
    two: U256,
    d: U256,
    d2: U256,
    sqrt_m1: U256,
    sqrt_exponent: U256,
    base: Point,
}

fn curve() -> &'static Curve {
    static CURVE: OnceLock<Curve> = OnceLock::new();
    CURVE.get_or_init(Curve::new)
}

impl Curve {
    fn new() -> Self {
        let field = Modulus::new(P);
        let order = Modulus::new(L);
        let one = field.to_mont(&U256::ONE);
        let two = field.to_mont(&U256::TWO);

        let inv_121666 = field.inv(&field.to_mont(&U256::from_u64(121_666)));
        let d = field.neg(&field.mul(&field.to_mont(&U256::from_u64(121_665)), &inv_121666));
        let d2 = field.add(&d, &d);
        let sqrt_m1 = field.pow(&two, &P.sub(&U256::ONE).0.shr(2));
        let sqrt_exponent = P.add(&U256::from_u64(3)).0.shr(3);

        let x = field.to_mont(&U256::from_le_bytes(&BASE_X));
        let y = field.to_mont(&U256::from_le_bytes(&BASE_Y));
        let base = Point {
            x,
            y,
            z: one,
            t: field.mul(&x, &y),
        };

        Self {
            field,
            order,
            one,
            two,
            d,
            d2,
            sqrt_m1,
            sqrt_exponent,
            base,
        }
    }

    fn identity(&self) -> Point {
        Point {
            x: U256::ZERO,
            y: self.one,
            z: self.one,
            t: U256::ZERO,
        }
    }

    fn add(&self, p: &Point, q: &Point) -> Point {
        let f = &self.field;
        let a = f.mul(&f.sub(&p.y, &p.x), &f.sub(&q.y, &q.x));
        let b = f.mul(&f.add(&p.y, &p.x), &f.add(&q.y, &q.x));
        let c = f.mul(&f.mul(&p.t, &self.d2), &q.t);
        let d = f.mul(&f.mul(&p.z, &self.two), &q.z);
        let e = f.sub(&b, &a);
        let f_diff = f.sub(&d, &c);
        let g = f.add(&d, &c);
        let h = f.add(&b, &a);
        Point {
            x: f.mul(&e, &f_diff),
            y: f.mul(&g, &h),
            t: f.mul(&e, &h),
            z: f.mul(&f_diff, &g),
        }
    }

    fn double(&self, p: &Point) -> Point {
        let f = &self.field;
        let a = f.mul(&p.x, &p.x);
        let b = f.mul(&p.y, &p.y);
        let c = f.mul(&self.two, &f.mul(&p.z, &p.z));
        let d = f.neg(&a);
        let x_plus_y = f.add(&p.x, &p.y);
        let e = f.sub(&f.sub(&f.mul(&x_plus_y, &x_plus_y), &a), &b);
        let g = f.add(&d, &b);
        let f_diff = f.sub(&g, &c);
        let h = f.sub(&d, &b);
        Point {
            x: f.mul(&e, &f_diff),
            y: f.mul(&g, &h),
            t: f.mul(&e, &h),
            z: f.mul(&f_diff, &g),
        }
    }

    fn select(mask: u64, a: &Point, b: &Point) -> Point {
        Point {
            x: U256::select(mask, &a.x, &b.x),
            y: U256::select(mask, &a.y, &b.y),
            z: U256::select(mask, &a.z, &b.z),
            t: U256::select(mask, &a.t, &b.t),
        }
    }

    /// Add-always scalar multiplication over all 256 scalar bits.
    fn scalar_mul(&self, point: &Point, scalar: &U256) -> Point {
        let mut acc = self.identity();
        for i in (0..256).rev() {
            acc = self.double(&acc);
            let sum = self.add(&acc, point);
            let mask = 0u64.wrapping_sub(u64::from(scalar.bit(i)));
            acc = Self::select(mask, &sum, &acc);
        }
        acc
    }

    fn is_identity(&self, p: &Point) -> bool {
        p.x.is_zero() && p.y == p.z
    }

    fn is_small_order(&self, p: &Point) -> bool {
        let doubled = self.double(&self.double(&self.double(p)));
        self.is_identity(&doubled)
    }

    fn encode(&self, point: &Point) -> [u8; 32] {
        let z_inv = self.field.inv(&point.z);
        let x = self.field.normalize(&self.field.mul(&point.x, &z_inv));
        let y = self.field.normalize(&self.field.mul(&point.y, &z_inv));
        let mut out = y.to_le_bytes();
        out[31] |= ((x.0[0] & 1) as u8) << 7;
        out
    }

    fn decode(&self, bytes: &[u8; 32]) -> Option<Point> {
        let sign = bytes[31] >> 7;
        let mut y_bytes = *bytes;
        y_bytes[31] &= 0x7f;
        let y_normal = U256::from_le_bytes(&y_bytes);
        if y_normal >= self.field.m {
            return None;
        }
        let y = self.field.to_mont(&y_normal);
        let y2 = self.field.mul(&y, &y);
        let u = self.field.sub(&y2, &self.one);
        let v = self.field.add(&self.field.mul(&self.d, &y2), &self.one);
        let x2 = self.field.mul(&u, &self.field.inv(&v));
        let mut x = self.sqrt(&x2)?;
        let x_normal = self.field.normalize(&x);
        if x_normal.is_zero() {
            if sign == 1 {
                return None;
            }
        } else if ((x_normal.0[0] & 1) as u8) != sign {
            x = self.field.neg(&x);
        }
        Some(Point {
            x,
            y,
            z: self.one,
            t: self.field.mul(&x, &y),
        })
    }

    fn sqrt(&self, value: &U256) -> Option<U256> {
        let mut root = self.field.pow(value, &self.sqrt_exponent);
        if self.field.mul(&root, &root) != *value {
            root = self.field.mul(&root, &self.sqrt_m1);
            if self.field.mul(&root, &root) != *value {
                return None;
            }
        }
        Some(root)
    }
}

fn scalar_from_hash(hash: &[u8; 64], order: &Modulus) -> U256 {
    let mut limbs = [0u64; 8];
    for (limb, chunk) in limbs.iter_mut().zip(hash.chunks_exact(8)) {
        let mut word = [0u8; 8];
        word.copy_from_slice(chunk);
        *limb = u64::from_le_bytes(word);
    }
    reduce_wide(&limbs, &order.m)
}

fn reduce_scalar(scalar: &U256, order: &Modulus) -> U256 {
    let limbs = [
        scalar.0[0],
        scalar.0[1],
        scalar.0[2],
        scalar.0[3],
        0,
        0,
        0,
        0,
    ];
    reduce_wide(&limbs, &order.m)
}

fn expanded_secret(seed: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let hash = Sha512::digest(seed);
    let mut scalar = [0u8; 32];
    scalar.copy_from_slice(&hash[..32]);
    scalar[0] &= 248;
    scalar[31] &= 127;
    scalar[31] |= 64;
    let mut prefix = [0u8; 32];
    prefix.copy_from_slice(&hash[32..]);
    (scalar, prefix)
}

/// Derive the 32-byte Ed25519 public key from a 32-byte secret seed.
///
/// Returns [`CryptoError::InvalidLength`] unless `seed` is 32 bytes.
pub fn ed25519_public_key(seed: &[u8]) -> Result<[u8; 32], CryptoError> {
    if seed.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut seed_bytes = [0u8; 32];
    seed_bytes.copy_from_slice(seed);
    let (scalar_bytes, _) = expanded_secret(&seed_bytes);
    let scalar = U256::from_le_bytes(&scalar_bytes);
    let curve = curve();
    Ok(curve.encode(&curve.scalar_mul(&curve.base, &scalar)))
}

/// Sign `message` with the Ed25519 key derived from a 32-byte `seed`.
///
/// Returns the 64-byte signature `R || S`, or
/// [`CryptoError::InvalidLength`] unless `seed` is 32 bytes.
pub fn ed25519_sign(seed: &[u8], message: &[u8]) -> Result<[u8; 64], CryptoError> {
    if seed.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut seed_bytes = [0u8; 32];
    seed_bytes.copy_from_slice(seed);
    let (scalar_bytes, prefix) = expanded_secret(&seed_bytes);
    let scalar = U256::from_le_bytes(&scalar_bytes);
    let curve = curve();

    let public_key = curve.encode(&curve.scalar_mul(&curve.base, &scalar));

    let mut nonce_input = Vec::with_capacity(32 + message.len());
    nonce_input.extend_from_slice(&prefix);
    nonce_input.extend_from_slice(message);
    let nonce = scalar_from_hash(&Sha512::digest(&nonce_input), &curve.order);
    let encoded_r = curve.encode(&curve.scalar_mul(&curve.base, &nonce));

    let mut challenge_input = Vec::with_capacity(64 + message.len());
    challenge_input.extend_from_slice(&encoded_r);
    challenge_input.extend_from_slice(&public_key);
    challenge_input.extend_from_slice(message);
    let challenge = scalar_from_hash(&Sha512::digest(&challenge_input), &curve.order);

    let nonce_mont = curve.order.to_mont(&nonce);
    let challenge_mont = curve.order.to_mont(&challenge);
    let scalar_reduced = reduce_scalar(&scalar, &curve.order);
    let scalar_mont = curve.order.to_mont(&scalar_reduced);
    let product = curve.order.mul(&challenge_mont, &scalar_mont);
    let s = curve
        .order
        .normalize(&curve.order.add(&product, &nonce_mont));

    let mut signature = [0u8; 64];
    signature[..32].copy_from_slice(&encoded_r);
    signature[32..].copy_from_slice(&s.to_le_bytes());
    Ok(signature)
}

/// Verify an Ed25519 `signature` over `message` with a 32-byte public key.
///
/// Rejects non-canonical `S` values, points that do not decode to a curve
/// point, and small-order public keys. Returns
/// [`CryptoError::InvalidLength`] for wrong-sized inputs,
/// [`CryptoError::InvalidInput`] for invalid encodings, and
/// [`CryptoError::AuthenticationFailed`] when the signature is wrong.
pub fn ed25519_verify(
    public_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), CryptoError> {
    if public_key.len() != 32 || signature.len() != 64 {
        return Err(CryptoError::InvalidLength);
    }
    let mut public_key_bytes = [0u8; 32];
    public_key_bytes.copy_from_slice(public_key);
    let mut r_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&signature[..32]);
    let mut s_bytes = [0u8; 32];
    s_bytes.copy_from_slice(&signature[32..]);

    let curve = curve();
    let a = curve
        .decode(&public_key_bytes)
        .ok_or_else(|| CryptoError::InvalidInput("invalid Ed25519 public key".into()))?;
    if curve.is_small_order(&a) {
        return Err(CryptoError::InvalidInput(
            "small-order Ed25519 public key".into(),
        ));
    }
    let r = curve
        .decode(&r_bytes)
        .ok_or_else(|| CryptoError::InvalidInput("invalid Ed25519 R value".into()))?;
    let s = U256::from_le_bytes(&s_bytes);
    if s >= curve.order.m {
        return Err(CryptoError::InvalidInput(
            "non-canonical Ed25519 S value".into(),
        ));
    }

    let mut challenge_input = Vec::with_capacity(64 + message.len());
    challenge_input.extend_from_slice(&r_bytes);
    challenge_input.extend_from_slice(&public_key_bytes);
    challenge_input.extend_from_slice(message);
    let challenge = scalar_from_hash(&Sha512::digest(&challenge_input), &curve.order);

    let sb = curve.scalar_mul(&curve.base, &s);
    let ka = curve.scalar_mul(&a, &challenge);
    let rhs = curve.add(&r, &ka);
    if ct_eq(&curve.encode(&sb), &curve.encode(&rhs)) {
        Ok(())
    } else {
        Err(CryptoError::AuthenticationFailed)
    }
}
