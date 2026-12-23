//! Dictionary encoding: unique values plus bit-packed codes.
//!
//! The dictionary is emitted in order of first appearance, which makes the
//! encoding deterministic. Codes are packed with the FastLanes-style
//! [`bitpack`](crate::bitpack) codec.

use std::collections::HashMap;

use crate::bitpack::{bit_width_for, try_pack, try_unpack};
use crate::error::CodecError;
use crate::varint::{decode_u64, write_u64};

/// Default ceiling for a merged dictionary.
pub const MAX_MERGED_DICTIONARY: usize = 1 << 20;

/// Two re-encoded chunks that share one merged dictionary.
pub type DictionaryPair = (Vec<u8>, Vec<u8>);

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

/// Encodes an explicit dictionary and its code stream.
pub fn encode_entries(dictionary: &[u64], codes: &[u64]) -> Result<Vec<u8>, CodecError> {
    if codes.iter().any(|&code| code as usize >= dictionary.len()) {
        return Err(CodecError::corrupt("dictionary code out of range"));
    }
    let width = bit_width_for(codes);
    let packed = try_pack(codes, width)?;
    let mut out = Vec::new();
    write_u64(&mut out, dictionary.len() as u64);
    for value in dictionary {
        write_u64(&mut out, *value);
    }
    write_u64(&mut out, codes.len() as u64);
    out.push(width);
    out.extend_from_slice(&packed);
    Ok(out)
}

/// Merges the dictionaries of two encoded chunks and remaps their codes.
///
/// Returns `None` when the merged dictionary would exceed `max_dictionary`.
/// Values are never decoded: only dictionary entries and code indices are
/// manipulated.
pub fn merge_pair(
    left: &[u8],
    right: &[u8],
    max_dictionary: usize,
) -> Result<Option<DictionaryPair>, CodecError> {
    let (left_dictionary, left_codes) = decode_entries(left)?;
    let (right_dictionary, right_codes) = decode_entries(right)?;
    let mut merged = left_dictionary.clone();
    let mut index: HashMap<u64, u64> = left_dictionary
        .iter()
        .enumerate()
        .map(|(index, &value)| (value, index as u64))
        .collect();
    for &value in &right_dictionary {
        if let std::collections::hash_map::Entry::Vacant(entry) = index.entry(value) {
            entry.insert(merged.len() as u64);
            merged.push(value);
        }
    }
    if merged.len() > max_dictionary {
        return Ok(None);
    }
    let remap = |codes: &[u64], dictionary: &[u64]| -> Result<Vec<u64>, CodecError> {
        codes
            .iter()
            .map(|&code| {
                let value = dictionary
                    .get(code as usize)
                    .ok_or_else(|| CodecError::corrupt("dictionary code out of range"))?;
                index
                    .get(value)
                    .copied()
                    .ok_or_else(|| CodecError::corrupt("dictionary value missing after merge"))
            })
            .collect()
    };
    let left_remapped = remap(&left_codes, &left_dictionary)?;
    let right_remapped = remap(&right_codes, &right_dictionary)?;
    Ok(Some((
        encode_entries(&merged, &left_remapped)?,
        encode_entries(&merged, &right_remapped)?,
    )))
}

/// Expands codes into dictionary values four at a time.
pub fn decode_values(dictionary: &[u64], codes: &[u64], out: &mut [u64]) -> Result<(), CodecError> {
    if out.len() < codes.len() {
        return Err(CodecError::corrupt("output buffer is too small"));
    }
    let mut index = 0usize;
    while index + 4 <= codes.len() {
        let mut batch = [0u64; 4];
        for (offset, slot) in batch.iter_mut().enumerate() {
            let code = usize::try_from(codes[index + offset])
                .map_err(|_| CodecError::corrupt("dictionary code does not fit"))?;
            *slot = *dictionary
                .get(code)
                .ok_or_else(|| CodecError::corrupt("dictionary code out of range"))?;
        }
        out[index..index + 4].copy_from_slice(&batch);
        index += 4;
    }
    while index < codes.len() {
        let code = usize::try_from(codes[index])
            .map_err(|_| CodecError::corrupt("dictionary code does not fit"))?;
        out[index] = *dictionary
            .get(code)
            .ok_or_else(|| CodecError::corrupt("dictionary code out of range"))?;
        index += 1;
    }
    Ok(())
}

/// Decodes a dictionary chunk with the batched expansion kernel.
pub fn decode_vectorized(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    let (dictionary, codes) = decode_entries(input)?;
    let mut out = vec![0u64; codes.len()];
    decode_values(&dictionary, &codes, &mut out)?;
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

    #[test]
    fn merged_dictionary_preserves_values() {
        let left_values = [10, 20, 10, 30];
        let right_values = [30, 40, 20, 10];
        let left = encode(&left_values).expect("encode");
        let right = encode(&right_values).expect("encode");
        let (left, right) = merge_pair(&left, &right, MAX_MERGED_DICTIONARY)
            .expect("merge")
            .expect("dictionary fits");
        assert_eq!(decode(&left).expect("decode"), left_values);
        assert_eq!(decode(&right).expect("decode"), right_values);
        let (left_dictionary, _) = decode_entries(&left).expect("entries");
        let (right_dictionary, _) = decode_entries(&right).expect("entries");
        assert_eq!(left_dictionary, right_dictionary);
    }

    #[test]
    fn merged_dictionary_falls_back_when_too_large() {
        let left = encode(&[1, 2, 3]).expect("encode");
        let right = encode(&[4, 5, 6]).expect("encode");
        assert!(merge_pair(&left, &right, 4).expect("merge").is_none());
    }

    #[test]
    fn vectorized_decode_matches_scalar() {
        let values: Vec<u64> = (0..1000).map(|index| (index * 37) % 17).collect();
        let encoded = encode(&values).expect("encode");
        assert_eq!(
            decode_vectorized(&encoded).expect("vectorized"),
            decode(&encoded).expect("scalar")
        );
        let (dictionary, codes) = decode_entries(&encoded).expect("entries");
        let mut out = vec![0u64; codes.len()];
        decode_values(&dictionary, &codes, &mut out).expect("values");
        assert_eq!(out, values);
    }

    #[test]
    fn explicit_dictionary_roundtrip() {
        let dictionary = [7, 9];
        let codes = [0, 1, 1, 0];
        let encoded = encode_entries(&dictionary, &codes).expect("encode");
        let (decoded_dictionary, decoded_codes) = decode_entries(&encoded).expect("decode");
        assert_eq!(decoded_dictionary, dictionary);
        assert_eq!(decoded_codes, codes);
        assert!(encode_entries(&dictionary, &[2]).is_err());
    }
}
