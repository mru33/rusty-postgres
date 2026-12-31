//! On-page layout for B-tree pages.
//!
//! Every index page is a [`rusty_storage::Page`] slotted page whose *special*
//! area holds a small B-tree header ([`PageHeader`]). Entries live in the
//! ordinary item area and are addressed by line pointers, so a page can be
//! rebuilt simply by resetting it and inserting the encoded entries in order.
//!
//! * A **leaf** item is `key_len:u16 | key | tid:u64`.
//! * An **internal** item is `child:u32 | key_len:u16 | key`, where `key` is the
//!   highest key reachable through `child` (the downlink's high key).
//!
//! Multi-byte fields are little-endian, matching the storage crate.

use rusty_storage::page::{ITEM_ID_SIZE, MAXALIGN, PAGE_HEADER_SIZE, PAGE_SIZE, Page};

use crate::{IndexError, Tid};

/// Size of the B-tree header kept in the page's special area.
pub(crate) const INDEX_HEADER_SIZE: usize = 24;

/// Magic number marking a page as a B-tree page (`"RXPG"`).
pub(crate) const PAGE_MAGIC: u32 = 0x5258_5047;

/// Sentinel block number for "no page".
pub(crate) const INVALID_BLOCK: u32 = u32::MAX;

const OFFSET_MAGIC: usize = 0;
const OFFSET_KIND: usize = 4;
const OFFSET_LEVEL: usize = 6;
const OFFSET_RIGHT: usize = 8;
const OFFSET_LEFT: usize = 12;
const OFFSET_NENTRIES: usize = 16;

/// The role of an index page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageKind {
    /// Stores `(key, tid)` entries.
    Leaf,
    /// Stores downlinks to child pages.
    Internal,
    /// A page that was unlinked and may be reused by a later bulk build.
    Free,
}

impl PageKind {
    pub(crate) const fn as_u8(self) -> u8 {
        match self {
            Self::Leaf => 1,
            Self::Internal => 2,
            Self::Free => 3,
        }
    }

    pub(crate) fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Leaf),
            2 => Ok(Self::Internal),
            3 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!("unknown page kind {other}"))),
        }
    }
}

/// The B-tree header stored in a page's special area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageHeader {
    pub kind: PageKind,
    pub level: u16,
    pub right: u32,
    pub left: u32,
    pub nentries: u32,
}

impl PageHeader {
    pub(crate) const fn new(kind: PageKind, level: u16) -> Self {
        Self {
            kind,
            level,
            right: INVALID_BLOCK,
            left: INVALID_BLOCK,
            nentries: 0,
        }
    }
}

/// A decoded leaf entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeafEntry {
    pub key: Vec<u8>,
    pub tid: Tid,
}

/// The upper boundary of a subtree: the largest `(key, tid)` it contains.
///
/// Separators carry the tuple identifier as well as the key so that duplicate
/// keys remain totally ordered across page boundaries. Searches that only know
/// a key compare the key part and descend to the leftmost possible leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Separator {
    pub key: Vec<u8>,
    pub tid: Tid,
}

impl Separator {
    pub(crate) fn empty() -> Self {
        Self {
            key: Vec::new(),
            tid: Tid::new(0),
        }
    }
}

/// A decoded internal-page downlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InternalEntry {
    pub child: u32,
    pub high: Separator,
}

/// Returns the number of bytes available for entries on a page.
pub(crate) fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - INDEX_HEADER_SIZE
}

fn aligned(len: usize) -> usize {
    (len + MAXALIGN - 1) & !(MAXALIGN - 1)
}

/// Returns the bytes one item of `payload_len` bytes consumes, including its
/// line pointer and alignment padding.
pub(crate) fn item_cost(payload_len: usize) -> usize {
    ITEM_ID_SIZE + aligned(payload_len)
}

/// Returns the total bytes used by `items`.
pub(crate) fn used(items: &[Vec<u8>]) -> usize {
    items.iter().map(|item| item_cost(item.len())).sum()
}

/// Returns `true` when `items` fit on one page.
pub(crate) fn fits(items: &[Vec<u8>]) -> bool {
    used(items) <= capacity()
}

/// Encodes a leaf entry.
pub(crate) fn encode_leaf(key: &[u8], tid: Tid) -> Vec<u8> {
    let mut payload = Vec::with_capacity(2 + key.len() + 8);
    payload.extend_from_slice(&(key.len() as u16).to_le_bytes());
    payload.extend_from_slice(key);
    payload.extend_from_slice(&tid.raw().to_le_bytes());
    payload
}

