//! WAL record compression.
//!
//! A [`WalCodec`] is injected through [`crate::writer::WalConfig`].  The
//! default [`NoCompression`] leaves payloads untouched.  [`RleCodec`] is a
//! small built-in run-length codec used by tests and by deployments that want
//! a dependency-free fallback for repetitive payloads such as full-page images.
//!
//! Compressed records store the uncompressed payload length in the record
//! header.  The reader validates that length against a hard cap *before*
//! allocating or decompressing anything, so a malicious record cannot request
//! an unbounded allocation.

use crate::error::WalError;

/// A pluggable record-payload codec.
///
/// Codecs are shared by the writer thread and readers, so they must be
/// thread-safe.
pub trait WalCodec: Send + Sync {
    /// Compresses `input`, or returns `None` when the codec declines.
    fn compress(&self, input: &[u8]) -> Option<Vec<u8>>;

    /// Decompresses `input` into exactly `expected_len` bytes.
    ///
    /// Implementations must reject streams that would produce more or fewer
    /// bytes than requested.
    fn decompress(&self, input: &[u8], expected_len: usize) -> Result<Vec<u8>, WalError>;
}

/// Codec that never compresses.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoCompression;

impl WalCodec for NoCompression {
    fn compress(&self, _input: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn decompress(&self, _input: &[u8], _expected_len: usize) -> Result<Vec<u8>, WalError> {
        Err(WalError::corrupt(
            "record is compressed but the reader is configured with NoCompression",
        ))
    }
}

/// Shared [`NoCompression`] codec.
pub static NO_COMPRESSION: NoCompression = NoCompression;

const RLE_MAGIC: u8 = b'R';
const RLE_LITERAL: u8 = 0;
const RLE_REPEAT: u8 = 1;
const RLE_MAX_CHUNK: usize = u16::MAX as usize;
const RLE_MIN_RUN: usize = 3;

/// Dependency-free run-length codec.
///
/// The stream starts with `R` followed by tokens:
///
/// * `0, len (u16), bytes...` - a literal run;
/// * `1, len (u16), byte` - a repeated byte.
#[derive(Clone, Copy, Debug, Default)]
pub struct RleCodec;

impl RleCodec {
    fn run_length(input: &[u8], position: usize) -> usize {
        let byte = input[position];
        let mut len = 1;
        while position + len < input.len() && input[position + len] == byte && len < RLE_MAX_CHUNK {
            len += 1;
        }
        len
    }
}

impl WalCodec for RleCodec {
    fn compress(&self, input: &[u8]) -> Option<Vec<u8>> {
        if input.is_empty() {
            return None;
        }
        let mut out = vec![RLE_MAGIC];
        let mut position = 0;
        while position < input.len() {
            let run = Self::run_length(input, position);
            if run >= RLE_MIN_RUN {
                out.push(RLE_REPEAT);
                out.extend_from_slice(&(run as u16).to_le_bytes());
                out.push(input[position]);
                position += run;
                continue;
            }
            let start = position;
            position += run;
            while position < input.len() && position - start < RLE_MAX_CHUNK {
                let next = Self::run_length(input, position);
                if next >= RLE_MIN_RUN || position - start + next > RLE_MAX_CHUNK {
                    break;
                }
                position += next;
            }
            out.push(RLE_LITERAL);
            out.extend_from_slice(&((position - start) as u16).to_le_bytes());
            out.extend_from_slice(&input[start..position]);
        }
        Some(out)
    }

