//! LEB128 unsigned varints and ZigZag-encoded signed varints.
//!
//! The low-level helpers are infallible to encode and fallible to decode. The
//! slice-level [`encode`]/[`decode`] pair is the codec API used by the
//! [`Codec`](crate::Codec) dispatcher.

use crate::error::CodecError;

/// Appends `value` to `out` as an unsigned LEB128 varint.
pub fn write_u64(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

/// Encodes a single unsigned value as a LEB128 varint.
pub fn encode_u64(value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    write_u64(&mut out, value);
    out
}

/// Decodes one unsigned LEB128 varint, returning the value and bytes consumed.
pub fn decode_u64(input: &[u8]) -> Result<(u64, usize), CodecError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (index, &byte) in input.iter().enumerate() {
        let payload = u64::from(byte & 0x7f);
        if shift >= 64 {
            return Err(CodecError::Overflow);
        }
        if shift == 63 && payload > 1 {
            return Err(CodecError::Overflow);
        }
        value |= payload << shift;
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
        shift += 7;
        if index >= 9 {
            return Err(CodecError::Overflow);
        }
    }
    Err(CodecError::Truncated)
}

/// Maps a signed value to an unsigned one with ZigZag encoding.
pub fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// Reverses [`zigzag_encode`].
pub fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// Appends a ZigZag-encoded signed varint.
pub fn write_i64(out: &mut Vec<u8>, value: i64) {
    write_u64(out, zigzag_encode(value));
}

/// Encodes a single signed value as a ZigZag varint.
pub fn encode_i64(value: i64) -> Vec<u8> {
    let mut out = Vec::new();
    write_i64(&mut out, value);
    out
}

/// Decodes one ZigZag varint, returning the value and bytes consumed.
pub fn decode_i64(input: &[u8]) -> Result<(i64, usize), CodecError> {
    let (raw, used) = decode_u64(input)?;
    Ok((zigzag_decode(raw), used))
}

/// Codec API: encodes a slice of unsigned values as a varint stream.
pub fn encode(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    for &value in values {
        write_u64(&mut out, value);
    }
    Ok(out)
}

/// Codec API: decodes a varint stream.
pub fn decode(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    let mut out = Vec::new();
    let mut position = 0;
    while position < input.len() {
        let (value, used) = decode_u64(&input[position..])?;
        position += used;
        out.push(value);
        if out.len() > crate::MAX_VALUES {
            return Err(CodecError::TooLarge);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leb128_known_values() {
        assert_eq!(encode_u64(0), vec![0]);
        assert_eq!(encode_u64(1), vec![1]);
        assert_eq!(encode_u64(127), vec![127]);
        assert_eq!(encode_u64(128), vec![0x80, 0x01]);
        assert_eq!(encode_u64(300), vec![0xac, 0x02]);
        assert_eq!(
            encode_u64(u64::MAX),
            vec![0xff; 9].into_iter().chain([1]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn leb128_roundtrip_bounds() {
        for value in [0, 1, 127, 128, 16_383, 16_384, u64::MAX / 2, u64::MAX] {
            let encoded = encode_u64(value);
            assert_eq!(decode_u64(&encoded), Ok((value, encoded.len())));
        }
    }

    #[test]
    fn leb128_rejects_truncated_and_overflow() {
        assert_eq!(decode_u64(&[0x80]), Err(CodecError::Truncated));
        assert_eq!(decode_u64(&[]), Err(CodecError::Truncated));
        assert_eq!(decode_u64(&[0xff; 11]), Err(CodecError::Overflow));
        assert_eq!(
            decode_u64(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02]),
            Err(CodecError::Overflow)
        );
    }

    #[test]
    fn zigzag_known_values() {
        assert_eq!(zigzag_encode(0), 0);
        assert_eq!(zigzag_encode(-1), 1);
        assert_eq!(zigzag_encode(1), 2);
        assert_eq!(zigzag_encode(-2), 3);
        assert_eq!(zigzag_encode(i64::MIN), u64::MAX);
        assert_eq!(zigzag_encode(i64::MAX), u64::MAX - 1);
        for value in [0, 1, -1, 42, -42, i64::MIN, i64::MAX] {
            assert_eq!(zigzag_decode(zigzag_encode(value)), value);
        }
    }

    #[test]
    fn stream_roundtrip() {
        let values = [0u64, 1, 127, 128, 300, u64::MAX];
        let encoded = encode(&values).expect("encode");
        assert_eq!(decode(&encoded).expect("decode"), values);
        assert_eq!(decode(&[]).expect("empty"), Vec::<u64>::new());
    }
}
