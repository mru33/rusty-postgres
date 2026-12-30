//! Fixed-size slotted pages.
//!
//! A [`Page`] is a block of [`PAGE_SIZE`] bytes laid out like a PostgreSQL heap
//! page. The first [`PAGE_HEADER_SIZE`] bytes hold the header fields; item
//! identifiers ("line pointers", [`ItemId`]) grow upward from the header and
//! item payloads grow downward from `pd_special`. The free gap is therefore
//! between `pd_lower` and `pd_upper`.
//!
//! All multi-byte header fields are stored little-endian so the golden bytes of
//! a page are deterministic across hosts.

use crate::checksum::{page_checksum16, verify_page_checksum};
use crate::error::StorageError;
use std::fmt;
use std::sync::Arc;

/// Size of a storage page in bytes (PostgreSQL's `BLCKSZ`).
pub const PAGE_SIZE: usize = 8192;

/// Size of the page header in bytes (`SizeOfPageHeaderData`).
pub const PAGE_HEADER_SIZE: usize = 24;

/// Alignment applied to item payloads (`MAXIMUM_ALIGNOF`).
pub const MAXALIGN: usize = 8;

/// Size of one [`ItemId`] line pointer in bytes.
pub const ITEM_ID_SIZE: usize = 4;

/// PostgreSQL page layout version stored in `pd_pagesize_version`.
pub const PAGE_LAYOUT_VERSION: u16 = 4;

/// Value stored in `pd_pagesize_version`: the page size with the layout
/// version in the low byte (`0x2004` for 8 KiB pages).
pub const PAGE_SIZE_VERSION: u16 = PAGE_SIZE as u16 | PAGE_LAYOUT_VERSION;

/// Byte offset of the 16-bit checksum field inside the header.
pub const PAGE_CHECKSUM_OFFSET: usize = 8;

/// Largest payload that can be stored on an otherwise empty page.
pub const MAX_ITEM_SIZE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE - ITEM_ID_SIZE) & !(MAXALIGN - 1);

/// A line pointer is unused: it has no payload and may be reclaimed.
pub const LP_UNUSED: u8 = 0;
/// A line pointer references a normal item payload.
pub const LP_NORMAL: u8 = 1;
/// A line pointer redirects to another line pointer.
pub const LP_REDIRECT: u8 = 2;
/// A line pointer references a payload that is dead but not yet reclaimed.
pub const LP_DEAD: u8 = 3;

const LSN_OFFSET: usize = 0;
const FLAGS_OFFSET: usize = 10;
const LOWER_OFFSET: usize = 12;
const UPPER_OFFSET: usize = 14;
const SPECIAL_OFFSET: usize = 16;
const PAGESIZE_VERSION_OFFSET: usize = 18;
const PRUNE_XID_OFFSET: usize = 20;

/// A decoded item identifier (line pointer).
///
/// The four bytes are packed exactly like PostgreSQL's `ItemIdData`:
/// bits `0..15` hold the payload offset, bits `15..17` the flags and bits
/// `17..32` the payload length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ItemId(u32);

impl ItemId {
    /// Size of an encoded item identifier in bytes.
    pub const SIZE: usize = ITEM_ID_SIZE;
    /// Largest value representable in the 15-bit offset field.
    pub const OFFSET_MAX: u16 = 0x7FFF;
    /// Largest value representable in the 15-bit length field.
    pub const LENGTH_MAX: u16 = 0x7FFF;
    /// Largest value representable in the 2-bit flags field.
    pub const FLAGS_MAX: u8 = 0b11;

    /// Packs an offset, length and flags into an item identifier.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] when a field does not fit in its bit
    /// width (offset or length above 32767, flags above 3).
    pub fn encode(offset: u16, length: u16, flags: u8) -> Result<Self, StorageError> {
        if offset > Self::OFFSET_MAX {
            return Err(StorageError::Corrupt(format!(
                "item offset {offset} exceeds 15 bits"
            )));
        }
        if length > Self::LENGTH_MAX {
            return Err(StorageError::Corrupt(format!(
                "item length {length} exceeds 15 bits"
            )));
        }
        if flags > Self::FLAGS_MAX {
            return Err(StorageError::Corrupt(format!(
                "item flags {flags} exceed 2 bits"
            )));
        }
        Ok(Self(
            u32::from(offset) | (u32::from(flags) << 15) | (u32::from(length) << 17),
        ))
    }

