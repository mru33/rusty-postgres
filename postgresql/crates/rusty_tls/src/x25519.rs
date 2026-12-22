//! X25519 Diffie-Hellman over Curve25519 (RFC 7748).

use crate::field::FieldElement;

/// The X25519 base point, `u = 9`.
pub const BASE_POINT: [u8; 32] = {
    let mut point = [0u8; 32];
    point[0] = 9;
    point
};

/// The size of an X25519 scalar or public key in bytes.
pub const X25519_LEN: usize = 32;

/// Clamp a scalar as RFC 7748 specifies.
fn clamp(scalar: &[u8; 32]) -> [u8; 32] {
    let mut clamped = *scalar;
    clamped[0] &= 248;
    clamped[31] &= 127;
    clamped[31] |= 64;
    clamped
}

/// Multiply the point with coordinate `point` by `scalar` on Curve25519.
///
/// Both inputs are 32-byte little-endian strings; the high bit of `point` is
/// ignored, as RFC 7748 requires. The scalar is clamped before use.
///
/// The Montgomery ladder performs one conditional swap per scalar bit, and
/// the swap is branch-free, so the running time does not depend on the scalar.
pub fn x25519(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
    let k = clamp(scalar);
    let x1 = FieldElement::from_bytes(point);
    let mut x2 = FieldElement::ONE;
    let mut z2 = FieldElement::ZERO;
    let mut x3 = x1;
    let mut z3 = FieldElement::ONE;
    let mut swap = 0u64;

    for position in (0..255).rev() {
        let bit = u64::from((k[position / 8] >> (position % 8)) & 1);
        swap ^= bit;
        FieldElement::conditional_swap(&mut x2, &mut x3, swap);
        FieldElement::conditional_swap(&mut z2, &mut z3, swap);
        swap = bit;

        let a = x2.add(z2);
        let aa = a.square();
        let b = x2.sub(z2);
        let bb = b.square();
        let e = aa.sub(bb);
        let c = x3.add(z3);
        let d = x3.sub(z3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x3 = da.add(cb).square();
        z3 = x1.mul(da.sub(cb).square());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(e.mul_small(121_665)));
    }

    FieldElement::conditional_swap(&mut x2, &mut x3, swap);
    FieldElement::conditional_swap(&mut z2, &mut z3, swap);

    x2.mul(z2.invert()).to_bytes()
}

/// Multiply the X25519 base point by `scalar`, returning the public key.
pub fn x25519_base(scalar: &[u8; 32]) -> [u8; 32] {
    x25519(scalar, &BASE_POINT)
}

/// Return whether every byte of `value` is zero.
///
/// A shared secret of all zeros means the peer sent a low-order point and the
/// key exchange must be aborted.
pub fn is_all_zero(value: &[u8; 32]) -> bool {
    let mut combined = 0u8;
    for byte in value {
        combined |= byte;
    }
    combined == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_crypto::hex_decode;

    fn hex(text: &str) -> [u8; 32] {
        let bytes = hex_decode(text).expect("valid hex");
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        out
    }

    // RFC 7748 section 5.2, first vector.
    #[test]
    fn rfc7748_vector_one() {
        let scalar = hex("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4");
        let point = hex("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c");
        let expected = hex("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552");
        assert_eq!(x25519(&scalar, &point), expected);
    }

    // RFC 7748 section 5.2, second vector.
    #[test]
    fn rfc7748_vector_two() {
        let scalar = hex("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d");
        let point = hex("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493");
        let expected = hex("95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957");
        assert_eq!(x25519(&scalar, &point), expected);
    }

    // RFC 7748 section 5.2: one iteration from the base point.
    #[test]
    fn rfc7748_base_point_iteration() {
        let k = BASE_POINT;
        let result = x25519(&k, &BASE_POINT);
        assert_eq!(
            result.to_vec(),
            hex("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079").to_vec()
        );
    }

    // RFC 7748 section 6.1 Diffie-Hellman example.
    #[test]
    fn rfc7748_diffie_hellman() {
        let alice_private = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let alice_public = hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let bob_private = hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        let bob_public = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let shared = hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");

        assert_eq!(x25519_base(&alice_private), alice_public);
        assert_eq!(x25519_base(&bob_private), bob_public);
        assert_eq!(x25519(&alice_private, &bob_public), shared);
        assert_eq!(x25519(&bob_private, &alice_public), shared);
    }

    #[test]
    fn low_order_point_yields_zero() {
        let scalar = hex("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4");
        let zero_point = [0u8; 32];
        assert!(is_all_zero(&x25519(&scalar, &zero_point)));
        assert!(!is_all_zero(&x25519_base(&scalar)));
    }

    #[test]
    fn base_point_constant_is_nine() {
        assert_eq!(BASE_POINT[0], 9);
        assert!(BASE_POINT[1..].iter().all(|byte| *byte == 0));
    }
}
