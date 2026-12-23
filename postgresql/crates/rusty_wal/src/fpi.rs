//! Full-page writes.
//!
//! After a checkpoint, the first change to a page is logged as a complete page
//! image; later changes to the same page are ordinary delta records.  The image
//! is hole-compressed (runs of zeros are encoded as holes) and redo restores it
//! only when the target page's LSN is older than the record's LSN, which makes
//! replay idempotent and repairs torn pages.

use std::collections::{BTreeMap, BTreeSet};

use rusty_storage::{PAGE_SIZE, Page};

use crate::error::WalError;
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::redo::ResourceManager;

/// Resource-manager id used by [`FpiResourceManager`].
pub const FPI_RMID: u8 = 4;

/// Info tag for a full-page-image record.
pub const FPI_IMAGE: u8 = 1;

/// Minimum zero run encoded as a hole.
pub const MIN_HOLE_LEN: usize = 16;

const FPI_MAGIC: u32 = 0x4650_4931;
const FPI_VERSION: u16 = 1;

/// Tracks which pages have been touched since the last checkpoint.
#[derive(Clone, Debug)]
pub struct FullPageWrites {
    enabled: bool,
    checkpoint_lsn: Lsn,
    touched: BTreeSet<u32>,
}

impl FullPageWrites {
    /// Creates a tracker, enabled or disabled.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            checkpoint_lsn: Lsn::ZERO,
            touched: BTreeSet::new(),
        }
    }

    /// Whether full-page writes are enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables full-page writes.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// The checkpoint LSN this tracker is relative to.
    pub fn checkpoint_lsn(&self) -> Lsn {
        self.checkpoint_lsn
    }

    /// Starts a new checkpoint, forgetting every touched page.
    pub fn start_checkpoint(&mut self, lsn: Lsn) {
        self.checkpoint_lsn = lsn;
        self.touched.clear();
    }

    /// Whether `block` has already been touched since the checkpoint.
    pub fn is_touched(&self, block: u32) -> bool {
        self.touched.contains(&block)
    }

    /// Pages touched since the checkpoint.
    pub fn touched_pages(&self) -> &BTreeSet<u32> {
        &self.touched
    }

    /// Marks `block` as touched and returns whether this was its first touch.
    pub fn note_touched(&mut self, block: u32) -> bool {
        self.touched.insert(block)
    }

    /// Returns a full image when `block` is dirtied for the first time after a
    /// checkpoint, or `None` for later changes (and when disabled).
    pub fn image_for(&mut self, block: u32, page: &Page) -> Option<FullPageImage> {
        if !self.enabled {
            return None;
        }
        if !self.touched.insert(block) {
            return None;
        }
        Some(FullPageImage::capture(block, page))
    }

    /// Builds the WAL payload for a page change: a full image on first touch,
    /// otherwise only the caller's delta.
    pub fn page_change(&mut self, block: u32, page: &Page, delta: &[u8]) -> PageChange {
        PageChange {
            block,
            image: self.image_for(block, page),
            delta: delta.to_vec(),
        }
    }
}

/// The WAL payload for one page change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageChange {
    /// Block that changed.
    pub block: u32,
    /// Full page image, present only on the first touch after a checkpoint.
    pub image: Option<FullPageImage>,
    /// The ordinary delta payload.
    pub delta: Vec<u8>,
}

impl Default for FullPageWrites {
    fn default() -> Self {
        Self::new(true)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FpiChunk {
    Data(Vec<u8>),
    Hole(u16),
}

/// A hole-compressed full page image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullPageImage {
    block: u32,
    page_len: u16,
    chunks: Vec<FpiChunk>,
}

impl FullPageImage {
    /// Captures `page`, encoding zero runs of at least [`MIN_HOLE_LEN`] as holes.
    pub fn capture(block: u32, page: &Page) -> Self {
        let bytes = page.as_bytes();
        let mut chunks = Vec::new();
        let mut position = 0;
        let mut data_start = 0;
        while position < bytes.len() {
            if bytes[position] != 0 {
                position += 1;
                continue;
            }
            let mut end = position;
            while end < bytes.len() && bytes[end] == 0 {
                end += 1;
            }
            if end - position >= MIN_HOLE_LEN {
                if data_start < position {
                    chunks.push(FpiChunk::Data(bytes[data_start..position].to_vec()));
                }
                chunks.push(FpiChunk::Hole((end - position) as u16));
                data_start = end;
            }
            position = end;
        }
        if data_start < bytes.len() {
            chunks.push(FpiChunk::Data(bytes[data_start..].to_vec()));
        }
        Self {
            block,
            page_len: PAGE_SIZE as u16,
            chunks,
        }
    }

