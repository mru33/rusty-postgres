//! Operating-system randomness.

use std::fs::File;
use std::io::Read;

use crate::CryptoError;

/// Path of the operating-system random device used by this crate.
const URANDOM: &str = "/dev/urandom";

/// Fill `buffer` with cryptographically secure random bytes from `/dev/urandom`.
///
/// # Errors
///
/// Returns [`CryptoError::RandomUnavailable`] if `/dev/urandom` cannot be
/// opened or read. This is the documented failure path on platforms without
/// that device (for example Windows), and on systems where the device is
/// missing or access is denied. Callers must handle the error rather than
/// falling back to a weaker source.
///
/// ```
/// # #[cfg(unix)] {
/// use rusty_crypto::random_bytes;
/// let mut buf = [0u8; 16];
/// random_bytes(&mut buf).unwrap();
/// # }
/// ```
pub fn random_bytes(buffer: &mut [u8]) -> Result<(), CryptoError> {
    read_from(URANDOM, buffer)
}

/// Return `N` random bytes from `/dev/urandom`.
///
/// See [`random_bytes`] for the error path.
pub fn random_array<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut out = [0u8; N];
    random_bytes(&mut out)?;
    Ok(out)
}

fn read_from(path: &str, buffer: &mut [u8]) -> Result<(), CryptoError> {
    let mut file = File::open(path).map_err(|_| CryptoError::RandomUnavailable)?;
    file.read_exact(buffer)
        .map_err(|_| CryptoError::RandomUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_source_reports_random_unavailable() {
        let mut buf = [0u8; 4];
        assert_eq!(
            read_from("/nonexistent/urandom", &mut buf),
            Err(CryptoError::RandomUnavailable)
        );
    }

    #[test]
    fn random_bytes_fills_buffer() {
        let mut buf = [0u8; 64];
        random_bytes(&mut buf).expect("urandom available on unix");
        // The probability of 64 zero bytes from urandom is 2^-512.
        assert!(buf.iter().any(|b| *b != 0));
    }

    #[test]
    fn random_arrays_differ() {
        let a: [u8; 32] = random_array().expect("urandom available on unix");
        let b: [u8; 32] = random_array().expect("urandom available on unix");
        assert_ne!(a, b);
    }
}
