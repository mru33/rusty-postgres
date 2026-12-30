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

/// Builds the four slicing-by-4 tables.
///
/// `tables[0]` is the bytewise table; each later table folds one more zero
/// byte into the recurrence, letting four input bytes be processed per
/// iteration without a serial dependency between the four lookups.  The
/// resulting register evolution is identical to the bytewise algorithm.
const fn build_tables() -> [[u32; 256]; 4] {
    let mut tables = [[0u32; 256]; 4];
    tables[0] = build_table();
    let mut slice = 1usize;
    while slice < 4 {
        let mut index = 0usize;
        while index < 256 {
            let previous = tables[slice - 1][index];
            tables[slice][index] = (previous >> 8) ^ tables[0][(previous & 0xFF) as usize];
            index += 1;
        }
        slice += 1;
    }
    tables
}

/// Precomputed CRC32C tables for the bytewise tail and slicing-by-4 bulk loop.
static TABLES: [[u32; 256]; 4] = build_tables();

/// Feeds `data` into a running, non-inverted CRC register, one byte at a time.
///
/// Used for the fewer than four trailing bytes of a sliced buffer and by
/// callers that feed several disjoint slices into one register.
fn update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        let index = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = TABLES[0][index] ^ (crc >> 8);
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
    // The four-byte body is written inline (rather than in a helper called per
    // chunk) so debug builds do not pay a call per four bytes.
    let mut crc = 0xFFFF_FFFFu32;
    let mut index = 0usize;
    while index + 4 <= data.len() {
        let folded = crc
            ^ u32::from_le_bytes([
                data[index],
                data[index + 1],
                data[index + 2],
                data[index + 3],
            ]);
        crc = TABLES[3][(folded & 0xFF) as usize]
            ^ TABLES[2][((folded >> 8) & 0xFF) as usize]
            ^ TABLES[1][((folded >> 16) & 0xFF) as usize]
            ^ TABLES[0][((folded >> 24) & 0xFF) as usize];
        index += 4;
    }
    crc = update(crc, &data[index..]);
    crc ^ 0xFFFF_FFFF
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
    fn slicing_matches_bytewise_for_every_length_and_alignment() {
        // Independent bytewise reference, written directly from the polynomial
        // so it cannot share an implementation bug with the sliced path.
        const POLY: u32 = 0x82F6_3B78;
        fn reference(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &byte in data {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ POLY
                    } else {
                        crc >> 1
                    };
                }
            }
            crc ^ 0xFFFF_FFFF
        }
        // Deterministic pseudo-random bytes with a non-zero period.
        let mut state = 0x1234_5678u32;
        let mut data = Vec::with_capacity(9000);
        while data.len() < 9000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            data.push((state & 0xFF) as u8);
        }
        for len in 0..=400 {
            assert_eq!(crc32c(&data[..len]), reference(&data[..len]), "len {len}");
        }
        for len in [1000, 4095, 4096, 4097, 8191, 8192, 8193, 9000] {
            assert_eq!(crc32c(&data[..len]), reference(&data[..len]), "len {len}");
        }
        // Same lengths at a shifted start exercise different chunk alignment.
        for start in 1..=7usize {
            let len = 4096;
            assert_eq!(
                crc32c(&data[start..start + len]),
                reference(&data[start..start + len]),
                "start {start}"
            );
        }
    }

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
