//! Data page checksum verification and maintenance.
//!
//! [`run`] implements `pg_checksums`: it walks every relation file in the
//! cluster, treats each [`rusty_storage::PAGE_SIZE`] block as a heap page, and
//! either verifies (check), fills in missing (enable) or ignores (disable) the
//! CRC32C stored in the page header. The data-checksum flag in `pg_control`
//! is updated through [`crate::control::ClusterControl`].

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use rusty_storage::page::PAGE_CHECKSUM_OFFSET;
use rusty_storage::{PAGE_SIZE, page_checksum16, verify_page_checksum};

use crate::control::ClusterControl;
use crate::error::InitdbError;

/// What `pg_checksums` should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksumAction {
    /// Verify every page and report bad ones.
    Check,
    /// Compute checksums for pages that lack them.
    Enable,
    /// Clear the checksum flag in `pg_control`.
    Disable,
}

/// A page whose stored checksum does not match its contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadPage {
    /// The relation file.
    pub path: PathBuf,
    /// The block number inside the file.
    pub block: u64,
}

/// What a checksum run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChecksumReport {
    /// Number of relation files scanned.
    pub files: u64,
    /// Number of non-empty pages examined.
    pub pages: u64,
    /// Pages that were all zeroes and therefore skipped.
    pub skipped_pages: u64,
    /// Pages whose checksum was written (enable only).
    pub updated_pages: u64,
    /// Pages whose checksum did not match.
    pub bad_pages: Vec<BadPage>,
}

impl ChecksumReport {
    /// Returns `true` when no page failed verification.
    pub fn is_clean(&self) -> bool {
        self.bad_pages.is_empty()
    }
}

/// Runs `action` against the cluster in `pgdata`.
///
/// `sync` controls whether modified files are fsynced. `verbose` prints one
/// line per relation file to `out`.
///
/// # Errors
///
/// Returns [`InitdbError`] when the control file is invalid, when a relation
/// file cannot be read (or written for [`ChecksumAction::Enable`]), or when
/// enabling finds a page whose existing checksum is already wrong.
pub fn run(
    pgdata: &Path,
    action: ChecksumAction,
    sync: bool,
    verbose: bool,
    out: &mut dyn Write,
) -> Result<ChecksumReport, InitdbError> {
    let mut control = ClusterControl::read(pgdata)?;
    if action == ChecksumAction::Check && !control.data_checksums() {
        return Err(InitdbError::Metadata(
            "data checksums are disabled in the control file; run pg_checksums --enable".to_owned(),
        ));
    }
    if action == ChecksumAction::Disable {
        control.set_data_checksums(false);
        control.write(pgdata, sync)?;
        return Ok(ChecksumReport::default());
    }

    let mut report = ChecksumReport::default();
    for path in relation_files(pgdata)? {
        let file = scan_file(&path, action, sync)?;
        report.files += 1;
        report.pages += file.pages;
        report.skipped_pages += file.skipped_pages;
        report.updated_pages += file.updated_pages;
        let bad = file.bad_pages.len();
        report.bad_pages.extend(file.bad_pages);
        if verbose {
            writeln!(
                out,
                "{}: {} pages, {} updated, {} bad",
                path.display(),
                file.pages,
                file.updated_pages,
                bad
            )
            .map_err(|error| InitdbError::io("<stdout>", error))?;
        }
    }

    if action == ChecksumAction::Enable {
        if !report.is_clean() {
            return Err(InitdbError::Metadata(format!(
                "{} page(s) have invalid checksums; refusing to enable checksums",
                report.bad_pages.len()
            )));
        }
        control.set_data_checksums(true);
        control.write(pgdata, sync)?;
    }
    Ok(report)
}

/// Computes checksums for every heap page that lacks one.
///
/// `initdb --data-checksums` calls this after the catalog has been written so
/// a fresh cluster's pages agree with the flag in `pg_control`. It does not
/// touch the control file; [`run`] does that for `pg_checksums`.
///
/// # Errors
///
/// Returns [`InitdbError`] when a relation file cannot be read or written, or
/// when a page already carries a wrong checksum.
pub fn enable_pages(pgdata: &Path, sync: bool) -> Result<ChecksumReport, InitdbError> {
    let mut report = ChecksumReport::default();
    for path in relation_files(pgdata)? {
        let file = scan_file(&path, ChecksumAction::Enable, sync)?;
        report.files += 1;
        report.pages += file.pages;
        report.skipped_pages += file.skipped_pages;
        report.updated_pages += file.updated_pages;
        report.bad_pages.extend(file.bad_pages);
    }
    if !report.is_clean() {
        return Err(InitdbError::Metadata(format!(
            "{} page(s) have invalid checksums",
            report.bad_pages.len()
        )));
    }
    Ok(report)
}

#[derive(Default)]
struct FileReport {
    pages: u64,
    skipped_pages: u64,
    updated_pages: u64,
    bad_pages: Vec<BadPage>,
}

