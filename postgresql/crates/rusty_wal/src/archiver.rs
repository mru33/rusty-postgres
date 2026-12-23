//! WAL archiving and restore.
//!
//! Sealed segments are renamed to `<name>.ready`, then `archive_command` is
//! invoked with `%p` (the ready file's path) and `%f` (the segment file name).
//! A successful command renames the status file to `<name>.done`; a failed one
//! leaves `.ready` in place so the next pass retries.  `restore_command` uses
//! the same placeholders for recovery, with `%p` as the destination path.
//!
//! The `.done` marker is the no-overwrite guard: a segment is never archived
//! twice.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::replication::ReplicationSlots;
use crate::segment::SegmentNaming;

/// Command templates used by the archiver.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveConfig {
    /// Shell command used to archive a segment (`%p`, `%f`).
    pub archive_command: Option<String>,
    /// Shell command used to restore a segment during recovery (`%p`, `%f`).
    pub restore_command: Option<String>,
}

impl ArchiveConfig {
    /// Creates a configuration.
    pub fn new(archive_command: Option<String>, restore_command: Option<String>) -> Self {
        Self {
            archive_command,
            restore_command,
        }
    }

    /// Sets the archive command.
    pub fn with_archive_command(mut self, command: impl Into<String>) -> Self {
        self.archive_command = Some(command.into());
        self
    }

    /// Sets the restore command.
    pub fn with_restore_command(mut self, command: impl Into<String>) -> Self {
        self.restore_command = Some(command.into());
        self
    }
}

/// Outcome of one archiver pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveReport {
    /// Sealed segments renamed to `.ready`.
    pub prepared: Vec<u64>,
    /// Segments successfully archived.
    pub archived: Vec<u64>,
    /// Segments skipped because they were already archived or absent.
    pub skipped: Vec<u64>,
    /// Segments whose archive command failed; they stay `.ready` for retry.
    pub failed: Vec<u64>,
}

/// Archives and restores WAL segments.
#[derive(Clone, Debug)]
pub struct Archiver {
    wal_dir: PathBuf,
    naming: SegmentNaming,
    config: ArchiveConfig,
    slots: ReplicationSlots,
}

impl Archiver {
    /// Creates an archiver for `wal_dir`.
    pub fn new(wal_dir: impl Into<PathBuf>, naming: SegmentNaming, config: ArchiveConfig) -> Self {
        Self {
            wal_dir: wal_dir.into(),
            naming,
            config,
            slots: ReplicationSlots::new(),
        }
    }

    /// Attaches replication slots that pin WAL segments.
    pub fn with_slots(mut self, slots: ReplicationSlots) -> Self {
        self.slots = slots;
        self
    }

    /// Replaces the replication slots that pin WAL segments.
    pub fn set_slots(&mut self, slots: ReplicationSlots) {
        self.slots = slots;
    }

    /// The replication slots pinning WAL.
    pub fn slots(&self) -> &ReplicationSlots {
        &self.slots
    }

    /// Segments that must be retained through `through`.
    pub fn retained_segments(&self, through: u64) -> Vec<u64> {
        self.slots.retained_segments(&self.naming, through)
    }

    /// The WAL directory.
    pub fn wal_dir(&self) -> &Path {
        &self.wal_dir
    }

    /// The command configuration.
    pub fn config(&self) -> &ArchiveConfig {
        &self.config
    }

    /// Renames every sealed segment to `.ready`.
    ///
    /// Segments that already have a `.ready` or `.done` file, and segments
    /// still retained by a replication slot, are left alone.  The directory is
    /// fsynced when anything was renamed.
    pub fn prepare_ready(&self) -> Result<Vec<u64>, WalError> {
        let mut renamed = Vec::new();
        for segment in self.segments_with_suffix(".sealed")? {
            if !self.slots.can_recycle(&self.naming, segment) {
                continue;
            }
            let sealed = self.naming.sealed_path(&self.wal_dir, segment);
            let ready = self.naming.ready_path(&self.wal_dir, segment);
            let done = self.naming.done_path(&self.wal_dir, segment);
            if ready.exists() || done.exists() {
                continue;
            }
            fs::rename(&sealed, &ready)?;
            renamed.push(segment);
        }
        if !renamed.is_empty() {
            fsync_dir(&self.wal_dir)?;
        }
        Ok(renamed)
    }

