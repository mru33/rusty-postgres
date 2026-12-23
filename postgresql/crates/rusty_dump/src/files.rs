//! Tar and directory archive layouts.
//!
//! Both layouts keep the Rusty TOC in `toc.dat` and store each data block in a
//! numbered file (`1.dat`, `2.dat`, ...). The TOC is the same checksummed
//! [`Archive`] container used by the custom format, with empty data payloads;
//! the payloads live in the numbered files.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::DumpError;
use crate::archive::{self, Archive, ArchiveError, Record};
use crate::stream::RecordWriter;
use crate::tar::{TarReader, finish, write_member};

/// Name of the TOC member or file.
pub const TOC_NAME: &str = "toc.dat";

/// An archive split into a TOC and numbered data files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveFiles {
    /// TOC with data placeholders.
    pub archive: Archive,
    /// Data payloads in data-record order.
    pub data: Vec<Vec<u8>>,
}

impl ArchiveFiles {
    /// Builds the file layout from a TOC archive and its payloads.
    ///
    /// # Errors
    ///
    /// Returns an error if the number of payloads does not match the number of
    /// data records.
    pub fn new(archive: Archive, data: Vec<Vec<u8>>) -> Result<Self, ArchiveError> {
        let records = archive
            .records
            .iter()
            .filter(|record| matches!(record, Record::Data(_)))
            .count();
        if records != data.len() {
            return Err(ArchiveError::RecordCountMismatch {
                expected: records as u64,
                actual: data.len() as u64,
            });
        }
        Ok(Self { archive, data })
    }

    /// Number of data files.
    pub fn data_files(&self) -> usize {
        self.data.len()
    }
}

/// Whether `bytes` look like a tar archive.
pub fn is_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 262 && &bytes[257..262] == b"ustar"
}

/// Writes a tar archive with `toc.dat` followed by the numbered data files.
///
/// # Errors
///
/// Returns an error if a member cannot be written.
pub fn write_tar<W: Write>(out: &mut W, files: &ArchiveFiles) -> Result<(), ArchiveError> {
    let mut toc = Vec::new();
    archive::write(&mut toc, &files.archive)?;
    write_member(out, TOC_NAME, &toc)?;
    for (index, data) in files.data.iter().enumerate() {
        write_member(out, &format!("{}.dat", index + 1), data)?;
    }
    finish(out)
}

/// Reads a tar archive and fills the TOC's data records from the data files.
///
/// # Errors
///
/// Returns an error for a malformed or truncated tar, a missing TOC, or a
/// missing data file.
pub fn read_tar<R: Read>(reader: R) -> Result<ArchiveFiles, ArchiveError> {
    let mut members = TarReader::new(reader);
    let mut toc: Option<Vec<u8>> = None;
    let mut data = BTreeMap::new();
    while let Some(member) = members.next_member()? {
        if member.name == TOC_NAME {
            toc = Some(member.data);
            continue;
        }
        if let Some(index) = data_index(&member.name) {
            data.insert(index, member.data);
        }
    }
    let toc =
        toc.ok_or_else(|| ArchiveError::TarHeader("tar archive has no toc.dat".to_owned()))?;
    let mut archive = archive::read(&mut toc.as_slice())?;
    fill_data(&mut archive, &mut data)?;
    let data = data.into_values().collect();
    Ok(ArchiveFiles { archive, data })
}

/// Writes a directory archive: `toc.dat` plus numbered data files.
///
/// # Errors
///
/// Returns an error if the directory or a file cannot be written.
pub fn write_directory(path: &Path, files: &ArchiveFiles) -> Result<(), DumpError> {
    fs::create_dir_all(path)?;
    let mut toc = Vec::new();
    archive::write(&mut toc, &files.archive)?;
    fs::write(path.join(TOC_NAME), toc)?;
    for (index, data) in files.data.iter().enumerate() {
        fs::write(path.join(format!("{}.dat", index + 1)), data)?;
    }
    Ok(())
}

/// Reads only `toc.dat` from a directory archive.
///
/// # Errors
///
/// Returns an error if `toc.dat` is missing or malformed.
pub fn read_directory_toc(path: &Path) -> Result<Archive, DumpError> {
    let toc = fs::read(path.join(TOC_NAME))?;
    Ok(archive::read(&mut toc.as_slice())?)
}