fn scan_file(path: &Path, action: ChecksumAction, sync: bool) -> Result<FileReport, InitdbError> {
    let writable = action == ChecksumAction::Enable;
    let mut file = OpenOptions::new()
        .read(true)
        .write(writable)
        .open(path)
        .map_err(|error| InitdbError::io(path, error))?;
    let len = file
        .metadata()
        .map_err(|error| InitdbError::io(path, error))?
        .len();
    if len % PAGE_SIZE as u64 != 0 {
        return Err(InitdbError::Metadata(format!(
            "{} is not a whole number of pages",
            path.display()
        )));
    }
    let blocks = len / PAGE_SIZE as u64;
    let mut report = FileReport::default();
    let mut buffer = [0u8; PAGE_SIZE];
    for block in 0..blocks {
        file.read_exact(&mut buffer)
            .map_err(|error| InitdbError::io(path, error))?;
        if buffer.iter().all(|byte| *byte == 0) {
            report.skipped_pages += 1;
            continue;
        }
        report.pages += 1;
        match action {
            ChecksumAction::Check => {
                if !verify_page_checksum(&buffer) {
                    report.bad_pages.push(BadPage {
                        path: path.to_path_buf(),
                        block,
                    });
                }
            }
            ChecksumAction::Enable => {
                let stored = u16::from_le_bytes([
                    buffer[PAGE_CHECKSUM_OFFSET],
                    buffer[PAGE_CHECKSUM_OFFSET + 1],
                ]);
                if stored == 0 {
                    let checksum = page_checksum16(&buffer);
                    buffer[PAGE_CHECKSUM_OFFSET..PAGE_CHECKSUM_OFFSET + 2]
                        .copy_from_slice(&checksum.to_le_bytes());
                    file.seek(SeekFrom::Start(block * PAGE_SIZE as u64))
                        .map_err(|error| InitdbError::io(path, error))?;
                    file.write_all(&buffer)
                        .map_err(|error| InitdbError::io(path, error))?;
                    file.seek(SeekFrom::Start((block + 1) * PAGE_SIZE as u64))
                        .map_err(|error| InitdbError::io(path, error))?;
                    report.updated_pages += 1;
                } else if !verify_page_checksum(&buffer) {
                    report.bad_pages.push(BadPage {
                        path: path.to_path_buf(),
                        block,
                    });
                }
            }
            ChecksumAction::Disable => {}
        }
    }
    if writable && sync && report.updated_pages > 0 {
        file.sync_all()
            .map_err(|error| InitdbError::io(path, error))?;
    }
    Ok(report)
}

/// Every main-fork and init-fork relation file below `pgdata`.
///
/// Free-space and visibility-map forks have their own header formats and
/// checksums, so they are skipped; only heap-shaped pages are returned.
pub fn relation_files(pgdata: &Path) -> Result<Vec<PathBuf>, InitdbError> {
    let mut files = Vec::new();
    for name in ["base", "global", "pg_tblspc"] {
        let root = pgdata.join(name);
        if root.is_dir() {
            walk(&root, &mut files)?;
        }
    }
    files.sort();
    Ok(files)
}

fn walk(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), InitdbError> {
    for entry in fs::read_dir(directory).map_err(|error| InitdbError::io(directory, error))? {
        let entry = entry.map_err(|error| InitdbError::io(directory, error))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|error| InitdbError::io(&path, error))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            walk(&path, files)?;
        } else if metadata.is_file()
            && let Some(name) = path.file_name().and_then(|name| name.to_str())
            && is_relation_file(name)
        {
            files.push(path);
        }
    }
    Ok(())
}

fn is_relation_file(name: &str) -> bool {
    let (stem, fork) = match name.split_once('_') {
        Some((stem, fork)) => (stem, Some(fork)),
        None => (name, None),
    };
    let numeric = !stem.is_empty() && stem.bytes().all(|byte| byte.is_ascii_digit());
    numeric && matches!(fork, None | Some("init"))
}

#[cfg(test)]
mod tests {
    use super::{ChecksumAction, ChecksumReport, is_relation_file};
    use crate::control::ClusterControl;
    use crate::metadata::{ClusterMetadata, write_metadata};
    use rusty_wal::{ControlFile, DEFAULT_SEGMENT_SIZE, TimelineId};

    #[test]
    fn relation_file_names_are_recognised() {
        assert!(is_relation_file("16384"));
        assert!(is_relation_file("5_init"));
        assert!(!is_relation_file("16384_fsm"));
        assert!(!is_relation_file("16384_vm"));
        assert!(!is_relation_file("pg_control"));
        assert!(!is_relation_file("cluster.meta"));
        assert!(!is_relation_file(""));
    }

    #[test]
    fn an_empty_report_is_clean() {
        let report = ChecksumReport::default();
        assert!(report.is_clean());
        assert_eq!(report.pages, 0);
    }

    #[test]
    fn disable_clears_the_control_flag() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "rusty_initdb_checksums_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("global")).unwrap();
        let control = ControlFile::new(1, DEFAULT_SEGMENT_SIZE, TimelineId::FIRST);
        ClusterControl::new(control, true)
            .write(&dir, true)
            .unwrap();
        let metadata = ClusterMetadata {
            layout: crate::metadata::CLUSTER_LAYOUT_VERSION,
            created_at: 0,
            catalog_generation: 0,
            system_identifier: 1,
            data_checksums: true,
            wal_segment_size: DEFAULT_SEGMENT_SIZE,
            encoding: rusty_catalog::ENCODING_UTF8,
            locale: "C".to_owned(),
            catalog_format_version: 1,
            feature_flags: Vec::new(),
        };
        write_metadata(&crate::metadata::path_in(&dir), &metadata).unwrap();
        let mut out = Vec::new();
        let report = super::run(&dir, ChecksumAction::Disable, false, false, &mut out).unwrap();
        assert!(report.is_clean());
        assert!(!ClusterControl::read(&dir).unwrap().data_checksums());
        let _ = std::fs::remove_dir_all(dir);
    }
}
