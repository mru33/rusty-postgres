//! Gorilla XOR compression for floating point and integer bit patterns.
//!
//! The first value is stored verbatim. Each following value is XORed with its
//! predecessor: a zero XOR costs one bit, a non-zero XOR stores the meaningful
//! bits between the leading and trailing zero runs. A window (leading,
//! trailing) is reused while it still covers the meaningful bits.
//!
//! Layout: `count` varint, then the first value as 8 little-endian bytes, then
//! the bit stream. Padding bits at the end are zero.

use crate::bits::{BitReader, BitWriter};
use crate::error::CodecError;
use crate::varint::{decode_u64 as decode_varint, write_u64};

fn encode_bits(values: &[u64], out: &mut Vec<u8>) -> Result<(), CodecError> {
    write_u64(out, values.len() as u64);
    let Some(&first) = values.first() else {
        return Ok(());
    };
    out.extend_from_slice(&first.to_le_bytes());
    let mut writer = BitWriter::new();
    let mut previous = first;
    let mut previous_leading = 0u8;
    let mut previous_trailing = 0u8;
    let mut have_window = false;
    for &value in &values[1..] {
        let xor = value ^ previous;
        if xor == 0 {
            writer.write(0, 1);
        } else {
            writer.write(1, 1);
            let leading = xor.leading_zeros() as u8;
            let trailing = xor.trailing_zeros() as u8;
            if have_window && leading >= previous_leading && trailing >= previous_trailing {
                writer.write(0, 1);
                let len = 64 - previous_leading - previous_trailing;
                writer.write(xor >> previous_trailing, len);
            } else {
                writer.write(1, 1);
                let len = 64 - leading - trailing;
                writer.write(u64::from(leading), 6);
                writer.write(u64::from(len - 1), 6);
                writer.write(xor >> trailing, len);
                previous_leading = leading;
                previous_trailing = trailing;
                have_window = true;
            }
        }
        previous = value;
    }
    out.extend_from_slice(&writer.finish());
    Ok(())
}

fn decode_bits(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    let (count, mut position) = decode_varint(input)?;
    let count = usize::try_from(count).map_err(|_| CodecError::TooLarge)?;
    if count > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    if count == 0 {
        if position != input.len() {
            return Err(CodecError::corrupt(
                "trailing bytes after empty gorilla stream",
            ));
        }
        return Ok(Vec::new());
    }
    let first_bytes = input
        .get(position..position + 8)
        .ok_or(CodecError::Truncated)?;
    position += 8;
    let mut first_array = [0u8; 8];
    first_array.copy_from_slice(first_bytes);
    let first = u64::from_le_bytes(first_array);
    let mut out = Vec::with_capacity(count);
    out.push(first);
    let mut reader = BitReader::new(&input[position..]);
    let mut previous = first;
    let mut previous_leading = 0u8;
    let mut previous_trailing = 0u8;
    let mut have_window = false;
    for _ in 1..count {
        if reader.read_bit()? {
            let new_window = reader.read_bit()?;
            let len = if new_window {
                let leading = reader.read(6)? as u8;
                let len = reader.read(6)? as usize + 1;
                if usize::from(leading) + len > 64 {
                    return Err(CodecError::corrupt("gorilla window exceeds 64 bits"));
                }
                previous_leading = leading;
                previous_trailing = (64 - usize::from(leading) - len) as u8;
                have_window = true;
                len
            } else {
                if !have_window {
                    return Err(CodecError::corrupt(
                        "gorilla window reuse before definition",
                    ));
                }
                64 - usize::from(previous_leading) - usize::from(previous_trailing)
            };
            let bits = reader.read(len as u8)?;
            previous ^= bits << previous_trailing;
        }
        out.push(previous);
    }
    if reader.remaining() >= 8 {
        return Err(CodecError::corrupt("trailing bits after gorilla stream"));
    }
    while reader.remaining() > 0 {
        if reader.read(1)? != 0 {
            return Err(CodecError::corrupt("non-zero gorilla padding"));
        }
    }
    Ok(out)
}

/// Encodes `u64` values with Gorilla XOR compression.
pub fn encode_u64(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    encode_bits(values, &mut out)?;
    Ok(out)
}

/// Decodes data produced by [`encode_u64`].
pub fn decode_u64(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    decode_bits(input)
}

/// Encodes `f64` values (by bit pattern) with Gorilla XOR compression.
pub fn encode_f64(values: &[f64]) -> Result<Vec<u8>, CodecError> {
    let bits: Vec<u64> = values.iter().map(|value| value.to_bits()).collect();
    encode_u64(&bits)
}

/// Decodes data produced by [`encode_f64`].
pub fn decode_f64(input: &[u8]) -> Result<Vec<f64>, CodecError> {
    Ok(decode_u64(input)?.into_iter().map(f64::from_bits).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u64_roundtrip_corpora() {
        let corpora: Vec<Vec<u64>> = vec![
            vec![],
            vec![1],
            vec![9; 100],
            (0..200).collect(),
            vec![0, u64::MAX, 1, u64::MAX - 1],
        ];
        for values in corpora {
            let encoded = encode_u64(&values).expect("encode");
            assert_eq!(decode_u64(&encoded).expect("decode"), values);
        }
    }

    #[test]
    fn f64_roundtrip_special_values() {
        let values = vec![
            0.0,
            -0.0,
            1.5,
            -2.25,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            1e300,
            -1e-300,
        ];
        let encoded = encode_f64(&values).expect("encode");
        let decoded = decode_f64(&encoded).expect("decode");
        assert_eq!(decoded.len(), values.len());
        for (decoded, original) in decoded.iter().zip(values.iter()) {
            assert_eq!(decoded.to_bits(), original.to_bits());
        }
    }

    #[test]
    fn slowly_changing_floats_are_compact() {
        let values: Vec<f64> = (0..1000)
            .map(|index| 100.0 + f64::from(index) * 0.01)
            .collect();
        let encoded = encode_f64(&values).expect("encode");
        assert!(encoded.len() < values.len() * 8, "{}", encoded.len());
    }

    #[test]
    fn repeated_floats_are_very_compact() {
        let values = vec![1.5f64; 1000];
        let encoded = encode_f64(&values).expect("encode");
        assert!(encoded.len() < values.len() / 4, "{}", encoded.len());
    }

    #[test]
    fn truncated_is_an_error() {
        let encoded = encode_u64(&[1, 2, 3, 4, 5]).expect("encode");
        for cut in 0..encoded.len() {
            let _ = decode_u64(&encoded[..cut]);
        }
        assert_eq!(decode_u64(&[1]), Err(CodecError::Truncated));
    }

    #[test]
    fn deterministic_output() {
        let values = vec![1, 2, 2, 1024, 1025];
        assert_eq!(encode_u64(&values), encode_u64(&values));
    }
}
