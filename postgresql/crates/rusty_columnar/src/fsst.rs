//! A small FSST-style string compressor.
//!
//! A symbol table of frequent substrings is built greedily from the input
//! corpus, stored in the encoded blob and used to replace substrings with
//! one-byte codes. Bytes that have no symbol are emitted as an escape code
//! followed by the literal byte.
//!
//! Limits and simplifications compared to full FSST:
//!
//! * at most [`MAX_SYMBOLS`] (254) symbols, each at most [`MAX_SYMBOL_LEN`] (8)
//!   bytes long;
//! * codes are one byte: `0` is the literal escape, `1..=table_len` index the
//!   table; there is no multi-byte escape or code stealing;
//! * the table is chosen by a deterministic frequency score and is not
//!   iteratively refined;
//! * the table is stored uncompressed in the blob.

use std::collections::HashMap;

use crate::error::CodecError;
use crate::varint::{decode_u64, write_u64};

/// Longest symbol the encoder will build or accept.
pub const MAX_SYMBOL_LEN: usize = 8;

/// Maximum number of symbols in the table (codes are one byte, 0 is escape).
pub const MAX_SYMBOLS: usize = 254;

/// Builds the deterministic symbol table for a corpus.
fn build_table<S: AsRef<[u8]>>(strings: &[S]) -> Vec<Vec<u8>> {
    let mut counts: HashMap<Vec<u8>, u64> = HashMap::new();
    for string in strings {
        let bytes = string.as_ref();
        for start in 0..bytes.len() {
            let max_len = MAX_SYMBOL_LEN.min(bytes.len() - start);
            for len in 2..=max_len {
                *counts
                    .entry(bytes[start..start + len].to_vec())
                    .or_default() += 1;
            }
        }
    }
    let mut candidates: Vec<(u64, Vec<u8>)> = counts
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .map(|(symbol, count)| (count, symbol))
        .collect();
    candidates.sort_by(|(count_a, symbol_a), (count_b, symbol_b)| {
        let score_a = count_a.saturating_mul(symbol_a.len() as u64 - 1);
        let score_b = count_b.saturating_mul(symbol_b.len() as u64 - 1);
        score_b
            .cmp(&score_a)
            .then_with(|| symbol_b.len().cmp(&symbol_a.len()))
            .then_with(|| symbol_a.cmp(symbol_b))
    });
    candidates
        .into_iter()
        .take(MAX_SYMBOLS)
        .map(|(_, symbol)| symbol)
        .collect()
}

/// Symbols grouped by their first byte, longest first.
fn build_matcher(table: &[Vec<u8>]) -> Vec<Vec<(usize, &Vec<u8>)>> {
    let mut by_first: Vec<Vec<(usize, &Vec<u8>)>> = vec![Vec::new(); 256];
    for (index, symbol) in table.iter().enumerate() {
        if let Some(&first) = symbol.first() {
            by_first[usize::from(first)].push((index, symbol));
        }
    }
    for list in &mut by_first {
        list.sort_by(|(index_a, symbol_a), (index_b, symbol_b)| {
            symbol_b
                .len()
                .cmp(&symbol_a.len())
                .then_with(|| index_a.cmp(index_b))
        });
    }
    by_first
}

/// Encodes one string into symbol codes (0 = escape, then literal byte).
fn encode_string(bytes: &[u8], matcher: &[Vec<(usize, &Vec<u8>)>], out: &mut Vec<u8>) {
    let mut position = 0;
    while position < bytes.len() {
        let mut best: Option<(usize, usize)> = None;
        for (index, symbol) in &matcher[usize::from(bytes[position])] {
            if bytes[position..].starts_with(symbol) {
                best = Some((*index, symbol.len()));
                break;
            }
        }
        if let Some((index, len)) = best {
            out.push((index + 1) as u8);
            position += len;
        } else {
            out.push(0);
            out.push(bytes[position]);
            position += 1;
        }
    }
}

/// Encodes a corpus of byte strings into one self-describing blob.
pub fn encode<S: AsRef<[u8]>>(strings: &[S]) -> Result<Vec<u8>, CodecError> {
    let table = build_table(strings);
    let matcher = build_matcher(&table);
    let mut out = Vec::new();
    write_u64(&mut out, table.len() as u64);
    for symbol in &table {
        out.push(symbol.len() as u8);
        out.extend_from_slice(symbol);
    }
    write_u64(&mut out, strings.len() as u64);
    for string in strings {
        let mut codes = Vec::new();
        encode_string(string.as_ref(), &matcher, &mut codes);
        write_u64(&mut out, codes.len() as u64);
        out.extend_from_slice(&codes);
    }
    Ok(out)
}