    /// The block this image belongs to.
    pub fn block(&self) -> u32 {
        self.block
    }

    /// Number of encoded chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Encoded size in bytes.
    pub fn encoded_len(&self) -> usize {
        4 + 2
            + 4
            + 2
            + 2
            + self
                .chunks
                .iter()
                .map(|chunk| match chunk {
                    FpiChunk::Data(data) => 3 + data.len(),
                    FpiChunk::Hole(_) => 3,
                })
                .sum::<usize>()
    }

    /// Encodes the image.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        out.extend_from_slice(&FPI_MAGIC.to_le_bytes());
        out.extend_from_slice(&FPI_VERSION.to_le_bytes());
        out.extend_from_slice(&self.block.to_le_bytes());
        out.extend_from_slice(&self.page_len.to_le_bytes());
        out.extend_from_slice(&(self.chunks.len() as u16).to_le_bytes());
        for chunk in &self.chunks {
            match chunk {
                FpiChunk::Data(data) => {
                    out.push(0);
                    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
                    out.extend_from_slice(data);
                }
                FpiChunk::Hole(len) => {
                    out.push(1);
                    out.extend_from_slice(&len.to_le_bytes());
                }
            }
        }
        out
    }

    /// Decodes an image, validating every length.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        let mut cursor = Cursor::new(payload);
        let magic = cursor.u32()?;
        if magic != FPI_MAGIC {
            return Err(WalError::corrupt(format!(
                "full-page image magic {magic:#010X} is not {FPI_MAGIC:#010X}"
            )));
        }
        let version = cursor.u16()?;
        if version != FPI_VERSION {
            return Err(WalError::corrupt(format!(
                "full-page image version {version} is not {FPI_VERSION}"
            )));
        }
        let block = cursor.u32()?;
        let page_len = cursor.u16()?;
        if page_len as usize != PAGE_SIZE {
            return Err(WalError::corrupt(format!(
                "full-page image is {page_len} bytes, expected {PAGE_SIZE}"
            )));
        }
        let chunk_count = cursor.u16()? as usize;
        let mut chunks = Vec::with_capacity(chunk_count);
        let mut total = 0usize;
        for _ in 0..chunk_count {
            let tag = cursor.u8()?;
            let len = cursor.u16()? as usize;
            if len == 0 {
                return Err(WalError::corrupt("zero-length full-page image chunk"));
            }
            total += len;
            if total > PAGE_SIZE {
                return Err(WalError::corrupt(
                    "full-page image chunks exceed the page size",
                ));
            }
            match tag {
                0 => chunks.push(FpiChunk::Data(cursor.bytes(len)?.to_vec())),
                1 => chunks.push(FpiChunk::Hole(len as u16)),
                other => {
                    return Err(WalError::corrupt(format!(
                        "unknown full-page image chunk tag {other}"
                    )));
                }
            }
        }
        if total != PAGE_SIZE {
            return Err(WalError::corrupt(format!(
                "full-page image chunks cover {total} of {PAGE_SIZE} bytes"
            )));
        }
        if !cursor.is_empty() {
            return Err(WalError::corrupt("trailing bytes in full-page image"));
        }
        Ok(Self {
            block,
            page_len,
            chunks,
        })
    }

    /// Restores the image into `page`.
    ///
    /// Hole regions are explicitly zeroed so a torn page is repaired exactly,
    /// including its header.
    pub fn apply(&self, page: &mut Page) -> Result<(), WalError> {
        if self.page_len as usize != PAGE_SIZE {
            return Err(WalError::corrupt("full-page image has the wrong page size"));
        }
        let target = page.as_bytes_mut();
        let mut position = 0usize;
        for chunk in &self.chunks {
            match chunk {
                FpiChunk::Data(data) => {
                    let end = position + data.len();
                    if end > PAGE_SIZE {
                        return Err(WalError::corrupt("full-page image overruns the page"));
                    }
                    target[position..end].copy_from_slice(data);
                    position = end;
                }
                FpiChunk::Hole(len) => {
                    let end = position + *len as usize;
                    if end > PAGE_SIZE {
                        return Err(WalError::corrupt("full-page image overruns the page"));
                    }
                    target[position..end].fill(0);
                    position = end;
                }
            }
        }
        if position != PAGE_SIZE {
            return Err(WalError::corrupt("full-page image did not cover the page"));
        }
        Ok(())
    }
}

