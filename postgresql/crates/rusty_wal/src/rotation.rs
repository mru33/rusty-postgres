//! Crash-safe WAL segment rotation.
//!
//! Rotation is the point where the WAL moves from one segment file to the
//! next.  A crash in the middle must leave the log readable as either the old
//! segment or the new one, never as a half-written mixture.  The protocol is:
//!
//! 1. create the next segment under its `.tmp` name and sync it;
//! 2. sync the current segment;
//! 3. close the current segment;
//! 4. rename the current segment to `<name>.sealed`;
//! 5. fsync the directory;
//! 6. rename the next segment from `.tmp` to its active name;
//! 7. fsync the directory.
//!
//! Recovery accepts an active or a `.sealed` segment and discards `.tmp`
//! leftovers, so every crash point resolves to the old state (sealed current)
//! or the new state (promoted next).

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::segment::SegmentNaming;

/// A step of the rotation protocol.
///
/// Hooks are called *after* the step has completed, which is the state a crash
/// would leave behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationStep {
    /// The next segment exists under its `.tmp` name.
    CreateNext,
    /// The next segment's contents have been synced.
    SyncNext,
    /// The current segment's contents have been synced.
    SyncCurrent,
    /// The current segment's file handle has been closed.
    CloseCurrent,
    /// The current segment has been renamed to `<name>.sealed`.
    SealCurrent,
    /// The directory has been synced after sealing.
    FsyncAfterSeal,
    /// The next segment has been promoted to its active name.
    PromoteNext,
    /// The directory has been synced after promotion.
    FsyncAfterPromote,
}

/// Performs the rotation protocol and returns the open next segment.
///
/// `hook` is invoked after every step; returning an error from it aborts the
/// rotation and simulates a crash at that point.  Production callers pass a
/// no-op hook.
pub fn rotate_segment<H>(
    dir: &Path,
    naming: &SegmentNaming,
    current_segment: u64,
    next_segment: u64,
    current: File,
    hook: &mut H,
) -> Result<File, WalError>
where
    H: FnMut(RotationStep) -> Result<(), WalError>,
{
    if next_segment != current_segment + 1 {
        return Err(WalError::InvalidConfig(format!(
            "segment rotation must be consecutive: {current_segment} -> {next_segment}"
        )));
    }
    let next_tmp = naming.tmp_path(dir, next_segment);
    let next_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&next_tmp)?;
    hook(RotationStep::CreateNext)?;

    rusty_sys::fdatasync(next_file.as_raw_fd())?;
    hook(RotationStep::SyncNext)?;

    rusty_sys::fdatasync(current.as_raw_fd())?;
    hook(RotationStep::SyncCurrent)?;

    drop(current);
    hook(RotationStep::CloseCurrent)?;

    fs::rename(
        naming.path(dir, current_segment),
        naming.sealed_path(dir, current_segment),
    )?;
    hook(RotationStep::SealCurrent)?;

    fsync_dir(dir)?;
    hook(RotationStep::FsyncAfterSeal)?;

    fs::rename(&next_tmp, naming.path(dir, next_segment))?;
    hook(RotationStep::PromoteNext)?;

    fsync_dir(dir)?;
    hook(RotationStep::FsyncAfterPromote)?;

    Ok(next_file)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    use super::{RotationStep, rotate_segment};
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::record::WalRecord;
    use crate::recovery::scan_directory;
    use crate::segment::SegmentNaming;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;

    const ALL_STEPS: [RotationStep; 8] = [
        RotationStep::CreateNext,
        RotationStep::SyncNext,
        RotationStep::SyncCurrent,
        RotationStep::CloseCurrent,
        RotationStep::SealCurrent,
        RotationStep::FsyncAfterSeal,
        RotationStep::PromoteNext,
        RotationStep::FsyncAfterPromote,
    ];

    fn naming() -> SegmentNaming {
        SegmentNaming::new(TimelineId::FIRST, 64).unwrap()
    }

    fn current_file(dir: &TempDir, data: &[u8]) -> std::fs::File {
        let path = naming().path(dir.path(), 0);
        fs::write(&path, data).unwrap();
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn rotation_seals_current_and_promotes_next() {
        let dir = TempDir::new("rotation_basic");
        let naming = naming();
        let current = current_file(&dir, &[7u8; 64]);
        let mut next =
            rotate_segment(dir.path(), &naming, 0, 1, current, &mut |_step| Ok(())).unwrap();
        assert!(!naming.path(dir.path(), 0).exists());
        assert!(naming.sealed_path(dir.path(), 0).exists());
        assert!(naming.path(dir.path(), 1).exists());
        next.write_all(b"next segment data").unwrap();
        next.sync_all().unwrap();
        drop(next);
        assert_eq!(
            fs::read(naming.path(dir.path(), 1)).unwrap(),
            b"next segment data"
        );
    }

    #[test]
    fn rotation_reports_every_step_in_order() {
        let dir = TempDir::new("rotation_steps");
        let current = current_file(&dir, &[1u8; 64]);
        let mut seen = Vec::new();
        rotate_segment(dir.path(), &naming(), 0, 1, current, &mut |step| {
            seen.push(step);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, ALL_STEPS);
    }

    #[test]
    fn crash_at_every_step_leaves_old_or_new_state() {
        for target in ALL_STEPS {
            let dir = TempDir::new("rotation_crash");
            let naming = naming();
            let old = WalRecord::new(Lsn::ZERO, 1, 1, 0, vec![9u8; 42])
                .encode()
                .unwrap();
            assert_eq!(old.len(), 64);
            let current = current_file(&dir, &old);
            let mut seen = Vec::new();
            let result = rotate_segment(dir.path(), &naming, 0, 1, current, &mut |step| {
                seen.push(step);
                if step == target {
                    Err(WalError::corrupt(format!("injected crash at {step:?}")))
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err(), "crash at {target:?}");
            assert_eq!(seen.last(), Some(&target));

            let old_path = if naming.path(dir.path(), 0).exists() {
                naming.path(dir.path(), 0)
            } else {
                naming.sealed_path(dir.path(), 0)
            };
            assert!(old_path.exists(), "old segment lost at {target:?}");
            assert_eq!(fs::read(old_path).unwrap(), old, "old data at {target:?}");

            let new_active = naming.path(dir.path(), 1).exists();
            let promoted = ALL_STEPS
                .iter()
                .position(|step| *step == RotationStep::PromoteNext)
                .unwrap();
            let target_pos = ALL_STEPS.iter().position(|step| *step == target).unwrap();
            if target_pos < promoted {
                assert!(!new_active, "next promoted early at {target:?}");
            } else {
                assert!(new_active, "next missing after promotion at {target:?}");
            }

            let index = scan_directory(dir.path(), &naming).unwrap();
            assert_eq!(index.end_lsn().as_u64(), 64, "recovery at {target:?}");
            assert_eq!(index.len(), 1, "old record recovered at {target:?}");
        }
    }

    #[test]
    fn rotation_rejects_non_consecutive_segments() {
        let dir = TempDir::new("rotation_gap");
        let current = current_file(&dir, &[0u8; 64]);
        let err =
            rotate_segment(dir.path(), &naming(), 0, 2, current, &mut |_| Ok(())).unwrap_err();
        assert!(matches!(err, WalError::InvalidConfig(_)), "{err}");
    }
}
