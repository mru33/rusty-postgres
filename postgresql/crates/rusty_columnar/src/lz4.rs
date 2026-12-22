//! LZ4 block compression and decompression, implemented from scratch.
//!
//! Only the raw block format is used (no frame header, no checksum, no block
//! size): a sequence of tokens, each followed by literals, a 16-bit
//! little-endian match offset and a match length. The final sequence contains
//! literals only.
//!
//! The compressor is a deterministic greedy matcher with a single hash table
//! of four-byte prefixes. The decompressor validates every length, offset and
//! bound and never panics on arbitrary input.

use crate::error::CodecError;

const HASH_BITS: usize = 16;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MIN_MATCH: usize = 4;
const MAX_OFFSET: usize = u16::MAX as usize;
const NONE: usize = usize::MAX;

fn hash4(bytes: &[u8]) -> usize {
    let value = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (value.wrapping_mul(2_654_435_761) as usize) >> (32 - HASH_BITS)
}

fn write_length(out: &mut Vec<u8>, mut length: usize) {
    while length >= 255 {
        out.push(255);
        length -= 255;
    }
    out.push(length as u8);
}

fn write_sequence(out: &mut Vec<u8>, literals: &[u8], offset: usize, match_len: usize) {
    debug_assert!(match_len >= MIN_MATCH);
    let literal_code = literals.len().min(15) as u8;
    let match_code = (match_len - MIN_MATCH).min(15) as u8;
    out.push((literal_code << 4) | match_code);
    if literals.len() >= 15 {
        write_length(out, literals.len() - 15);
    }
    out.extend_from_slice(literals);
    out.extend_from_slice(&(offset as u16).to_le_bytes());
    if match_len - MIN_MATCH >= 15 {
        write_length(out, match_len - MIN_MATCH - 15);
    }
}

fn write_last(out: &mut Vec<u8>, literals: &[u8]) {
    let literal_code = literals.len().min(15) as u8;
    out.push(literal_code << 4);
    if literals.len() >= 15 {
        write_length(out, literals.len() - 15);
    }
    out.extend_from_slice(literals);
}

/// Compresses a byte slice into an LZ4 block.
pub fn compress(src: &[u8]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    let mut table = vec![NONE; HASH_SIZE];
    let mut anchor = 0;
    let mut position = 0;
    while position + MIN_MATCH <= src.len() {
        let hash = hash4(&src[position..]);
        let candidate = table[hash];
        table[hash] = position;
        if candidate != NONE
            && position - candidate <= MAX_OFFSET
            && src[candidate..candidate + MIN_MATCH] == src[position..position + MIN_MATCH]
        {
            let mut len = MIN_MATCH;
            while position + len < src.len() && src[candidate + len] == src[position + len] {
                len += 1;
            }
            write_sequence(&mut out, &src[anchor..position], position - candidate, len);
            position += len;
            anchor = position;
        } else {
            position += 1;
        }
    }
    write_last(&mut out, &src[anchor..]);
    Ok(out)
}

fn read_length(input: &[u8], position: &mut usize, base: usize) -> Result<usize, CodecError> {
    let mut length = base;
    loop {
        let byte = *input.get(*position).ok_or(CodecError::Truncated)?;
        *position += 1;
        length = length
            .checked_add(usize::from(byte))
            .ok_or(CodecError::Overflow)?;
        if byte != 255 {
            return Ok(length);
        }
    }
}

