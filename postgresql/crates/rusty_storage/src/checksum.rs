//! CRC32C (Castagnoli) checksums for pages and arbitrary byte slices.
//!
//! The table is generated at compile time from the reflected Castagnoli
//! polynomial, so there is no third-party dependency and no runtime
//! initialisation.

use crate::page::PAGE_CHECKSUM_OFFSET;

/// The Castagnoli polynomial in reflected form (`0x1EDC6F41` reflected).
const CASTAGNOLI_REFLECTED: u32 = 0x82F6_3B78;

/// Builds the standard 256-entry CRC32C lookup table.
const fn build_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ CASTAGNOLI_REFLECTED
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

/// Precomputed CRC32C table.
static TABLE: [u32; 256] = build_table();

/// Feeds `data` into a running, non-inverted CRC register.
fn update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        let index = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = TABLE[index] ^ (crc >> 8);
    }
    crc
}

/// Computes the CRC32C (Castagnoli) checksum of `data`.
///
/// This uses the standard initial value and final inversion, so it matches
/// other CRC32C implementations: the ASCII string `"123456789"` hashes to
/// `0xE3069283`.
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    update(0xFFFF_FFFF, data) ^ 0xFFFF_FFFF
}

/// Computes the CRC32C of a page while treating the checksum field as zero.
///
/// The page checksum covers the whole page, but the field that stores the
/// result must not influence it; zeroing it virtually (without touching the
/// caller's bytes) makes the checksum idempotent and verifiable.
#[must_use]
pub fn page_checksum(page: &[u8]) -> u32 {
    if page.len() < PAGE_CHECKSUM_OFFSET + 2 {
        return crc32c(page);
    }
    let mut crc = 0xFFFF_FFFF;
    crc = update(crc, &page[..PAGE_CHECKSUM_OFFSET]);
    crc = update(crc, &[0, 0]);
    crc = update(crc, &page[PAGE_CHECKSUM_OFFSET + 2..]);
    crc ^ 0xFFFF_FFFF
}

/// Folds the 32-bit page CRC into the 16-bit value stored in the header.
#[must_use]
pub fn page_checksum16(page: &[u8]) -> u16 {
    let crc = page_checksum(page);
    (crc ^ (crc >> 16)) as u16
}

/// Returns `true` when the stored header checksum matches the page contents.
///
/// Pages shorter than the header always fail verification.
#[must_use]
pub fn verify_page_checksum(page: &[u8]) -> bool {
    if page.len() < PAGE_CHECKSUM_OFFSET + 2 {
        return false;
    }
    let stored = u16::from_le_bytes([page[PAGE_CHECKSUM_OFFSET], page[PAGE_CHECKSUM_OFFSET + 1]]);
    stored == page_checksum16(page)
}

#[cfg(test)]
mod tests {
    use super::{crc32c, page_checksum, page_checksum16, verify_page_checksum};
    use crate::page::{PAGE_CHECKSUM_OFFSET, PAGE_SIZE, Page};

    #[test]
    fn crc32c_matches_the_standard_vector() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn crc32c_of_empty_input_is_zero() {
        assert_eq!(crc32c(b""), 0);
    }

    #[test]
    fn crc32c_detects_single_bit_changes() {
        let a = crc32c(b"rusty postgresql");
        let b = crc32c(b"rusty PostgreSQL");
        assert_ne!(a, b);
    }

    #[test]
    fn page_checksum_ignores_the_checksum_field() {
        let mut page = Page::new();
        page.init();
        let before = page_checksum(page.as_bytes());
        page.set_checksum(0xABCD);
        let after = page_checksum(page.as_bytes());
        assert_eq!(before, after);
    }

    #[test]
    fn page_checksum_verifies_and_detects_corruption() {
        let mut page = Page::new();
        page.init();
        page.update_checksum();
        assert!(verify_page_checksum(page.as_bytes()));
        assert_eq!(page.checksum(), page_checksum16(page.as_bytes()));

        page.as_bytes_mut()[PAGE_SIZE - 1] ^= 0xFF;
        assert!(!verify_page_checksum(page.as_bytes()));
    }

    #[test]
    fn short_input_is_handled_without_panicking() {
        assert!(!verify_page_checksum(&[0u8; 4]));
        assert_eq!(page_checksum(&[1, 2, 3]), crc32c(&[1, 2, 3]));
        let _ = page_checksum16(&[]);
        assert_eq!(PAGE_CHECKSUM_OFFSET, 8);
    }
}
