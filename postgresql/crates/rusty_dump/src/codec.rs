//! Data-block codecs for the custom archive.
//!
//! The archive header records one codec for every data block. `None` stores
//! bytes verbatim; [`ArchiveCodec::Rle`] stores a run-length encoded block
//! prefixed with the original length. The RLE format is:
//!
//! * a token below `128` is a literal run of `token + 1` bytes;
//! * a token at least `128` repeats the next byte `(token - 128) + 2` times.

use std::fmt;

/// A codec for archive data blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveCodec {
    /// Store bytes unchanged.
    #[default]
    None,
    /// Run-length encoding.
    Rle,
}

impl ArchiveCodec {
    /// The codec selected by a `--compress` level.
    ///
    /// Levels `1` through `9` all select RLE, the only compressing codec, so
    /// the levels collapse.
    pub fn from_level(level: u8) -> Self {
        if level == 0 { Self::None } else { Self::Rle }
    }

    /// The stable identifier stored in the archive header.
    pub fn id(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Rle => 1,
        }
    }

    /// Decodes a stored identifier.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError::UnknownCodec`] for an identifier this version
    /// does not know.
    pub fn from_id(id: u8) -> Result<Self, CodecError> {
        match id {
            0 => Ok(Self::None),
            1 => Ok(Self::Rle),
            other => Err(CodecError::UnknownCodec(other)),
        }
    }

    /// A short human-readable name.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Rle => "rle",
        }
    }
}

/// A codec error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// The compressed stream ends in the middle of a token.
    Truncated,
    /// The decompressed data is longer than the recorded length.
    TooLong,
    /// The decompressed data is shorter than the recorded length.
    LengthMismatch {
        /// Length recorded in the block prefix.
        expected: usize,
        /// Length actually produced.
        actual: usize,
    },
    /// An unknown codec identifier was stored.
    UnknownCodec(u8),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("compressed block is truncated"),
            Self::TooLong => f.write_str("compressed block expands past its recorded length"),
            Self::LengthMismatch { expected, actual } => write!(
                f,
                "compressed block records {expected} bytes but produced {actual}"
            ),
            Self::UnknownCodec(id) => write!(f, "unknown archive codec {id}"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Compresses `input` with run-length encoding.
pub fn rle_compress(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let mut run = 1;
        while index + run < input.len() && input[index + run] == input[index] && run < 129 {
            run += 1;
        }
        if run >= 2 {
            out.push(128 + u8::try_from(run - 2).unwrap_or(127));
            out.push(input[index]);
            index += run;
            continue;
        }
        let start = index;
        index += 1;
        while index < input.len() && index - start < 128 {
            if index + 1 < input.len() && input[index] == input[index + 1] {
                break;
            }
            index += 1;
        }
        out.push(u8::try_from(index - start - 1).unwrap_or(127));
        out.extend_from_slice(&input[start..index]);
    }
    out
}

/// Expands an RLE block that should contain `expected` bytes.
///
/// # Errors
///
/// Returns a [`CodecError`] for a truncated stream or a length mismatch.
pub fn rle_decompress(input: &[u8], expected: usize) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(expected);
    let mut index = 0;
    while index < input.len() {
        let token = input[index];
        index += 1;
        if token < 128 {
            let length = usize::from(token) + 1;
            let end = index.checked_add(length).ok_or(CodecError::Truncated)?;
            if end > input.len() {
                return Err(CodecError::Truncated);
            }
            out.extend_from_slice(&input[index..end]);
            index = end;
        } else {
            let length = usize::from(token - 128) + 2;
            let byte = *input.get(index).ok_or(CodecError::Truncated)?;
            index += 1;
            out.resize(out.len() + length, byte);
        }
        if out.len() > expected {
            return Err(CodecError::TooLong);
        }
    }
    if out.len() != expected {
        return Err(CodecError::LengthMismatch {
            expected,
            actual: out.len(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_collapse_to_the_available_codecs() {
        assert_eq!(ArchiveCodec::from_level(0), ArchiveCodec::None);
        assert_eq!(ArchiveCodec::from_level(1), ArchiveCodec::Rle);
        assert_eq!(ArchiveCodec::from_level(9), ArchiveCodec::Rle);
    }

    #[test]
    fn codec_ids_roundtrip() {
        for codec in [ArchiveCodec::None, ArchiveCodec::Rle] {
            assert_eq!(ArchiveCodec::from_id(codec.id()).unwrap(), codec);
            assert!(!codec.name().is_empty());
        }
        assert_eq!(
            ArchiveCodec::from_id(200),
            Err(CodecError::UnknownCodec(200))
        );
    }

    #[test]
    fn rle_roundtrips_various_inputs() {
        for input in [
            Vec::new(),
            b"a".to_vec(),
            b"aaaaaaaaaa".to_vec(),
            b"abcabcabc".to_vec(),
            vec![7u8; 1000],
            (0..=255u8).collect::<Vec<_>>(),
        ] {
            let compressed = rle_compress(&input);
            assert_eq!(rle_decompress(&compressed, input.len()).unwrap(), input);
        }
    }

    #[test]
    fn rle_shrinks_long_runs() {
        let input = vec![9u8; 500];
        assert!(rle_compress(&input).len() < input.len());
    }

    #[test]
    fn rle_rejects_truncated_input() {
        let compressed = rle_compress(b"aaaa");
        assert_eq!(
            rle_decompress(&compressed[..1], 4),
            Err(CodecError::Truncated)
        );
    }

    #[test]
    fn rle_rejects_a_length_mismatch() {
        let compressed = rle_compress(b"aaaa");
        assert!(matches!(
            rle_decompress(&compressed, 5),
            Err(CodecError::LengthMismatch { .. })
        ));
        assert_eq!(rle_decompress(&compressed, 3), Err(CodecError::TooLong));
    }
}