/// Redo for full-page-image records.
pub struct FpiResourceManager {
    pages: BTreeMap<u32, Page>,
    applied: u64,
    skipped: u64,
}

impl FpiResourceManager {
    /// Creates an empty manager.
    pub fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            applied: 0,
            skipped: 0,
        }
    }

    /// The current page for `block`.
    pub fn page(&self, block: u32) -> Option<&Page> {
        self.pages.get(&block)
    }

    /// Installs a page, returning the previous one.
    pub fn insert_page(&mut self, block: u32, page: Page) -> Option<Page> {
        self.pages.insert(block, page)
    }

    /// Number of images applied.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// Number of images skipped because the page was already newer.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Applies one image if `page_lsn < record_lsn`.
    ///
    /// Returns whether the image was applied.
    pub fn apply_image(
        &mut self,
        image: &FullPageImage,
        record_lsn: Lsn,
    ) -> Result<bool, WalError> {
        let page = self.pages.entry(image.block).or_default();
        if Lsn::new(page.lsn()) >= record_lsn {
            self.skipped += 1;
            return Ok(false);
        }
        image.apply(page)?;
        page.set_lsn(record_lsn.as_u64());
        page.update_checksum();
        self.applied += 1;
        Ok(true)
    }
}

impl Default for FpiResourceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceManager for FpiResourceManager {
    fn rmid(&self) -> u8 {
        FPI_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        if record.rmid != FPI_RMID {
            return Err(WalError::corrupt(format!(
                "record rmid {} is not a full-page-write record",
                record.rmid
            )));
        }
        if record.info != FPI_IMAGE {
            return Err(WalError::corrupt(format!(
                "unexpected full-page-write info tag {}",
                record.info
            )));
        }
        let image = FullPageImage::decode(&record.payload)?;
        self.apply_image(&image, record.lsn)?;
        Ok(())
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    fn bytes(&mut self, len: usize) -> Result<&'a [u8], WalError> {
        if self.bytes.len() - self.position < len {
            return Err(WalError::corrupt("truncated full-page image"));
        }
        let start = self.position;
        self.position += len;
        Ok(&self.bytes[start..self.position])
    }

    fn u8(&mut self) -> Result<u8, WalError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, WalError> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, WalError> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
}

#[cfg(test)]
mod tests {
    use rusty_storage::page::PAGE_CHECKSUM_OFFSET;
    use rusty_storage::{PAGE_HEADER_SIZE, PAGE_SIZE, Page};

    use super::{FPI_RMID, FpiResourceManager, FullPageImage, FullPageWrites};
    use crate::compression::{Lz4Codec, RleCodec, WalCodec};
    use crate::lsn::Lsn;
    use crate::record::WalRecord;
    use crate::redo::ResourceManager;

    fn sample_page() -> Page {
        let mut page = Page::new();
        page.init();
        page.insert_item(b"hello full page").unwrap();
        page.set_lsn(10);
        page.update_checksum();
        page
    }

    #[test]
    fn first_touch_logs_an_image_and_later_touches_do_not() {
        let mut tracker = FullPageWrites::new(true);
        tracker.start_checkpoint(Lsn::new(100));
        let page = sample_page();
        assert!(tracker.image_for(1, &page).is_some());
        assert!(tracker.image_for(1, &page).is_none());
        assert!(tracker.image_for(2, &page).is_some());
        assert!(tracker.is_touched(1));
        assert_eq!(tracker.touched_pages().len(), 2);
        tracker.start_checkpoint(Lsn::new(200));
        assert!(tracker.image_for(1, &page).is_some());
        let change = tracker.page_change(4, &page, b"delta-1");
        assert_eq!(change.block, 4);
        assert!(change.image.is_some());
        assert_eq!(change.delta, b"delta-1".to_vec());
        let change = tracker.page_change(4, &page, b"delta-2");
        assert!(change.image.is_none());
        assert_eq!(change.delta, b"delta-2".to_vec());
        tracker.set_enabled(false);
        assert!(tracker.image_for(3, &page).is_none());
    }

