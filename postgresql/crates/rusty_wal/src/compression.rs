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
    use super::{NoCompression, RleCodec, WalCodec, WalStats};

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
}
