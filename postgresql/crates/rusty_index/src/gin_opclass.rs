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

use crate::IndexError;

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
