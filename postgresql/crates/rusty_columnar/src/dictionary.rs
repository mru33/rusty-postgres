//! Dictionary encoding: unique values plus bit-packed codes.
//!
//! The dictionary is emitted in order of first appearance, which makes the
//! encoding deterministic. Codes are packed with the FastLanes-style
//! [`bitpack`](crate::bitpack) codec.

use std::collections::HashMap;

use crate::bitpack::{bit_width_for, try_pack, try_unpack};
use crate::error::CodecError;
use crate::varint::{decode_u64, write_u64};

/// Encodes values using a dictionary and bit-packed codes.
pub fn encode(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut dictionary: Vec<u64> = Vec::new();
    let mut index: HashMap<u64, u64> = HashMap::new();
    let mut codes: Vec<u64> = Vec::with_capacity(values.len());
    for &value in values {
        let code = *index.entry(value).or_insert_with(|| {
            dictionary.push(value);
            (dictionary.len() - 1) as u64
        });
        codes.push(code);
    }
    let width = bit_width_for(&codes);
    let packed = try_pack(&codes, width)?;
    let mut out = Vec::new();
    write_u64(&mut out, dictionary.len() as u64);
    for value in &dictionary {
        write_u64(&mut out, *value);
    }
    write_u64(&mut out, values.len() as u64);
    out.push(width);
    out.extend_from_slice(&packed);
    Ok(out)
}

/// Decodes the dictionary and the code stream without expanding the codes.
///
/// This lets a caller filter dictionary entries once instead of materializing
/// every value, which is what the columnar AM does before assembling rows.
pub fn decode_entries(input: &[u8]) -> Result<(Vec<u64>, Vec<u64>), CodecError> {
    let (dictionary_len, mut position) = decode_u64(input)?;
    let dictionary_len = usize::try_from(dictionary_len).map_err(|_| CodecError::TooLarge)?;
    if dictionary_len > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    let mut dictionary = Vec::with_capacity(dictionary_len);
    for _ in 0..dictionary_len {
        let (value, used) = decode_u64(&input[position..])?;
        position += used;
        dictionary.push(value);
    }
    let (count, used) = decode_u64(&input[position..])?;
    position += used;
    let count = usize::try_from(count).map_err(|_| CodecError::TooLarge)?;
    if count > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    let width = *input.get(position).ok_or(CodecError::Truncated)?;
    position += 1;
    let codes = try_unpack(&input[position..], width, count)?;
    if codes.iter().any(|&code| code as usize >= dictionary.len()) {
        return Err(CodecError::corrupt("dictionary code out of range"));
    }
    Ok((dictionary, codes))
}

/// Decodes data produced by [`encode`].
pub fn decode(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    let (dictionary, codes) = decode_entries(input)?;
    Ok(codes
        .into_iter()
        .map(|code| dictionary[code as usize])
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_corpora() {
        let corpora: Vec<Vec<u64>> = vec![
            vec![],
            vec![42],
            vec![7; 100],
            vec![1, 2, 1, 2, 3, 3, 3, 1],
            (0..300).map(|value| value % 17).collect(),
            (0..300).collect(),
        ];
        for values in corpora {
            let encoded = encode(&values).expect("encode");
            assert_eq!(decode(&encoded).expect("decode"), values);
        }
    }

    #[test]
    fn low_cardinality_is_compact() {
        // Large, sparse values with only four distinct entries: codes are 2 bits.
        let values: Vec<u64> = (0..10_000)
            .map(|value| 1_000_000 * (value % 4 + 1))
            .collect();
        let encoded = encode(&values).expect("encode");
        assert!(encoded.len() < values.len() / 2, "{}", encoded.len());
    }

    #[test]
    fn bad_code_is_corrupt() {
        // dictionary [1], count 1, width 1, packed code 1 (out of range)
        let mut input = Vec::new();
        write_u64(&mut input, 1);
        write_u64(&mut input, 1);
        write_u64(&mut input, 1);
        input.push(1);
        input.extend_from_slice(&crate::bitpack::pack(&[1], 1));
        assert!(matches!(decode(&input), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn truncated_is_an_error() {
        let encoded = encode(&[1, 2, 3, 1]).expect("encode");
        for cut in 0..encoded.len() {
            let _ = decode(&encoded[..cut]);
        }
        assert!(decode(&[]).is_err());
    }
}