    fn decompress(&self, input: &[u8], expected_len: usize) -> Result<Vec<u8>, WalError> {
        if input.is_empty() {
            if expected_len == 0 {
                return Ok(Vec::new());
            }
            return Err(WalError::corrupt("RLE stream is empty"));
        }
        if input[0] != RLE_MAGIC {
            return Err(WalError::corrupt(
                "RLE stream has a bad magic byte; the record may use a different codec",
            ));
        }
        let mut out = Vec::new();
        let mut position = 1;
        while position < input.len() {
            let token = input[position];
            position += 1;
            if position + 2 > input.len() {
                return Err(WalError::corrupt("RLE token length is truncated"));
            }
            let count = u16::from_le_bytes([input[position], input[position + 1]]) as usize;
            position += 2;
            if count == 0 {
                return Err(WalError::corrupt("RLE token has zero length"));
            }
            if out.len() + count > expected_len {
                return Err(WalError::corrupt(format!(
                    "RLE stream expands past the declared {expected_len}-byte payload"
                )));
            }
            match token {
                RLE_LITERAL => {
                    if position + count > input.len() {
                        return Err(WalError::corrupt("RLE literal is truncated"));
                    }
                    out.extend_from_slice(&input[position..position + count]);
                    position += count;
                }
                RLE_REPEAT => {
                    if position >= input.len() {
                        return Err(WalError::corrupt("RLE repeat byte is missing"));
                    }
                    let byte = input[position];
                    position += 1;
                    for _ in 0..count {
                        out.push(byte);
                    }
                }
                other => {
                    return Err(WalError::corrupt(format!(
                        "RLE stream has unknown token {other}"
                    )));
                }
            }
        }
        if out.len() != expected_len {
            return Err(WalError::corrupt(format!(
                "RLE stream produced {} bytes, expected {expected_len}",
                out.len()
            )));
        }
        Ok(out)
    }
}

/// Shared [`RleCodec`] instance.
pub static RLE: RleCodec = RleCodec;

const LZ4_MIN_MATCH: usize = 4;
const LZ4_MFLIMIT: usize = 12;
const LZ4_LAST_LITERALS: usize = 5;
const LZ4_MAX_OFFSET: usize = u16::MAX as usize;
const LZ4_HASH_LOG: usize = 12;
const LZ4_HASH_SIZE: usize = 1 << LZ4_HASH_LOG;
const LZ4_HASH_MULTIPLIER: u32 = 2_654_435_761;

/// Largest LZ4 block this codec will expand to.
///
/// The record decoder applies its own, smaller cap; this is a second guard for
/// direct callers of [`WalCodec::decompress`].
pub const MAX_LZ4_OUTPUT: usize = 64 * 1024 * 1024;

/// LZ4 block codec implemented from scratch.
///
/// The compressor uses a 4096-entry hash table over four-byte sequences and
/// emits standard LZ4 sequences (token, literal length, literals, 16-bit
/// offset, match length).  The decompressor enforces the declared output
/// length before extending the buffer, so a malformed or malicious block
/// cannot allocate beyond the caller's expectation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lz4Codec;

impl Lz4Codec {
    fn hash(sequence: u32) -> usize {
        (sequence.wrapping_mul(LZ4_HASH_MULTIPLIER) >> (32 - LZ4_HASH_LOG)) as usize
    }

    fn read_u32(input: &[u8], position: usize) -> u32 {
        u32::from_le_bytes(
            input[position..position + 4]
                .try_into()
                .expect("callers check four bytes"),
        )
    }
}

impl WalCodec for Lz4Codec {
    fn compress(&self, input: &[u8]) -> Option<Vec<u8>> {
        if input.is_empty() {
            return Some(vec![0]);
        }
        let mut out = Vec::with_capacity(input.len() / 2 + 8);
        let mut table = vec![usize::MAX; LZ4_HASH_SIZE];
        let mut anchor = 0usize;
        let mut position = 0usize;
        let match_limit = input.len().saturating_sub(LZ4_LAST_LITERALS);
        let match_find_limit = input.len().saturating_sub(LZ4_MFLIMIT);

        while position + LZ4_MIN_MATCH <= input.len() && position < match_find_limit {
            let sequence = Self::read_u32(input, position);
            let slot = Self::hash(sequence);
            let candidate = table[slot];
            table[slot] = position;
            if candidate != usize::MAX
                && position - candidate <= LZ4_MAX_OFFSET
                && Self::read_u32(input, candidate) == sequence
            {
                let mut match_len = LZ4_MIN_MATCH;
                while position + match_len < match_limit
                    && input[candidate + match_len] == input[position + match_len]
                {
                    match_len += 1;
                }
                write_lz4_sequence(
                    &mut out,
                    &input[anchor..position],
                    (position - candidate) as u16,
                    match_len,
                );
                let match_end = position + match_len;
                let mut insert = position + 1;
                while insert + LZ4_MIN_MATCH <= input.len() && insert < match_end {
                    let hash = Self::hash(Self::read_u32(input, insert));
                    table[hash] = insert;
                    insert += 1;
                }
                position = match_end;
                anchor = position;
                continue;
            }
            position += 1;
        }
        write_lz4_last_literals(&mut out, &input[anchor..]);
        Some(out)
    }

