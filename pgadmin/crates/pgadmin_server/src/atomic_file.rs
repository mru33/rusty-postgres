//! Atomic file replacement shared by the JSON stores.
//!
//! A new document is written to a temporary file in the destination
//! directory, synced, renamed over the destination, and (on Unix) the parent
//! directory is synced. A failure removes the temporary file.

#[cfg(unix)]
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use crate::error::{Error, Result};

/// Replaces `path` with `contents` atomically.
///
/// `label` names the store in error messages (for example `profile store`).
pub(crate) fn write_atomically(path: &Path, contents: &[u8], label: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|error| {
            Error::internal(format!(
                "{label} {}: could not create directory: {error}",
                path.display()
            ))
        })?;
    }
    let directory = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store.json");
    let temporary = path.with_file_name(format!(".{file_name}.tmp-{}", crate::random::token(8)));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        #[cfg(unix)]
        {
            File::open(directory)?.sync_all()?;
        }
        Ok(())
    })();

    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(Error::internal(format!(
            "{label} {}: could not write file: {error}",
            path.display()
        )));
    }
    Ok(())
}
