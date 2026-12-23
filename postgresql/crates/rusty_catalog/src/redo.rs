//! Catalog WAL records and redo.
//!
//! Every durable catalog change writes a [`CatalogRecord`] to the catalog WAL
//! stream before the corresponding heap or index page is written. [`CatalogRedo`]
//! implements [`ResourceManager`] for those records and replays them at boot.
//!
//! Redo is logical and idempotent: a row record is applied only when no
//! visible row with the same key already exists, index records check for the
//! tuple identifier before inserting, and records at or below the catalog
//! header's applied LSN are skipped. The heap access method keeps the physical
//! page LSNs for its own WAL records; the catalog tracks the applied LSN of its
//! logical stream in the CRC-checked header.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusty_heap::{HeapTable, Tid as HeapTid, decode_tuple};
use rusty_index::{BTreeIndex, Tid as IndexTid};
use rusty_mvcc::{Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus};
use rusty_wal::{
    DEFAULT_SEGMENT_SIZE, Lsn, ResourceManager, TimelineId, WalError, WalReader, WalRecord,
};

use crate::error::CatalogError;
use crate::meta::CatalogMeta;
use crate::oid::Oid;
use crate::system::{
    ACCESS_METHODS, CatalogRow, SYSTEM_INDEXES, SYSTEM_RELATIONS, SystemIndex,
    encode_system_index_key,
};

/// Resource-manager id used by catalog WAL records.
pub const CATALOG_RMID: u8 = 42;

/// Record kind: insert a row.
pub const CATALOG_ROW_INSERT: u8 = 1;
/// Record kind: update a row.
pub const CATALOG_ROW_UPDATE: u8 = 2;
/// Record kind: delete a row.
pub const CATALOG_ROW_DELETE: u8 = 3;
/// Record kind: catalog metadata.
pub const CATALOG_META: u8 = 4;
/// Record kind: insert an index entry.
pub const CATALOG_INDEX_INSERT: u8 = 5;
/// Record kind: delete an index entry.
pub const CATALOG_INDEX_DELETE: u8 = 6;
/// Record kind: an object was dropped by a drop plan.
pub const CATALOG_DROP_OBJECT: u8 = 7;

/// One logical catalog change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogRecord {
    /// Insert the encoded row into `catalog` under `key`.
    RowInsert {
        /// System relation OID.
        catalog: Oid,
        /// Natural key of the row.
        key: Vec<u8>,
        /// Heap tuple bytes (header plus values).
        tuple: Vec<u8>,
    },
    /// Replace the row in `catalog` under `key`.
    RowUpdate {
        /// System relation OID.
        catalog: Oid,
        /// Natural key of the row.
        key: Vec<u8>,
        /// Heap tuple bytes (header plus values).
        tuple: Vec<u8>,
    },
    /// Delete every row of `catalog` under `key`.
    RowDelete {
        /// System relation OID.
        catalog: Oid,
        /// Natural key of the row.
        key: Vec<u8>,
    },
    /// Catalog metadata: generation, next OID, next XID and the root relation
    /// OIDs.
    Meta {
        /// New metadata values.
        meta: CatalogMeta,
        /// OIDs of the system relations that make up the catalog root.
        root_oids: Vec<Oid>,
    },
    /// Insert `tid` under `key` into an index.
    IndexInsert {
        /// Index OID.
        index: Oid,
        /// Encoded index key.
        key: Vec<u8>,
        /// Heap tuple identifier.
        tid: u64,
    },
    /// Delete `tid` from `key` in an index.
    IndexDelete {
        /// Index OID.
        index: Oid,
        /// Encoded index key.
        key: Vec<u8>,
        /// Heap tuple identifier.
        tid: u64,
    },
    /// A drop plan removed the object at `address`.
    DropObject {
        /// Original address of the dropped object.
        address: crate::depend::ObjectAddress,
    },
}

