//! Minimal DER (ITU-T X.690) tag-length-value reader and writer.

use crate::CryptoError;

/// A DER tag-length-value element with a borrowed value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DerValue<'a> {
    /// The tag byte (class, constructed bit and tag number).
    pub tag: u8,
    /// The value bytes, excluding the tag and length.
    pub value: &'a [u8],
}

/// A sequential reader over a DER byte slice.
#[derive(Clone, Debug)]
pub struct DerReader<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> DerReader<'a> {
    /// Start reading at the beginning of `input`.
    pub fn new(input: &'a [u8]) -> Self {
        Self { input, position: 0 }
    }

    /// True when every byte has been consumed.
    pub fn is_empty(&self) -> bool {
        self.position >= self.input.len()
    }

    /// Current byte offset from the start of the input.
    pub fn position(&self) -> usize {
        self.position
    }

    /// Tag of the next element without consuming it.
    pub fn peek_tag(&self) -> Option<u8> {
        self.input.get(self.position).copied()
    }

    /// Read the next element.
    ///
    /// Rejects truncated input, the indefinite length form, non-minimal
    /// lengths and high-tag-number form (not used by X.509).
    pub fn read(&mut self) -> Result<DerValue<'a>, CryptoError> {
        let tag = *self
            .input
            .get(self.position)
            .ok_or_else(|| invalid("truncated DER tag"))?;
        if tag & 0x1f == 0x1f {
            return Err(invalid("high-tag-number DER form is not supported"));
        }
        let first_length = *self
            .input
            .get(self.position + 1)
            .ok_or_else(|| invalid("truncated DER length"))?;
        let (length, header) = if first_length < 0x80 {
            (usize::from(first_length), 2)
        } else if first_length == 0x80 {
            return Err(invalid("indefinite DER length is not allowed"));
        } else {
            let count = usize::from(first_length & 0x7f);
            if count > 8 {
                return Err(invalid("DER length is too large"));
            }
            let start = self.position + 2;
            let bytes = self
                .input
                .get(start..start + count)
                .ok_or_else(|| invalid("truncated DER length"))?;
            if bytes[0] == 0 {
                return Err(invalid("non-minimal DER length"));
            }
            let mut length = 0usize;
            for byte in bytes {
                length = length
                    .checked_mul(256)
                    .and_then(|v| v.checked_add(usize::from(*byte)))
                    .ok_or_else(|| invalid("DER length overflow"))?;
            }
            if length < 0x80 {
                return Err(invalid("non-minimal DER length"));
            }
            (length, 2 + count)
        };
        let value_start = self.position + header;
        let value_end = value_start
            .checked_add(length)
            .ok_or_else(|| invalid("DER length overflow"))?;
        let value = self
            .input
            .get(value_start..value_end)
            .ok_or_else(|| invalid("truncated DER value"))?;
        self.position = value_end;
        Ok(DerValue { tag, value })
    }

    /// Read the next element, or return `None` at the end of input.
    pub fn read_optional(&mut self) -> Result<Option<DerValue<'a>>, CryptoError> {
        if self.is_empty() {
            Ok(None)
        } else {
            self.read().map(Some)
        }
    }

    /// Read the next element and require the given tag.
    pub fn expect(&mut self, tag: u8) -> Result<&'a [u8], CryptoError> {
        let value = self.read()?;
        if value.tag != tag {
            return Err(invalid("unexpected DER tag"));
        }
        Ok(value.value)
    }

    /// Require that the whole input has been consumed.
    pub fn finish(&self) -> Result<(), CryptoError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(invalid("trailing bytes after DER value"))
        }
    }
}

/// Encode one DER tag-length-value element.
pub fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 6);
    out.push(tag);
    encode_length(value.len(), &mut out);
    out.extend_from_slice(value);
    out
}

/// Encode a DER SEQUENCE containing the given already-encoded children.
pub fn der_sequence(children: &[&[u8]]) -> Vec<u8> {
    let mut contents = Vec::new();
    for child in children {
        contents.extend_from_slice(child);
    }
    der_tlv(0x30, &contents)
}

fn encode_length(length: usize, out: &mut Vec<u8>) {
    if length < 0x80 {
        out.push(length as u8);
        return;
    }
    let bytes = length.to_be_bytes();
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len() - 1);
    let significant = &bytes[first..];
    out.push(0x80 | significant.len() as u8);
    out.extend_from_slice(significant);
}

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}
