//! FastLanes-style bit packing.
//!
//! Values are processed in vectors of [`VECTOR_VALUES`] (1024) values. Inside a
//! vector the values are distributed round-robin over [`LANES`] (64) lanes:
//! value `i` of a vector belongs to lane `i % LANES`. Each lane is then packed
//! as one contiguous LSB-first bit stream. Because every lane holds exactly 16
//! values for a full vector, unpacking a lane does the same amount of work for
//! every bit width, which is the property FastLanes exploits for SIMD-friendly
//! decoding. Partial vectors use the same lane assignment; the number of values
//! in a lane is derived from the total count, so no metadata is needed.

use crate::bits::{BitReader, BitWriter};
use crate::error::CodecError;

/// Number of values in a packing vector.
pub const VECTOR_VALUES: usize = 1024;

/// Number of interleaved lanes in a packing vector.
pub const LANES: usize = 64;

/// Minimum bit width needed to represent every value (0 for an empty slice).
pub fn bit_width_for(values: &[u64]) -> u8 {
    let Some(max) = values.iter().copied().max() else {
        return 0;
    };
    (64 - max.leading_zeros()) as u8
}

/// Number of values stored in `lane` when a vector holds `count` values.
fn values_in_lane(count: usize, lane: usize) -> usize {
    let base = count / LANES;
    let extra = count % LANES;
    base + usize::from(lane < extra)
}

/// Packs values with the given bit width.
///
/// Values that do not fit in `bit_width` bits and widths above 64 are rejected
/// by [`try_pack`]; this convenience wrapper returns an empty buffer for such
/// input. Use [`try_pack`] when the error matters.
pub fn pack(values: &[u64], bit_width: u8) -> Vec<u8> {
    try_pack(values, bit_width).unwrap_or_default()
}

/// Checked variant of [`pack`].
pub fn try_pack(values: &[u64], bit_width: u8) -> Result<Vec<u8>, CodecError> {
    if bit_width > 64 {
        return Err(CodecError::InvalidBitWidth);
    }
    if bit_width < 64 && values.iter().any(|&value| value >> bit_width != 0) {
        return Err(CodecError::Overflow);
    }
    let mut writer = BitWriter::new();
    for chunk in values.chunks(VECTOR_VALUES) {
        for lane in 0..LANES {
            for index in (lane..chunk.len()).step_by(LANES) {
                writer.write(chunk[index], bit_width);
            }
        }
    }
    Ok(writer.finish())
}

/// Unpacks `count` values previously produced by [`pack`].
///
/// Malformed input yields an empty vector; use [`try_unpack`] to observe the
/// error. This function never panics, whatever the input.
pub fn unpack(bytes: &[u8], bit_width: u8, count: usize) -> Vec<u64> {
    try_unpack(bytes, bit_width, count).unwrap_or_default()
}

/// Checked variant of [`unpack`].
///
/// The byte length must be exactly the number of bytes needed for
/// `count * bit_width` bits (zero-padded to a byte boundary).
pub fn try_unpack(bytes: &[u8], bit_width: u8, count: usize) -> Result<Vec<u64>, CodecError> {
    if bit_width > 64 {
        return Err(CodecError::InvalidBitWidth);
    }
    if count > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    let bits = count
        .checked_mul(usize::from(bit_width))
        .ok_or(CodecError::Overflow)?;
    let expected = bits.div_ceil(8);
    if bytes.len() < expected {
        return Err(CodecError::Truncated);
    }
    if bytes.len() > expected {
        return Err(CodecError::corrupt("trailing bytes after bit-packed data"));
    }
    let mut out = vec![0u64; count];
    if bit_width == 0 {
        return Ok(out);
    }
    let mut reader = BitReader::new(bytes);
    for start in (0..count).step_by(VECTOR_VALUES) {
        let chunk_len = (count - start).min(VECTOR_VALUES);
        for lane in 0..LANES {
            let in_lane = values_in_lane(chunk_len, lane);
            for position in 0..in_lane {
                out[start + lane + position * LANES] = reader.read(bit_width)?;
            }
        }
    }
    Ok(out)
}

/// Which bit-unpacking implementation is selected at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnpackImplementation {
    /// The reference bit-by-bit decoder.
    Scalar,
    /// Word-at-a-time decoding for byte-aligned widths.
    Vectorized,
}

/// Selects the unpacking implementation from the available SIMD features.
#[must_use]
pub fn unpack_implementation() -> UnpackImplementation {
    if rusty_sys::simd::avx2_available() || rusty_sys::simd::neon_available() {
        UnpackImplementation::Vectorized
    } else {
        UnpackImplementation::Scalar
    }
}