/// Decodes a leaf entry.
pub(crate) fn decode_leaf(payload: &[u8]) -> Result<LeafEntry, IndexError> {
    if payload.len() < 10 {
        return Err(IndexError::Corrupt(
            "leaf item is shorter than 10 bytes".into(),
        ));
    }
    let key_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if key_len + 10 != payload.len() {
        return Err(IndexError::Corrupt(
            "leaf item key length does not match its payload".into(),
        ));
    }
    let key = payload[2..2 + key_len].to_vec();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&payload[2 + key_len..]);
    Ok(LeafEntry {
        key,
        tid: Tid::new(u64::from_le_bytes(raw)),
    })
}

/// A deduplicated leaf item: one key and every tuple identifier for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeafPosting {
    pub key: Vec<u8>,
    pub tids: Vec<Tid>,
    pub payloads: Vec<Option<Vec<u8>>>,
}

impl LeafPosting {
    pub(crate) fn new(key: Vec<u8>, tids: Vec<Tid>) -> Self {
        let payloads = vec![None; tids.len()];
        Self {
            key,
            tids,
            payloads,
        }
    }

    pub(crate) fn payload(&self, position: usize) -> Option<&[u8]> {
        self.payloads.get(position).and_then(Option::as_deref)
    }
}

fn write_varint(mut value: u64, output: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            output.push(byte);
            return;
        }
        output.push(byte | 0x80);
    }
}

fn read_varint(input: &[u8], position: &mut usize) -> Result<u64, IndexError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *input
            .get(*position)
            .ok_or_else(|| IndexError::Corrupt("varint overruns its payload".into()))?;
        *position += 1;
        if shift >= 64 {
            return Err(IndexError::Corrupt("varint is too long".into()));
        }
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

/// Encodes one deduplicated leaf item with delta-varint tuple identifiers.
#[cfg(test)]
pub(crate) fn encode_leaf_posting(key: &[u8], tids: &[Tid]) -> Vec<u8> {
    encode_leaf_posting_with(key, tids, &[])
}

/// Encodes one deduplicated leaf item with optional per-tuple payloads.
///
/// A payload of `None` is encoded as a zero length marker; `Some(bytes)` is
/// encoded as `bytes.len() + 1` followed by the bytes.
pub(crate) fn encode_leaf_posting_with(
    key: &[u8],
    tids: &[Tid],
    payloads: &[Option<Vec<u8>>],
) -> Vec<u8> {
    let mut output = Vec::with_capacity(6 + key.len() + tids.len());
    output.extend_from_slice(&(key.len() as u16).to_le_bytes());
    output.extend_from_slice(key);
    output.extend_from_slice(&(tids.len() as u32).to_le_bytes());
    let mut previous = 0u64;
    for (position, tid) in tids.iter().enumerate() {
        let raw = tid.raw();
        if position == 0 {
            write_varint(raw, &mut output);
        } else {
            write_varint(raw - previous, &mut output);
        }
        previous = raw;
        match payloads.get(position).and_then(Option::as_deref) {
            Some(payload) => {
                write_varint(payload.len() as u64 + 1, &mut output);
                output.extend_from_slice(payload);
            }
            None => write_varint(0, &mut output),
        }
    }
    output
}