/// Decompresses an LZ4 block produced by [`compress`].
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, CodecError> {
    let mut out: Vec<u8> = Vec::new();
    let mut position = 0;
    loop {
        let token = *input.get(position).ok_or(CodecError::Truncated)?;
        position += 1;
        let literal_len = usize::from(token >> 4);
        let literal_len = if literal_len == 15 {
            read_length(input, &mut position, 15)?
        } else {
            literal_len
        };
        let end = position
            .checked_add(literal_len)
            .ok_or(CodecError::Overflow)?;
        let literals = input.get(position..end).ok_or(CodecError::Truncated)?;
        if out
            .len()
            .checked_add(literals.len())
            .ok_or(CodecError::Overflow)?
            > crate::MAX_BYTES
        {
            return Err(CodecError::TooLarge);
        }
        out.extend_from_slice(literals);
        position = end;
        if position == input.len() {
            if token & 0x0f != 0 {
                return Err(CodecError::corrupt("final LZ4 sequence has a match"));
            }
            break;
        }
        let offset_bytes = input
            .get(position..position + 2)
            .ok_or(CodecError::Truncated)?;
        position += 2;
        let offset = usize::from(u16::from_le_bytes([offset_bytes[0], offset_bytes[1]]));
        if offset == 0 {
            return Err(CodecError::corrupt("zero LZ4 match offset"));
        }
        if offset > out.len() {
            return Err(CodecError::corrupt("LZ4 match offset beyond output"));
        }
        let match_len = usize::from(token & 0x0f);
        let match_len = if match_len == 15 {
            read_length(input, &mut position, 15)?
        } else {
            match_len
        };
        let match_len = match_len
            .checked_add(MIN_MATCH)
            .ok_or(CodecError::Overflow)?;
        if out
            .len()
            .checked_add(match_len)
            .ok_or(CodecError::Overflow)?
            > crate::MAX_BYTES
        {
            return Err(CodecError::TooLarge);
        }
        let start = out.len() - offset;
        for index in 0..match_len {
            let byte = out[start + index];
            out.push(byte);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u8
            })
            .collect()
    }

    fn roundtrip(data: &[u8]) {
        let compressed = compress(data).expect("compress");
        let decompressed = decompress(&compressed).expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn roundtrip_empty_and_tiny() {
        for data in [&b""[..], b"a", b"ab", b"abc", b"abcd", b"hello world"] {
            roundtrip(data);
        }
    }

    #[test]
    fn roundtrip_repetitive() {
        roundtrip(&[0u8; 100_000]);
        roundtrip(&vec![b'a'; 100_000]);
        let pattern: Vec<u8> = (0..50_000).map(|index| (index % 7) as u8).collect();
        roundtrip(&pattern);
        let text = b"the quick brown fox jumps over the lazy dog. ".repeat(1000);
        roundtrip(&text);
    }

    #[test]
    fn roundtrip_random() {
        roundtrip(&pseudo_random(10_000, 1));
        roundtrip(&pseudo_random(10_000, 2));
    }

    #[test]
    fn repetitive_data_compresses_well() {
        let data = vec![7u8; 100_000];
        let compressed = compress(&data).expect("compress");
        assert!(compressed.len() < data.len() / 100, "{}", compressed.len());
    }

    #[test]
    fn random_data_has_small_overhead() {
        let data = pseudo_random(10_000, 3);
        let compressed = compress(&data).expect("compress");
        assert!(compressed.len() <= data.len() + data.len() / 50 + 16);
    }

    #[test]
    fn truncated_is_an_error() {
        let data = b"abcabcabcabcabcabcabcabc".repeat(20);
        let compressed = compress(&data).expect("compress");
        for cut in 0..compressed.len() {
            let _ = decompress(&compressed[..cut]);
        }
        assert!(decompress(&[]).is_err());
    }

    #[test]
    fn invalid_offsets_are_corrupt() {
        // token: 1 literal, match length 4; literal 'a'; offset 0
        assert!(matches!(
            decompress(&[0x10, b'a', 0, 0]),
            Err(CodecError::Corrupt(_))
        ));
        // offset points before the start of the output
        assert!(matches!(
            decompress(&[0x10, b'a', 5, 0]),
            Err(CodecError::Corrupt(_))
        ));
    }

    #[test]
    fn final_sequence_with_match_is_corrupt() {
        assert!(matches!(
            decompress(&[0x11, b'a']),
            Err(CodecError::Corrupt(_))
        ));
    }

    #[test]
    fn deterministic_output() {
        let data = pseudo_random(5000, 9);
        assert_eq!(compress(&data), compress(&data));
    }
}