impl CatalogRecord {
    /// Returns the record kind stored in the WAL info byte.
    pub fn kind(&self) -> u8 {
        match self {
            Self::RowInsert { .. } => CATALOG_ROW_INSERT,
            Self::RowUpdate { .. } => CATALOG_ROW_UPDATE,
            Self::RowDelete { .. } => CATALOG_ROW_DELETE,
            Self::Meta { .. } => CATALOG_META,
            Self::IndexInsert { .. } => CATALOG_INDEX_INSERT,
            Self::IndexDelete { .. } => CATALOG_INDEX_DELETE,
            Self::DropObject { .. } => CATALOG_DROP_OBJECT,
        }
    }

    /// Encodes the payload (the kind lives in the WAL info byte).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::RowInsert {
                catalog,
                key,
                tuple,
            }
            | Self::RowUpdate {
                catalog,
                key,
                tuple,
            } => {
                put_u32(&mut out, catalog.value());
                put_bytes(&mut out, key);
                put_bytes(&mut out, tuple);
            }
            Self::RowDelete { catalog, key } => {
                put_u32(&mut out, catalog.value());
                put_bytes(&mut out, key);
            }
            Self::Meta { meta, root_oids } => {
                put_u64(&mut out, meta.generation);
                put_u32(&mut out, meta.next_oid.value());
                put_u32(&mut out, meta.next_xid);
                let count = u16::try_from(root_oids.len()).unwrap_or(u16::MAX);
                put_u16(&mut out, count);
                for oid in root_oids.iter().take(usize::from(count)) {
                    put_u32(&mut out, oid.value());
                }
            }
            Self::IndexInsert { index, key, tid } | Self::IndexDelete { index, key, tid } => {
                put_u32(&mut out, index.value());
                put_bytes(&mut out, key);
                put_u64(&mut out, *tid);
            }
            Self::DropObject { address } => {
                put_u32(&mut out, address.class.value());
                put_u32(&mut out, address.object.value());
                put_u32(&mut out, address.sub_id);
            }
        }
        out
    }

    /// Decodes a record from its info byte and payload.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] for an unknown kind or a truncated
    /// payload.
    pub fn decode(info: u8, payload: &[u8]) -> Result<Self, WalError> {
        let mut cursor = Cursor::new(payload);
        let record = match info {
            CATALOG_ROW_INSERT | CATALOG_ROW_UPDATE => {
                let catalog = Oid::new(cursor.u32()?);
                let key = cursor.bytes()?;
                let tuple = cursor.bytes()?;
                if info == CATALOG_ROW_INSERT {
                    Self::RowInsert {
                        catalog,
                        key,
                        tuple,
                    }
                } else {
                    Self::RowUpdate {
                        catalog,
                        key,
                        tuple,
                    }
                }
            }
            CATALOG_ROW_DELETE => {
                let catalog = Oid::new(cursor.u32()?);
                let key = cursor.bytes()?;
                Self::RowDelete { catalog, key }
            }
            CATALOG_META => {
                let generation = cursor.u64()?;
                let next_oid = Oid::new(cursor.u32()?);
                let next_xid = cursor.u32()?;
                let count = usize::from(cursor.u16()?);
                let mut root_oids = Vec::with_capacity(count);
                for _ in 0..count {
                    root_oids.push(Oid::new(cursor.u32()?));
                }
                Self::Meta {
                    meta: CatalogMeta {
                        generation,
                        next_oid,
                        next_xid,
                        applied_lsn: 0,
                    },
                    root_oids,
                }
            }
            CATALOG_INDEX_INSERT | CATALOG_INDEX_DELETE => {
                let index = Oid::new(cursor.u32()?);
                let key = cursor.bytes()?;
                let tid = cursor.u64()?;
                if info == CATALOG_INDEX_INSERT {
                    Self::IndexInsert { index, key, tid }
                } else {
                    Self::IndexDelete { index, key, tid }
                }
            }
            CATALOG_DROP_OBJECT => Self::DropObject {
                address: crate::depend::ObjectAddress::with_sub_id(
                    Oid::new(cursor.u32()?),
                    Oid::new(cursor.u32()?),
                    cursor.u32()?,
                ),
            },
            other => {
                return Err(WalError::corrupt(format!(
                    "unknown catalog record kind {other}"
                )));
            }
        };
        cursor.finish()?;
        Ok(record)
    }
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, u32::try_from(bytes.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(bytes);
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], WalError> {
        let end = self
            .position
            .checked_add(len)
            .ok_or_else(|| WalError::corrupt("catalog record length overflow"))?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or_else(|| WalError::corrupt("catalog record payload is truncated"))?;
        self.position = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, WalError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, WalError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, WalError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, WalError> {
        let len = usize::try_from(self.u32()?)
            .map_err(|_| WalError::corrupt("catalog record byte length does not fit in usize"))?;
        Ok(self.take(len)?.to_vec())
    }

    fn finish(&self) -> Result<(), WalError> {
        if self.position == self.bytes.len() {
            Ok(())
        } else {
            Err(WalError::corrupt(format!(
                "catalog record has {} trailing bytes",
                self.bytes.len() - self.position
            )))
        }
    }
}