    #[test]
    fn hole_detection_shrinks_and_roundtrips() {
        let page = sample_page();
        let image = FullPageImage::capture(7, &page);
        assert!(image.encoded_len() < PAGE_SIZE, "holes should compress");
        assert!(image.chunk_count() > 1);
        let encoded = image.encode();
        let decoded = FullPageImage::decode(&encoded).unwrap();
        assert_eq!(decoded, image);
        assert_eq!(decoded.block(), 7);
        let mut restored = Page::new();
        decoded.apply(&mut restored).unwrap();
        assert_eq!(restored.as_bytes(), page.as_bytes());
    }

    #[test]
    fn fpi_redo_is_idempotent_and_respects_page_lsn() {
        let original = sample_page();
        let image = FullPageImage::capture(5, &original);
        let record = WalRecord::new(Lsn::ZERO, 1, FPI_RMID, super::FPI_IMAGE, image.encode())
            .with_lsn(Lsn::new(100));
        let mut manager = FpiResourceManager::new();
        manager.redo(&record).unwrap();
        assert_eq!(manager.applied(), 1);
        assert_eq!(Lsn::new(manager.page(5).unwrap().lsn()), Lsn::new(100));
        let after_first = manager.page(5).unwrap().as_bytes().to_vec();
        manager.redo(&record).unwrap();
        assert_eq!(manager.applied(), 1);
        assert_eq!(manager.skipped(), 1);
        assert_eq!(
            manager.page(5).unwrap().as_bytes().as_slice(),
            after_first.as_slice()
        );
    }

    #[test]
    fn torn_page_is_recovered_from_the_fpi() {
        let original = sample_page();
        let image = FullPageImage::capture(3, &original);
        let record = WalRecord::new(Lsn::ZERO, 1, FPI_RMID, super::FPI_IMAGE, image.encode())
            .with_lsn(Lsn::new(200));

        let mut torn = Page::new();
        torn.as_bytes_mut()[..PAGE_SIZE].fill(0xA5);
        torn.set_lsn(5);
        let mut manager = FpiResourceManager::new();
        manager.insert_page(3, torn);
        manager.redo(&record).unwrap();

        let healed = manager.page(3).unwrap();
        assert_eq!(healed.lsn(), 200);
        assert!(healed.verify_checksum());
        assert_eq!(
            &healed.as_bytes()[PAGE_CHECKSUM_OFFSET + 2..],
            &original.as_bytes()[PAGE_CHECKSUM_OFFSET + 2..]
        );
        assert_eq!(healed.lower(), original.lower());
        assert_eq!(healed.upper(), original.upper());
    }

    #[test]
    fn fpi_payload_compression_ratio_is_measured() {
        let mut page = Page::new();
        page.init();
        page.as_bytes_mut()[PAGE_HEADER_SIZE..].fill(0xAA);
        page.set_lsn(1);
        page.update_checksum();
        let image = FullPageImage::capture(1, &page);
        let raw = image.encode();
        let compressed = RleCodec.compress(&raw).unwrap();
        let ratio = compressed.len() as f64 / raw.len() as f64;
        println!(
            "FPI+RLE: raw={} compressed={} ratio={ratio:.3}",
            raw.len(),
            compressed.len()
        );
        assert!(compressed.len() < raw.len());
        assert!(ratio < 0.5, "ratio {ratio}");
        assert_eq!(RleCodec.decompress(&compressed, raw.len()).unwrap(), raw);
    }

    #[test]
    fn lz4_ratios_for_real_heap_page_and_fpi_payload() {
        let page = sample_page();
        let raw_page = page.as_bytes();
        let page_lz4 = Lz4Codec.compress(raw_page).unwrap();
        let page_ratio = page_lz4.len() as f64 / raw_page.len() as f64;

        let fpi_payload = FullPageImage::capture(1, &page).encode();
        let fpi_lz4 = Lz4Codec.compress(&fpi_payload).unwrap();
        let fpi_ratio = fpi_lz4.len() as f64 / fpi_payload.len() as f64;

        println!(
            "LZ4 heap page: raw={} compressed={} ratio={page_ratio:.4}; FPI payload: raw={} compressed={} ratio={fpi_ratio:.4}",
            raw_page.len(),
            page_lz4.len(),
            fpi_payload.len(),
            fpi_lz4.len()
        );
        assert!(page_lz4.len() < raw_page.len());
        assert_eq!(
            Lz4Codec.decompress(&page_lz4, raw_page.len()).unwrap(),
            raw_page
        );
        assert_eq!(
            Lz4Codec.decompress(&fpi_lz4, fpi_payload.len()).unwrap(),
            fpi_payload
        );
    }
}