/// Decodes one deduplicated leaf item.
pub(crate) fn decode_leaf_posting(payload: &[u8]) -> Result<LeafPosting, IndexError> {
    if payload.len() < 6 {
        return Err(IndexError::Corrupt(
            "posting item is shorter than six bytes".into(),
        ));
    }
    let key_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if 6 + key_len > payload.len() {
        return Err(IndexError::Corrupt(
            "posting item key overruns its payload".into(),
        ));
    }
    let key = payload[2..2 + key_len].to_vec();
    let mut count_bytes = [0u8; 4];
    count_bytes.copy_from_slice(&payload[2 + key_len..6 + key_len]);
    let count = u32::from_le_bytes(count_bytes) as usize;
    let mut position = 6 + key_len;
    let mut tids = Vec::with_capacity(count.min(1024));
    let mut payloads = Vec::with_capacity(count.min(1024));
    let mut previous = 0u64;
    for index in 0..count {
        let value = read_varint(payload, &mut position)?;
        let raw = if index == 0 {
            value
        } else {
            if value == 0 {
                return Err(IndexError::Corrupt(
                    "posting item repeats a tuple identifier".into(),
                ));
            }
            previous
                .checked_add(value)
                .ok_or_else(|| IndexError::Corrupt("posting tuple identifier overflow".into()))?
        };
        tids.push(Tid::new(raw));
        previous = raw;
        let marker = read_varint(payload, &mut position)?;
        if marker == 0 {
            payloads.push(None);
        } else {
            let length = usize::try_from(marker - 1)
                .map_err(|_| IndexError::Corrupt("posting payload is too long".into()))?;
            let end = position
                .checked_add(length)
                .filter(|end| *end <= payload.len())
                .ok_or_else(|| IndexError::Corrupt("posting payload overruns its item".into()))?;
            payloads.push(Some(payload[position..end].to_vec()));
            position = end;
        }
    }
    if position != payload.len() {
        return Err(IndexError::Corrupt(
            "posting item has trailing bytes".into(),
        ));
    }
    Ok(LeafPosting {
        key,
        tids,
        payloads,
    })
}

/// Returns the key stored in leaf posting item `index`.
pub(crate) fn leaf_key(page: &Page, index: usize) -> Result<&[u8], IndexError> {
    let payload = page
        .get_item(index)
        .map_err(|err| IndexError::Corrupt(format!("posting item {index}: {err}")))?;
    if payload.len() < 6 {
        return Err(IndexError::Corrupt(
            "posting item is shorter than six bytes".into(),
        ));
    }
    let key_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    let end = 2 + key_len;
    if end > payload.len() {
        return Err(IndexError::Corrupt(
            "posting item key overruns its payload".into(),
        ));
    }
    Ok(&payload[2..end])
}

/// Reads one deduplicated leaf item from `page`.
pub(crate) fn read_leaf_posting(page: &Page, index: usize) -> Result<LeafPosting, IndexError> {
    let payload = page
        .get_item(index)
        .map_err(|err| IndexError::Corrupt(format!("posting item {index}: {err}")))?;
    let posting = decode_leaf_posting(payload)?;
    if posting.tids.is_empty() {
        return Err(IndexError::Corrupt(format!(
            "posting item {index} has no tuple identifiers"
        )));
    }
    Ok(posting)
}

/// Reads every deduplicated leaf item from `page`.
pub(crate) fn read_leaf_postings(page: &Page) -> Result<Vec<LeafPosting>, IndexError> {
    let mut postings = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        postings.push(read_leaf_posting(page, index)?);
    }
    Ok(postings)
}

/// Encodes an internal downlink.
pub(crate) fn encode_internal(child: u32, high: &Separator) -> Vec<u8> {
    let mut payload = Vec::with_capacity(14 + high.key.len());
    payload.extend_from_slice(&child.to_le_bytes());
    payload.extend_from_slice(&(high.key.len() as u16).to_le_bytes());
    payload.extend_from_slice(&high.key);
    payload.extend_from_slice(&high.tid.raw().to_le_bytes());
    payload
}

/// Decodes an internal downlink.
pub(crate) fn decode_internal(payload: &[u8]) -> Result<InternalEntry, IndexError> {
    if payload.len() < 14 {
        return Err(IndexError::Corrupt(
            "internal item is shorter than 14 bytes".into(),
        ));
    }
    let child = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let key_len = usize::from(u16::from_le_bytes([payload[4], payload[5]]));
    if key_len + 14 != payload.len() {
        return Err(IndexError::Corrupt(
            "internal item key length does not match its payload".into(),
        ));
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&payload[6 + key_len..]);
    Ok(InternalEntry {
        child,
        high: Separator {
            key: payload[6..6 + key_len].to_vec(),
            tid: Tid::new(u64::from_le_bytes(raw)),
        },
    })
}

/// Reads every leaf entry from `page` in line-pointer order.
///
/// Leaf items are stored as deduplicated postings; each posting expands to one
/// entry per tuple identifier.
pub(crate) fn read_leaf_entries(page: &Page) -> Result<Vec<LeafEntry>, IndexError> {
    let mut entries = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        let payload = page
            .get_item(index)
            .map_err(|err| IndexError::Corrupt(format!("leaf item {index}: {err}")))?;
        let posting = decode_leaf_posting(payload)?;
        for tid in posting.tids {
            entries.push(LeafEntry {
                key: posting.key.clone(),
                tid,
            });
        }
    }
    Ok(entries)
}