    fn decompress(&self, input: &[u8], expected_len: usize) -> Result<Vec<u8>, WalError> {
        if expected_len > MAX_LZ4_OUTPUT {
            return Err(WalError::corrupt(format!(
                "LZ4 output of {expected_len} bytes exceeds the {MAX_LZ4_OUTPUT}-byte cap"
            )));
        }
        let mut out = Vec::new();
        let mut position = 0usize;
        while position < input.len() {
            let token = input[position];
            position += 1;

            let mut literal_len = usize::from(token >> 4);
            if literal_len == 15 {
                literal_len = literal_len
                    .checked_add(read_lz4_len(input, &mut position)?)
                    .ok_or_else(|| WalError::corrupt("LZ4 literal length overflow"))?;
            }
            if literal_len > expected_len - out.len() {
                return Err(WalError::corrupt(format!(
                    "LZ4 literal run of {literal_len} bytes exceeds the declared {expected_len}-byte output"
                )));
            }
            if literal_len > input.len() - position {
                return Err(WalError::corrupt("LZ4 literal run is truncated"));
            }
            out.extend_from_slice(&input[position..position + literal_len]);
            position += literal_len;

            if position == input.len() {
                break;
            }
            if input.len() - position < 2 {
                return Err(WalError::corrupt("LZ4 match offset is truncated"));
            }
            let offset = u16::from_le_bytes([input[position], input[position + 1]]) as usize;
            position += 2;
            if offset == 0 || offset > out.len() {
                return Err(WalError::corrupt(format!(
                    "LZ4 match offset {offset} is invalid at output position {}",
                    out.len()
                )));
            }

            let mut match_len = usize::from(token & 0x0F) + LZ4_MIN_MATCH;
            if token & 0x0F == 15 {
                match_len = match_len
                    .checked_add(read_lz4_len(input, &mut position)?)
                    .ok_or_else(|| WalError::corrupt("LZ4 match length overflow"))?;
            }
            if match_len > expected_len - out.len() {
                return Err(WalError::corrupt(format!(
                    "LZ4 match of {match_len} bytes exceeds the declared {expected_len}-byte output"
                )));
            }
            for _ in 0..match_len {
                let byte = out[out.len() - offset];
                out.push(byte);
            }
        }
        if out.len() != expected_len {
            return Err(WalError::corrupt(format!(
                "LZ4 block produced {} bytes, expected {expected_len}",
                out.len()
            )));
        }
        Ok(out)
    }
}

/// Shared [`Lz4Codec`] instance.
pub static LZ4: Lz4Codec = Lz4Codec;

fn write_lz4_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 255 {
        out.push(255);
        len -= 255;
    }
    out.push(len as u8);
}

fn write_lz4_sequence(out: &mut Vec<u8>, literals: &[u8], offset: u16, match_len: usize) {
    let literal_len = literals.len();
    let match_code = match_len - LZ4_MIN_MATCH;
    let token = ((literal_len.min(15) as u8) << 4) | match_code.min(15) as u8;
    out.push(token);
    if literal_len >= 15 {
        write_lz4_len(out, literal_len - 15);
    }
    out.extend_from_slice(literals);
    out.extend_from_slice(&offset.to_le_bytes());
    if match_code >= 15 {
        write_lz4_len(out, match_code - 15);
    }
}

fn write_lz4_last_literals(out: &mut Vec<u8>, literals: &[u8]) {
    let literal_len = literals.len();
    out.push((literal_len.min(15) as u8) << 4);
    if literal_len >= 15 {
        write_lz4_len(out, literal_len - 15);
    }
    out.extend_from_slice(literals);
}

fn read_lz4_len(input: &[u8], position: &mut usize) -> Result<usize, WalError> {
    let mut total = 0usize;
    loop {
        if *position >= input.len() {
            return Err(WalError::corrupt("LZ4 length extension is truncated"));
        }
        let byte = input[*position];
        *position += 1;
        total = total
            .checked_add(usize::from(byte))
            .ok_or_else(|| WalError::corrupt("LZ4 length overflow"))?;
        if byte != 255 {
            return Ok(total);
        }
    }
}

/// Counters describing payload compression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalStats {
    /// Records appended.
    pub records_written: u64,
    /// Records whose payload was stored compressed.
    pub compressed_records: u64,
    /// Payload bytes avoided by compression.
    pub bytes_saved: u64,
    /// Payload bytes before compression.
    pub raw_payload_bytes: u64,
    /// Payload bytes actually stored.
    pub stored_payload_bytes: u64,
}