/// Decodes with the runtime-selected implementation.
pub fn try_unpack_selected(
    bytes: &[u8],
    bit_width: u8,
    count: usize,
) -> Result<Vec<u64>, CodecError> {
    match unpack_implementation() {
        UnpackImplementation::Vectorized => try_unpack_vectorized(bytes, bit_width, count),
        UnpackImplementation::Scalar => try_unpack(bytes, bit_width, count),
    }
}

/// Word-at-a-time unpacking for byte-aligned widths (8, 16, 32, 64).
///
/// Other widths fall back to the scalar reference. The lane layout is the same
/// as [`try_unpack`], so both implementations produce identical values.
pub fn try_unpack_vectorized(
    bytes: &[u8],
    bit_width: u8,
    count: usize,
) -> Result<Vec<u64>, CodecError> {
    if bit_width > 64 {
        return Err(CodecError::InvalidBitWidth);
    }
    if count > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    if !matches!(bit_width, 0 | 8 | 16 | 32 | 64) {
        return try_unpack(bytes, bit_width, count);
    }
    let bits = count
        .checked_mul(usize::from(bit_width))
        .ok_or(CodecError::Overflow)?;
    let expected = bits.div_ceil(8);
    if bytes.len() < expected {
        return Err(CodecError::Truncated);
    }
    if bytes.len() > expected {
        return Err(CodecError::corrupt("trailing bytes after bit-packed data"));
    }
    if bit_width == 0 {
        return Ok(vec![0; count]);
    }
    let bytes_per_value = usize::from(bit_width / 8);
    let mut out = vec![0u64; count];
    let mut position = 0usize;
    for start in (0..count).step_by(VECTOR_VALUES) {
        let chunk_len = (count - start).min(VECTOR_VALUES);
        for lane in 0..LANES {
            let in_lane = values_in_lane(chunk_len, lane);
            let needed = in_lane * bytes_per_value;
            let end = position.checked_add(needed).ok_or(CodecError::Overflow)?;
            let slice = bytes.get(position..end).ok_or(CodecError::Truncated)?;
            position = end;
            decode_aligned_lane(slice, bit_width, in_lane, &mut out, start + lane)?;
        }
    }
    Ok(out)
}

fn decode_aligned_lane(
    slice: &[u8],
    bit_width: u8,
    count: usize,
    out: &mut [u64],
    first: usize,
) -> Result<(), CodecError> {
    let mut written = 0usize;
    let mut position = 0usize;
    while written < count {
        match bit_width {
            8 => {
                while written + 8 <= count {
                    let word = read_word(slice, &mut position)?;
                    for offset in 0..8 {
                        out[first + (written + offset) * LANES] = (word >> (8 * offset)) & 0xff;
                    }
                    written += 8;
                }
                while written < count {
                    out[first + written * LANES] = u64::from(slice[position]);
                    position += 1;
                    written += 1;
                }
            }
            16 => {
                while written + 4 <= count {
                    let word = read_word(slice, &mut position)?;
                    for offset in 0..4 {
                        out[first + (written + offset) * LANES] = (word >> (16 * offset)) & 0xffff;
                    }
                    written += 4;
                }
                while written < count {
                    let raw = u16::from_le_bytes([slice[position], slice[position + 1]]);
                    out[first + written * LANES] = u64::from(raw);
                    position += 2;
                    written += 1;
                }
            }
            32 => {
                while written + 2 <= count {
                    let word = read_word(slice, &mut position)?;
                    out[first + written * LANES] = word & 0xffff_ffff;
                    out[first + (written + 1) * LANES] = word >> 32;
                    written += 2;
                }
                while written < count {
                    let raw = u32::from_le_bytes([
                        slice[position],
                        slice[position + 1],
                        slice[position + 2],
                        slice[position + 3],
                    ]);
                    out[first + written * LANES] = u64::from(raw);
                    position += 4;
                    written += 1;
                }
            }
            64 => {
                while written < count {
                    out[first + written * LANES] = read_word(slice, &mut position)?;
                    written += 1;
                }
            }
            _ => return Err(CodecError::InvalidBitWidth),
        }
    }
    Ok(())
}

