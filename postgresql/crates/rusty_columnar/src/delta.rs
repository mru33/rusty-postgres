//! Delta and delta-of-delta encoding.
//!
//! The first value is stored verbatim as an unsigned varint. Every following
//! value stores the ZigZag-encoded difference to its predecessor (delta), or
//! the difference of consecutive deltas (delta of delta). Differences use
//! wrapping 64-bit arithmetic, so arbitrary value sequences round-trip.

use crate::error::CodecError;
use crate::varint::{decode_u64, write_u64, zigzag_decode, zigzag_encode};

/// Encodes values as first value plus ZigZag deltas.
pub fn encode(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    let Some(&first) = values.first() else {
        return Ok(out);
    };
    write_u64(&mut out, first);
    let mut previous = first;
    for &value in &values[1..] {
        let delta = (value as i64).wrapping_sub(previous as i64);
        write_u64(&mut out, zigzag_encode(delta));
        previous = value;
    }
    Ok(out)
}

/// Decodes data produced by [`encode`].
pub fn decode(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let (first, mut position) = decode_u64(input)?;
    let mut out = vec![first];
    let mut previous = first;
    while position < input.len() {
        let (raw, used) = decode_u64(&input[position..])?;
        position += used;
        let value = (previous as i64).wrapping_add(zigzag_decode(raw)) as u64;
        out.push(value);
        previous = value;
        if out.len() > crate::MAX_VALUES {
            return Err(CodecError::TooLarge);
        }
    }
    Ok(out)
}

/// Encodes values as first value, first delta, then delta-of-delta values.
pub fn encode_delta_of_delta(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    let Some(&first) = values.first() else {
        return Ok(out);
    };
    write_u64(&mut out, first);
    if values.len() < 2 {
        return Ok(out);
    }
    let mut previous = values[1];
    let mut previous_delta = (values[1] as i64).wrapping_sub(first as i64);
    write_u64(&mut out, zigzag_encode(previous_delta));
    for &value in &values[2..] {
        let delta = (value as i64).wrapping_sub(previous as i64);
        write_u64(&mut out, zigzag_encode(delta.wrapping_sub(previous_delta)));
        previous = value;
        previous_delta = delta;
    }
    Ok(out)
}

/// Decodes data produced by [`encode_delta_of_delta`].
pub fn decode_delta_of_delta(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let (first, mut position) = decode_u64(input)?;
    let mut out = vec![first];
    if position >= input.len() {
        return Ok(out);
    }
    let (raw, used) = decode_u64(&input[position..])?;
    position += used;
    let mut previous_delta = zigzag_decode(raw);
    let mut previous = (first as i64).wrapping_add(previous_delta) as u64;
    out.push(previous);
    while position < input.len() {
        let (raw, used) = decode_u64(&input[position..])?;
        position += used;
        previous_delta = previous_delta.wrapping_add(zigzag_decode(raw));
        previous = (previous as i64).wrapping_add(previous_delta) as u64;
        out.push(previous);
        if out.len() > crate::MAX_VALUES {
            return Err(CodecError::TooLarge);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpora() -> Vec<Vec<u64>> {
        vec![
            vec![],
            vec![42],
            vec![7; 32],
            (0..100).collect(),
            (0..100).map(|value| value * 1_000).collect(),
            (0..100).map(|value| 10_000 - value).collect(),
            vec![0, u64::MAX, 1, u64::MAX - 1, 5, 0],
            vec![u64::MAX; 10],
        ]
    }

    #[test]
    fn delta_roundtrip_corpora() {
        for values in corpora() {
            let encoded = encode(&values).expect("encode");
            assert_eq!(decode(&encoded).expect("decode"), values);
        }
    }

    #[test]
    fn delta_of_delta_roundtrip_corpora() {
        for values in corpora() {
            let encoded = encode_delta_of_delta(&values).expect("encode");
            assert_eq!(decode_delta_of_delta(&encoded).expect("decode"), values);
        }
    }

    #[test]
    fn delta_compresses_sequential_values() {
        let values: Vec<u64> = (0..1000).collect();
        let encoded = encode(&values).expect("encode");
        assert!(encoded.len() < values.len() * 8 / 4);
    }

    #[test]
    fn delta_of_delta_compresses_arithmetic_sequence() {
        let values: Vec<u64> = (0..1000).map(|value| value * 7 + 3).collect();
        let encoded = encode_delta_of_delta(&values).expect("encode");
        // first value + first delta + 998 one-byte zero deltas
        assert!(encoded.len() < 1020);
    }

    #[test]
    fn truncated_delta_is_an_error() {
        let encoded = encode(&[1, 2, 3, 4]).expect("encode");
        for cut in 1..encoded.len() {
            // Some cuts are valid prefixes, but none may panic.
            let _ = decode(&encoded[..cut]);
        }
        assert!(decode(&[0x80]).is_err());
        assert!(decode_delta_of_delta(&[0x80]).is_err());
    }

    #[test]
    fn deterministic_output() {
        let values = vec![5, 5, 6, 9, 100];
        assert_eq!(encode(&values), encode(&values));
        assert_eq!(
            encode_delta_of_delta(&values),
            encode_delta_of_delta(&values)
        );
    }
}
