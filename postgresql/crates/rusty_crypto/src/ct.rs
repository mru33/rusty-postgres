//! Constant-time comparison.

use std::hint::black_box;

/// Compare two byte strings without early exit on the first difference.
///
/// The running time depends on the lengths (which are generally public) but
/// not on the contents. Lengths that differ return `false` immediately.
///
/// ```
/// use rusty_crypto::ct_eq;
/// assert!(ct_eq(b"same", b"same"));
/// assert!(!ct_eq(b"same", b"diff"));
/// assert!(!ct_eq(b"short", b"longer"));
/// ```
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        difference |= x ^ y;
    }
    black_box(difference) == 0
}