/// Reads every internal downlink from `page` in line-pointer order.
pub(crate) fn read_internal_entries(page: &Page) -> Result<Vec<InternalEntry>, IndexError> {
    let mut entries = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        let payload = page
            .get_item(index)
            .map_err(|err| IndexError::Corrupt(format!("internal item {index}: {err}")))?;
        entries.push(decode_internal(payload)?);
    }
    Ok(entries)
}

/// Writes the B-tree header into the page's special area.
pub(crate) fn write_header(page: &mut Page, header: &PageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - INDEX_HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the B-tree header size"
        )));
    }
    let area = &mut page.as_bytes_mut()[special..];
    area[OFFSET_MAGIC..OFFSET_MAGIC + 4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    area[OFFSET_KIND] = header.kind.as_u8();
    area[OFFSET_KIND + 1] = 0;
    area[OFFSET_LEVEL..OFFSET_LEVEL + 2].copy_from_slice(&header.level.to_le_bytes());
    area[OFFSET_RIGHT..OFFSET_RIGHT + 4].copy_from_slice(&header.right.to_le_bytes());
    area[OFFSET_LEFT..OFFSET_LEFT + 4].copy_from_slice(&header.left.to_le_bytes());
    area[OFFSET_NENTRIES..OFFSET_NENTRIES + 4].copy_from_slice(&header.nentries.to_le_bytes());
    Ok(())
}

/// Reads the B-tree header from the page's special area.
pub(crate) fn read_header(page: &Page) -> Result<PageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - INDEX_HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the B-tree header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([
        area[OFFSET_MAGIC],
        area[OFFSET_MAGIC + 1],
        area[OFFSET_MAGIC + 2],
        area[OFFSET_MAGIC + 3],
    ]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not a B-tree page"
        )));
    }
    Ok(PageHeader {
        kind: PageKind::from_u8(area[OFFSET_KIND])?,
        level: u16::from_le_bytes([area[OFFSET_LEVEL], area[OFFSET_LEVEL + 1]]),
        right: u32::from_le_bytes([
            area[OFFSET_RIGHT],
            area[OFFSET_RIGHT + 1],
            area[OFFSET_RIGHT + 2],
            area[OFFSET_RIGHT + 3],
        ]),
        left: u32::from_le_bytes([
            area[OFFSET_LEFT],
            area[OFFSET_LEFT + 1],
            area[OFFSET_LEFT + 2],
            area[OFFSET_LEFT + 3],
        ]),
        nentries: u32::from_le_bytes([
            area[OFFSET_NENTRIES],
            area[OFFSET_NENTRIES + 1],
            area[OFFSET_NENTRIES + 2],
            area[OFFSET_NENTRIES + 3],
        ]),
    })
}

/// Initialises `page` as an empty B-tree page with `header`.
pub(crate) fn init_empty(page: &mut Page, header: &PageHeader) -> Result<(), IndexError> {
    page.init();
    page.set_special((PAGE_SIZE - INDEX_HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - INDEX_HEADER_SIZE) as u16);
    let mut header = header.clone();
    header.nentries = 0;
    write_header(page, &header)
}

/// Replaces the contents of `page` with `items` and `header`.
pub(crate) fn rebuild(
    page: &mut Page,
    header: &PageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    if !fits(items) {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding B-tree page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - INDEX_HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - INDEX_HEADER_SIZE) as u16);
    for payload in items {
        page.insert_item(payload)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert item: {err}")))?;
    }
    let mut header = header.clone();
    header.nentries = items.len() as u32;
    write_header(page, &header)
}