/// Reads a directory archive and fills the TOC's data records.
///
/// # Errors
///
/// Returns an error if `toc.dat` or a numbered data file is missing or
/// malformed.
pub fn read_directory(path: &Path) -> Result<ArchiveFiles, DumpError> {
    let toc = fs::read(path.join(TOC_NAME))?;
    let mut archive = archive::read(&mut toc.as_slice())?;
    let records = archive
        .records
        .iter()
        .filter(|record| matches!(record, Record::Data(_)))
        .count();
    let mut data = BTreeMap::new();
    for index in 1..=records {
        let file: PathBuf = path.join(format!("{index}.dat"));
        data.insert(index as u32, fs::read(file)?);
    }
    fill_data(&mut archive, &mut data)?;
    let data = data.into_values().collect();
    Ok(ArchiveFiles { archive, data })
}

/// [`RecordWriter`] that writes table payloads as numbered tar members.
///
/// The TOC member is written separately after the data members.
pub struct TarDataWriter<W: Write> {
    out: W,
    pending: Vec<u8>,
    ordinal: u32,
}

impl<W: Write> TarDataWriter<W> {
    /// Creates a tar data writer.
    pub fn new(out: W) -> Self {
        Self {
            out,
            pending: Vec::new(),
            ordinal: 0,
        }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.out
    }
}

impl<W: Write> RecordWriter for TarDataWriter<W> {
    fn begin(&mut self, _meta: &crate::archive::ArchiveMeta) -> Result<(), DumpError> {
        Ok(())
    }

    fn entry(&mut self, _entry: &crate::archive::ArchiveEntry) -> Result<(), DumpError> {
        Ok(())
    }

    fn begin_data(&mut self, _table: &str, _sql: &str) -> Result<(), DumpError> {
        self.ordinal += 1;
        self.pending.clear();
        Ok(())
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), DumpError> {
        self.pending.extend_from_slice(data);
        Ok(())
    }

    fn end_data(&mut self, _rows: u64) -> Result<(), DumpError> {
        write_member(
            &mut self.out,
            &format!("{}.dat", self.ordinal),
            &self.pending,
        )?;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DumpError> {
        self.out.flush()?;
        Ok(())
    }
}

/// [`RecordWriter`] that writes table payloads into a directory.
pub struct DirectoryDataWriter {
    directory: PathBuf,
    ordinal: u32,
    file: Option<File>,
}

impl DirectoryDataWriter {
    /// Creates a writer whose first data file is `1.dat`.
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            ordinal: 0,
            file: None,
        }
    }

    /// Creates a writer whose first data file is `first.dat`.
    pub fn with_first_ordinal(directory: PathBuf, first: u32) -> Self {
        Self {
            directory,
            ordinal: first.saturating_sub(1),
            file: None,
        }
    }
}

impl RecordWriter for DirectoryDataWriter {
    fn begin(&mut self, _meta: &crate::archive::ArchiveMeta) -> Result<(), DumpError> {
        Ok(())
    }

    fn entry(&mut self, _entry: &crate::archive::ArchiveEntry) -> Result<(), DumpError> {
        Ok(())
    }

    fn begin_data(&mut self, _table: &str, _sql: &str) -> Result<(), DumpError> {
        self.ordinal += 1;
        let path = self.directory.join(format!("{}.dat", self.ordinal));
        self.file = Some(File::create(path)?);
        Ok(())
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), DumpError> {
        if let Some(file) = &mut self.file {
            file.write_all(data)?;
        }
        Ok(())
    }

    fn end_data(&mut self, _rows: u64) -> Result<(), DumpError> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), DumpError> {
        Ok(())
    }
}

fn data_index(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".dat")?;
    stem.parse().ok()
}