/// Packs a heap tuple identifier into the index's opaque 64-bit value.
pub(crate) fn encode_heap_tid(tid: HeapTid) -> IndexTid {
    IndexTid::new((u64::from(tid.block()) << 16) | u64::from(tid.offset()))
}

/// Unpacks an index tuple identifier back into a heap TID.
pub(crate) fn decode_heap_tid(tid: IndexTid) -> HeapTid {
    let raw = tid.raw();
    HeapTid::new(
        u32::try_from(raw >> 16).unwrap_or(u32::MAX),
        u16::try_from(raw & 0xFFFF).unwrap_or(u16::MAX),
    )
}

/// Returns the B-tree path of a system index under `root`.
pub(crate) fn system_index_path(root: &Path, oid: Oid) -> PathBuf {
    root.join("base")
        .join("1")
        .join("index")
        .join(oid.value().to_string())
}

/// The state returned by [`CatalogRedo::finish`].
pub struct CatalogRedoOutcome {
    /// Recovered heap relations.
    pub heaps: BTreeMap<Oid, HeapTable>,
    /// Recovered B-tree indexes.
    pub indexes: BTreeMap<Oid, BTreeIndex>,
    /// Recovered metadata.
    pub meta: CatalogMeta,
    /// The commit log used during redo.
    pub clog: Clog,
    /// Number of records applied.
    pub replayed: u64,
    /// Number of records skipped as already applied.
    pub skipped: u64,
    /// Number of indexes rebuilt because they disagreed with the heap.
    pub rebuilt_indexes: u64,
}

/// Redo for catalog WAL records.
pub struct CatalogRedo {
    root: PathBuf,
    heaps: BTreeMap<Oid, HeapTable>,
    indexes: BTreeMap<Oid, BTreeIndex>,
    access_methods: BTreeMap<Oid, String>,
    meta: CatalogMeta,
    clog: Clog,
    snapshot: Snapshot,
    applied_lsn: Lsn,
    replayed: u64,
    skipped: u64,
    rebuilt_indexes: u64,
    dirty_catalogs: BTreeSet<Oid>,
}

