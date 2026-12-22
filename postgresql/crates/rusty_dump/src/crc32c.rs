//! CRC32C (Castagnoli) checksums used by the archive container.

/// Reflected CRC32C polynomial.
const POLYNOMIAL: u32 = 0x82F6_3B78;

/// Computes the CRC32C checksum of `data`.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (POLYNOMIAL & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(
            crc32c(b"The quick brown fox jumps over the lazy dog"),
            0x2262_0404
        );
    }

    #[test]
    fn single_bit_changes_the_checksum() {
        assert_ne!(crc32c(b"rusty"), crc32c(b"rustY"));
    }
}
