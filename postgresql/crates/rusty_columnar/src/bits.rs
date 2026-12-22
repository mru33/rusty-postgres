//! Small LSB-first bit reader/writer used by the bit-packing and Gorilla codecs.

use crate::error::CodecError;

/// Writes values of at most 64 bits, least-significant bit first.
pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    pub(crate) fn new() -> Self {
        Self {
            bytes: Vec::new(),
            bit_len: 0,
        }
    }

    /// Appends the low `width` bits of `value`.
    ///
    /// `width` must be at most 64. Bits above `width` are ignored.
    pub(crate) fn write(&mut self, value: u64, width: u8) {
        debug_assert!(width <= 64);
        for index in 0..u32::from(width) {
            let bit = (value >> index) & 1;
            if self.bit_len % 8 == 0 {
                self.bytes.push(0);
            }
            if bit == 1 {
                let byte = self.bit_len / 8;
                self.bytes[byte] |= 1 << (self.bit_len % 8);
            }
            self.bit_len += 1;
        }
    }

    /// Finishes the stream, zero-padding the final byte.
    pub(crate) fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

/// Reads values of at most 64 bits, least-significant bit first.
pub(crate) struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    /// Reads the next `width` bits (at most 64).
    pub(crate) fn read(&mut self, width: u8) -> Result<u64, CodecError> {
        if width > 64 {
            return Err(CodecError::InvalidBitWidth);
        }
        let width = usize::from(width);
        let end = self
            .bit_pos
            .checked_add(width)
            .ok_or(CodecError::Overflow)?;
        if end > self.bytes.len() * 8 {
            return Err(CodecError::Truncated);
        }
        let mut value = 0u64;
        for index in 0..width {
            let position = self.bit_pos + index;
            let bit = (self.bytes[position / 8] >> (position % 8)) & 1;
            value |= u64::from(bit) << index;
        }
        self.bit_pos = end;
        Ok(value)
    }

    /// Reads a single bit.
    pub(crate) fn read_bit(&mut self) -> Result<bool, CodecError> {
        Ok(self.read(1)? == 1)
    }

    /// Number of bits not yet consumed.
    pub(crate) fn remaining(&self) -> usize {
        self.bytes.len() * 8 - self.bit_pos
    }
}