fn fill_data(archive: &mut Archive, data: &mut BTreeMap<u32, Vec<u8>>) -> Result<(), ArchiveError> {
    let mut index = 1u32;
    for record in &mut archive.records {
        let Record::Data(block) = record else {
            continue;
        };
        let payload = data.get(&index).cloned().ok_or(ArchiveError::Truncated)?;
        block.rows = payload.iter().filter(|byte| **byte == b'\n').count() as u64;
        block.data = payload;
        index += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{ArchiveEntry, ArchiveMeta, DataBlock, EntryKind, Section};

    fn sample() -> ArchiveFiles {
        let archive = Archive {
            meta: ArchiveMeta {
                database: "app".to_owned(),
                encoding: "UTF8".to_owned(),
                header: "SET client_encoding = 'UTF8';\n".to_owned(),
                ..ArchiveMeta::default()
            },
            records: vec![
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Table,
                    section: Section::PreData,
                    name: "\"public\".\"users\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "CREATE TABLE \"public\".\"users\" (\"id\" integer);\n".to_owned(),
                    drop: None,
                    drop_if_exists: None,
                }),
                Record::Data(DataBlock {
                    table: "\"public\".\"users\"".to_owned(),
                    sql: "COPY \"public\".\"users\" (\"id\") FROM stdin;\n".to_owned(),
                    rows: 0,
                    data: Vec::new(),
                }),
                Record::Data(DataBlock {
                    table: "\"public\".\"orders\"".to_owned(),
                    sql: "COPY \"public\".\"orders\" (\"id\") FROM stdin;\n".to_owned(),
                    rows: 0,
                    data: Vec::new(),
                }),
            ],
        };
        ArchiveFiles::new(archive, vec![b"1\n2\n".to_vec(), b"3\n".to_vec()]).unwrap()
    }

    #[test]
    fn tar_roundtrip_fills_data_and_rows() {
        let files = sample();
        let mut bytes = Vec::new();
        write_tar(&mut bytes, &files).unwrap();
        assert!(is_tar(&bytes));
        let decoded = read_tar(bytes.as_slice()).unwrap();
        assert_eq!(decoded.archive.meta, files.archive.meta);
        assert_eq!(decoded.data, files.data);
        let rows: Vec<u64> = decoded
            .archive
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Data(block) => Some(block.rows),
                Record::Entry(_) => None,
            })
            .collect();
        assert_eq!(rows, [2, 1]);
    }

    #[test]
    fn directory_roundtrip() {
        let files = sample();
        let path = std::env::temp_dir().join(format!(
            "rusty_dump_directory_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_dir_all(&path);
        write_directory(&path, &files).unwrap();
        let decoded = read_directory(&path).unwrap();
        assert_eq!(decoded.archive.meta, files.archive.meta);
        assert_eq!(decoded.data, files.data);
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn missing_directory_data_file_is_an_error() {
        let files = sample();
        let path = std::env::temp_dir().join(format!("rusty_dump_missing_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        write_directory(&path, &files).unwrap();
        fs::remove_file(path.join("2.dat")).unwrap();
        assert!(read_directory(&path).is_err());
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn truncated_tar_is_an_error() {
        let files = sample();
        let mut bytes = Vec::new();
        write_tar(&mut bytes, &files).unwrap();
        bytes.truncate(700);
        assert!(read_tar(bytes.as_slice()).is_err());
    }

    #[test]
    fn tar_without_toc_is_an_error() {
        let mut bytes = Vec::new();
        write_member(&mut bytes, "1.dat", b"data").unwrap();
        finish(&mut bytes).unwrap();
        assert!(read_tar(bytes.as_slice()).is_err());
    }

    #[test]
    fn tar_data_writer_writes_numbered_members() {
        let mut bytes = Vec::new();
        {
            let mut writer = TarDataWriter::new(&mut bytes);
            writer.begin_data("t", "COPY t FROM stdin;\n").unwrap();
            writer.write_data(b"1\n").unwrap();
            writer.end_data(1).unwrap();
            writer.begin_data("t", "COPY t FROM stdin;\n").unwrap();
            writer.write_data(b"2\n").unwrap();
            writer.end_data(1).unwrap();
            writer.finish().unwrap();
        }
        let mut reader = TarReader::new(bytes.as_slice());
        let first = reader.next_member().unwrap().unwrap();
        assert_eq!(first.name, "1.dat");
        assert_eq!(first.data, b"1\n");
        let second = reader.next_member().unwrap().unwrap();
        assert_eq!(second.name, "2.dat");
        assert_eq!(second.data, b"2\n");
    }

    #[test]
    fn directory_data_writer_writes_numbered_files() {
        let path = std::env::temp_dir().join(format!(
            "rusty_dump_data_writer_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        {
            let mut writer = DirectoryDataWriter::new(path.clone());
            writer.begin_data("t", "").unwrap();
            writer.write_data(b"1\n").unwrap();
            writer.end_data(1).unwrap();
            writer.begin_data("t", "").unwrap();
            writer.write_data(b"2\n").unwrap();
            writer.end_data(1).unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(fs::read(path.join("1.dat")).unwrap(), b"1\n");
        assert_eq!(fs::read(path.join("2.dat")).unwrap(), b"2\n");
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn directory_data_writer_can_start_at_an_ordinal() {
        let path = std::env::temp_dir().join(format!(
            "rusty_dump_ordinal_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        {
            let mut writer = DirectoryDataWriter::with_first_ordinal(path.clone(), 3);
            writer.begin_data("t", "").unwrap();
            writer.write_data(b"x\n").unwrap();
            writer.end_data(1).unwrap();
        }
        assert_eq!(fs::read(path.join("3.dat")).unwrap(), b"x\n");
        assert!(!path.join("1.dat").exists());
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn archive_files_rejects_a_payload_count_mismatch() {
        let files = sample();
        assert!(matches!(
            ArchiveFiles::new(files.archive, vec![b"1\n".to_vec()]),
            Err(ArchiveError::RecordCountMismatch { .. })
        ));
    }
}