    /// Archives every `.ready` segment.
    ///
    /// Command failures are collected in [`ArchiveReport::failed`] and are
    /// retried on the next pass.
    pub fn archive_pending(&self) -> Result<ArchiveReport, WalError> {
        let mut report = ArchiveReport {
            prepared: self.prepare_ready()?,
            ..ArchiveReport::default()
        };
        for segment in self.segments_with_suffix(".ready")? {
            match self.archive_segment(segment) {
                Ok(true) => report.archived.push(segment),
                Ok(false) => report.skipped.push(segment),
                Err(_) => report.failed.push(segment),
            }
        }
        Ok(report)
    }

    /// Archives one segment.
    ///
    /// Returns `false` when there is nothing to do (no `.ready` file, a
    /// `.done` marker already exists, or a replication slot still retains the
    /// segment).
    pub fn archive_segment(&self, segment: u64) -> Result<bool, WalError> {
        if !self.slots.can_recycle(&self.naming, segment) {
            return Ok(false);
        }
        let ready = self.naming.ready_path(&self.wal_dir, segment);
        let done = self.naming.done_path(&self.wal_dir, segment);
        if !ready.exists() || done.exists() {
            return Ok(false);
        }
        let command = self.config.archive_command.as_ref().ok_or_else(|| {
            WalError::InvalidConfig("archive_command is not configured".to_string())
        })?;
        let expanded = expand_template(command, &ready, &self.naming.file_name(segment));
        let output = Command::new("sh").arg("-c").arg(&expanded).output()?;
        if !output.status.success() {
            return Err(WalError::Io(io::Error::other(format!(
                "archive command failed with status {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))));
        }
        fs::rename(&ready, &done)?;
        fsync_dir(&self.wal_dir)?;
        Ok(true)
    }

    /// Runs `restore_command` for a segment if it is not already present.
    ///
    /// Returns the active segment path.
    pub fn restore_segment(&self, segment: u64) -> Result<PathBuf, WalError> {
        let active = self.naming.path(&self.wal_dir, segment);
        if active.exists() {
            return Ok(active);
        }
        let sealed = self.naming.sealed_path(&self.wal_dir, segment);
        if sealed.exists() {
            return Ok(sealed);
        }
        let command = self.config.restore_command.as_ref().ok_or_else(|| {
            WalError::InvalidConfig("restore_command is not configured".to_string())
        })?;
        let expanded = expand_template(command, &active, &self.naming.file_name(segment));
        let output = Command::new("sh").arg("-c").arg(&expanded).output()?;
        if !output.status.success() {
            return Err(WalError::Io(io::Error::other(format!(
                "restore command failed with status {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))));
        }
        if !active.exists() {
            return Err(WalError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("restore command did not create {}", active.display()),
            )));
        }
        fsync_dir(&self.wal_dir)?;
        Ok(active)
    }

    /// Whether the `.done` marker exists for `segment`.
    pub fn is_archived(&self, segment: u64) -> bool {
        self.naming.done_path(&self.wal_dir, segment).exists()
    }

    fn segments_with_suffix(&self, suffix: &str) -> Result<Vec<u64>, WalError> {
        let mut segments = Vec::new();
        let read_dir = match fs::read_dir(&self.wal_dir) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(segments),
            Err(err) => return Err(WalError::Io(err)),
        };
        for entry in read_dir {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(base) = name.strip_suffix(suffix) else {
                continue;
            };
            if let Some(segment) = self.naming.segment_from_file_name(base) {
                segments.push(segment);
            }
        }
        segments.sort_unstable();
        segments.dedup();
        Ok(segments)
    }
}

fn expand_template(template: &str, path: &Path, file_name: &str) -> String {
    let mut out = String::new();
    let mut chars = template.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('p') => out.push_str(&path.to_string_lossy()),
            Some('f') => out.push_str(file_name),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

#[derive(Default)]
struct BackgroundState {
    stop: bool,
    wake: bool,
    passes: u64,
    last_report: Option<ArchiveReport>,
    error: Option<String>,
}

/// A background thread that keeps archiving pending segments.
pub struct BackgroundArchiver {
    shared: Arc<(Mutex<BackgroundState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundArchiver {
    /// Starts the archiver thread.  It performs an initial pass immediately.
    pub fn start(archiver: Archiver) -> Result<Self, WalError> {
        let shared = Arc::new((
            Mutex::new(BackgroundState {
                wake: true,
                ..BackgroundState::default()
            }),
            Condvar::new(),
        ));
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rusty-wal-archiver".to_string())
            .spawn(move || archiver_loop(archiver, thread_shared))?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    /// Wakes the thread for another pass.
    pub fn wake(&self) {
        let (lock, condvar) = &*self.shared;
        let mut guard = lock_shared(lock);
        guard.wake = true;
        condvar.notify_all();
    }

    /// Number of completed passes.
    pub fn passes(&self) -> u64 {
        let (lock, _) = &*self.shared;
        lock_shared(lock).passes
    }

    /// The most recent archive report.
    pub fn last_report(&self) -> Option<ArchiveReport> {
        let (lock, _) = &*self.shared;
        lock_shared(lock).last_report.clone()
    }

    /// The most recent error, if any.
    pub fn error(&self) -> Option<String> {
        let (lock, _) = &*self.shared;
        lock_shared(lock).error.clone()
    }

    /// Stops the thread after one final pass and returns its last report.
    pub fn stop(mut self) -> Result<Option<ArchiveReport>, WalError> {
        self.shutdown();
        let (lock, _) = &*self.shared;
        let guard = lock_shared(lock);
        if let Some(error) = &guard.error {
            return Err(WalError::Io(io::Error::other(error.clone())));
        }
        Ok(guard.last_report.clone())
    }

    fn shutdown(&mut self) {
        {
            let (lock, condvar) = &*self.shared;
            let mut guard = lock_shared(lock);
            guard.stop = true;
            guard.wake = true;
            condvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BackgroundArchiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn archiver_loop(archiver: Archiver, shared: Arc<(Mutex<BackgroundState>, Condvar)>) {
    let (lock, condvar) = &*shared;
    loop {
        let stop = {
            let mut guard = lock_shared(lock);
            while !guard.stop && !guard.wake {
                guard = condvar
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            guard.wake = false;
            guard.stop
        };
        let result = archiver.archive_pending();
        {
            let mut guard = lock_shared(lock);
            guard.passes += 1;
            match result {
                Ok(report) => {
                    guard.last_report = Some(report);
                    guard.error = None;
                }
                Err(err) => guard.error = Some(err.to_string()),
            }
            condvar.notify_all();
        }
        if stop {
            break;
        }
    }
}

fn lock_shared(lock: &Mutex<BackgroundState>) -> MutexGuard<'_, BackgroundState> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{ArchiveConfig, Archiver, BackgroundArchiver, expand_template};
    use crate::replication::ReplicationSlots;
    use crate::segment::SegmentNaming;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    fn naming() -> SegmentNaming {
        SegmentNaming::new(TimelineId::FIRST, 64).unwrap()
    }

    fn archiver(wal: &TempDir, archive: &TempDir, command: &str) -> Archiver {
        Archiver::new(
            wal.path(),
            naming(),
            ArchiveConfig {
                archive_command: Some(format!("{command} %p {}/%f", archive.path().display())),
                restore_command: None,
            },
        )
    }

    #[test]
    fn template_expansion_handles_p_f_and_percent() {
        let path = std::path::Path::new("/tmp/wal/0001");
        assert_eq!(
            expand_template("cp %p %f", path, "0001"),
            "cp /tmp/wal/0001 0001"
        );
        assert_eq!(expand_template("100%% %x", path, "0001"), "100% %x");
        assert_eq!(expand_template("trailing %", path, "0001"), "trailing %");
    }

    #[test]
    fn sealed_segment_is_archived_and_marked_done() {
        let wal = TempDir::new("archive_wal");
        let archive = TempDir::new("archive_dest");
        let naming = naming();
        fs::write(naming.sealed_path(wal.path(), 2), b"segment two").unwrap();
        let archiver = archiver(&wal, &archive, "cp");

        let report = archiver.archive_pending().unwrap();
        assert_eq!(report.prepared, [2]);
        assert_eq!(report.archived, [2]);
        assert!(report.failed.is_empty());
        assert!(!naming.ready_path(wal.path(), 2).exists());
        assert!(naming.done_path(wal.path(), 2).exists());
        assert!(archiver.is_archived(2));
        assert_eq!(
            fs::read(archive.path().join(naming.file_name(2))).unwrap(),
            b"segment two"
        );
    }

    #[test]
    fn failed_archive_stays_ready_and_retries() {
        let wal = TempDir::new("archive_retry_wal");
        let archive = TempDir::new("archive_retry_dest");
        let naming = naming();
        fs::write(naming.ready_path(wal.path(), 0), b"payload").unwrap();
        let missing = archive.path().join("missing");
        let archiver = Archiver::new(
            wal.path(),
            naming,
            ArchiveConfig::default()
                .with_archive_command(format!("cp %p {}/%f", missing.display())),
        );

        let report = archiver.archive_pending().unwrap();
        assert_eq!(report.failed, [0]);
        assert!(naming.ready_path(wal.path(), 0).exists());
        assert!(!naming.done_path(wal.path(), 0).exists());

        fs::create_dir_all(&missing).unwrap();
        let report = archiver.archive_pending().unwrap();
        assert_eq!(report.archived, [0]);
        assert!(naming.done_path(wal.path(), 0).exists());
    }

    #[test]
    fn done_marker_prevents_overwrite() {
        let wal = TempDir::new("archive_done_wal");
        let archive = TempDir::new("archive_done_dest");
        let naming = naming();
        fs::write(naming.ready_path(wal.path(), 1), b"payload").unwrap();
        fs::write(naming.done_path(wal.path(), 1), b"done").unwrap();
        let marker = archive.path().join("ran");
        let archiver = Archiver::new(
            wal.path(),
            naming,
            ArchiveConfig::default().with_archive_command(format!("touch {}", marker.display())),
        );
        let report = archiver.archive_pending().unwrap();
        assert_eq!(report.skipped, [1]);
        assert!(!marker.exists());
        assert!(!archiver.archive_segment(1).unwrap());
    }

    #[test]
    fn restore_command_fetches_a_missing_segment() {
        let wal = TempDir::new("restore_wal");
        let archive = TempDir::new("restore_archive");
        let naming = naming();
        fs::write(archive.path().join(naming.file_name(0)), b"archived wal").unwrap();
        let archiver = Archiver::new(
            wal.path(),
            naming,
            ArchiveConfig::default()
                .with_restore_command(format!("cp {}/%f %p", archive.path().display())),
        );
        let restored = archiver.restore_segment(0).unwrap();
        assert_eq!(restored, naming.path(wal.path(), 0));
        assert_eq!(fs::read(&restored).unwrap(), b"archived wal");
        // Already present: the command is not needed.
        fs::write(&restored, b"local").unwrap();
        assert_eq!(archiver.restore_segment(0).unwrap(), restored);
        assert_eq!(fs::read(&restored).unwrap(), b"local");
    }

    #[test]
    fn restore_failure_is_reported() {
        let wal = TempDir::new("restore_fail_wal");
        let naming = naming();
        let archiver = Archiver::new(
            wal.path(),
            naming,
            ArchiveConfig::default().with_restore_command("cp /definitely/not/here %p"),
        );
        assert!(archiver.restore_segment(0).is_err());
        let no_command = Archiver::new(wal.path(), naming, ArchiveConfig::default());
        assert!(no_command.restore_segment(0).is_err());
    }

    #[test]
    fn replication_slots_prevent_archiving_retained_segments() {
        let wal = TempDir::new("archive_slots_wal");
        let archive = TempDir::new("archive_slots_dest");
        let naming = naming();
        fs::write(naming.sealed_path(wal.path(), 1), b"one").unwrap();
        fs::write(naming.sealed_path(wal.path(), 4), b"four").unwrap();
        let mut slots = ReplicationSlots::new();
        slots.upsert("standby", naming.segment_start(3));
        let mut archiver = archiver(&wal, &archive, "cp").with_slots(slots);
        assert_eq!(archiver.retained_segments(4), vec![3, 4]);

        let report = archiver.archive_pending().unwrap();
        assert_eq!(report.prepared, [1]);
        assert_eq!(report.archived, [1]);
        assert!(naming.sealed_path(wal.path(), 4).exists());
        assert!(!naming.ready_path(wal.path(), 4).exists());

        archiver.set_slots(ReplicationSlots::new());
        let report = archiver.archive_pending().unwrap();
        assert_eq!(report.prepared, [4]);
        assert_eq!(report.archived, [4]);
        assert!(naming.done_path(wal.path(), 4).exists());
    }

    #[test]
    fn background_archiver_runs_a_pass_and_stops() {
        let wal = TempDir::new("archive_bg_wal");
        let archive = TempDir::new("archive_bg_dest");
        let naming = naming();
        fs::write(naming.sealed_path(wal.path(), 3), b"three").unwrap();
        let archiver = archiver(&wal, &archive, "cp");
        let background = BackgroundArchiver::start(archiver).unwrap();
        let _ = background.stop().unwrap();
        assert!(naming.done_path(wal.path(), 3).exists());
        assert_eq!(
            fs::read(archive.path().join(naming.file_name(3))).unwrap(),
            b"three"
        );
    }

    #[test]
    fn background_archiver_can_be_woken_again() {
        let wal = TempDir::new("archive_wake_wal");
        let archive = TempDir::new("archive_wake_dest");
        let naming = naming();
        fs::write(naming.ready_path(wal.path(), 4), b"four").unwrap();
        let archiver = archiver(&wal, &archive, "cp");
        let background = BackgroundArchiver::start(archiver).unwrap();
        background.wake();
        let _ = background.stop().unwrap();
        let _ = fs::metadata(naming.done_path(wal.path(), 4)).unwrap();
    }
}