/// Decodes a blob produced by [`encode`].
pub fn decode(blob: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
    let (table_len, mut position) = decode_u64(blob)?;
    let table_len = usize::try_from(table_len).map_err(|_| CodecError::TooLarge)?;
    if table_len > MAX_SYMBOLS {
        return Err(CodecError::TooLarge);
    }
    let mut table: Vec<Vec<u8>> = Vec::with_capacity(table_len);
    for _ in 0..table_len {
        let len = usize::from(*blob.get(position).ok_or(CodecError::Truncated)?);
        position += 1;
        if len == 0 || len > MAX_SYMBOL_LEN {
            return Err(CodecError::corrupt("invalid FSST symbol length"));
        }
        let end = position.checked_add(len).ok_or(CodecError::Overflow)?;
        let symbol = blob.get(position..end).ok_or(CodecError::Truncated)?;
        table.push(symbol.to_vec());
        position = end;
    }
    let (count, used) = decode_u64(&blob[position..])?;
    position += used;
    let count = usize::try_from(count).map_err(|_| CodecError::TooLarge)?;
    if count > crate::MAX_VALUES {
        return Err(CodecError::TooLarge);
    }
    let mut out = Vec::with_capacity(count.min(1024));
    let mut total = 0usize;
    for _ in 0..count {
        let (code_len, used) = decode_u64(&blob[position..])?;
        position += used;
        let code_len = usize::try_from(code_len).map_err(|_| CodecError::TooLarge)?;
        let end = position.checked_add(code_len).ok_or(CodecError::Overflow)?;
        let codes = blob.get(position..end).ok_or(CodecError::Truncated)?;
        position = end;
        let mut string = Vec::new();
        let mut index = 0;
        while index < codes.len() {
            let code = codes[index];
            index += 1;
            if code == 0 {
                let literal = *codes.get(index).ok_or(CodecError::Truncated)?;
                index += 1;
                string.push(literal);
            } else {
                let symbol = table
                    .get(usize::from(code) - 1)
                    .ok_or_else(|| CodecError::corrupt("FSST code out of range"))?;
                string.extend_from_slice(symbol);
            }
            if string.len() > crate::MAX_BYTES {
                return Err(CodecError::TooLarge);
            }
        }
        total = total
            .checked_add(string.len())
            .ok_or(CodecError::TooLarge)?;
        if total > crate::MAX_BYTES {
            return Err(CodecError::TooLarge);
        }
        out.push(string);
    }
    if position != blob.len() {
        return Err(CodecError::corrupt("trailing bytes after FSST blob"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus() -> Vec<Vec<u8>> {
        let line = b"the quick brown fox jumps over the lazy dog; ";
        (0..64)
            .map(|index| {
                let mut value = line.to_vec();
                value.extend_from_slice(format!("row {index}").as_bytes());
                value
            })
            .collect()
    }

    #[test]
    fn roundtrip_corpora() {
        let corpora: Vec<Vec<Vec<u8>>> = vec![
            vec![],
            vec![Vec::new()],
            vec![b"a".to_vec()],
            vec![b"hello world".to_vec(), b"hello there".to_vec()],
            corpus(),
        ];
        for strings in corpora {
            let blob = encode(&strings).expect("encode");
            assert_eq!(decode(&blob).expect("decode"), strings);
        }
    }

    #[test]
    fn text_compresses() {
        let strings = corpus();
        let raw: usize = strings.iter().map(Vec::len).sum();
        let blob = encode(&strings).expect("encode");
        assert!(blob.len() < raw, "{} vs {}", blob.len(), raw);
    }

    #[test]
    fn deterministic_output() {
        let strings = corpus();
        assert_eq!(encode(&strings), encode(&strings));
    }

    #[test]
    fn truncated_is_an_error() {
        let blob = encode(&corpus()).expect("encode");
        for cut in 0..blob.len() {
            let _ = decode(&blob[..cut]);
        }
        assert!(decode(&[]).is_err());
    }

    #[test]
    fn bad_symbol_length_is_corrupt() {
        // table of one 9-byte symbol
        let mut blob = Vec::new();
        write_u64(&mut blob, 1);
        blob.push(9);
        blob.extend_from_slice(b"123456789");
        assert!(matches!(decode(&blob), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn bad_code_is_corrupt() {
        // empty table, one string with code 1
        let mut blob = Vec::new();
        write_u64(&mut blob, 0);
        write_u64(&mut blob, 1);
        write_u64(&mut blob, 1);
        blob.push(1);
        assert!(matches!(decode(&blob), Err(CodecError::Corrupt(_))));
    }

    #[test]
    fn escape_roundtrips_arbitrary_bytes() {
        let strings = vec![vec![0u8, 255, 128, 1, 2, 3]];
        let blob = encode(&strings).expect("encode");
        assert_eq!(decode(&blob).expect("decode"), strings);
    }
}