impl WalStats {
    /// Fraction of payload bytes stored (`stored / raw`).
    ///
    /// Returns `1.0` before anything is written.
    pub fn ratio(&self) -> f64 {
        if self.raw_payload_bytes == 0 {
            1.0
        } else {
            self.stored_payload_bytes as f64 / self.raw_payload_bytes as f64
        }
    }

    /// Fraction of payload bytes saved (`1 - ratio`).
    pub fn saving_ratio(&self) -> f64 {
        1.0 - self.ratio()
    }

    /// Records one appended record.
    pub fn observe(&mut self, raw_payload_len: usize, stored_payload_len: usize, compressed: bool) {
        self.records_written += 1;
        self.raw_payload_bytes += raw_payload_len as u64;
        self.stored_payload_bytes += stored_payload_len as u64;
        if compressed {
            self.compressed_records += 1;
            self.bytes_saved += raw_payload_len.saturating_sub(stored_payload_len) as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Lz4Codec, MAX_LZ4_OUTPUT, NoCompression, RleCodec, WalCodec, WalStats};

    fn rng(state: &mut u64) -> u64 {
        let mut value = *state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *state = value;
        value
    }

    fn random_bytes(seed: &mut u64, len: usize) -> Vec<u8> {
        (0..len).map(|_| rng(seed) as u8).collect()
    }

    #[test]
    fn rle_roundtrips_repetitive_input() {
        let codec = RleCodec;
        let input = [vec![7u8; 300], b"abcabc".to_vec(), vec![0u8; 64]].concat();
        let compressed = codec.compress(&input).unwrap();
        assert!(compressed.len() < input.len());
        assert_eq!(codec.decompress(&compressed, input.len()).unwrap(), input);
    }

    #[test]
    fn rle_handles_mixed_and_incompressible_input() {
        let codec = RleCodec;
        for input in [
            b"a".to_vec(),
            b"aa".to_vec(),
            b"aaa".to_vec(),
            b"ab".to_vec(),
            (0u8..=255).collect::<Vec<_>>(),
        ] {
            let compressed = codec.compress(&input).unwrap();
            assert_eq!(codec.decompress(&compressed, input.len()).unwrap(), input);
        }
        assert!(codec.compress(&[]).is_none());
    }

    #[test]
    fn rle_rejects_bad_streams() {
        let codec = RleCodec;
        assert!(codec.decompress(b"", 4).is_err());
        assert!(codec.decompress(b"X", 0).is_err());
        assert!(
            codec
                .decompress(&[b'R', 0, 1, 0], 1)
                .unwrap_err()
                .is_corrupt()
        );
        assert!(
            codec
                .decompress(&[b'R', 9, 1, 0], 1)
                .unwrap_err()
                .is_corrupt()
        );
        assert!(
            codec
                .decompress(&[b'R', 0, 4, 0, b'a'], 1)
                .unwrap_err()
                .is_corrupt()
        );
        assert!(
            codec
                .decompress(&[b'R', 1, 2, 0], 1)
                .unwrap_err()
                .is_corrupt()
        );
        assert!(
            codec
                .decompress(&[b'R', 1, 1, 0, b'a'], 2)
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn no_compression_declines_and_rejects_decompression() {
        let codec = NoCompression;
        assert!(codec.compress(b"anything").is_none());
        assert!(codec.decompress(b"whatever", 8).unwrap_err().is_corrupt());
    }

    #[test]
    fn stats_track_ratio_and_savings() {
        let mut stats = WalStats::default();
        assert_eq!(stats.ratio(), 1.0);
        stats.observe(100, 40, true);
        stats.observe(50, 50, false);
        assert_eq!(stats.records_written, 2);
        assert_eq!(stats.compressed_records, 1);
        assert_eq!(stats.bytes_saved, 60);
        assert_eq!(stats.raw_payload_bytes, 150);
        assert_eq!(stats.stored_payload_bytes, 90);
        assert!((stats.ratio() - 0.6).abs() < f64::EPSILON);
        assert!((stats.saving_ratio() - 0.4).abs() < f64::EPSILON);
    }

    fn lz4_roundtrip(input: &[u8]) -> Vec<u8> {
        let compressed = Lz4Codec.compress(input).unwrap();
        assert_eq!(
            Lz4Codec.decompress(&compressed, input.len()).unwrap(),
            input
        );
        compressed
    }

    #[test]
    fn lz4_roundtrips_empty_and_single_bytes() {
        assert_eq!(Lz4Codec.compress(&[]).unwrap(), vec![0]);
        assert!(Lz4Codec.decompress(&[0], 0).unwrap().is_empty());
        for byte in [0u8, 1, 0x7F, 0xFF] {
            let compressed = lz4_roundtrip(&[byte]);
            assert_eq!(compressed, vec![0x10, byte]);
        }
    }

    #[test]
    fn lz4_roundtrips_repetitive_data_and_shrinks_it() {
        let input = vec![0xABu8; 1000];
        let compressed = lz4_roundtrip(&input);
        assert!(compressed.len() < input.len() / 4, "{}", compressed.len());
    }

    #[test]
    fn lz4_roundtrips_random_data() {
        let mut seed = 0x1234_5678_9ABC_DEF0;
        for len in [0usize, 1, 2, 3, 4, 11, 12, 13, 64, 4096] {
            let input = random_bytes(&mut seed, len);
            lz4_roundtrip(&input);
        }
    }

    #[test]
    fn lz4_roundtrips_mixed_data() {
        let mut seed = 0xDEAD_BEEF_CAFE_1234;
        let mut input = Vec::new();
        input.extend_from_slice(b"header:");
        input.extend(random_bytes(&mut seed, 300));
        input.extend(std::iter::repeat_n(0x11u8, 500));
        input.extend_from_slice(b"trailer:");
        input.extend(random_bytes(&mut seed, 50));
        lz4_roundtrip(&input);
    }

    #[test]
    fn lz4_decodes_embedded_reference_vectors() {
        // A final literal-only sequence: token 0x50, five literals.
        let literals = [0x50, b'a', b'b', b'c', b'd', b'e'];
        assert_eq!(Lz4Codec.decompress(&literals, 5).unwrap(), b"abcde");

        // Four literals, offset 4, match length 4, then one final literal.
        let matched = [0x40, b'a', b'b', b'c', b'd', 0x04, 0x00, 0x10, b'X'];
        assert_eq!(Lz4Codec.decompress(&matched, 9).unwrap(), b"abcdabcdX");

        // Extended literal length: 15 + 2 = 17 literals.
        let mut extended = vec![0xF0, 0x02];
        extended.extend(std::iter::repeat_n(b'z', 17));
        assert_eq!(Lz4Codec.decompress(&extended, 17).unwrap(), vec![b'z'; 17]);
    }

    #[test]
    fn lz4_compressor_matches_small_golden_blocks() {
        assert_eq!(
            Lz4Codec.compress(b"abcde").unwrap(),
            vec![0x50, b'a', b'b', b'c', b'd', b'e']
        );
        let twenty = vec![b'a'; 20];
        let mut expected = vec![0x1A, b'a', 0x01, 0x00, 0x50];
        expected.extend(std::iter::repeat_n(b'a', 5));
        assert_eq!(Lz4Codec.compress(&twenty).unwrap(), expected);
    }

    #[test]
    fn lz4_rejects_decompression_bombs() {
        let err = Lz4Codec.decompress(&[0], MAX_LZ4_OUTPUT + 1).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        // A tiny stream whose match length claims far more output than allowed.
        let bomb = [0x1F, b'a', 0x01, 0x00, 0xFF, 0xFF, 0x01];
        assert!(Lz4Codec.decompress(&bomb, 16).unwrap_err().is_corrupt());
    }

    #[test]
    fn lz4_rejects_corrupt_streams() {
        let cases: &[(&[u8], usize)] = &[
            (&[0x00, 0x00, 0x00], 4),
            (&[0x10, b'a', 0x05, 0x00], 8),
            (&[0x50, b'a'], 5),
            (&[0xF0], 16),
            (&[0x10, b'a'], 2),
            (&[0x1F, b'a', 0x01, 0x00, 0xFF, 0xFF, 0x01], 16),
        ];
        for (stream, expected) in cases {
            let err = Lz4Codec.decompress(stream, *expected).unwrap_err();
            assert!(err.is_corrupt(), "{err}");
        }
    }

    #[test]
    fn lz4_and_rle_reject_each_others_streams() {
        let rle_stream = RleCodec.compress(&[0xAAu8; 200]).unwrap();
        assert!(Lz4Codec.decompress(&rle_stream, 200).is_err());
        let lz4_stream = Lz4Codec.compress(&[0xAAu8; 200]).unwrap();
        assert!(RleCodec.decompress(&lz4_stream, 200).is_err());
    }
}
