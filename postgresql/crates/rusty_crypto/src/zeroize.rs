//! Best-effort secure zeroing of secret buffers.

use std::hint::black_box;

/// Overwrite `buffer` with zeros in a way the optimizer is not allowed to
/// remove.
///
/// This is the safe-Rust approximation of `memset_s`/`explicit_bzero`: it fills
/// the buffer and then passes it through [`std::hint::black_box`], which
/// prevents the write from being treated as dead. No Rust guarantee can fully
/// rule out copies made by the optimizer or by earlier code, so treat this as
/// best effort, not as an absolute guarantee.
///
/// ```
/// use rusty_crypto::zeroize;
/// let mut secret = [0xabu8; 16];
/// zeroize(&mut secret);
/// assert_eq!(secret, [0u8; 16]);
/// ```
pub fn zeroize(buffer: &mut [u8]) {
    buffer.fill(0);
    black_box(buffer);
}
