//! Run-length encoding: `(value, run length)` pairs with varint fields.

use crate::error::CodecError;
use crate::varint::{decode_u64, write_u64};

/// Encodes values as runs of equal values.
pub fn encode(values: &[u64]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    let mut iter = values.iter().copied();
    let Some(mut value) = iter.next() else {
        return Ok(out);
    };
    let mut run = 1u64;
    for next in iter {
        if next == value {
            run += 1;
        } else {
            write_u64(&mut out, value);
            write_u64(&mut out, run);
            value = next;
            run = 1;
        }
    }
    write_u64(&mut out, value);
    write_u64(&mut out, run);
    Ok(out)
}

/// Decodes the `(value, run length)` pairs without expanding them.
pub fn decode_runs(input: &[u8]) -> Result<Vec<(u64, u64)>, CodecError> {
    let mut runs = Vec::new();
    let mut position = 0;
    let mut total = 0u64;
    while position < input.len() {
        let (value, used) = decode_u64(&input[position..])?;
        position += used;
        let (run, used) = decode_u64(&input[position..])?;
        position += used;
        if run == 0 {
            return Err(CodecError::corrupt("zero-length run"));
        }
        total = total.checked_add(run).ok_or(CodecError::TooLarge)?;
        if total > crate::MAX_VALUES as u64 {
            return Err(CodecError::TooLarge);
        }
        runs.push((value, run));
    }
    Ok(runs)
}

/// Decodes data produced by [`encode`].
pub fn decode(input: &[u8]) -> Result<Vec<u64>, CodecError> {
    let runs = decode_runs(input)?;
    let total: usize = runs.iter().map(|&(_, run)| run as usize).sum();
    let mut out = Vec::with_capacity(total);
    for (value, run) in runs {
        for _ in 0..run {
            out.push(value);
        }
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
            vec![1],
            vec![7; 100],
            vec![1, 1, 1, 2, 2, 3, 1, 1],
            (0..200).collect(),
        ];
        for values in corpora {
            let encoded = encode(&values).expect("encode");
            assert_eq!(decode(&encoded).expect("decode"), values);
        }
    }

    #[test]
    fn runs_are_compact() {
        let encoded = encode(&[5; 1000]).expect("encode");
        assert_eq!(encoded, vec![5, 0xe8, 0x07]);
    }

    #[test]
    fn zero_run_is_corrupt() {
        // value 3, run 0
        assert!(matches!(decode(&[3, 0]), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn truncated_is_an_error() {
        assert_eq!(decode(&[1]), Err(CodecError::Truncated));
        assert_eq!(decode(&[0x80]), Err(CodecError::Truncated));
    }

    #[test]
    fn huge_run_is_too_large() {
        let mut input = Vec::new();
        write_u64(&mut input, 1);
        write_u64(&mut input, u64::MAX);
        assert_eq!(decode(&input), Err(CodecError::TooLarge));
    }
}