fn read_word(slice: &[u8], position: &mut usize) -> Result<u64, CodecError> {
    let end = (*position).checked_add(8).ok_or(CodecError::Overflow)?;
    let bytes = slice.get(*position..end).ok_or(CodecError::Truncated)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(bytes);
    *position = end;
    Ok(u64::from_le_bytes(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed
    }

    #[test]
    fn bit_width_detection() {
        assert_eq!(bit_width_for(&[]), 0);
        assert_eq!(bit_width_for(&[0]), 0);
        assert_eq!(bit_width_for(&[1]), 1);
        assert_eq!(bit_width_for(&[2]), 2);
        assert_eq!(bit_width_for(&[255]), 8);
        assert_eq!(bit_width_for(&[256]), 9);
        assert_eq!(bit_width_for(&[u64::MAX]), 64);
    }

    #[test]
    fn known_small_vector() {
        // Four values, four lanes, two bits each: 00 01 10 11 (LSB first).
        let packed = pack(&[0, 1, 2, 3], 2);
        assert_eq!(packed, vec![0b1110_0100]);
        assert_eq!(try_unpack(&packed, 2, 4).expect("unpack"), vec![0, 1, 2, 3]);
    }

    #[test]
    fn known_single_lane_vector() {
        // 1024 values of width 1: every lane holds 16 values, all ones.
        let values = vec![1u64; VECTOR_VALUES];
        let packed = pack(&values, 1);
        assert_eq!(packed.len(), VECTOR_VALUES / 8);
        assert!(packed.iter().all(|&byte| byte == 0xff));
        assert_eq!(
            try_unpack(&packed, 1, VECTOR_VALUES).expect("unpack"),
            values
        );
    }

    #[test]
    fn full_width_roundtrip() {
        let mut seed = 7;
        let values: Vec<u64> = (0..VECTOR_VALUES).map(|_| lcg(&mut seed)).collect();
        let packed = try_pack(&values, 64).expect("pack");
        assert_eq!(packed.len(), VECTOR_VALUES * 8);
        assert_eq!(
            try_unpack(&packed, 64, values.len()).expect("unpack"),
            values
        );
    }

    #[test]
    fn every_width_roundtrip() {
        let mut seed = 11;
        for width in 0..=64u8 {
            let mask = if width == 64 {
                u64::MAX
            } else {
                (1u64 << width) - 1
            };
            let values: Vec<u64> = (0..137).map(|_| lcg(&mut seed) & mask).collect();
            let packed = try_pack(&values, width).expect("pack");
            assert_eq!(
                try_unpack(&packed, width, values.len()).expect("unpack"),
                values,
                "width {width}"
            );
        }
    }

    #[test]
    fn partial_vector_roundtrip() {
        for count in [1usize, 2, 63, 64, 65, 1023, 1025, 2049] {
            let values: Vec<u64> = (0..count as u64).map(|value| value % 1000).collect();
            let width = bit_width_for(&values);
            let packed = try_pack(&values, width).expect("pack");
            assert_eq!(
                try_unpack(&packed, width, count).expect("unpack"),
                values,
                "count {count}"
            );
        }
    }

    #[test]
    fn malformed_input_is_an_error() {
        let packed = pack(&[1, 2, 3, 4], 3);
        assert_eq!(
            try_unpack(&packed[..packed.len() - 1], 3, 4),
            Err(CodecError::Truncated)
        );
        let mut extra = packed.clone();
        extra.push(0);
        assert!(matches!(
            try_unpack(&extra, 3, 4),
            Err(CodecError::Corrupt(_))
        ));
        assert_eq!(try_unpack(&packed, 65, 4), Err(CodecError::InvalidBitWidth));
        assert!(unpack(&[0xff], 9, usize::MAX).is_empty());
    }

    #[test]
    fn pack_rejects_values_that_do_not_fit() {
        assert_eq!(try_pack(&[4], 2), Err(CodecError::Overflow));
        assert_eq!(try_pack(&[1], 65), Err(CodecError::InvalidBitWidth));
        assert!(pack(&[4], 2).is_empty());
    }

    #[test]
    fn vectorized_unpack_matches_scalar_for_every_width() {
        let mut seed = 1234u64;
        for width in 0..=64u8 {
            let mask = if width == 64 {
                u64::MAX
            } else if width == 0 {
                0
            } else {
                (1u64 << width) - 1
            };
            for count in [0usize, 1, 7, 8, 63, 64, 65, 137, 1024, 1025] {
                let values: Vec<u64> = (0..count).map(|_| lcg(&mut seed) & mask).collect();
                let packed = pack(&values, width);
                let scalar = try_unpack(&packed, width, count).expect("scalar");
                let vectorized = try_unpack_vectorized(&packed, width, count).expect("vectorized");
                assert_eq!(vectorized, scalar, "width {width}, count {count}");
                assert_eq!(
                    try_unpack_selected(&packed, width, count).expect("selected"),
                    scalar
                );
            }
        }
        assert!(matches!(
            unpack_implementation(),
            UnpackImplementation::Scalar | UnpackImplementation::Vectorized
        ));
    }

    #[test]
    fn deterministic_output() {
        let values: Vec<u64> = (0..300).map(|value| value * 37 % 91).collect();
        assert_eq!(pack(&values, 7), pack(&values, 7));
    }
}
