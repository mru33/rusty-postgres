//! GIN operator classes.
//!
//! An operator class turns a document into the set of keys GIN indexes. The
//! encodings are deliberately simple and documented so callers can produce
//! documents without a parser:
//!
//! * [`ArrayOps`] reads a sequence of `u16 length | element bytes` fields and
//!   uses every element as a key.
//! * [`JsonbOps`] reads a sequence of `u16 path length | path |
//!   u16 value length | value` fields and uses `path || 0x00 || value` as the
//!   key for each path/value pair.
//! * [`TextOps`] uses every three-byte window of the text as a trigram token;
//!   text shorter than three bytes becomes a single token.
//!
//! All lengths are little-endian.

use std::collections::BTreeSet;

use crate::IndexError;
use crate::gin::GinQuery;

/// Extracts GIN keys from a document.
pub trait GinOpClass {
    /// Returns the operator class name.
    fn name(&self) -> &'static str;

    /// Returns the keys contained in `document`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the document encoding is malformed.
    fn extract(&self, document: &[u8]) -> Result<Vec<Vec<u8>>, IndexError>;
}

fn read_u16(input: &[u8], position: &mut usize) -> Result<usize, IndexError> {
    let bytes = input
        .get(*position..*position + 2)
        .ok_or_else(|| IndexError::Corrupt("document ended inside a length field".into()))?;
    *position += 2;
    Ok(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

fn read_field<'a>(input: &'a [u8], position: &mut usize) -> Result<&'a [u8], IndexError> {
    let length = read_u16(input, position)?;
    let field = input
        .get(*position..*position + length)
        .ok_or_else(|| IndexError::Corrupt("document ended inside a field".into()))?;
    *position += length;
    Ok(field)
}

/// Treats each element of a length-prefixed array as a key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArrayOps;

impl GinOpClass for ArrayOps {
    fn name(&self) -> &'static str {
        "array_ops"
    }

    fn extract(&self, document: &[u8]) -> Result<Vec<Vec<u8>>, IndexError> {
        let mut keys = Vec::new();
        let mut position = 0usize;
        while position < document.len() {
            keys.push(read_field(document, &mut position)?.to_vec());
        }
        Ok(keys)
    }
}

/// Indexes JSON-style path/value pairs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonbOps;

impl GinOpClass for JsonbOps {
    fn name(&self) -> &'static str {
        "jsonb_ops"
    }

    fn extract(&self, document: &[u8]) -> Result<Vec<Vec<u8>>, IndexError> {
        let mut keys = Vec::new();
        let mut position = 0usize;
        while position < document.len() {
            let path = read_field(document, &mut position)?;
            let value = read_field(document, &mut position)?;
            let mut token = Vec::with_capacity(path.len() + 1 + value.len());
            token.extend_from_slice(path);
            token.push(0);
            token.extend_from_slice(value);
            keys.push(token);
        }
        Ok(keys)
    }
}

/// Indexes text by trigram.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextOps;

impl GinOpClass for TextOps {
    fn name(&self) -> &'static str {
        "text_ops"
    }

    fn extract(&self, document: &[u8]) -> Result<Vec<Vec<u8>>, IndexError> {
        if document.len() < 3 {
            return Ok(if document.is_empty() {
                Vec::new()
            } else {
                vec![document.to_vec()]
            });
        }
        Ok(document
            .windows(3)
            .map(<[u8]>::to_vec)
            .collect::<Vec<Vec<u8>>>())
    }
}

fn push_word_trigrams(word: &str, left_pad: bool, right_pad: bool, output: &mut BTreeSet<Vec<u8>>) {
    let mut padded = String::new();
    if left_pad {
        padded.push_str("  ");
    }
    padded.push_str(word);
    if right_pad {
        padded.push(' ');
    }
    let characters: Vec<char> = padded.chars().collect();
    for window in characters.windows(3) {
        let token: String = window.iter().collect();
        output.insert(token.into_bytes());
    }
}

fn flush_word(word: &mut String, output: &mut BTreeSet<Vec<u8>>) {
    if !word.is_empty() {
        push_word_trigrams(word, true, true, output);
        word.clear();
    }
}

/// Returns the unique, lowercase trigrams of `text` with pg_trgm padding.
///
/// Every alphanumeric word is padded with two leading spaces and one trailing
/// space. Characters are processed as Unicode scalar values, so multibyte text
/// never produces a partial UTF-8 token.
#[must_use]
pub fn text_trigrams(text: &str) -> Vec<Vec<u8>> {
    let mut output = BTreeSet::new();
    let mut word = String::new();
    for character in text.chars() {
        if character.is_alphanumeric() {
            word.extend(character.to_lowercase());
        } else {
            flush_word(&mut word, &mut output);
        }
    }
    flush_word(&mut word, &mut output);
    output.into_iter().collect()
}

/// GIN opclass that indexes pg_trgm-style text trigrams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrigramOps;