impl CatalogRedo {
    /// Creates a redo context over opened heaps and indexes.
    ///
    /// `next_xid` bounds the snapshot used to look for already applied rows.
    pub fn new(
        root: PathBuf,
        heaps: BTreeMap<Oid, HeapTable>,
        indexes: BTreeMap<Oid, BTreeIndex>,
        meta: CatalogMeta,
        clog: Clog,
        next_xid: TransactionId,
    ) -> Self {
        let access_methods = ACCESS_METHODS
            .iter()
            .map(|method| (method.oid, method.name.to_owned()))
            .collect();
        let next_xid = if next_xid.is_normal() {
            next_xid
        } else {
            TransactionId::FIRST_NORMAL
        };
        Self {
            root,
            heaps,
            indexes,
            access_methods,
            meta,
            clog,
            snapshot: Snapshot::new(TransactionId::INVALID, next_xid, Vec::new(), CommandId::MAX),
            applied_lsn: Lsn::new(meta.applied_lsn),
            replayed: 0,
            skipped: 0,
            rebuilt_indexes: 0,
            dirty_catalogs: BTreeSet::new(),
        }
    }

    /// Returns the metadata as recovered so far.
    pub fn meta(&self) -> CatalogMeta {
        self.meta
    }

    /// Returns the number of records applied.
    pub fn replayed(&self) -> u64 {
        self.replayed
    }

    /// Returns the number of records skipped as already applied.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Returns the number of indexes rebuilt.
    pub fn rebuilt_indexes(&self) -> u64 {
        self.rebuilt_indexes
    }

    /// Applies one record, reporting whether it changed anything.
    ///
    /// Records at or below the last applied LSN are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Corrupt`] for malformed records or inconsistent
    /// metadata and [`CatalogError::Storage`] for heap or index failures.
    pub fn apply(&mut self, record: &WalRecord) -> Result<bool, CatalogError> {
        if record.rmid != CATALOG_RMID {
            return Err(CatalogError::InvalidOperation(format!(
                "WAL record has resource-manager id {}, not the catalog id {CATALOG_RMID}",
                record.rmid
            )));
        }
        if record.lsn <= self.applied_lsn {
            self.skipped += 1;
            return Ok(false);
        }
        let decoded = CatalogRecord::decode(record.info, &record.payload)?;
        match decoded {
            CatalogRecord::RowInsert {
                catalog,
                key,
                tuple,
            } => {
                self.redo_row(catalog, &key, &tuple, record.xid, false)?;
            }
            CatalogRecord::RowUpdate {
                catalog,
                key,
                tuple,
            } => {
                self.redo_row(catalog, &key, &tuple, record.xid, true)?;
            }
            CatalogRecord::RowDelete { catalog, key } => {
                self.redo_delete(catalog, &key, record.xid)?;
            }
            CatalogRecord::Meta { meta, root_oids } => {
                self.redo_meta(meta, &root_oids, record.lsn)?;
            }
            CatalogRecord::IndexInsert { index, key, tid } => {
                let entry = IndexTid::new(tid);
                let btree = self.indexes.get_mut(&index).ok_or_else(|| {
                    CatalogError::Storage(format!("missing system index OID {}", index.value()))
                })?;
                if !btree.search(&key)?.contains(&entry) {
                    let _ = btree.insert(&key, entry)?;
                }
            }
            CatalogRecord::IndexDelete { index, key, tid } => {
                if let Some(btree) = self.indexes.get_mut(&index) {
                    let _ = btree.delete(&key, IndexTid::new(tid));
                }
            }
            // The row records that follow a drop marker perform the removal;
            // the marker preserves the original object address in the log.
            CatalogRecord::DropObject { .. } => {}
        }
        self.applied_lsn = record.lsn;
        self.replayed += 1;
        Ok(true)
    }

    fn redo_meta(
        &mut self,
        meta: CatalogMeta,
        root_oids: &[Oid],
        lsn: Lsn,
    ) -> Result<(), CatalogError> {
        let mut stored: Vec<u32> = root_oids.iter().map(|oid| oid.value()).collect();
        stored.sort_unstable();
        let mut expected: Vec<u32> = SYSTEM_RELATIONS
            .iter()
            .map(|relation| relation.oid.value())
            .collect();
        expected.sort_unstable();
        if stored != expected {
            return Err(CatalogError::Corrupt(format!(
                "catalog metadata root OIDs {stored:?} do not match this build's {expected:?}"
            )));
        }
        if meta.generation > self.meta.generation {
            self.meta.generation = meta.generation;
            self.meta.next_oid = self.meta.next_oid.max(meta.next_oid);
            self.meta.next_xid = self.meta.next_xid.max(meta.next_xid);
        }
        self.meta.applied_lsn = lsn.as_u64();
        Ok(())
    }