    /// The canonical unused line pointer (`LP_UNUSED`, zero offset and length).
    #[must_use]
    pub fn unused() -> Self {
        Self(0)
    }

    /// Decodes a raw 32-bit line pointer without validating its fields.
    #[must_use]
    pub fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw 32-bit representation.
    #[must_use]
    pub fn raw(self) -> u32 {
        self.0
    }

    /// Returns the payload offset in bytes.
    #[must_use]
    pub fn offset(self) -> u16 {
        (self.0 & 0x7FFF) as u16
    }

    /// Returns the 2-bit flags.
    #[must_use]
    pub fn flags(self) -> u8 {
        ((self.0 >> 15) & 0b11) as u8
    }

    /// Returns the payload length in bytes.
    #[must_use]
    pub fn length(self) -> u16 {
        ((self.0 >> 17) & 0x7FFF) as u16
    }

    /// Returns `true` when the line pointer is unused.
    #[must_use]
    pub fn is_unused(self) -> bool {
        self.flags() == LP_UNUSED
    }
}

/// Optional callbacks that compress and decompress page images.
///
/// The default for a [`crate::buffer::BufferPool`] is no codec at all, so
/// pages are stored verbatim. A codec is only a storage hook: the buffer pool
/// still exposes whole [`Page`] values, and a decompression failure is reported
/// as [`StorageError::Corrupt`].
#[derive(Clone, Copy)]
pub struct PageCodec {
    compress_fn: fn(&[u8]) -> Result<Vec<u8>, StorageError>,
    decompress_fn: fn(&[u8]) -> Result<Vec<u8>, StorageError>,
}

impl PageCodec {
    /// Creates a codec from a compression and a decompression callback.
    pub fn new(
        compress_fn: fn(&[u8]) -> Result<Vec<u8>, StorageError>,
        decompress_fn: fn(&[u8]) -> Result<Vec<u8>, StorageError>,
    ) -> Self {
        Self {
            compress_fn,
            decompress_fn,
        }
    }

    /// Compresses a page image.
    ///
    /// # Errors
    ///
    /// Propagates the compression callback's error.
    pub fn compress(&self, page: &[u8]) -> Result<Vec<u8>, StorageError> {
        (self.compress_fn)(page)
    }

    /// Decompresses a page image.
    ///
    /// # Errors
    ///
    /// Propagates the decompression callback's error.
    pub fn decompress(&self, bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        (self.decompress_fn)(bytes)
    }
}

impl fmt::Debug for PageCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PageCodec")
    }
}

/// A fixed-size 8 KiB page of storage.
#[derive(Clone)]
pub struct Page {
    data: Arc<[u8; PAGE_SIZE]>,
}

impl Page {
    /// Creates a zeroed page with no header.
    ///
    /// Call [`init`](Self::init) before using the page for items.
    #[must_use]
    pub fn new() -> Self {
        Self {
            data: Arc::new([0u8; PAGE_SIZE]),
        }
    }