/// Creates a valid page that is not part of the tree.
#[allow(dead_code)]
pub(crate) fn free_page() -> Result<Page, IndexError> {
    let mut page = Page::new();
    init_empty(&mut page, &PageHeader::new(PageKind::Free, 0))?;
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::{
        INVALID_BLOCK, InternalEntry, LeafEntry, PageHeader, PageKind, Separator, capacity,
        decode_internal, decode_leaf, encode_internal, fits, free_page, init_empty, item_cost,
        read_header, read_internal_entries, read_leaf_entries, rebuild, used, write_header,
    };
    use crate::{IndexError, Tid};
    use rusty_storage::page::Page;

    fn empty(kind: PageKind, level: u16) -> (Page, PageHeader) {
        let header = PageHeader::new(kind, level);
        let mut page = Page::new();
        init_empty(&mut page, &header).unwrap();
        (page, header)
    }

    #[test]
    fn leaf_entries_roundtrip_through_a_page() {
        let (mut page, mut header) = empty(PageKind::Leaf, 0);
        let entries = [
            LeafEntry {
                key: b"alpha".to_vec(),
                tid: Tid::new(1),
            },
            LeafEntry {
                key: b"beta".to_vec(),
                tid: Tid::new(2),
            },
        ];
        let items: Vec<Vec<u8>> = entries
            .iter()
            .map(|entry| super::encode_leaf_posting(&entry.key, std::slice::from_ref(&entry.tid)))
            .collect();
        header.right = 7;
        rebuild(&mut page, &header, &items).unwrap();
        assert_eq!(read_leaf_entries(&page).unwrap(), entries);
        let read = read_header(&page).unwrap();
        assert_eq!(read.right, 7);
        assert_eq!(read.nentries, 2);
    }

    #[test]
    fn internal_entries_roundtrip_through_a_page() {
        let (mut page, header) = empty(PageKind::Internal, 3);
        let entries = [
            InternalEntry {
                child: 11,
                high: Separator {
                    key: b"m".to_vec(),
                    tid: Tid::new(3),
                },
            },
            InternalEntry {
                child: 12,
                high: Separator {
                    key: b"z".to_vec(),
                    tid: Tid::new(9),
                },
            },
        ];
        let items: Vec<Vec<u8>> = entries
            .iter()
            .map(|entry| encode_internal(entry.child, &entry.high))
            .collect();
        rebuild(&mut page, &header, &items).unwrap();
        assert_eq!(read_internal_entries(&page).unwrap(), entries);
        assert_eq!(read_header(&page).unwrap().level, 3);
    }

    #[test]
    fn header_roundtrips_all_fields() {
        let (mut page, _) = empty(PageKind::Leaf, 1);
        let header = PageHeader {
            kind: PageKind::Internal,
            level: 9,
            right: 3,
            left: 2,
            nentries: 4,
        };
        write_header(&mut page, &header).unwrap();
        assert_eq!(read_header(&page).unwrap(), header);
        assert_ne!(header.right, INVALID_BLOCK);
    }

    #[test]
    fn capacity_accounting_matches_item_area() {
        assert_eq!(capacity(), 8192 - 24 - 24);
        assert!(item_cost(0) >= 4);
        assert_eq!(item_cost(1), item_cost(8));
        let items = vec![vec![0u8; 16], vec![0u8; 16]];
        assert_eq!(used(&items), 2 * item_cost(16));
        assert!(fits(&items));
        assert!(fits(&[vec![0u8; capacity() - 8]]));
        assert!(!fits(&[vec![0u8; capacity()]]));
        assert!(!fits(&[vec![0u8; capacity() + 1]]));
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        assert!(matches!(
            decode_leaf(&[0, 0, 1, 2, 3]),
            Err(IndexError::Corrupt(_))
        ));
        assert!(matches!(
            decode_leaf(&[1, 0, 9, 0, 0, 0, 0, 0, 0, 0]),
            Err(IndexError::Corrupt(_))
        ));
        assert!(matches!(
            decode_internal(&[1, 2, 3]),
            Err(IndexError::Corrupt(_))
        ));
        assert!(matches!(
            decode_internal(&[1, 0, 0, 0, 2, 0, 9]),
            Err(IndexError::Corrupt(_))
        ));
    }

    #[test]
    fn free_page_has_a_valid_header() {
        let page = free_page().unwrap();
        let header = read_header(&page).unwrap();
        assert_eq!(header.kind, PageKind::Free);
        assert_eq!(header.nentries, 0);
        assert_eq!(header.right, INVALID_BLOCK);
        assert_eq!(read_leaf_entries(&page).unwrap(), Vec::new());
    }

    #[test]
    fn rebuild_refuses_an_oversized_page() {
        let (mut page, header) = empty(PageKind::Leaf, 0);
        let items = vec![vec![0u8; capacity()], vec![1u8; 8]];
        assert!(matches!(
            rebuild(&mut page, &header, &items),
            Err(IndexError::Corrupt(_))
        ));
    }

    #[test]
    fn reading_a_non_index_page_is_an_error() {
        let mut page = Page::new();
        page.init();
        assert!(matches!(read_header(&page), Err(IndexError::Corrupt(_))));
    }
}
