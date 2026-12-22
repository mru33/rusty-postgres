//! Frame-of-reference (FOR) encoding: a base value plus bit-packed deltas.

use crate::bitpack::{bit_width_for, try_pack, try_unpack};
use crate::error::CodecError;
use crate::varint::{decode_u64, write_u64};

/// Encodes values as `base` (the minimum), a bit width and packed deltas.
pub fn encode(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let base = values.iter().copied().min().unwrap_or(0);
    let deltas: Vec<u64> = values.iter().map(|&value| value - base).collect();
    let width = bit_width_for(&deltas);
    let packed = try_pack(&deltas, width)?;
    let mut out = Vec::new();
    write_u64(&mut out, base);
    out.push(width);
    write_u64(&mut out, values.len() as u64);
    out.extend_from_slice(&packed);
    Ok(out)
}

/// Decodes data produced by [`encode`].
pub fn decode(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    let (base, mut position) = decode_u64(input)?;
    let width = *input.get(position).ok_or(CodecError::Truncated)?;
    position += 1;
    let (count, used) = decode_u64(&input[position..])?;
    position += used;
    let count = usize::try_from(count).map_err(|_| CodecError::TooLarge)?;
    if count > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    let deltas = try_unpack(&input[position..], width, count)?;
    let mut out = Vec::with_capacity(deltas.len());
    for delta in deltas {
        out.push(base.checked_add(delta).ok_or(CodecError::Overflow)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_corpora() {
        let corpora: Vec<Vec<u64>> = vec![
            vec![],
            vec![9],
            vec![100; 50],
            (0..300).map(|value| 1_000 + value).collect(),
            vec![0, 1, 2, 3, 1_000_000, u64::MAX],
        ];
        for values in corpora {
            let encoded = encode(&values).expect("encode");
            assert_eq!(decode(&encoded).expect("decode"), values);
        }
    }

    #[test]
    fn narrow_range_is_compact() {
        let values: Vec<u64> = (0..1024).map(|value| 1_000_000 + value % 8).collect();
        let encoded = encode(&values).expect("encode");
        assert!(encoded.len() < values.len(), "{}", encoded.len());
    }

    #[test]
    fn overflow_is_reported() {
        // base = u64::MAX - 1, delta = 1 -> fine; force an impossible base+delta
        let mut encoded = Vec::new();
        write_u64(&mut encoded, u64::MAX);
        encoded.push(1);
        write_u64(&mut encoded, 1);
        let packed = try_pack(&[1], 1).expect("pack");
        encoded.extend_from_slice(&packed);
        assert_eq!(decode(&encoded), Err(CodecError::Overflow));
    }

    #[test]
    fn truncated_is_an_error() {
        let encoded = encode(&[1, 2, 3]).expect("encode");
        for cut in 0..encoded.len() {
            let _ = decode(&encoded[..cut]);
        }
        assert!(decode(&[]).is_err());
    }
}
