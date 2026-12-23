//! Minimal POSIX ustar archive support.
//!
//! Only regular files with short names are written. The reader validates the
//! header checksum, so a truncated or corrupted member is reported instead of
//! silently restored.

use std::io::{Read, Write};

use crate::archive::ArchiveError;

/// Size of one tar block.
pub const BLOCK: usize = 512;

/// One member read from a tar stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TarMember {
    /// Member name.
    pub name: String,
    /// Member contents.
    pub data: Vec<u8>,
}

/// Writes one regular-file member.
///
/// # Errors
///
/// Returns an error if the name is too long, the size does not fit the ustar
/// size field, or the writer fails.
pub fn write_member<W: Write>(out: &mut W, name: &str, data: &[u8]) -> Result<(), ArchiveError> {
    let mut header = [0u8; BLOCK];
    if name.len() > 100 {
        return Err(ArchiveError::TarHeader(format!(
            "member name {:?} is longer than 100 bytes",
            name
        )));
    }
    header[..name.len()].copy_from_slice(name.as_bytes());
    write_octal(&mut header[100..108], 0o644)?;
    write_octal(&mut header[108..116], 0)?;
    write_octal(&mut header[116..124], 0)?;
    write_octal(&mut header[124..136], data.len() as u64)?;
    write_octal(&mut header[136..148], 0)?;
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[265..269].copy_from_slice(b"root");
    header[297..301].copy_from_slice(b"root");
    let checksum: u64 = header.iter().map(|byte| u64::from(*byte)).sum();
    write_checksum(&mut header[148..156], checksum)?;

    out.write_all(&header)?;
    out.write_all(data)?;
    let padding = (BLOCK - data.len() % BLOCK) % BLOCK;
    if padding > 0 {
        out.write_all(&vec![0u8; padding])?;
    }
    Ok(())
}

/// Writes the two zero blocks that end a tar archive.
///
/// # Errors
///
/// Returns an error if the writer fails.
pub fn finish<W: Write>(out: &mut W) -> Result<(), ArchiveError> {
    out.write_all(&[0u8; BLOCK * 2])?;
    out.flush()?;
    Ok(())
}

fn write_octal(field: &mut [u8], value: u64) -> Result<(), ArchiveError> {
    let digits = field.len() - 1;
    let capacity = 8u64
        .checked_pow(u32::try_from(digits).unwrap_or(u32::MAX))
        .unwrap_or(u64::MAX);
    if value >= capacity {
        return Err(ArchiveError::TarHeader(format!(
            "value {value} does not fit in a {digits}-digit octal field"
        )));
    }
    let text = format!("{value:0width$o}", width = digits);
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
    Ok(())
}

fn write_checksum(field: &mut [u8], checksum: u64) -> Result<(), ArchiveError> {
    let text = format!("{checksum:06o}");
    if text.len() > 6 {
        return Err(ArchiveError::TarHeader(
            "checksum does not fit the header field".to_owned(),
        ));
    }
    field[..6].copy_from_slice(text.as_bytes());
    field[6] = 0;
    field[7] = b' ';
    Ok(())
}

/// Reads members from a tar stream.
pub struct TarReader<R: Read> {
    reader: R,
    done: bool,
    members: usize,
}

impl<R: Read> TarReader<R> {
    /// Creates a reader.
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            done: false,
            members: 0,
        }
    }

    /// Reads the next member, or `None` at the end of the archive.
    ///
    /// # Errors
    ///
    /// Returns an [`ArchiveError`] for a truncated stream, a malformed header
    /// or a checksum mismatch.
    pub fn next_member(&mut self) -> Result<Option<TarMember>, ArchiveError> {
        if self.done {
            return Ok(None);
        }
        let mut header = [0u8; BLOCK];
        read_block(&mut self.reader, &mut header)?;
        if header.iter().all(|byte| *byte == 0) {
            self.done = true;
            return Ok(None);
        }

        let stored = parse_octal(&header[148..156])?;
        let mut checksum_header = header;
        checksum_header[148..156].fill(b' ');
        let computed: u64 = checksum_header.iter().map(|byte| u64::from(*byte)).sum();
        let name = field_text(&header[..100]);
        if stored != computed {
            return Err(ArchiveError::TarChecksum {
                member: name.to_owned(),
            });
        }
        let size = parse_octal(&header[124..136])?;
        let size = usize::try_from(size)
            .map_err(|_| ArchiveError::TarHeader("member is too large".to_owned()))?;
        let prefix = field_text(&header[345..500]);
        let name = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let mut data = vec![0u8; size];
        read_block(&mut self.reader, &mut data)?;
        let padding = (BLOCK - size % BLOCK) % BLOCK;
        if padding > 0 {
            let mut padding_bytes = vec![0u8; padding];
            read_block(&mut self.reader, &mut padding_bytes)?;
        }
        self.members += 1;
        Ok(Some(TarMember { name, data }))
    }

    /// Number of members read so far.
    pub fn members(&self) -> usize {
        self.members
    }
}

fn field_text(field: &[u8]) -> &str {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).unwrap_or("")
}

fn parse_octal(field: &[u8]) -> Result<u64, ArchiveError> {
    let text: String = field
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| char::from(*byte))
        .filter(|character| *character != ' ')
        .collect();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(&text, 8)
        .map_err(|_| ArchiveError::TarHeader(format!("invalid octal field {text:?}")))
}

fn read_block<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<(), ArchiveError> {
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            ArchiveError::Truncated
        } else {
            ArchiveError::Io(error)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_two_members() {
        let mut bytes = Vec::new();
        write_member(&mut bytes, "toc.dat", b"hello").unwrap();
        write_member(&mut bytes, "1.dat", b"row1\nrow2\n").unwrap();
        finish(&mut bytes).unwrap();

        let mut reader = TarReader::new(bytes.as_slice());
        let first = reader.next_member().unwrap().unwrap();
        assert_eq!(first.name, "toc.dat");
        assert_eq!(first.data, b"hello");
        let second = reader.next_member().unwrap().unwrap();
        assert_eq!(second.name, "1.dat");
        assert_eq!(second.data, b"row1\nrow2\n");
        assert!(reader.next_member().unwrap().is_none());
    }

    #[test]
    fn member_payload_is_padded_to_a_block() {
        let mut bytes = Vec::new();
        write_member(&mut bytes, "1.dat", b"abc").unwrap();
        finish(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 512 * 4);
    }

    #[test]
    fn corrupted_checksum_is_detected() {
        let mut bytes = Vec::new();
        write_member(&mut bytes, "1.dat", b"payload").unwrap();
        finish(&mut bytes).unwrap();
        bytes[0] = b'2';
        let mut reader = TarReader::new(bytes.as_slice());
        assert!(matches!(
            reader.next_member(),
            Err(ArchiveError::TarChecksum { .. })
        ));
    }

    #[test]
    fn truncated_member_is_detected() {
        let mut bytes = Vec::new();
        write_member(&mut bytes, "1.dat", &[7u8; 600]).unwrap();
        bytes.truncate(512 + 100);
        let mut reader = TarReader::new(bytes.as_slice());
        assert!(matches!(reader.next_member(), Err(ArchiveError::Truncated)));
    }

    #[test]
    fn empty_archive_is_valid() {
        let mut bytes = Vec::new();
        finish(&mut bytes).unwrap();
        let mut reader = TarReader::new(bytes.as_slice());
        assert!(reader.next_member().unwrap().is_none());
    }
}