impl GinOpClass for TrigramOps {
    fn name(&self) -> &'static str {
        "trigram_ops"
    }

    fn extract(&self, document: &[u8]) -> Result<Vec<Vec<u8>>, IndexError> {
        let text = std::str::from_utf8(document)
            .map_err(|_| IndexError::Corrupt("trigram document is not UTF-8".into()))?;
        Ok(text_trigrams(text))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LikeToken {
    Literal(char),
    One,
    Many,
}

fn parse_like(pattern: &str) -> Vec<LikeToken> {
    let mut tokens = Vec::new();
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                if let Some(escaped) = characters.next() {
                    tokens.push(LikeToken::Literal(escaped));
                } else {
                    tokens.push(LikeToken::Literal('\\'));
                }
            }
            '%' => tokens.push(LikeToken::Many),
            '_' => tokens.push(LikeToken::One),
            other => tokens.push(LikeToken::Literal(other)),
        }
    }
    tokens
}

fn query_from_pattern(pattern: &str) -> Option<GinQuery> {
    let tokens = parse_like(&pattern.to_lowercase());
    let mut keys = BTreeSet::new();
    let mut index = 0usize;
    while index < tokens.len() {
        if !matches!(tokens[index], LikeToken::Literal(_)) {
            index += 1;
            continue;
        }
        let run_start = index;
        let mut run_chars = Vec::new();
        while index < tokens.len() {
            match tokens[index] {
                LikeToken::Literal(character) => {
                    run_chars.push(character);
                    index += 1;
                }
                _ => break,
            }
        }
        let run_end = index;
        let starts_at_start = run_start == 0;
        let ends_at_end = run_end == tokens.len();
        let mut position = 0usize;
        while position < run_chars.len() {
            if !run_chars[position].is_alphanumeric() {
                position += 1;
                continue;
            }
            let word_start = position;
            while position < run_chars.len() && run_chars[position].is_alphanumeric() {
                position += 1;
            }
            let word_end = position;
            let left_pad = if word_start > 0 {
                true
            } else {
                starts_at_start
            };
            let right_pad = if word_end < run_chars.len() {
                true
            } else {
                ends_at_end
            };
            let word: String = run_chars[word_start..word_end].iter().collect();
            push_word_trigrams(&word, left_pad, right_pad, &mut keys);
        }
    }
    if keys.is_empty() {
        None
    } else {
        Some(GinQuery::ExistsAll(keys.into_iter().collect()))
    }
}

/// Decomposes a SQL `LIKE` pattern into required trigrams.
///
/// The trigram index is case-folded, so the pattern is lowercased for the index
/// lookup; the caller must recheck the exact `LIKE` predicate. Returns `None`
/// when the pattern contains no usable trigram.
#[must_use]
pub fn like_query(pattern: &str) -> Option<GinQuery> {
    query_from_pattern(pattern)
}

/// Decomposes a SQL `ILIKE` pattern into required trigrams.
///
/// This is the case-insensitive counterpart of [`like_query`].
#[must_use]
pub fn ilike_query(pattern: &str) -> Option<GinQuery> {
    query_from_pattern(pattern)
}

fn longest_literal_run(pattern: &str, special: &[char]) -> Option<Vec<Vec<u8>>> {
    let mut best: Vec<Vec<u8>> = Vec::new();
    let mut run = String::new();
    for character in pattern.chars().chain(std::iter::once(' ')) {
        if special.contains(&character) || character == ' ' {
            if !run.is_empty() {
                let mut keys = BTreeSet::new();
                let mut word = String::new();
                for character in run.chars() {
                    if character.is_alphanumeric() {
                        word.extend(character.to_lowercase());
                    } else if !word.is_empty() {
                        let characters: Vec<char> = word.chars().collect();
                        for window in characters.windows(3) {
                            keys.insert(window.iter().collect::<String>().into_bytes());
                        }
                        word.clear();
                    }
                }
                if word.chars().count() >= 3 {
                    let characters: Vec<char> = word.chars().collect();
                    for window in characters.windows(3) {
                        keys.insert(window.iter().collect::<String>().into_bytes());
                    }
                }
                if keys.len() > best.len() {
                    best = keys.into_iter().collect();
                }
                run.clear();
            }
        } else {
            run.push(character);
        }
    }
    if best.is_empty() { None } else { Some(best) }
}

/// Decomposes a `SIMILAR TO` pattern using its longest literal run.
///
/// Only a run of at least three alphanumeric characters contributes; the
/// result is an AND query over that run's plain trigrams. The caller must
/// recheck the exact predicate.
#[must_use]
pub fn similar_to_query(pattern: &str) -> Option<GinQuery> {
    let special = [
        '%', '_', '.', '[', ']', '(', ')', '*', '+', '?', '{', '}', '|', '^', '$', '\\',
    ];
    longest_literal_run(pattern, &special).map(GinQuery::ExistsAll)
}

/// Decomposes a regular expression using its longest literal run.
///
/// Only a run of at least three alphanumeric characters contributes; the
/// result is an AND query over that run's plain trigrams. The caller must
/// recheck the exact regex.
#[must_use]
pub fn regex_query(pattern: &str) -> Option<GinQuery> {
    let special = [
        '.', '[', ']', '(', ')', '*', '+', '?', '{', '}', '|', '^', '$', '\\',
    ];
    longest_literal_run(pattern, &special).map(GinQuery::ExistsAll)
}