    fn redo_row(
        &mut self,
        catalog: Oid,
        key: &[u8],
        tuple: &[u8],
        xid: u32,
        update: bool,
    ) -> Result<(), CatalogError> {
        self.dirty_catalogs.insert(catalog);
        let (_, values) = decode_tuple(tuple)?;
        let existing = self.rows_with_key(catalog, key)?;
        if existing
            .iter()
            .any(|(_, existing_values)| existing_values == &values)
        {
            return Ok(());
        }
        if update {
            for (tid, _) in &existing {
                if let Some(heap) = self.heaps.get(&catalog) {
                    let _ = heap.delete(*tid, TransactionId::from_u32(xid), CommandId::FIRST)?;
                }
            }
        } else if !existing.is_empty() {
            return Ok(());
        }
        let header = HeapTupleHeader::new(TransactionId::from_u32(xid), CommandId::FIRST);
        self.heaps
            .get(&catalog)
            .ok_or_else(|| {
                CatalogError::Storage(format!("missing system relation OID {}", catalog.value()))
            })?
            .insert(header, &values)?;
        Ok(())
    }

    fn redo_delete(&mut self, catalog: Oid, key: &[u8], xid: u32) -> Result<(), CatalogError> {
        self.dirty_catalogs.insert(catalog);
        let existing = self.rows_with_key(catalog, key)?;
        let Some(heap) = self.heaps.get(&catalog) else {
            return Err(CatalogError::Storage(format!(
                "missing system relation OID {}",
                catalog.value()
            )));
        };
        for (tid, _) in existing {
            let _ = heap.delete(tid, TransactionId::from_u32(xid), CommandId::FIRST)?;
        }
        Ok(())
    }

    fn rows_with_key(
        &self,
        catalog: Oid,
        key: &[u8],
    ) -> Result<Vec<(HeapTid, Vec<rusty_types::Datum>)>, CatalogError> {
        let heap = self.heaps.get(&catalog).ok_or_else(|| {
            CatalogError::Storage(format!("missing system relation OID {}", catalog.value()))
        })?;
        let tuples = heap.scan(&self.snapshot, &self.clog, TransactionId::INVALID)?;
        let mut result = Vec::new();
        for tuple in tuples {
            let row = CatalogRow::decode(catalog, &tuple.values, &self.access_methods)?;
            if row.natural_key()? == key {
                result.push((tuple.tid, tuple.values));
            }
        }
        Ok(result)
    }

    /// Rebuilds every system index whose B-tree is inconsistent with its heap.
    ///
    /// Returns the number of rebuilt indexes. An index is rebuilt when
    /// [`BTreeIndex::check`] fails or when a heap row's entry is missing.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a heap scan or index rebuild fails.
    pub fn rebuild_inconsistent_indexes(&mut self) -> Result<u64, CatalogError> {
        let mut rebuilt = 0;
        for definition in SYSTEM_INDEXES {
            let expected = self.expected_entries(definition)?;
            let force = self.dirty_catalogs.contains(&definition.relation);
            let needs_rebuild = {
                let index = self.indexes.get_mut(&definition.oid).ok_or_else(|| {
                    CatalogError::Storage(format!("missing system index {}", definition.name))
                })?;
                let mut needs = force || index.check().is_err();
                if !needs {
                    for (key, tid) in &expected {
                        match index.search(key) {
                            Ok(tids) => {
                                if !tids.contains(tid) {
                                    needs = true;
                                    break;
                                }
                            }
                            Err(_) => {
                                needs = true;
                                break;
                            }
                        }
                    }
                }
                needs
            };
            if needs_rebuild {
                let path = system_index_path(&self.root, definition.oid);
                let mut index = BTreeIndex::create(&path, false)?;
                for (key, tid) in expected {
                    let _ = index.insert(&key, tid)?;
                }
                self.indexes.insert(definition.oid, index);
                rebuilt += 1;
            }
        }
        self.rebuilt_indexes = rebuilt;
        Ok(rebuilt)
    }

