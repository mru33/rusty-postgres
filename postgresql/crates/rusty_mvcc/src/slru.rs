//! A small SLRU-style page file shared by the subtransaction and multixact
//! stores.
//!
//! Pages are cached in memory and persisted into 32-page segment files named
//! `0000`, `0001`, ... through [`rusty_storage::RelationFile`].

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use rusty_storage::{PAGE_SIZE, Page, RelationFile, StorageError};

use crate::error::MvccError;

/// Pages in one SLRU segment.
pub(crate) const PAGES_PER_SEGMENT: u32 = 32;

fn segment_name(segment: u32) -> String {
    format!("{segment:04X}")
}

#[derive(Debug)]
pub(crate) struct Slru {
    dir: Option<PathBuf>,
    segments: BTreeMap<u32, RelationFile>,
    pages: BTreeMap<u32, Box<[u8]>>,
    dirty: BTreeSet<u32>,
    oldest_page: u32,
    writes: u64,
}

impl Slru {
    pub(crate) fn in_memory() -> Self {
        Self {
            dir: None,
            segments: BTreeMap::new(),
            pages: BTreeMap::new(),
            dirty: BTreeSet::new(),
            oldest_page: 0,
            writes: 0,
        }
    }

    pub(crate) fn open(dir: impl AsRef<Path>) -> Result<Self, MvccError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let mut slru = Self {
            dir: Some(dir.clone()),
            ..Self::in_memory()
        };

        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_file() && name.len() == 4 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                paths.push(path);
            }
        }
        paths.sort();

        for path in paths {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let segment = u32::from_str_radix(&name, 16)
                .map_err(|_| MvccError::Corrupt(format!("bad SLRU segment name {name}")))?;
            let file = RelationFile::open(&path)?;
            let blocks = file.nblocks()?;
            if blocks > u64::from(PAGES_PER_SEGMENT) {
                return Err(MvccError::Corrupt(format!(
                    "SLRU segment {segment} has {blocks} pages, at most {PAGES_PER_SEGMENT} allowed"
                )));
            }
            slru.segments.insert(segment, file);
        }

        let segments: Vec<u32> = slru.segments.keys().copied().collect();
        for segment in segments {
            let blocks = slru
                .segments
                .get(&segment)
                .ok_or_else(|| MvccError::Corrupt(format!("missing SLRU segment {segment}")))?
                .nblocks()?;
            for block in 0..u32::try_from(blocks).unwrap_or(u32::MAX) {
                let mut page = Page::new();
                slru.segments
                    .get_mut(&segment)
                    .ok_or_else(|| MvccError::Corrupt(format!("missing SLRU segment {segment}")))?
                    .read_block(block, &mut page)?;
                let absolute = segment * PAGES_PER_SEGMENT + block;
                slru.pages
                    .insert(absolute, page.as_bytes().to_vec().into_boxed_slice());
            }
        }

        Ok(slru)
    }

    pub(crate) fn page(&self, page: u32) -> Option<&[u8]> {
        self.pages.get(&page).map(|bytes| bytes.as_ref())
    }

    pub(crate) fn page_mut(&mut self, page: u32) -> Result<&mut [u8], MvccError> {
        if page < self.oldest_page {
            return Err(MvccError::Corrupt(format!(
                "SLRU page {page} is below the truncation floor {}",
                self.oldest_page
            )));
        }
        let bytes = self
            .pages
            .entry(page)
            .or_insert_with(|| vec![0u8; PAGE_SIZE].into_boxed_slice());
        self.dirty.insert(page);
        Ok(bytes.as_mut())
    }

    pub(crate) fn pages(&self) -> &BTreeMap<u32, Box<[u8]>> {
        &self.pages
    }

    pub(crate) fn oldest_page(&self) -> u32 {
        self.oldest_page
    }

    pub(crate) fn writes(&self) -> u64 {
        self.writes
    }

    pub(crate) fn checkpoint(&mut self) -> Result<(), MvccError> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        if self.dir.is_none() {
            self.dirty.clear();
            return Ok(());
        }

        let dirty: Vec<u32> = self.dirty.iter().copied().collect();
        let mut touched = BTreeSet::new();
        for page in dirty {
            let segment = page / PAGES_PER_SEGMENT;
            let block = page % PAGES_PER_SEGMENT;
            let bytes = self
                .pages
                .get(&page)
                .ok_or_else(|| MvccError::Corrupt(format!("dirty SLRU page {page} is not cached")))?
                .clone();
            self.ensure_segment(segment)?;
            let file = self
                .segments
                .get_mut(&segment)
                .ok_or_else(|| MvccError::Corrupt(format!("SLRU segment {segment} is missing")))?;
            file.extend_to(u64::from(block) + 1)?;
            let mut storage_page = Page::new();
            storage_page.as_bytes_mut().copy_from_slice(&bytes);
            file.write_block(block, &storage_page)?;
            touched.insert(segment);
            self.writes += 1;
        }
        for segment in touched {
            let file = self
                .segments
                .get_mut(&segment)
                .ok_or_else(|| MvccError::Corrupt(format!("SLRU segment {segment} is missing")))?;
            file.fsync()?;
        }
        self.dirty.clear();
        Ok(())
    }

    pub(crate) fn truncate(&mut self, keep_page: u32) -> Result<u64, MvccError> {
        if keep_page <= self.oldest_page {
            return Ok(0);
        }
        let dropped: Vec<u32> = self
            .pages
            .range(..keep_page)
            .map(|(&page, _)| page)
            .collect();
        for page in &dropped {
            self.pages.remove(page);
            self.dirty.remove(page);
        }
        let old_segments: Vec<u32> = self
            .segments
            .keys()
            .copied()
            .filter(|&segment| segment * PAGES_PER_SEGMENT + PAGES_PER_SEGMENT - 1 < keep_page)
            .collect();
        for segment in old_segments {
            self.segments.remove(&segment);
            if let Some(dir) = &self.dir {
                let path = dir.join(segment_name(segment));
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(MvccError::Io(err)),
                }
            }
        }
        self.oldest_page = keep_page;
        Ok(u64::try_from(dropped.len()).unwrap_or(u64::MAX))
    }

    fn ensure_segment(&mut self, segment: u32) -> Result<(), MvccError> {
        if self.segments.contains_key(&segment) {
            return Ok(());
        }
        let dir = self
            .dir
            .clone()
            .ok_or_else(|| MvccError::Unsupported("SLRU is not file-backed".into()))?;
        let path = dir.join(segment_name(segment));
        let file = match RelationFile::open(&path) {
            Ok(file) => file,
            Err(StorageError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                RelationFile::create(&path)?
            }
            Err(err) => return Err(err.into()),
        };
        self.segments.insert(segment, file);
        Ok(())
    }
}