    /// Copies exactly [`PAGE_SIZE`] bytes into a new page.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidPage`] when `bytes` is not exactly
    /// [`PAGE_SIZE`] bytes long.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, StorageError> {
        if bytes.len() != PAGE_SIZE {
            return Err(StorageError::InvalidPage);
        }
        let mut data = [0u8; PAGE_SIZE];
        data.copy_from_slice(bytes);
        Ok(Self { data: Arc::new(data) })
    }

    /// Returns the whole page as a byte array.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; PAGE_SIZE] {
        &self.data
    }

    /// Returns the whole page as a mutable byte array.
    pub fn as_bytes_mut(&mut self) -> &mut [u8; PAGE_SIZE] {
        Arc::make_mut(&mut self.data)
    }

    #[inline]
    fn data_mut(&mut self) -> &mut [u8; PAGE_SIZE] {
        Arc::make_mut(&mut self.data)
    }

    /// Resets the page to an empty, initialised state.
    ///
    /// `pd_lower` is set just past the header, `pd_upper` and `pd_special` to
    /// the end of the page, and `pd_pagesize_version` to [`PAGE_SIZE_VERSION`].
    pub fn init(&mut self) {
        self.data_mut().fill(0);
        self.set_lower(PAGE_HEADER_SIZE as u16);
        self.set_upper(PAGE_SIZE as u16);
        self.set_special(PAGE_SIZE as u16);
        self.set_pagesize_version(PAGE_SIZE_VERSION);
    }

    fn get_u16(&self, offset: usize) -> u16 {
        u16::from_le_bytes([self.data[offset], self.data[offset + 1]])
    }

    fn set_u16(&mut self, offset: usize, value: u16) {
        self.data_mut()[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn get_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes([
            self.data[offset],
            self.data[offset + 1],
            self.data[offset + 2],
            self.data[offset + 3],
        ])
    }

    fn set_u32(&mut self, offset: usize, value: u32) {
        self.data_mut()[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn get_u64(&self, offset: usize) -> u64 {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&self.data[offset..offset + 8]);
        u64::from_le_bytes(bytes)
    }

    fn set_u64(&mut self, offset: usize, value: u64) {
        self.data_mut()[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// Returns the log sequence number (`pd_lsn`).
    #[must_use]
    pub fn lsn(&self) -> u64 {
        self.get_u64(LSN_OFFSET)
    }

    /// Sets the log sequence number (`pd_lsn`).
    pub fn set_lsn(&mut self, lsn: u64) {
        self.set_u64(LSN_OFFSET, lsn);
    }

    /// Returns the stored checksum (`pd_checksum`).
    #[must_use]
    pub fn checksum(&self) -> u16 {
        self.get_u16(PAGE_CHECKSUM_OFFSET)
    }

    /// Sets the stored checksum (`pd_checksum`).
    pub fn set_checksum(&mut self, checksum: u16) {
        self.set_u16(PAGE_CHECKSUM_OFFSET, checksum);
    }

    /// Recomputes and stores the page checksum.
    pub fn update_checksum(&mut self) {
        let checksum = page_checksum16(self.data.as_slice());
        self.set_checksum(checksum);
    }

    /// Returns `true` when the stored checksum matches the page contents.
    #[must_use]
    pub fn verify_checksum(&self) -> bool {
        verify_page_checksum(self.data.as_slice())
    }

    /// Returns the page flags (`pd_flags`).
    #[must_use]
    pub fn flags(&self) -> u16 {
        self.get_u16(FLAGS_OFFSET)
    }

    /// Sets the page flags (`pd_flags`).
    pub fn set_flags(&mut self, flags: u16) {
        self.set_u16(FLAGS_OFFSET, flags);
    }

    /// Returns the offset of the first free byte after the line pointers
    /// (`pd_lower`).
    #[must_use]
    pub fn lower(&self) -> u16 {
        self.get_u16(LOWER_OFFSET)
    }

    /// Sets `pd_lower`.
    pub fn set_lower(&mut self, lower: u16) {
        self.set_u16(LOWER_OFFSET, lower);
    }

    /// Returns the offset of the first item payload byte (`pd_upper`).
    #[must_use]
    pub fn upper(&self) -> u16 {
        self.get_u16(UPPER_OFFSET)
    }

    /// Sets `pd_upper`.
    pub fn set_upper(&mut self, upper: u16) {
        self.set_u16(UPPER_OFFSET, upper);
    }

    /// Returns the start of the special area (`pd_special`).
    #[must_use]
    pub fn special(&self) -> u16 {
        self.get_u16(SPECIAL_OFFSET)
    }

    /// Sets `pd_special`.
    pub fn set_special(&mut self, special: u16) {
        self.set_u16(SPECIAL_OFFSET, special);
    }

    /// Returns the encoded page size and layout version
    /// (`pd_pagesize_version`).
    #[must_use]
    pub fn pagesize_version(&self) -> u16 {
        self.get_u16(PAGESIZE_VERSION_OFFSET)
    }

    /// Sets `pd_pagesize_version`.
    pub fn set_pagesize_version(&mut self, value: u16) {
        self.set_u16(PAGESIZE_VERSION_OFFSET, value);
    }

    /// Returns the pruning transaction id (`pd_prune_xid`).
    #[must_use]
    pub fn prune_xid(&self) -> u32 {
        self.get_u32(PRUNE_XID_OFFSET)
    }

    /// Sets `pd_prune_xid`.
    pub fn set_prune_xid(&mut self, xid: u32) {
        self.set_u32(PRUNE_XID_OFFSET, xid);
    }

    /// Checks the structural invariants of the header.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::InvalidPage`] when an offset is out of bounds or
    /// the region ordering is impossible, and [`StorageError::Corrupt`] when
    /// the line-pointer area is not a whole number of [`ItemId`] entries.
    pub fn validate(&self) -> Result<(), StorageError> {
        let lower = usize::from(self.lower());
        let upper = usize::from(self.upper());
        let special = usize::from(self.special());
        if !(PAGE_HEADER_SIZE..=PAGE_SIZE).contains(&lower) {
            return Err(StorageError::InvalidPage);
        }
        if !(PAGE_HEADER_SIZE..=PAGE_SIZE).contains(&upper) {
            return Err(StorageError::InvalidPage);
        }
        if special > PAGE_SIZE {
            return Err(StorageError::InvalidPage);
        }
        if lower > upper || upper > special {
            return Err(StorageError::InvalidPage);
        }
        if (lower - PAGE_HEADER_SIZE) % ITEM_ID_SIZE != 0 {
            return Err(StorageError::Corrupt(
                "line-pointer area is not a multiple of ItemId size".into(),
            ));
        }
        Ok(())
    }

    /// Returns the number of line pointers.
    ///
    /// A malformed `pd_lower` yields `0`; use [`validate`](Self::validate) to
    /// distinguish that from a genuinely empty page.
    #[must_use]
    pub fn item_count(&self) -> usize {
        let lower = usize::from(self.lower());
        if !(PAGE_HEADER_SIZE..=PAGE_SIZE).contains(&lower) {
            return 0;
        }
        (lower - PAGE_HEADER_SIZE) / ITEM_ID_SIZE
    }

    /// Returns the line pointer at `index`.
    ///
    /// # Errors
    ///
    /// Returns a [`StorageError`] when the header is invalid or `index` is out
    /// of range.
    pub fn item_id(&self, index: usize) -> Result<ItemId, StorageError> {
        self.validate()?;
        let count = self.item_count();
        if index >= count {
            return Err(StorageError::Corrupt(format!(
                "item index {index} is out of range ({count} items)"
            )));
        }
        let offset = PAGE_HEADER_SIZE + index * ITEM_ID_SIZE;
        let bytes = self
            .data
            .get(offset..offset + ITEM_ID_SIZE)
            .ok_or_else(|| StorageError::Corrupt(format!("item {index} pointer out of page")))?;
        Ok(ItemId::from_raw(u32::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ])))
    }

    fn write_item_id(&mut self, index: usize, id: ItemId) {
        let offset = PAGE_HEADER_SIZE + index * ITEM_ID_SIZE;
        self.data_mut()[offset..offset + ITEM_ID_SIZE].copy_from_slice(&id.raw().to_le_bytes());
    }

    /// Returns the payload referenced by the line pointer at `index`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Corrupt`] when the line pointer is unused (or a
    /// redirect) or when its offset and length fall outside the item area.
    pub fn get_item(&self, index: usize) -> Result<&[u8], StorageError> {
        let id = self.item_id(index)?;
        if !matches!(id.flags(), LP_NORMAL | LP_DEAD) {
            return Err(StorageError::Corrupt(format!(
                "item {index} has flags {} and no payload",
                id.flags()
            )));
        }
        let offset = usize::from(id.offset());
        let length = usize::from(id.length());
        let end = offset
            .checked_add(length)
            .ok_or_else(|| StorageError::Corrupt(format!("item {index} range overflows")))?;
        let upper = usize::from(self.upper());
        let special = usize::from(self.special());
        if offset < upper || end > special {
            return Err(StorageError::Corrupt(format!(
                "item {index} range {offset}..{end} is outside the item area {upper}..{special}"
            )));
        }
        self.data.get(offset..end).ok_or_else(|| {
            StorageError::Corrupt(format!(
                "item {index} range {offset}..{end} is outside the page"
            ))
        })
    }

    /// Inserts a normal item and returns its line-pointer index.
    ///
    /// The payload is aligned to [`MAXALIGN`].
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NoSpace`] when the payload plus its line
    /// pointer does not fit in the free gap.
    pub fn insert_item(&mut self, data: &[u8]) -> Result<usize, StorageError> {
        self.insert_item_with_flags(data, LP_NORMAL)
    }

    fn insert_item_with_flags(&mut self, data: &[u8], flags: u8) -> Result<usize, StorageError> {
        self.validate()?;
        if data.len() > MAX_ITEM_SIZE {
            return Err(StorageError::NoSpace);
        }
        let aligned = maxalign(data.len());
        let needed = ITEM_ID_SIZE + aligned;
        if needed > self.free_space() {
            return Err(StorageError::NoSpace);
        }
        let upper = usize::from(self.upper());
        let lower = usize::from(self.lower());
        let new_upper = upper.checked_sub(aligned).ok_or(StorageError::NoSpace)?;
        if new_upper < lower + ITEM_ID_SIZE {
            return Err(StorageError::NoSpace);
        }
        let index = self.item_count();
        let id = ItemId::encode(new_upper as u16, data.len() as u16, flags)?;
        {
            let page = self.data_mut();
            page[new_upper..new_upper + data.len()].copy_from_slice(data);
            page[new_upper + data.len()..new_upper + aligned].fill(0);
        }
        self.write_item_id(index, id);
        self.set_lower((lower + ITEM_ID_SIZE) as u16);
        self.set_upper(new_upper as u16);
        Ok(index)
    }

    /// Marks the line pointer at `index` as unused, leaving a hole.
    ///
    /// The payload bytes are not reclaimed until [`defragment`](Self::defragment)
    /// runs.
    ///
    /// # Errors
    ///
    /// Returns a [`StorageError`] when the index is out of range or the entry is
    /// already unused.
    pub fn delete_item(&mut self, index: usize) -> Result<(), StorageError> {
        let id = self.item_id(index)?;
        if id.is_unused() {
            return Err(StorageError::Corrupt(format!(
                "item {index} is already unused"
            )));
        }
        self.write_item_id(index, ItemId::unused());
        Ok(())
    }

    /// Compacts live items toward the end of the page, reclaiming holes.
    ///
    /// Unused line pointers and zero-length entries are dropped. Returns the
    /// number of items that were kept.
    ///
    /// # Errors
    ///
    /// Returns a [`StorageError`] when the existing contents are malformed.
    pub fn defragment(&mut self) -> Result<usize, StorageError> {
        self.validate()?;
        let count = self.item_count();
        let mut live: Vec<(u8, Vec<u8>)> = Vec::new();
        for index in 0..count {
            let id = self.item_id(index)?;
            if id.is_unused() || id.length() == 0 {
                continue;
            }
            let offset = usize::from(id.offset());
            let length = usize::from(id.length());
            let end = offset
                .checked_add(length)
                .ok_or_else(|| StorageError::Corrupt(format!("item {index} range overflows")))?;
            let payload = self
                .data
                .get(offset..end)
                .ok_or_else(|| StorageError::Corrupt(format!("item {index} out of page")))?;
            live.push((id.flags(), payload.to_vec()));
        }
        self.set_lower(PAGE_HEADER_SIZE as u16);
        self.set_upper(self.special());
        for (flags, payload) in &live {
            self.insert_item_with_flags(payload, *flags)?;
        }
        Ok(live.len())
    }

    /// Returns the free bytes between the line-pointer area and item payloads.
    #[must_use]
    pub fn free_space(&self) -> usize {
        usize::from(self.upper()).saturating_sub(usize::from(self.lower()))
    }

    /// Returns the largest payload [`insert_item`](Self::insert_item) accepts on
    /// an empty page.
    #[must_use]
    pub fn max_item_size(&self) -> usize {
        MAX_ITEM_SIZE
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("lsn", &self.lsn())
            .field("checksum", &self.checksum())
            .field("flags", &self.flags())
            .field("lower", &self.lower())
            .field("upper", &self.upper())
            .field("special", &self.special())
            .field("pagesize_version", &self.pagesize_version())
            .field("prune_xid", &self.prune_xid())
            .finish()
    }
}

/// Rounds `len` up to a multiple of [`MAXALIGN`].
fn maxalign(len: usize) -> usize {
    (len + MAXALIGN - 1) & !(MAXALIGN - 1)
}

#[cfg(test)]
mod tests {
    use super::{
        ItemId, LP_DEAD, LP_NORMAL, LP_UNUSED, MAX_ITEM_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE,
        PAGE_SIZE_VERSION, Page,
    };
    use crate::error::StorageError;

    fn page() -> Page {
        let mut page = Page::new();
        page.init();
        page
    }

    #[test]
    fn header_golden_bytes_after_init() {
        let page = page();
        let expected = [
            0u8, 0, 0, 0, 0, 0, 0, 0, // pd_lsn
            0, 0, // pd_checksum
            0, 0, // pd_flags
            24, 0, // pd_lower
            0, 32, // pd_upper (8192)
            0, 32, // pd_special (8192)
            4, 32, // pd_pagesize_version (0x2004)
            0, 0, 0, 0, // pd_prune_xid
        ];
        assert_eq!(&page.as_bytes()[..PAGE_HEADER_SIZE], &expected);
        assert_eq!(page.pagesize_version(), PAGE_SIZE_VERSION);
        assert_eq!(page.lower() as usize, PAGE_HEADER_SIZE);
        assert_eq!(page.upper() as usize, PAGE_SIZE);
        assert_eq!(page.special() as usize, PAGE_SIZE);
        // Everything past the header is zeroed.
        assert!(page.as_bytes()[PAGE_HEADER_SIZE..].iter().all(|&b| b == 0));
    }

    #[test]
    fn header_accessors_roundtrip() {
        let mut page = page();
        page.set_lsn(0x0102_0304_0506_0708);
        page.set_checksum(0xBEEF);
        page.set_flags(0x00F0);
        page.set_lower(32);
        page.set_upper(256);
        page.set_special(512);
        page.set_pagesize_version(0x1234);
        page.set_prune_xid(0xDEAD_BEEF);

        assert_eq!(page.lsn(), 0x0102_0304_0506_0708);
        assert_eq!(page.checksum(), 0xBEEF);
        assert_eq!(page.flags(), 0x00F0);
        assert_eq!(page.lower(), 32);
        assert_eq!(page.upper(), 256);
        assert_eq!(page.special(), 512);
        assert_eq!(page.pagesize_version(), 0x1234);
        assert_eq!(page.prune_xid(), 0xDEAD_BEEF);

        // LSN is stored little-endian in the first eight bytes.
        assert_eq!(
            &page.as_bytes()[..8],
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]
        );
    }

    #[test]
    fn item_id_encodes_and_decodes_all_fields() {
        let id = ItemId::encode(0x1234, 0x0ABC, LP_DEAD).unwrap();
        assert_eq!(id.offset(), 0x1234);
        assert_eq!(id.length(), 0x0ABC);
        assert_eq!(id.flags(), LP_DEAD);
        assert_eq!(ItemId::from_raw(id.raw()), id);
        assert_eq!(ItemId::encode(0, 0, LP_UNUSED).unwrap(), ItemId::unused());
        assert!(ItemId::unused().is_unused());
    }

    #[test]
    fn item_id_rejects_out_of_range_fields() {
        assert!(matches!(
            ItemId::encode(0x8000, 0, LP_NORMAL),
            Err(StorageError::Corrupt(_))
        ));
        assert!(matches!(
            ItemId::encode(0, 0x8000, LP_NORMAL),
            Err(StorageError::Corrupt(_))
        ));
        assert!(matches!(
            ItemId::encode(0, 0, 4),
            Err(StorageError::Corrupt(_))
        ));
    }

    #[test]
    fn insert_and_get_item_roundtrip() {
        let mut page = page();
        let index = page.insert_item(b"hello").unwrap();
        assert_eq!(index, 0);
        assert_eq!(page.item_count(), 1);
        assert_eq!(page.get_item(0).unwrap(), b"hello");

        let second = page.insert_item(b"world!").unwrap();
        assert_eq!(second, 1);
        assert_eq!(page.item_count(), 2);
        assert_eq!(page.get_item(1).unwrap(), b"world!");
        assert_eq!(page.get_item(0).unwrap(), b"hello");
    }

    #[test]
    fn inserted_items_are_maxaligned() {
        let mut page = page();
        page.insert_item(b"x").unwrap();
        page.insert_item(b"yy").unwrap();
        for index in 0..2 {
            let id = page.item_id(index).unwrap();
            assert_eq!(usize::from(id.offset()) % super::MAXALIGN, 0);
        }
        // The two 8-byte-aligned payloads sit back to back.
        assert_eq!(
            page.item_id(0).unwrap().offset() - page.item_id(1).unwrap().offset(),
            8
        );
    }

    #[test]
    fn insert_rejects_when_full() {
        let mut page = page();
        page.insert_item(&vec![0u8; MAX_ITEM_SIZE]).unwrap();
        assert_eq!(page.free_space(), 4);
        assert!(matches!(page.insert_item(b"x"), Err(StorageError::NoSpace)));
    }

    #[test]
    fn insert_rejects_oversized_item() {
        let mut page = page();
        assert!(matches!(
            page.insert_item(&vec![0u8; MAX_ITEM_SIZE + 1]),
            Err(StorageError::NoSpace)
        ));
        assert_eq!(page.max_item_size(), MAX_ITEM_SIZE);
        assert_eq!(page.item_count(), 0);
    }

    #[test]
    fn delete_marks_unused_and_leaves_a_hole() {
        let mut page = page();
        page.insert_item(b"aaaa").unwrap();
        page.insert_item(b"bbbb").unwrap();
        let free_before = page.free_space();
        let upper_before = page.upper();

        page.delete_item(0).unwrap();

        assert_eq!(page.item_count(), 2);
        assert_eq!(page.item_id(0).unwrap().flags(), LP_UNUSED);
        assert_eq!(page.free_space(), free_before);
        assert_eq!(page.upper(), upper_before);
        assert!(matches!(page.get_item(0), Err(StorageError::Corrupt(_))));
        assert_eq!(page.get_item(1).unwrap(), b"bbbb");
        assert!(matches!(page.delete_item(0), Err(StorageError::Corrupt(_))));
    }

    #[test]
    fn defragment_reclaims_holes() {
        let mut page = page();
        page.insert_item(b"aaaa").unwrap();
        page.insert_item(b"bbbb").unwrap();
        page.insert_item(b"cccc").unwrap();
        page.delete_item(1).unwrap();
        let free_before = page.free_space();

        let kept = page.defragment().unwrap();

        assert_eq!(kept, 2);
        assert_eq!(page.item_count(), 2);
        assert!(page.free_space() > free_before);
        assert_eq!(page.get_item(0).unwrap(), b"aaaa");
        assert_eq!(page.get_item(1).unwrap(), b"cccc");
        // Compaction packed payloads against the end of the page.
        assert_eq!(page.upper() as usize + 16, PAGE_SIZE);
    }

    #[test]
    fn malformed_lower_is_reported_not_panicking() {
        let mut page = page();
        page.as_bytes_mut()[12..14].copy_from_slice(&25u16.to_le_bytes());
        assert!(matches!(page.validate(), Err(StorageError::Corrupt(_))));
        assert!(matches!(page.get_item(0), Err(StorageError::Corrupt(_))));

        page.as_bytes_mut()[12..14].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(matches!(page.validate(), Err(StorageError::InvalidPage)));
        assert_eq!(page.item_count(), 0);
    }

    #[test]
    fn malformed_item_range_is_reported_not_panicking() {
        let mut page = page();
        page.insert_item(b"hello").unwrap();
        // Reference offset 8191 with length 5: the range runs past the page.
        let bad = ItemId::encode(8191, 5, LP_NORMAL).unwrap();
        page.as_bytes_mut()[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + 4]
            .copy_from_slice(&bad.raw().to_le_bytes());
        assert!(matches!(page.get_item(0), Err(StorageError::Corrupt(_))));

        // Offset below pd_upper is rejected too.
        let bad = ItemId::encode(0, 5, LP_NORMAL).unwrap();
        page.as_bytes_mut()[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + 4]
            .copy_from_slice(&bad.raw().to_le_bytes());
        assert!(matches!(page.get_item(0), Err(StorageError::Corrupt(_))));
    }

    #[test]
    fn out_of_range_item_index_is_an_error() {
        let page = page();
        assert!(matches!(page.get_item(0), Err(StorageError::Corrupt(_))));
        assert!(matches!(page.item_id(7), Err(StorageError::Corrupt(_))));
    }

    #[test]
    fn page_bytes_can_live_in_a_memory_context() {
        let mut context = rusty_mem::MemoryContext::new("pages");
        let page = page();
        let id = context.alloc(PAGE_SIZE).unwrap();
        context.write(id, page.as_bytes()).unwrap();
        assert_eq!(context.read(id), page.as_bytes());
    }

    #[test]
    fn from_bytes_requires_exactly_one_page() {
        let page = page();
        let decoded = Page::from_bytes(page.as_bytes()).unwrap();
        assert_eq!(decoded.lower(), page.lower());
        assert!(matches!(
            Page::from_bytes(&[0u8; 10]),
            Err(StorageError::InvalidPage)
        ));
        assert!(matches!(
            Page::from_bytes(&[0u8; PAGE_SIZE + 1]),
            Err(StorageError::InvalidPage)
        ));
    }

    fn test_compress(bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        let mut encoded = vec![0xAB];
        encoded.extend_from_slice(bytes);
        Ok(encoded)
    }

    fn test_decompress(bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        match bytes.split_first() {
            Some((0xAB, rest)) => Ok(rest.to_vec()),
            _ => Err(StorageError::Corrupt(
                "compressed page is missing its marker".into(),
            )),
        }
    }

    #[test]
    fn page_codec_roundtrips() {
        let codec = super::PageCodec::new(test_compress, test_decompress);
        let page = page();
        let encoded = codec.compress(page.as_bytes()).unwrap();
        let decoded = codec.decompress(&encoded).unwrap();
        assert_eq!(decoded, page.as_bytes());
        assert_eq!(Page::from_bytes(&decoded).unwrap().lower(), page.lower());
    }

    #[test]
    fn page_codec_rejects_corrupt_input() {
        let codec = super::PageCodec::new(test_compress, test_decompress);
        let page = page();
        let mut encoded = codec.compress(page.as_bytes()).unwrap();
        encoded[0] = 0x00;
        assert!(matches!(
            codec.decompress(&encoded),
            Err(StorageError::Corrupt(_))
        ));
        assert!(matches!(
            Page::from_bytes(&codec.decompress(&[0xAB]).unwrap()),
            Err(StorageError::InvalidPage)
        ));
    }
}