    fn expected_entries(
        &self,
        definition: &SystemIndex,
    ) -> Result<Vec<(Vec<u8>, IndexTid)>, CatalogError> {
        let heap = self.heaps.get(&definition.relation).ok_or_else(|| {
            CatalogError::Storage(format!(
                "missing system relation OID {}",
                definition.relation.value()
            ))
        })?;
        let tuples = heap.scan(&self.snapshot, &self.clog, TransactionId::INVALID)?;
        let mut entries = Vec::with_capacity(tuples.len());
        for tuple in tuples {
            let key = encode_system_index_key(definition, &tuple.values)?;
            entries.push((key, encode_heap_tid(tuple.tid)));
        }
        Ok(entries)
    }

    /// Consumes the redo context and returns the recovered state.
    pub fn finish(self) -> CatalogRedoOutcome {
        CatalogRedoOutcome {
            heaps: self.heaps,
            indexes: self.indexes,
            meta: self.meta,
            clog: self.clog,
            replayed: self.replayed,
            skipped: self.skipped,
            rebuilt_indexes: self.rebuilt_indexes,
        }
    }
}

impl ResourceManager for CatalogRedo {
    fn rmid(&self) -> u8 {
        CATALOG_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        self.apply(record)
            .map(|_| ())
            .map_err(|err| WalError::corrupt(err.to_string()))
    }
}

/// The transaction ids discovered while scanning the catalog WAL at boot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryXids {
    /// Transactions marked aborted because they were still in progress.
    pub aborted: Vec<TransactionId>,
    /// The first transaction id that is safe to assign after recovery.
    pub next_xid: TransactionId,
}

/// Marks every catalog-WAL transaction still `InProgress` in the commit log as
/// aborted and returns the affected ids.
///
/// This runs at boot before redo: a transaction that never committed cannot
/// leave visible rows behind. The returned next xid is past every xid seen in
/// the WAL, so a crashed transaction's id is never reused.
///
/// # Errors
///
/// Returns [`CatalogError`] when the WAL cannot be read or the commit log
/// cannot be updated.
pub fn abort_in_progress_xids(
    wal_dir: &Path,
    redo_lsn: Lsn,
    clog: &mut Clog,
) -> Result<RecoveryXids, CatalogError> {
    let mut reader =
        match WalReader::open(wal_dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, redo_lsn) {
            Ok(reader) => reader,
            Err(_) => return Ok(RecoveryXids::default()),
        };
    let mut in_progress = BTreeSet::new();
    let mut max_xid = TransactionId::INVALID;
    while let Some(record) = reader.next_record()? {
        if record.rmid != CATALOG_RMID {
            continue;
        }
        let xid = TransactionId::from_u32(record.xid);
        if !xid.is_normal() {
            continue;
        }
        if xid.as_u32() > max_xid.as_u32() {
            max_xid = xid;
        }
        if clog.get_status(xid) == TransactionStatus::InProgress {
            in_progress.insert(xid);
        }
    }
    let mut aborted = Vec::new();
    for xid in in_progress {
        clog.set_status(xid, TransactionStatus::Aborted)?;
        aborted.push(xid);
    }
    if !aborted.is_empty() {
        clog.checkpoint()?;
    }
    let next_xid = if max_xid.is_normal() {
        max_xid.next()
    } else {
        TransactionId::FIRST_NORMAL
    };
    Ok(RecoveryXids { aborted, next_xid })
}
