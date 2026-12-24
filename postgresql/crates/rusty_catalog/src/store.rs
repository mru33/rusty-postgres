//! Durable catalog storage on top of the heap access method.
//!
//! [`CatalogStore`] keeps the in-memory [`Catalog`] in sync with the system
//! relations stored as heap tables:
//!
//! * `base/1/<relation OID>` holds each system catalog heap (plus its FSM and
//!   toast forks),
//! * `pg_xact/` holds the commit log,
//! * `pg_wal/<relation OID>/` holds the heap WAL stream of each relation,
//! * `catalog.meta` holds the CRC-checked generation, next OID and next
//!   transaction id.
//!
//! A DDL change runs in a [`CatalogTransaction`]: the change is first applied
//! to a staged copy of the catalog, its rows are inserted into (or deleted
//! from) the heaps under a fresh transaction id, the header is updated, and
//! only then is the change committed in the commit log and published to the
//! live catalog. An error or an explicit abort leaves the live catalog
//! untouched, and the uncommitted heap rows stay invisible because their
//! transaction never committed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusty_heap::{HeapTable, Tid as HeapTid};
use rusty_index::{BTreeIndex, Tid as IndexTid};
use rusty_mvcc::{
    CommandId, HeapTupleHeader, Snapshot, TransactionHandle, TransactionId, TransactionManager,
};
use rusty_types::Datum;
use rusty_wal::{
    ControlFile, ControlFileState, DEFAULT_SEGMENT_SIZE, Lsn, SegmentNaming, TimelineId, WalConfig,
    WalReader, WalWriter,
};

use crate::acl::Privileges;
use crate::cache::{
    CacheEntry, CacheKey, CacheKind, CacheStats, CatalogCache, InvalidationMessage,
};
use crate::catalog::Catalog;
use crate::constraint::ConstraintEntry;
use crate::depend::{Dependency, DropBehavior, DropPlan, DropReport, ObjectAddress};
use crate::error::CatalogError;
use crate::function::FunctionEntry;
use crate::index::IndexEntry;
use crate::meta::{CatalogMeta, read_meta, write_meta};
use crate::namespace::Namespace;
use crate::oid::{
    Oid, PG_AM_RELATION, PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION, PG_AUTH_MEMBERS_RELATION,
    PG_AUTHID_RELATION, PG_CLASS_RELATION, PG_COLLATION_RELATION, PG_CONSTRAINT_RELATION,
    PG_DATABASE_RELATION, PG_DEPEND_RELATION, PG_DESCRIPTION_RELATION, PG_ENUM_RELATION,
    PG_EXTENSION_RELATION, PG_INDEX_RELATION, PG_INHERITS_RELATION, PG_LANGUAGE_RELATION,
    PG_NAMESPACE_RELATION, PG_PARTITIONED_TABLE_RELATION, PG_POLICY_RELATION, PG_PROC_RELATION,
    PG_PUBLICATION_NAMESPACE_RELATION, PG_PUBLICATION_REL_RELATION, PG_PUBLICATION_RELATION,
    PG_REWRITE_RELATION, PG_SHDEPEND_RELATION, PG_SHDESCRIPTION_RELATION, PG_STATISTIC_RELATION,
    PG_SUBSCRIPTION_REL_RELATION, PG_SUBSCRIPTION_RELATION, PG_TABLESPACE_RELATION,
    PG_TRIGGER_RELATION, PG_TYPE_RELATION,
};
use crate::redo::{
    CATALOG_RMID, CatalogRecord, CatalogRedo, abort_in_progress_xids, decode_heap_tid,
    encode_heap_tid,
};
use crate::relation::{Attribute, RelKind, Relation};
use crate::role::RoleEntry;
use crate::system::{
    ACCESS_METHODS, AuxRow, CatalogRow, SYSTEM_INDEXES, SYSTEM_RELATIONS, datum_oid,
    encode_system_index_key, oid_datum, system_index,
};
use crate::type_entry::TypeEntry;

const BASE_DIR: &str = "base";
const DATABASE_DIR: &str = "1";
const INDEX_DIR: &str = "index";
const PG_XACT_DIR: &str = "pg_xact";
const PG_WAL_DIR: &str = "pg_wal";
const CATALOG_WAL_DIR: &str = "catalog";
const CONTROL_FILE: &str = "pg_control";

/// Identifier written into the control file of a catalog cluster.
const SYSTEM_IDENTIFIER: u64 = 0x5259_5354_454D_0001;

/// Order in which system relations are read at open.
///
/// `pg_am` comes first so `pg_class.relam` can be resolved, and namespaces
/// come before every schema-scoped object.
const LOAD_ORDER: &[Oid] = &[
    PG_AM_RELATION,
    PG_NAMESPACE_RELATION,
    PG_TABLESPACE_RELATION,
    PG_AUTHID_RELATION,
    PG_AUTH_MEMBERS_RELATION,
    PG_DATABASE_RELATION,
    PG_TYPE_RELATION,
    PG_CLASS_RELATION,
    PG_ATTRIBUTE_RELATION,
    PG_PROC_RELATION,
    PG_INDEX_RELATION,
    PG_INHERITS_RELATION,
    PG_PARTITIONED_TABLE_RELATION,
    PG_LANGUAGE_RELATION,
    PG_CONSTRAINT_RELATION,
    PG_DEPEND_RELATION,
    PG_ATTRDEF_RELATION,
    PG_SHDEPEND_RELATION,
    PG_SHDESCRIPTION_RELATION,
    PG_DESCRIPTION_RELATION,
    PG_STATISTIC_RELATION,
    PG_COLLATION_RELATION,
    PG_EXTENSION_RELATION,
    PG_ENUM_RELATION,
    PG_TRIGGER_RELATION,
    PG_REWRITE_RELATION,
    PG_POLICY_RELATION,
    PG_PUBLICATION_RELATION,
    PG_PUBLICATION_REL_RELATION,
    PG_PUBLICATION_NAMESPACE_RELATION,
    PG_SUBSCRIPTION_RELATION,
    PG_SUBSCRIPTION_REL_RELATION,
];

/// System relations that must contain at least one row in a valid cluster.
///
/// `pg_proc`, `pg_index` and `pg_constraint` may legitimately be empty.
const REQUIRED_NONEMPTY: &[Oid] = &[
    PG_AM_RELATION,
    PG_NAMESPACE_RELATION,
    PG_TABLESPACE_RELATION,
    PG_AUTHID_RELATION,
    PG_DATABASE_RELATION,
    PG_TYPE_RELATION,
    PG_CLASS_RELATION,
    PG_ATTRIBUTE_RELATION,
    PG_DEPEND_RELATION,
    PG_INDEX_RELATION,
];

/// A durable catalog backed by heap-stored system relations.
pub struct CatalogStore {
    root: PathBuf,
    catalog: Catalog,
    heaps: BTreeMap<Oid, HeapTable>,
    indexes: BTreeMap<Oid, BTreeIndex>,
    access_methods: BTreeMap<Oid, String>,
    manager: TransactionManager,
    meta: CatalogMeta,
    cache: CatalogCache,
    wal: WalWriter,
}

impl std::fmt::Debug for CatalogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogStore")
            .field("root", &self.root)
            .field("catalog", &self.catalog)
            .field("heaps", &self.heaps.keys().collect::<Vec<_>>())
            .field("indexes", &self.indexes.keys().collect::<Vec<_>>())
            .field("access_methods", &self.access_methods)
            .field("manager", &self.manager)
            .field("meta", &self.meta)
            .field("cache", &self.cache)
            .field("wal_lsn", &self.wal.write_lsn())
            .finish()
    }
}

impl CatalogStore {
    /// Creates a new catalog cluster under `root`.
    ///
    /// The directory is populated with the bootstrap catalog, written through
    /// the heap access method in one committed transaction, and the header is
    /// created with the resulting generation and allocator state.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] for filesystem or heap failures and
    /// [`CatalogError::Corrupt`] if bootstrap data cannot be encoded.
    pub fn create(root: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join(BASE_DIR).join(DATABASE_DIR))?;
        fs::create_dir_all(root.join(PG_WAL_DIR))?;
        let wal = WalWriter::create(Self::catalog_wal_dir_in(&root), WalConfig::default())?;
        ControlFile::new(SYSTEM_IDENTIFIER, DEFAULT_SEGMENT_SIZE, TimelineId::FIRST)
            .with_state(ControlFileState::Running)
            .write_atomic(root.join(CONTROL_FILE))?;

        let catalog = Catalog::bootstrap()?;
        let clog = rusty_mvcc::Clog::open(root.join(PG_XACT_DIR))?;
        let manager = TransactionManager::with_clog(TransactionId::FIRST_NORMAL, clog);
        let meta = CatalogMeta::new(
            catalog.oid_allocator().next_oid(),
            manager.next_xid().as_u32(),
        );
        let access_methods = ACCESS_METHODS
            .iter()
            .map(|method| (method.oid, method.name.to_owned()))
            .collect();
        let mut store = Self {
            root,
            catalog,
            heaps: BTreeMap::new(),
            indexes: BTreeMap::new(),
            access_methods,
            manager,
            meta,
            cache: CatalogCache::new(meta.generation),
            wal,
        };
        store.create_heaps()?;
        store.create_indexes()?;
        store.write_bootstrap_rows()?;
        Ok(store)
    }

    /// Opens an existing catalog cluster under `root` and runs boot recovery.
    ///
    /// Recovery reads the catalog WAL from the last checkpoint, aborts
    /// transactions that never committed, applies catalog redo, rebuilds
    /// indexes that disagree with their heaps and then reloads the in-memory
    /// catalog from the recovered heaps.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] when a relation, index or the commit
    /// log cannot be opened, and [`CatalogError::Corrupt`] when the header,
    /// the WAL or a stored row fails validation.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let root = root.as_ref().to_path_buf();
        let mut meta = read_meta(&root)?;
        let control = read_control(&root)?;
        let wal_dir = Self::catalog_wal_dir_in(&root);
        let naming = SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE)?;
        let wal_index = rusty_wal::scan_directory(&wal_dir, &naming)?;
        if meta.applied_lsn > wal_index.last_record_lsn().as_u64() {
            return Err(CatalogError::Corrupt(format!(
                "catalog header is ahead of the WAL: header applied LSN {}, last WAL record LSN {}",
                meta.applied_lsn,
                wal_index.last_record_lsn().as_u64()
            )));
        }

        let mut clog = rusty_mvcc::Clog::open(root.join(PG_XACT_DIR))?;
        let recovered = abort_in_progress_xids(&wal_dir, control.redo_lsn, &mut clog)?;
        if recovered.next_xid.as_u32() > meta.next_xid {
            meta.next_xid = recovered.next_xid.as_u32();
        }

        let mut heaps = BTreeMap::new();
        for definition in SYSTEM_RELATIONS {
            let path = Self::relation_path_in(&root, definition.oid);
            let heap = HeapTable::open(&path).map_err(|err| {
                CatalogError::Storage(format!(
                    "opening system relation {}: {err}",
                    definition.name
                ))
            })?;
            heap.enable_wal(
                root.join(PG_WAL_DIR)
                    .join(definition.oid.value().to_string()),
            )?;
            heaps.insert(definition.oid, heap);
        }
        let mut indexes = BTreeMap::new();
        for definition in SYSTEM_INDEXES {
            let path = crate::redo::system_index_path(&root, definition.oid);
            let index = BTreeIndex::open(&path).map_err(|err| {
                CatalogError::Storage(format!("opening system index {}: {err}", definition.name))
            })?;
            indexes.insert(definition.oid, index);
        }

        let next_xid = TransactionId::from_u32(meta.next_xid);
        let mut redo = CatalogRedo::new(root.clone(), heaps, indexes, meta, clog, next_xid);
        let mut reader = WalReader::open(
            &wal_dir,
            TimelineId::FIRST,
            DEFAULT_SEGMENT_SIZE,
            control.redo_lsn,
        )?;
        while let Some(record) = reader.next_record()? {
            redo.apply(&record)?;
        }
        redo.rebuild_inconsistent_indexes()?;
        let outcome = redo.finish();
        write_meta(&root, &outcome.meta)?;

        let (wal, _) = WalWriter::open(&wal_dir, WalConfig::default())?;
        let manager = TransactionManager::with_clog(
            TransactionId::from_u32(outcome.meta.next_xid),
            outcome.clog,
        );
        let mut store = Self {
            root,
            catalog: Catalog::new(),
            heaps: outcome.heaps,
            indexes: outcome.indexes,
            access_methods: BTreeMap::new(),
            manager,
            meta: outcome.meta,
            cache: CatalogCache::new(outcome.meta.generation),
            wal,
        };
        store.load()?;
        let next = store.catalog.oid_allocator().next_oid();
        if next != store.meta.next_oid {
            store.meta.next_oid = next;
            write_meta(&store.root, &store.meta)?;
        }
        Ok(store)
    }

    /// Returns the data-directory root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path of a system relation's heap file.
    pub fn relation_path(&self, oid: Oid) -> PathBuf {
        Self::relation_path_in(&self.root, oid)
    }

    fn relation_path_in(root: &Path, oid: Oid) -> PathBuf {
        root.join(BASE_DIR)
            .join(DATABASE_DIR)
            .join(oid.value().to_string())
    }

    fn wal_path(&self, oid: Oid) -> PathBuf {
        self.root.join(PG_WAL_DIR).join(oid.value().to_string())
    }

    fn catalog_wal_dir_in(root: &Path) -> PathBuf {
        root.join(PG_WAL_DIR).join(CATALOG_WAL_DIR)
    }

    /// Returns the catalog WAL directory.
    pub fn catalog_wal_dir(&self) -> PathBuf {
        Self::catalog_wal_dir_in(&self.root)
    }

    /// Returns the WAL write position.
    pub fn wal_lsn(&self) -> Lsn {
        self.wal.write_lsn()
    }

    /// Returns the control file path.
    pub fn control_path(&self) -> PathBuf {
        self.root.join(CONTROL_FILE)
    }

    /// Returns the path of a system index's B-tree file.
    pub fn index_path(&self, oid: Oid) -> PathBuf {
        Self::index_path_in(&self.root, oid)
    }

    fn index_path_in(root: &Path, oid: Oid) -> PathBuf {
        crate::redo::system_index_path(root, oid)
    }

    /// Creates the B-tree files of every system index.
    ///
    /// Storage is non-unique. Logical uniqueness is enforced by the catalog
    /// entries and by MVCC visibility, and a row rewrite can leave an old and
    /// a new entry for one key until the old tuple is cleaned up.
    fn create_indexes(&mut self) -> Result<(), CatalogError> {
        fs::create_dir_all(self.root.join(BASE_DIR).join(DATABASE_DIR).join(INDEX_DIR))?;
        for definition in SYSTEM_INDEXES {
            let path = Self::index_path_in(&self.root, definition.oid);
            let index = BTreeIndex::create(&path, false)?;
            self.indexes.insert(definition.oid, index);
        }
        Ok(())
    }

    /// Returns the in-memory catalog.
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Returns the catalog generation recorded in the header.
    pub fn generation(&self) -> u64 {
        self.meta.generation
    }

    /// Returns the next OID the allocator will hand out.
    pub fn next_oid(&self) -> Oid {
        self.meta.next_oid
    }

    /// Returns the next transaction id.
    pub fn next_xid(&self) -> u32 {
        self.meta.next_xid
    }

    /// Returns the access-method table loaded from `pg_am`.
    pub fn access_methods(&self) -> &BTreeMap<Oid, String> {
        &self.access_methods
    }

    /// Returns the syscache/relcache.
    pub fn cache(&self) -> &CatalogCache {
        &self.cache
    }

    /// Returns the cache counters.
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Allocates an OID and records it in the header before publishing it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::OutOfOids`] when the OID space is exhausted and
    /// [`CatalogError::Storage`] when the header cannot be written.
    pub fn allocate_oid(&mut self) -> Result<Oid, CatalogError> {
        let mut allocator = self.catalog.oid_allocator().clone();
        let oid = allocator.allocate()?;
        let next = allocator.next_oid();
        let mut meta = self.meta;
        meta.next_oid = next;
        write_meta(&self.root, &meta)?;
        self.catalog.reserve_oid(oid);
        self.meta = meta;
        Ok(oid)
    }

    /// Returns a cached relation, loading it from the catalog on a miss.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation does not exist.
    pub fn cached_relation(&mut self, oid: Oid) -> Result<Relation, CatalogError> {
        let cached = match self.cache.lookup(CacheKind::Relation, oid) {
            Some(CacheEntry::Relation(relation)) => Some(relation.clone()),
            _ => None,
        };
        if let Some(relation) = cached {
            return Ok(relation);
        }
        let relation = self.catalog.relation_by_oid(oid)?.clone();
        self.cache.insert(
            CacheKind::Relation,
            oid,
            CacheEntry::Relation(relation.clone()),
        );
        Ok(relation)
    }

    /// Returns a cached namespace, loading it from the catalog on a miss.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace does not exist.
    pub fn cached_namespace(&mut self, oid: Oid) -> Result<Namespace, CatalogError> {
        let cached = match self.cache.lookup(CacheKind::Namespace, oid) {
            Some(CacheEntry::Namespace(namespace)) => Some(namespace.clone()),
            _ => None,
        };
        if let Some(namespace) = cached {
            return Ok(namespace);
        }
        let namespace = self.catalog.namespace_by_oid(oid)?.clone();
        self.cache.insert(
            CacheKind::Namespace,
            oid,
            CacheEntry::Namespace(namespace.clone()),
        );
        Ok(namespace)
    }

    /// Returns a cached type, loading it from the catalog on a miss.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the type does not exist.
    pub fn cached_type(&mut self, oid: Oid) -> Result<TypeEntry, CatalogError> {
        let cached = match self.cache.lookup(CacheKind::TypeEntry, oid) {
            Some(CacheEntry::Type(entry)) => Some(entry.clone()),
            _ => None,
        };
        if let Some(entry) = cached {
            return Ok(entry);
        }
        let entry = self.catalog.type_by_oid(oid)?.clone();
        self.cache
            .insert(CacheKind::TypeEntry, oid, CacheEntry::Type(entry.clone()));
        Ok(entry)
    }

    /// Returns a cached attribute, loading it from the catalog on a miss.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation or attribute does
    /// not exist.
    pub fn cached_attribute(
        &mut self,
        relation: Oid,
        attnum: i16,
    ) -> Result<Attribute, CatalogError> {
        let key = CacheKey::OidAttnum(relation, attnum);
        let cached = match self.cache.lookup_key(PG_ATTRIBUTE_RELATION, &key) {
            Some(CacheEntry::Attribute(attribute)) => Some(attribute.clone()),
            _ => None,
        };
        if let Some(attribute) = cached {
            return Ok(attribute);
        }
        let attribute = self.catalog.attribute_by_number(relation, attnum)?.clone();
        self.cache.insert_key(
            PG_ATTRIBUTE_RELATION,
            key,
            CacheEntry::Attribute(attribute.clone()),
        );
        Ok(attribute)
    }

    /// Returns a full copy of the in-memory catalog.
    pub fn load_catalog(&self) -> Catalog {
        self.catalog.clone()
    }

    /// Returns a read-only handle to the current catalog state.
    ///
    /// The handle owns a snapshot, so it stays consistent while the store
    /// applies further DDL under `&mut self`.
    pub fn snapshot_handle(&self) -> CatalogSnapshotHandle {
        CatalogSnapshotHandle {
            catalog: Arc::new(self.catalog.clone()),
            generation: self.meta.generation,
        }
    }

    /// Resolves `key` through a system index's B-tree.
    ///
    /// Index entries are heap tuple identifiers; each one is fetched through
    /// MVCC, so entries left by aborted transactions are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown index,
    /// [`CatalogError::InvalidOperation`] for a malformed key, and
    /// [`CatalogError::Corrupt`] or [`CatalogError::Storage`] for index and
    /// heap failures.
    pub fn lookup_by_index(
        &mut self,
        index_name: &str,
        key: &[Datum],
    ) -> Result<Vec<ObjectAddress>, CatalogError> {
        let definition = system_index(index_name)
            .ok_or_else(|| CatalogError::NotFound(format!("system index \"{index_name}\"")))?;
        if key.len() != definition.columns.len() {
            return Err(CatalogError::InvalidOperation(format!(
                "index {} takes {} key columns, got {}",
                index_name,
                definition.columns.len(),
                key.len()
            )));
        }
        let encoded = crate::system::encode_index_key(key)?;
        let tids = {
            let index = self.indexes.get_mut(&definition.oid).ok_or_else(|| {
                CatalogError::Storage(format!("missing system index {}", definition.name))
            })?;
            index.search(&encoded)?
        };
        let snapshot = self.manager.snapshot();
        let current_xid = self.manager.current_xid();
        let heap = self.heaps.get(&definition.relation).ok_or_else(|| {
            CatalogError::Storage(format!(
                "missing system relation OID {}",
                definition.relation.value()
            ))
        })?;
        let clog = self.manager.clog();
        let mut result = Vec::new();
        for tid in tids {
            let heap_tid = decode_heap_tid(tid);
            let Some(tuple) = heap.fetch_visible(heap_tid, &snapshot, &clog, current_xid)? else {
                continue;
            };
            let row = CatalogRow::decode(definition.relation, &tuple.values, &self.access_methods)?;
            match &row {
                CatalogRow::Dependency(dependency) => match index_name {
                    "pg_depend_depender_index" => result.push(dependency.referenced),
                    "pg_depend_reference_index" => result.push(dependency.dependent),
                    _ => result.extend(row.object_addresses()),
                },
                _ => result.extend(row.object_addresses()),
            }
        }
        result.sort_unstable();
        result.dedup();
        Ok(result)
    }

    /// Runs the B-tree consistency check on every system index.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Corrupt`] when a B-tree invariant is violated.
    pub fn check_indexes(&mut self) -> Result<(), CatalogError> {
        for definition in SYSTEM_INDEXES {
            let index = self.indexes.get_mut(&definition.oid).ok_or_else(|| {
                CatalogError::Storage(format!("missing system index {}", definition.name))
            })?;
            index.check()?;
        }
        Ok(())
    }

    /// Computes and stores `pg_statistic` rows for a user relation from a
    /// sample of its rows.
    ///
    /// The executor supplies the sample. For every column this records the
    /// null fraction, the number of distinct values, a most-common-value list
    /// with frequencies and an equi-depth histogram.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown relation,
    /// [`CatalogError::InvalidOperation`] for a system relation and storage
    /// errors from the catalog writes.
    pub fn analyze_relation(
        &mut self,
        relation: Oid,
        sample: &[Vec<Datum>],
    ) -> Result<usize, CatalogError> {
        let entry = self.catalog.relation_by_oid(relation)?;
        if entry.is_system() {
            return Err(CatalogError::InvalidOperation(format!(
                "cannot analyze system relation \"{}\"",
                entry.name
            )));
        }
        let rows = statistics_rows(relation, sample)?;
        let count = rows.len();
        let mut transaction = self.transaction()?;
        transaction.replace_relation_statistics(relation, rows)?;
        transaction.commit()?;
        Ok(count)
    }

    /// Flushes every heap, persists the commit log and rewrites the header.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] when a flush or write fails.
    pub fn close(mut self) -> Result<(), CatalogError> {
        for heap in self.heaps.values() {
            heap.flush()?;
        }
        write_meta(&self.root, &self.meta)?;
        let manager = &mut self.manager;
        manager.checkpoint()?;
        Ok(())
    }

    /// Runs a catalog checkpoint.
    ///
    /// Flushes the catalog heaps, persists the commit log and the CRC header,
    /// then records the current WAL position as the redo LSN in the control
    /// file. Recovery after this point starts at the returned LSN.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] when a flush or write fails.
    pub fn checkpoint(&mut self) -> Result<CatalogCheckpoint, CatalogError> {
        for heap in self.heaps.values() {
            heap.flush()?;
        }
        write_meta(&self.root, &self.meta)?;
        self.manager.checkpoint()?;
        self.wal.flush()?;
        let redo_lsn = self.wal.write_lsn();
        ControlFile::new(SYSTEM_IDENTIFIER, DEFAULT_SEGMENT_SIZE, TimelineId::FIRST)
            .with_lsns(redo_lsn, redo_lsn)
            .with_state(ControlFileState::Running)
            .write_atomic(self.control_path())?;
        Ok(CatalogCheckpoint { redo_lsn })
    }

    fn create_heaps(&mut self) -> Result<(), CatalogError> {
        for definition in SYSTEM_RELATIONS {
            let path = Self::relation_path_in(&self.root, definition.oid);
            let heap = HeapTable::create(&path)?;
            heap.enable_wal(self.wal_path(definition.oid))?;
            self.heaps.insert(definition.oid, heap);
        }
        Ok(())
    }

    fn write_bootstrap_rows(&mut self) -> Result<(), CatalogError> {
        let rows = self.bootstrap_rows()?;
        let mut transaction = self.transaction()?;
        for row in rows {
            transaction.write_row(row)?;
        }
        transaction.commit()
    }

    fn bootstrap_rows(&self) -> Result<Vec<CatalogRow>, CatalogError> {
        let mut rows = Vec::new();
        for method in ACCESS_METHODS {
            rows.push(CatalogRow::AccessMethod {
                oid: method.oid,
                name: method.name.to_owned(),
                handler: method.handler,
                amtype: method.amtype,
            });
        }
        rows.extend(catalog_rows(&self.catalog)?);
        Ok(rows)
    }

    fn load(&mut self) -> Result<(), CatalogError> {
        // At open no transaction is running. Every normal xid below next_xid
        // falls inside the snapshot bounds, and an empty xip means the commit
        // log alone decides visibility.
        let snapshot = Snapshot::new(
            TransactionId::INVALID,
            self.manager.next_xid(),
            Vec::new(),
            CommandId::MAX,
        );
        for relation in LOAD_ORDER {
            let tuples = {
                let clog = self.manager.clog();
                let heap = self.heaps.get(relation).ok_or_else(|| {
                    CatalogError::Storage(format!(
                        "missing system relation OID {}",
                        relation.value()
                    ))
                })?;
                heap.scan(&snapshot, &clog, TransactionId::INVALID)?
            };
            if REQUIRED_NONEMPTY.contains(relation) && tuples.is_empty() {
                return Err(CatalogError::Corrupt(format!(
                    "system relation {} contains no rows",
                    crate::system::system_relation(*relation).map_or("unknown", |entry| entry.name)
                )));
            }
            for tuple in tuples {
                let row = CatalogRow::decode(*relation, &tuple.values, &self.access_methods)?;
                self.apply_row(row)?;
            }
        }
        let next = self.meta.next_oid.value();
        if next > 1 {
            self.catalog.reserve_oid(Oid::new(next - 1));
        }
        self.cache = CatalogCache::new(self.meta.generation);
        Ok(())
    }

    fn apply_row(&mut self, row: CatalogRow) -> Result<(), CatalogError> {
        match row {
            CatalogRow::Namespace(entry) => self.catalog.add_namespace(entry),
            CatalogRow::Relation(entry) => self.catalog.add_relation(entry),
            CatalogRow::Attribute {
                relation,
                attribute,
            } => self.catalog.add_attribute(relation, attribute),
            CatalogRow::Type(entry) => self.catalog.add_type(entry),
            CatalogRow::Function(entry) => self.catalog.add_function(entry),
            CatalogRow::Database(entry) => self.catalog.add_database(entry),
            CatalogRow::Role(entry) => self.catalog.add_role(entry),
            CatalogRow::AuthMember(entry) => self.catalog.add_auth_member(entry),
            CatalogRow::Index(entry) => self.catalog.add_index(entry),
            CatalogRow::Constraint(entry) => self.catalog.add_constraint(entry),
            CatalogRow::Dependency(entry) => self.catalog.add_dependency(entry),
            CatalogRow::AccessMethod { oid, name, .. } => {
                self.access_methods.insert(oid, name);
                Ok(())
            }
            CatalogRow::Aux(row) => {
                let attrdef = if row.catalog == PG_ATTRDEF_RELATION {
                    Some(attrdef_values(&row)?)
                } else {
                    None
                };
                self.catalog.add_aux_row(row)?;
                if let Some((relation, attnum, expression)) = attrdef {
                    self.catalog
                        .set_attribute_default(relation, attnum, Some(expression))?;
                }
                Ok(())
            }
        }
    }

    /// Starts a catalog transaction.
    ///
    /// The transaction stages a copy of the in-memory catalog. Dropping it
    /// without [`CatalogTransaction::commit`] aborts it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] when a transaction id cannot be
    /// assigned.
    pub fn transaction(&mut self) -> Result<CatalogTransaction<'_>, CatalogError> {
        let handle = self.manager.begin();
        let xid = self.manager.assign_xid(handle)?;
        let cid = self.manager.advance_command_id();
        let staged = self.catalog.clone();
        Ok(CatalogTransaction {
            store: self,
            handle,
            xid,
            cid,
            staged,
            invalidations: Vec::new(),
            dirty: BTreeSet::new(),
            member_deletes: Vec::new(),
            index_deletes: Vec::new(),
            finished: false,
        })
    }

    /// Creates a namespace durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::create_namespace`].
    pub fn create_namespace(&mut self, name: &str, owner: Oid) -> Result<Oid, CatalogError> {
        let mut transaction = self.transaction()?;
        let oid = transaction.create_namespace(name, owner)?;
        transaction.commit()?;
        Ok(oid)
    }

    /// Creates a relation durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::create_relation`].
    pub fn create_relation(
        &mut self,
        namespace: Oid,
        name: &str,
        relkind: RelKind,
        owner: Oid,
    ) -> Result<Oid, CatalogError> {
        let mut transaction = self.transaction()?;
        let oid = transaction.create_relation(namespace, name, relkind, owner)?;
        transaction.commit()?;
        Ok(oid)
    }

    /// Adds an attribute durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_attribute`].
    pub fn add_attribute(
        &mut self,
        relation: Oid,
        attribute: Attribute,
    ) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_attribute(relation, attribute)?;
        transaction.commit()
    }

    /// Drops an attribute durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::drop_attribute`].
    pub fn drop_attribute(&mut self, relation: Oid, attnum: i16) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.drop_attribute(relation, attnum)?;
        transaction.commit()
    }

    /// Drops a relation durably, including its attributes, indexes,
    /// constraints and dependency rows.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::drop_relation`].
    pub fn drop_relation(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.drop_relation(oid)?;
        transaction.commit()
    }

    /// Adds a type durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_type`].
    pub fn add_type(&mut self, entry: TypeEntry) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_type(entry)?;
        transaction.commit()
    }

    /// Adds a function durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_function`].
    pub fn add_function(&mut self, entry: FunctionEntry) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_function(entry)?;
        transaction.commit()
    }

    /// Creates a database durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::create_database`].
    pub fn create_database(&mut self, name: &str, owner: Oid) -> Result<Oid, CatalogError> {
        let mut transaction = self.transaction()?;
        let oid = transaction.create_database(name, owner)?;
        transaction.commit()?;
        Ok(oid)
    }

    /// Adds a role durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_role`].
    pub fn add_role(&mut self, entry: RoleEntry) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_role(entry)?;
        transaction.commit()
    }

    /// Adds an index durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_index`].
    pub fn add_index(&mut self, entry: IndexEntry) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_index(entry)?;
        transaction.commit()
    }

    /// Adds a constraint durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_constraint`].
    pub fn add_constraint(&mut self, entry: ConstraintEntry) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_constraint(entry)?;
        transaction.commit()
    }

    /// Records a dependency durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_dependency`].
    pub fn add_dependency(&mut self, dependency: Dependency) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_dependency(dependency)?;
        transaction.commit()
    }

    /// Plans a drop against the current catalog.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`crate::depend::plan_drop`].
    pub fn plan_drop(
        &self,
        address: ObjectAddress,
        behavior: DropBehavior,
    ) -> Result<DropPlan, CatalogError> {
        crate::depend::plan_drop(&self.catalog, address, behavior)
    }

    /// Applies a drop plan durably.
    ///
    /// The plan runs through the normal DDL path: staged catalog, WAL row and
    /// index records, CRC header, transaction commit and cache invalidation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when the plan cannot be applied or committed.
    pub fn apply_drop(&mut self, plan: &DropPlan) -> Result<DropReport, CatalogError> {
        let mut transaction = self.transaction()?;
        let report = transaction.apply_drop(plan)?;
        transaction.commit()?;
        Ok(report)
    }

    /// Applies a drop plan after checking that `role` owns every object or is
    /// a superuser.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::PermissionDenied`] (SQLSTATE `42501`) when the
    /// role lacks ownership, plus the errors of [`CatalogStore::apply_drop`].
    pub fn apply_drop_as(
        &mut self,
        role: Oid,
        plan: &DropPlan,
    ) -> Result<DropReport, CatalogError> {
        self.check_drop_ownership(role, plan)?;
        self.apply_drop(plan)
    }

    fn check_drop_ownership(&self, role: Oid, plan: &DropPlan) -> Result<(), CatalogError> {
        if self.catalog.is_superuser(role) {
            return Ok(());
        }
        let effective = self.catalog.effective_roles(role);
        for address in &plan.order {
            let Some(owner) = self.catalog.object_owner(*address) else {
                return Err(CatalogError::PermissionDenied(format!(
                    "must be owner of object {address}"
                )));
            };
            if owner != role && !effective.contains(&owner) {
                return Err(CatalogError::PermissionDenied(format!(
                    "must be owner of object {address}"
                )));
            }
        }
        Ok(())
    }

    /// Grants privileges on an object durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::grant_privilege`].
    pub fn grant_privilege(
        &mut self,
        grantor: Oid,
        grantee: Oid,
        object: ObjectAddress,
        privileges: Privileges,
    ) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.grant_privilege(grantor, grantee, object, privileges)?;
        transaction.commit()
    }

    /// Revokes privileges on an object durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::revoke_privilege`].
    pub fn revoke_privilege(
        &mut self,
        grantee: Oid,
        object: ObjectAddress,
        privileges: Privileges,
    ) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.revoke_privilege(grantee, object, privileges)?;
        transaction.commit()
    }

    /// Grants a role to a member durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::grant_role`].
    pub fn grant_role(&mut self, role: Oid, member: Oid) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.grant_role(role, member)?;
        transaction.commit()
    }

    /// Revokes a role from a member durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::revoke_role`].
    pub fn revoke_role(&mut self, role: Oid, member: Oid) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.revoke_role(role, member)?;
        transaction.commit()
    }

    /// Adds an auxiliary catalog row durably.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`CatalogTransaction::add_aux_row`].
    pub fn add_aux_row(&mut self, row: AuxRow) -> Result<(), CatalogError> {
        let mut transaction = self.transaction()?;
        transaction.add_aux_row(row)?;
        transaction.commit()
    }

    /// Applies a typed DDL request and returns the affected object OID.
    ///
    /// Operations that do not create an object return [`Oid::INVALID`].
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidOperation`] when `kind` and `payload` do
    /// not match, or any error the underlying DDL operation reports.
    pub fn apply_ddl(&mut self, kind: DdlKind, payload: DdlPayload) -> Result<Oid, CatalogError> {
        match (kind, payload) {
            (DdlKind::CreateNamespace, DdlPayload::Namespace(name, owner)) => {
                self.create_namespace(&name, owner)
            }
            (DdlKind::CreateRelation, DdlPayload::Relation(namespace, name, relkind, owner)) => {
                self.create_relation(namespace, &name, relkind, owner)
            }
            (DdlKind::AddAttribute, DdlPayload::Attribute(relation, attribute)) => {
                self.add_attribute(relation, attribute)?;
                Ok(Oid::INVALID)
            }
            (DdlKind::DropAttribute, DdlPayload::DropAttribute(relation, attnum)) => {
                self.drop_attribute(relation, attnum)?;
                Ok(Oid::INVALID)
            }
            (DdlKind::DropRelation, DdlPayload::DropRelation(oid)) => {
                self.drop_relation(oid)?;
                Ok(oid)
            }
            (DdlKind::AddType, DdlPayload::Type(entry)) => {
                let oid = entry.oid;
                self.add_type(entry)?;
                Ok(oid)
            }
            (DdlKind::AddFunction, DdlPayload::Function(entry)) => {
                let oid = entry.oid;
                self.add_function(entry)?;
                Ok(oid)
            }
            (DdlKind::CreateDatabase, DdlPayload::Database(name, owner)) => {
                self.create_database(&name, owner)
            }
            (DdlKind::AddRole, DdlPayload::Role(entry)) => {
                let oid = entry.oid;
                self.add_role(entry)?;
                Ok(oid)
            }
            (DdlKind::AddIndex, DdlPayload::Index(entry)) => {
                let oid = entry.oid;
                self.add_index(entry)?;
                Ok(oid)
            }
            (DdlKind::AddConstraint, DdlPayload::Constraint(entry)) => {
                let oid = entry.oid;
                self.add_constraint(entry)?;
                Ok(oid)
            }
            (DdlKind::AddDependency, DdlPayload::Dependency(dependency)) => {
                self.add_dependency(dependency)?;
                Ok(Oid::INVALID)
            }
            (DdlKind::AddAuxRow, DdlPayload::Aux(row)) => {
                let oid = row
                    .values
                    .first()
                    .and_then(datum_oid)
                    .unwrap_or(Oid::INVALID);
                self.add_aux_row(row)?;
                Ok(oid)
            }
            (DdlKind::Grant, DdlPayload::Grant(grantor, grantee, object, privileges)) => {
                self.grant_privilege(grantor, grantee, object, privileges)?;
                Ok(object.object)
            }
            (DdlKind::Revoke, DdlPayload::Revoke(grantee, object, privileges)) => {
                self.revoke_privilege(grantee, object, privileges)?;
                Ok(object.object)
            }
            (DdlKind::GrantRole, DdlPayload::GrantRole(role, member)) => {
                self.grant_role(role, member)?;
                Ok(member)
            }
            (DdlKind::RevokeRole, DdlPayload::RevokeRole(role, member)) => {
                self.revoke_role(role, member)?;
                Ok(member)
            }
            (DdlKind::Analyze, DdlPayload::Analyze(relation, sample)) => {
                self.analyze_relation(relation, &sample)?;
                Ok(relation)
            }
            (kind, payload) => Err(CatalogError::InvalidOperation(format!(
                "DDL kind {kind:?} does not accept payload {payload:?}"
            ))),
        }
    }
}

/// A catalog transaction that stages changes before publishing them.
///
/// Rows are written to the heap immediately under the transaction's xid; they
/// become visible to other snapshots only when [`CatalogTransaction::commit`]
/// marks the xid committed in the durable commit log. The staged catalog is
/// published only after that commit succeeds.
pub struct CatalogTransaction<'a> {
    store: &'a mut CatalogStore,
    handle: TransactionHandle,
    xid: TransactionId,
    cid: CommandId,
    staged: Catalog,
    invalidations: Vec<InvalidationMessage>,
    dirty: BTreeSet<ObjectAddress>,
    member_deletes: Vec<Oid>,
    index_deletes: Vec<(Oid, Vec<u8>, IndexTid)>,
    finished: bool,
}

impl CatalogTransaction<'_> {
    /// Returns the staged catalog.
    pub fn catalog(&self) -> &Catalog {
        &self.staged
    }

    /// Creates a namespace in the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown owner,
    /// [`CatalogError::Duplicate`] for an existing name and
    /// [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn create_namespace(&mut self, name: &str, owner: Oid) -> Result<Oid, CatalogError> {
        let oid = self.staged.create_namespace(name, owner)?;
        let namespace = self.staged.namespace_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Namespace(namespace))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_NAMESPACE_RELATION,
            CacheKey::Oid(oid),
        ));
        // A new namespace can change search_path resolution for every
        // schema-scoped object.
        self.invalidations
            .push(InvalidationMessage::all(PG_CLASS_RELATION));
        self.invalidations
            .push(InvalidationMessage::all(PG_TYPE_RELATION));
        self.invalidations
            .push(InvalidationMessage::all(PG_PROC_RELATION));
        Ok(oid)
    }

    /// Creates a relation in the staged catalog and writes its `pg_class`
    /// row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown namespace or owner,
    /// [`CatalogError::Duplicate`] for an existing name and
    /// [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn create_relation(
        &mut self,
        namespace: Oid,
        name: &str,
        relkind: RelKind,
        owner: Oid,
    ) -> Result<Oid, CatalogError> {
        let oid = self
            .staged
            .create_relation(namespace, name, relkind, owner)?;
        let relation = self.staged.relation_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Relation(relation))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_CLASS_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(oid)
    }

    /// Adds an attribute to a relation and writes its `pg_attribute` row.
    ///
    /// A default expression also creates a `pg_attrdef` row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown relation and
    /// [`CatalogError::Duplicate`] for a repeated column name or number.
    pub fn add_attribute(
        &mut self,
        relation: Oid,
        attribute: Attribute,
    ) -> Result<(), CatalogError> {
        let attnum = attribute.attnum;
        self.staged.add_attribute(relation, attribute)?;
        let stored = self.staged.attribute_by_number(relation, attnum)?.clone();
        let default_expr = stored.default_expr.clone();
        self.write_row(CatalogRow::Attribute {
            relation,
            attribute: stored,
        })?;
        self.invalidations.push(InvalidationMessage::key(
            PG_ATTRIBUTE_RELATION,
            CacheKey::OidAttnum(relation, attnum),
        ));
        if let Some(expression) = default_expr {
            let attrdef_oid = self.staged.allocate_oid()?;
            let row = AuxRow::new(
                PG_ATTRDEF_RELATION,
                vec![
                    oid_datum(attrdef_oid),
                    oid_datum(relation),
                    rusty_types::Datum::Int2(attnum),
                    rusty_types::Datum::Text(expression),
                ],
            )?;
            self.staged.add_aux_row(row.clone())?;
            self.write_row(CatalogRow::Aux(row))?;
            self.invalidations
                .push(InvalidationMessage::all(PG_ATTRDEF_RELATION));
        }
        Ok(())
    }

    /// Marks an attribute dropped and replaces its row with a dropped
    /// tombstone.
    ///
    /// The matching `pg_attrdef` row is deleted.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown relation or
    /// attribute number.
    pub fn drop_attribute(&mut self, relation: Oid, attnum: i16) -> Result<(), CatalogError> {
        let mut attribute = self.staged.attribute_by_number(relation, attnum)?.clone();
        self.staged.drop_attribute(relation, attnum)?;
        attribute.dropped = true;
        self.delete_matching(PG_ATTRIBUTE_RELATION, |row| {
            row.is_attribute_of(relation, attnum)
        })?;
        self.write_row(CatalogRow::Attribute {
            relation,
            attribute,
        })?;
        let attrdef_key = [oid_datum(relation), rusty_types::Datum::Int2(attnum)];
        let _ = self
            .staged
            .remove_aux_row(PG_ATTRDEF_RELATION, &attrdef_key);
        self.delete_matching(PG_ATTRDEF_RELATION, |row| {
            matches!(
                row,
                CatalogRow::Aux(aux)
                    if aux.values.get(1) == Some(&attrdef_key[0])
                        && aux.values.get(2) == Some(&attrdef_key[1])
            )
        })?;
        self.invalidations.push(InvalidationMessage::key(
            PG_ATTRIBUTE_RELATION,
            CacheKey::OidAttnum(relation, attnum),
        ));
        self.invalidations
            .push(InvalidationMessage::all(PG_ATTRDEF_RELATION));
        Ok(())
    }

    /// Drops a relation and deletes its dependent catalog rows.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown relation.
    pub fn drop_relation(&mut self, oid: Oid) -> Result<(), CatalogError> {
        self.staged.drop_relation(oid)?;
        for relation in [
            PG_CLASS_RELATION,
            PG_ATTRIBUTE_RELATION,
            PG_INDEX_RELATION,
            PG_CONSTRAINT_RELATION,
            PG_DEPEND_RELATION,
            PG_ATTRDEF_RELATION,
        ] {
            self.delete_matching(relation, |row| match row {
                CatalogRow::Aux(aux) => {
                    aux.catalog == PG_ATTRDEF_RELATION
                        && aux.values.get(1).and_then(crate::system::datum_oid) == Some(oid)
                }
                other => other.references_relation(oid),
            })?;
        }
        self.invalidations.push(InvalidationMessage::key(
            PG_CLASS_RELATION,
            CacheKey::Oid(oid),
        ));
        for catalog in [
            PG_ATTRIBUTE_RELATION,
            PG_INDEX_RELATION,
            PG_CONSTRAINT_RELATION,
            PG_DEPEND_RELATION,
            PG_ATTRDEF_RELATION,
        ] {
            self.invalidations.push(InvalidationMessage::all(catalog));
        }
        Ok(())
    }

    /// Adds a type to the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_type`].
    pub fn add_type(&mut self, entry: TypeEntry) -> Result<(), CatalogError> {
        let oid = entry.oid;
        self.staged.add_type(entry)?;
        let stored = self.staged.type_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Type(stored))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_TYPE_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(())
    }

    /// Adds a function to the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_function`].
    pub fn add_function(&mut self, entry: FunctionEntry) -> Result<(), CatalogError> {
        let oid = entry.oid;
        self.staged.add_function(entry)?;
        let stored = self.staged.function_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Function(stored))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_PROC_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(())
    }

    /// Creates a database in the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::create_database`].
    pub fn create_database(&mut self, name: &str, owner: Oid) -> Result<Oid, CatalogError> {
        let oid = self.staged.create_database(name, owner)?;
        let stored = self.staged.database_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Database(stored))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_DATABASE_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(oid)
    }

    /// Adds a role to the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_role`].
    pub fn add_role(&mut self, entry: RoleEntry) -> Result<(), CatalogError> {
        let oid = entry.oid;
        self.staged.add_role(entry)?;
        let stored = self.staged.role_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Role(stored))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_AUTHID_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(())
    }

    /// Adds an index to the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_index`].
    pub fn add_index(&mut self, entry: IndexEntry) -> Result<(), CatalogError> {
        let oid = entry.oid;
        self.staged.add_index(entry)?;
        let stored = self.staged.index_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Index(stored))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_INDEX_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(())
    }

    /// Adds a constraint to the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_constraint`].
    pub fn add_constraint(&mut self, entry: ConstraintEntry) -> Result<(), CatalogError> {
        let oid = entry.oid;
        self.staged.add_constraint(entry)?;
        let stored = self.staged.constraint_by_oid(oid)?.clone();
        self.write_row(CatalogRow::Constraint(stored))?;
        self.invalidations.push(InvalidationMessage::key(
            PG_CONSTRAINT_RELATION,
            CacheKey::Oid(oid),
        ));
        Ok(())
    }

    /// Records a dependency in the staged catalog and writes its row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_dependency`].
    pub fn add_dependency(&mut self, dependency: Dependency) -> Result<(), CatalogError> {
        self.staged.add_dependency(dependency)?;
        self.write_row(CatalogRow::Dependency(dependency))?;
        self.invalidations
            .push(InvalidationMessage::all(PG_DEPEND_RELATION));
        Ok(())
    }

    /// Grants privileges on an object and rewrites its catalog row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the object has no ACL.
    pub fn grant_privilege(
        &mut self,
        grantor: Oid,
        grantee: Oid,
        object: ObjectAddress,
        privileges: Privileges,
    ) -> Result<(), CatalogError> {
        self.staged
            .grant_privilege(grantor, grantee, object, privileges)?;
        self.dirty.insert(object);
        self.invalidations.push(InvalidationMessage::key(
            object.class,
            CacheKey::Oid(object.object),
        ));
        Ok(())
    }

    /// Revokes privileges on an object.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the object has no ACL.
    pub fn revoke_privilege(
        &mut self,
        grantee: Oid,
        object: ObjectAddress,
        privileges: Privileges,
    ) -> Result<(), CatalogError> {
        self.staged.revoke_privilege(grantee, object, privileges)?;
        self.dirty.insert(object);
        self.invalidations.push(InvalidationMessage::key(
            object.class,
            CacheKey::Oid(object.object),
        ));
        Ok(())
    }

    /// Grants role `role` to `member`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::grant_role`].
    pub fn grant_role(&mut self, role: Oid, member: Oid) -> Result<(), CatalogError> {
        if let Some(entry) = self.staged.grant_role(role, member)? {
            self.write_row(CatalogRow::AuthMember(entry))?;
            self.invalidations.push(InvalidationMessage::key(
                PG_AUTH_MEMBERS_RELATION,
                CacheKey::Oid(entry.oid),
            ));
        }
        Ok(())
    }

    /// Revokes role `role` from `member`.
    ///
    /// The `pg_auth_members` row is deleted when the transaction commits.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::revoke_role`].
    pub fn revoke_role(&mut self, role: Oid, member: Oid) -> Result<(), CatalogError> {
        if let Some(entry) = self.staged.revoke_role(role, member)? {
            self.member_deletes.push(entry.oid);
            self.invalidations.push(InvalidationMessage::key(
                PG_AUTH_MEMBERS_RELATION,
                CacheKey::Oid(entry.oid),
            ));
        }
        Ok(())
    }

    /// Adds an auxiliary catalog row.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_aux_row`].
    pub fn add_aux_row(&mut self, row: AuxRow) -> Result<(), CatalogError> {
        let catalog = row.catalog;
        self.staged.add_aux_row(row.clone())?;
        self.write_row(CatalogRow::Aux(row))?;
        self.invalidations.push(InvalidationMessage::all(catalog));
        Ok(())
    }

    /// Replaces the auxiliary row with the same natural key.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_aux_row`].
    pub fn replace_aux_row(&mut self, row: AuxRow) -> Result<(), CatalogError> {
        let catalog = row.catalog;
        let key = row.key()?;
        if self.staged.aux_row_by_key(catalog, &key).is_ok() {
            self.delete_matching(catalog, |existing| {
                matches!(
                    existing,
                    CatalogRow::Aux(aux) if aux.key().ok().as_deref() == Some(key.as_slice())
                )
            })?;
            self.staged.remove_aux_row_by_key(catalog, &key)?;
        }
        self.staged.add_aux_row(row.clone())?;
        self.write_row(CatalogRow::Aux(row))?;
        self.invalidations.push(InvalidationMessage::all(catalog));
        Ok(())
    }

    /// Replaces every `pg_statistic` row of `relation` with `rows`.
    ///
    /// Statistics for columns that are no longer present are removed, matching
    /// a fresh `ANALYZE` of the whole relation.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::add_aux_row`].
    pub fn replace_relation_statistics(
        &mut self,
        relation: Oid,
        rows: Vec<AuxRow>,
    ) -> Result<(), CatalogError> {
        let stale: Vec<Vec<u8>> = self
            .staged
            .aux_rows(PG_STATISTIC_RELATION)
            .filter(|row| row.values.first().and_then(datum_oid) == Some(relation))
            .map(AuxRow::key)
            .collect::<Result<_, _>>()?;
        for key in &stale {
            self.staged
                .remove_aux_row_by_key(PG_STATISTIC_RELATION, key)?;
        }
        self.delete_matching(PG_STATISTIC_RELATION, |row| {
            matches!(
                row,
                CatalogRow::Aux(aux)
                    if aux.values.first().and_then(datum_oid) == Some(relation)
            )
        })?;
        for row in rows {
            self.add_aux_row(row)?;
        }
        Ok(())
    }

    fn rewrite_object(&mut self, object: ObjectAddress) -> Result<(), CatalogError> {
        match object.class {
            PG_CLASS_RELATION => {
                let entry = self.staged.relation_by_oid(object.object)?.clone();
                self.replace_row(
                    PG_CLASS_RELATION,
                    |row| matches!(row, CatalogRow::Relation(relation) if relation.oid == object.object),
                    CatalogRow::Relation(entry),
                )
            }
            PG_ATTRIBUTE_RELATION => {
                let attnum = i16::try_from(object.sub_id)
                    .map_err(|_| CatalogError::NotFound(format!("attribute {}", object.sub_id)))?;
                let attribute = self
                    .staged
                    .attribute_by_number(object.object, attnum)?
                    .clone();
                self.replace_row(
                    PG_ATTRIBUTE_RELATION,
                    |row| row.is_attribute_of(object.object, attnum),
                    CatalogRow::Attribute {
                        relation: object.object,
                        attribute,
                    },
                )
            }
            PG_NAMESPACE_RELATION => {
                let entry = self.staged.namespace_by_oid(object.object)?.clone();
                self.replace_row(
                    PG_NAMESPACE_RELATION,
                    |row| matches!(row, CatalogRow::Namespace(namespace) if namespace.oid == object.object),
                    CatalogRow::Namespace(entry),
                )
            }
            PG_DATABASE_RELATION => {
                let entry = self.staged.database_by_oid(object.object)?.clone();
                self.replace_row(
                    PG_DATABASE_RELATION,
                    |row| matches!(row, CatalogRow::Database(database) if database.oid == object.object),
                    CatalogRow::Database(entry),
                )
            }
            PG_PROC_RELATION => {
                let entry = self.staged.function_by_oid(object.object)?.clone();
                self.replace_row(
                    PG_PROC_RELATION,
                    |row| matches!(row, CatalogRow::Function(function) if function.oid == object.object),
                    CatalogRow::Function(entry),
                )
            }
            other => Err(CatalogError::InvalidOperation(format!(
                "ACLs are not stored for catalog OID {}",
                other.value()
            ))),
        }
    }

    fn replace_row(
        &mut self,
        relation: Oid,
        matches: impl FnMut(&CatalogRow) -> bool,
        row: CatalogRow,
    ) -> Result<(), CatalogError> {
        self.delete_matching(relation, matches)?;
        self.write_row(row)
    }

    /// Stages a drop plan and writes its row and index removals.
    ///
    /// The plan is first applied to the staged catalog. Every object address
    /// is recorded in the WAL, then each system relation is reconciled with
    /// the staged result: vanished rows are deleted, changed rows replaced.
    /// MVCC makes the whole set atomic at commit.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when the plan cannot be applied or a heap or
    /// index write fails.
    pub fn apply_drop(&mut self, plan: &DropPlan) -> Result<DropReport, CatalogError> {
        self.staged.apply_drop(plan)?;
        for address in &plan.order {
            self.append_record(CatalogRecord::DropObject { address: *address })?;
        }
        let expected = grouped_catalog_rows(&self.staged)?;
        let relations: Vec<Oid> = SYSTEM_RELATIONS
            .iter()
            .map(|relation| relation.oid)
            .filter(|oid| *oid != PG_AM_RELATION)
            .collect();
        for relation in relations {
            let empty = BTreeMap::new();
            let wanted = expected.get(&relation).unwrap_or(&empty);
            self.reconcile_rows(relation, wanted)?;
        }
        Ok(DropReport {
            dropped: plan.order.clone(),
        })
    }

    /// Reconciles one system relation's heap with the expected row set.
    fn reconcile_rows(
        &mut self,
        relation: Oid,
        expected: &BTreeMap<Vec<u8>, CatalogRow>,
    ) -> Result<(), CatalogError> {
        let snapshot = self.store.manager.snapshot();
        let current_xid = self.store.manager.current_xid();
        let tuples = {
            let clog = self.store.manager.clog();
            let heap = self.store.heaps.get(&relation).ok_or_else(|| {
                CatalogError::Storage(format!("missing system relation OID {}", relation.value()))
            })?;
            heap.scan(&snapshot, &clog, current_xid)?
        };
        let mut seen = BTreeSet::new();
        for tuple in tuples {
            let row = CatalogRow::decode(relation, &tuple.values, &self.store.access_methods)?;
            let key = row.natural_key()?;
            seen.insert(key.clone());
            let wanted = expected.get(&key);
            let replace = match wanted {
                Some(wanted) => wanted.encode()? != tuple.values,
                None => true,
            };
            if !replace || tuple.header.has_xmax() {
                continue;
            }
            self.append_record(CatalogRecord::RowDelete {
                catalog: relation,
                key,
            })?;
            let heap = self.store.heaps.get(&relation).ok_or_else(|| {
                CatalogError::Storage(format!("missing system relation OID {}", relation.value()))
            })?;
            if heap.delete(tuple.tid, self.xid, self.cid)? {
                self.defer_index_delete(relation, &tuple.values, tuple.tid)?;
                self.push_row_invalidation(&row);
            }
            if let Some(wanted) = wanted {
                self.write_row(wanted.clone())?;
            }
        }
        for (key, wanted) in expected {
            if !seen.contains(key) {
                self.write_row(wanted.clone())?;
            }
        }
        Ok(())
    }

    /// Adds an invalidation message for a catalog row.
    fn push_row_invalidation(&mut self, row: &CatalogRow) {
        let catalog = row.relation_oid();
        let key = match row {
            CatalogRow::Namespace(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Relation(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Attribute {
                relation,
                attribute,
            } => CacheKey::OidAttnum(*relation, attribute.attnum),
            CatalogRow::Type(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Function(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Database(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Role(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::AuthMember(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Index(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Constraint(entry) => CacheKey::Oid(entry.oid),
            CatalogRow::Dependency(_) => {
                self.invalidations.push(InvalidationMessage::all(catalog));
                return;
            }
            CatalogRow::AccessMethod { oid, .. } => CacheKey::Oid(*oid),
            CatalogRow::Aux(aux) => match aux.key() {
                Ok(key) => CacheKey::Bytes(key),
                Err(_) => {
                    self.invalidations.push(InvalidationMessage::all(catalog));
                    return;
                }
            },
        };
        self.invalidations
            .push(InvalidationMessage::key(catalog, key));
    }

    fn write_row(&mut self, row: CatalogRow) -> Result<(), CatalogError> {
        let relation = row.relation_oid();
        let values = row.encode()?;
        let key = row.natural_key()?;
        let header = HeapTupleHeader::new(self.xid, self.cid);
        let tuple = rusty_heap::encode_tuple(&header, &values)?;
        self.append_record(CatalogRecord::RowInsert {
            catalog: relation,
            key,
            tuple,
        })?;
        let heap = self.store.heaps.get(&relation).ok_or_else(|| {
            CatalogError::Storage(format!("missing system relation OID {}", relation.value()))
        })?;
        let tid = heap.insert(header, &values)?;
        self.index_row(relation, &values, tid)
    }

    /// Appends one catalog WAL record and makes it durable.
    ///
    /// The record is flushed before the caller writes the heap or index page it
    /// describes, which is the write-ahead ordering rule.
    fn append_record(&mut self, record: CatalogRecord) -> Result<Lsn, CatalogError> {
        let lsn = self.store.wal.append(
            self.xid.as_u32(),
            CATALOG_RMID,
            record.kind(),
            &record.encode(),
        )?;
        self.store.wal.flush()?;
        Ok(lsn)
    }

    /// Adds the row's entries to every system index defined on its relation.
    fn index_row(
        &mut self,
        relation: Oid,
        values: &[Datum],
        tid: HeapTid,
    ) -> Result<(), CatalogError> {
        for definition in SYSTEM_INDEXES
            .iter()
            .filter(|definition| definition.relation == relation)
        {
            let key = encode_system_index_key(definition, values)?;
            let index_tid = encode_heap_tid(tid);
            self.append_record(CatalogRecord::IndexInsert {
                index: definition.oid,
                key: key.clone(),
                tid: index_tid.raw(),
            })?;
            let index = self.store.indexes.get_mut(&definition.oid).ok_or_else(|| {
                CatalogError::Storage(format!("missing system index {}", definition.name))
            })?;
            let _inserted = index.insert(&key, index_tid)?;
        }
        Ok(())
    }

    /// Queues index-entry removal for a tuple that is being deleted.
    ///
    /// Entries are removed only after the transaction commits, so an abort
    /// leaves the index pointing at the still-visible tuple.
    fn defer_index_delete(
        &mut self,
        relation: Oid,
        values: &[Datum],
        tid: HeapTid,
    ) -> Result<(), CatalogError> {
        for definition in SYSTEM_INDEXES
            .iter()
            .filter(|definition| definition.relation == relation)
        {
            let key = encode_system_index_key(definition, values)?;
            self.index_deletes
                .push((definition.oid, key, encode_heap_tid(tid)));
        }
        Ok(())
    }

    fn delete_matching(
        &mut self,
        relation: Oid,
        mut matches: impl FnMut(&CatalogRow) -> bool,
    ) -> Result<usize, CatalogError> {
        let snapshot = self.store.manager.snapshot();
        let current_xid = self.store.manager.current_xid();
        let tuples = {
            let clog = self.store.manager.clog();
            let heap = self.store.heaps.get(&relation).ok_or_else(|| {
                CatalogError::Storage(format!("missing system relation OID {}", relation.value()))
            })?;
            heap.scan(&snapshot, &clog, current_xid)?
        };
        let mut deleted = 0;
        for tuple in tuples {
            let row = CatalogRow::decode(relation, &tuple.values, &self.store.access_methods)?;
            if !matches(&row) || tuple.header.has_xmax() {
                continue;
            }
            let key = row.natural_key()?;
            self.append_record(CatalogRecord::RowDelete {
                catalog: relation,
                key,
            })?;
            let heap = self.store.heaps.get(&relation).ok_or_else(|| {
                CatalogError::Storage(format!("missing system relation OID {}", relation.value()))
            })?;
            if heap.delete(tuple.tid, self.xid, self.cid)? {
                self.defer_index_delete(relation, &tuple.values, tuple.tid)?;
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Commits the transaction, records the metadata in the WAL and publishes
    /// the staged catalog.
    ///
    /// The commit-log record is made durable before the metadata WAL record,
    /// so a crash can leave an unused OID gap but never a committed row that
    /// the header does not cover. Index deletions are logged and applied after
    /// the staged catalog is published.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] when the WAL, header or commit log
    /// cannot be written.
    pub fn commit(mut self) -> Result<(), CatalogError> {
        let member_deletes = std::mem::take(&mut self.member_deletes);
        let dirty = std::mem::take(&mut self.dirty);
        if !dirty.is_empty() || !member_deletes.is_empty() {
            // A subsequent command id makes rows written earlier in this
            // transaction visible to the delete and rewrite scans, so each
            // object is touched exactly once.
            self.cid = self.store.manager.advance_command_id();
            for oid in member_deletes {
                self.delete_matching(
                    PG_AUTH_MEMBERS_RELATION,
                    |row| matches!(row, CatalogRow::AuthMember(entry) if entry.oid == oid),
                )?;
            }
            for object in dirty {
                self.rewrite_object(object)?;
            }
        }

        let mut meta = self.store.meta;
        meta.generation = meta.generation.wrapping_add(1);
        meta.next_oid = self.staged.oid_allocator().next_oid();
        meta.next_xid = self.store.manager.next_xid().as_u32();

        self.store.manager.commit(self.handle)?;
        self.store.manager.checkpoint()?;

        let root_oids: Vec<Oid> = SYSTEM_RELATIONS
            .iter()
            .map(|relation| relation.oid)
            .collect();
        let lsn = self.append_record(CatalogRecord::Meta { meta, root_oids })?;
        meta.applied_lsn = lsn.as_u64();
        write_meta(&self.store.root, &meta)?;

        self.store.meta = meta;
        self.store.catalog = std::mem::take(&mut self.staged);
        let invalidations = std::mem::take(&mut self.invalidations);
        self.store.cache.invalidate(meta.generation, &invalidations);
        self.finished = true;

        let deletes = std::mem::take(&mut self.index_deletes);
        for (index_oid, key, tid) in deletes {
            self.append_record(CatalogRecord::IndexDelete {
                index: index_oid,
                key: key.clone(),
                tid: tid.raw(),
            })?;
            if let Some(index) = self.store.indexes.get_mut(&index_oid) {
                match index.delete(&key, tid) {
                    Ok(_) | Err(rusty_index::IndexError::NotFound) => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(())
    }

    /// Aborts the transaction and discards the staged catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Storage`] when the commit log cannot be
    /// updated.
    pub fn abort(mut self) -> Result<(), CatalogError> {
        self.store.manager.abort(self.handle)?;
        self.store.manager.checkpoint()?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for CatalogTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.store.manager.abort(self.handle);
            let _ = self.store.manager.checkpoint();
        }
    }
}

/// A read-only catalog view held by a server while DDL runs under a lock.
///
/// The handle owns a snapshot of the catalog and the generation it was taken
/// at. Because DDL requires `&mut CatalogStore`, a handle never observes a
/// half-applied change.
#[derive(Clone, Debug)]
pub struct CatalogSnapshotHandle {
    catalog: Arc<Catalog>,
    generation: u64,
}

impl CatalogSnapshotHandle {
    /// Returns the snapshot's catalog.
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Returns the generation the snapshot was taken at.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// The kind of DDL request accepted by [`CatalogStore::apply_ddl`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DdlKind {
    /// Create a namespace.
    CreateNamespace,
    /// Create a relation.
    CreateRelation,
    /// Add an attribute to a relation.
    AddAttribute,
    /// Drop an attribute from a relation.
    DropAttribute,
    /// Drop a relation and its dependent rows.
    DropRelation,
    /// Add a type.
    AddType,
    /// Add a function.
    AddFunction,
    /// Create a database.
    CreateDatabase,
    /// Add a role.
    AddRole,
    /// Add an index.
    AddIndex,
    /// Add a constraint.
    AddConstraint,
    /// Record a dependency.
    AddDependency,
    /// Add an auxiliary catalog row.
    AddAuxRow,
    /// Grant privileges on an object.
    Grant,
    /// Revoke privileges on an object.
    Revoke,
    /// Grant a role to a member.
    GrantRole,
    /// Revoke a role from a member.
    RevokeRole,
    /// Analyze a relation from a row sample.
    Analyze,
}

/// The payload of a [`CatalogStore::apply_ddl`] request.
///
/// Each variant documents the tuple fields it carries.
#[derive(Clone, Debug, PartialEq)]
pub enum DdlPayload {
    /// `(name, owner)` for [`DdlKind::CreateNamespace`].
    Namespace(String, Oid),
    /// `(namespace, name, relkind, owner)` for [`DdlKind::CreateRelation`].
    Relation(Oid, String, RelKind, Oid),
    /// `(relation, attribute)` for [`DdlKind::AddAttribute`].
    Attribute(Oid, Attribute),
    /// `(relation, attnum)` for [`DdlKind::DropAttribute`].
    DropAttribute(Oid, i16),
    /// `(relation)` for [`DdlKind::DropRelation`].
    DropRelation(Oid),
    /// A type entry for [`DdlKind::AddType`].
    Type(TypeEntry),
    /// A function entry for [`DdlKind::AddFunction`].
    Function(FunctionEntry),
    /// `(name, owner)` for [`DdlKind::CreateDatabase`].
    Database(String, Oid),
    /// A role entry for [`DdlKind::AddRole`].
    Role(RoleEntry),
    /// An index entry for [`DdlKind::AddIndex`].
    Index(IndexEntry),
    /// A constraint entry for [`DdlKind::AddConstraint`].
    Constraint(ConstraintEntry),
    /// A dependency row for [`DdlKind::AddDependency`].
    Dependency(Dependency),
    /// An auxiliary row for [`DdlKind::AddAuxRow`].
    Aux(AuxRow),
    /// `(grantor, grantee, object, privileges)` for [`DdlKind::Grant`].
    Grant(Oid, Oid, ObjectAddress, Privileges),
    /// `(grantee, object, privileges)` for [`DdlKind::Revoke`].
    Revoke(Oid, ObjectAddress, Privileges),
    /// `(role, member)` for [`DdlKind::GrantRole`].
    GrantRole(Oid, Oid),
    /// `(role, member)` for [`DdlKind::RevokeRole`].
    RevokeRole(Oid, Oid),
    /// `(relation, sample rows)` for [`DdlKind::Analyze`].
    Analyze(Oid, Vec<Vec<Datum>>),
}

/// The result of a catalog checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogCheckpoint {
    redo_lsn: Lsn,
}

impl CatalogCheckpoint {
    /// Returns the redo LSN written to the control file.
    pub fn redo_lsn(&self) -> Lsn {
        self.redo_lsn
    }
}

/// Reads the control file, defaulting to a zero redo LSN when it is absent.
fn read_control(root: &Path) -> Result<ControlFile, CatalogError> {
    let path = root.join(CONTROL_FILE);
    if path.exists() {
        Ok(ControlFile::read(&path)?)
    } else {
        Ok(ControlFile::new(
            SYSTEM_IDENTIFIER,
            DEFAULT_SEGMENT_SIZE,
            TimelineId::FIRST,
        ))
    }
}

/// Collects every system-catalog row represented by `catalog`.
fn catalog_rows(catalog: &Catalog) -> Result<Vec<CatalogRow>, CatalogError> {
    let mut rows = Vec::new();
    rows.extend(catalog.namespaces().cloned().map(CatalogRow::Namespace));
    rows.extend(catalog.roles().cloned().map(CatalogRow::Role));
    rows.extend(catalog.auth_members().copied().map(CatalogRow::AuthMember));
    rows.extend(catalog.databases().cloned().map(CatalogRow::Database));
    rows.extend(catalog.types().cloned().map(CatalogRow::Type));
    for relation in catalog.relations() {
        for attribute in &relation.columns {
            rows.push(CatalogRow::Attribute {
                relation: relation.oid,
                attribute: attribute.clone(),
            });
        }
        rows.push(CatalogRow::Relation(relation.clone()));
    }
    rows.extend(catalog.functions().cloned().map(CatalogRow::Function));
    rows.extend(catalog.indexes().cloned().map(CatalogRow::Index));
    rows.extend(catalog.constraints().cloned().map(CatalogRow::Constraint));
    rows.extend(
        catalog
            .dependency_rows()
            .copied()
            .map(CatalogRow::Dependency),
    );
    rows.extend(catalog.aux_rows_all().cloned().map(CatalogRow::Aux));
    Ok(rows)
}

/// Groups catalog rows by system relation and natural key.
fn grouped_catalog_rows(
    catalog: &Catalog,
) -> Result<BTreeMap<Oid, BTreeMap<Vec<u8>, CatalogRow>>, CatalogError> {
    let mut grouped: BTreeMap<Oid, BTreeMap<Vec<u8>, CatalogRow>> = BTreeMap::new();
    for row in catalog_rows(catalog)? {
        let relation = row.relation_oid();
        let key = row.natural_key()?;
        grouped.entry(relation).or_default().insert(key, row);
    }
    Ok(grouped)
}

/// Extracts `(relation, attnum, default expression)` from a `pg_attrdef` row.
fn attrdef_values(row: &AuxRow) -> Result<(Oid, i16, String), CatalogError> {
    let relation = row
        .values
        .get(1)
        .and_then(datum_oid)
        .ok_or_else(|| CatalogError::Corrupt("pg_attrdef.adrelid is not an OID".into()))?;
    let attnum = match row.values.get(2) {
        Some(Datum::Int2(value)) => *value,
        _ => {
            return Err(CatalogError::Corrupt(
                "pg_attrdef.adnum is not an int2".into(),
            ));
        }
    };
    let expression = match row.values.get(3) {
        Some(Datum::Text(value)) => value.clone(),
        _ => {
            return Err(CatalogError::Corrupt("pg_attrdef.adbin is not text".into()));
        }
    };
    Ok((relation, attnum, expression))
}

/// Builds `pg_statistic` rows for every column of a sample.
fn statistics_rows(relation: Oid, sample: &[Vec<Datum>]) -> Result<Vec<AuxRow>, CatalogError> {
    if sample.is_empty() {
        return Ok(Vec::new());
    }
    let row_count = sample.len();
    let width = sample.iter().map(Vec::len).max().unwrap_or(0);
    let mut rows = Vec::new();
    for column in 0..width {
        let mut nulls = 0usize;
        let mut groups: BTreeMap<String, (Datum, usize)> = BTreeMap::new();
        let mut ordered: Vec<(String, Datum)> = Vec::new();
        for row in sample {
            match row.get(column) {
                Some(value) if !value.is_null() => {
                    let text = value.to_string();
                    groups
                        .entry(text.clone())
                        .or_insert_with(|| (value.clone(), 0))
                        .1 += 1;
                    ordered.push((text, value.clone()));
                }
                _ => nulls += 1,
            }
        }
        let null_fraction = nulls as f32 / row_count as f32;
        let distinct = groups.len() as f32;

        let mut mcv: Vec<(String, usize, Datum)> = groups
            .into_iter()
            .map(|(text, (value, count))| (text, count, value))
            .collect();
        mcv.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        mcv.truncate(10);
        let mcv_values = mcv
            .iter()
            .map(|(_, _, value)| value.to_string())
            .collect::<Vec<_>>()
            .join("\u{1f}");
        let mcv_frequencies = mcv
            .iter()
            .map(|(_, count, _)| format!("{:.6}", *count as f64 / row_count as f64))
            .collect::<Vec<_>>()
            .join(" ");

        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        let histogram: Vec<String> = if ordered.len() >= 2 {
            (0..=10)
                .map(|step| {
                    let position = step * (ordered.len() - 1) / 10;
                    ordered[position].1.to_string()
                })
                .collect()
        } else {
            Vec::new()
        };
        let histogram_values = histogram.join("\u{1f}");
        let average_width = if ordered.is_empty() {
            0
        } else {
            ordered.iter().map(|(text, _)| text.len()).sum::<usize>() / ordered.len()
        };
        let attnum = i16::try_from(column + 1).map_err(|_| {
            CatalogError::InvalidOperation(
                "pg_statistic cannot represent more than i16::MAX columns".into(),
            )
        })?;
        let stakind2 = if histogram.is_empty() { 0 } else { 2 };
        let values = vec![
            oid_datum(relation),
            Datum::Int2(attnum),
            Datum::Bool(false),
            Datum::Float4(null_fraction),
            Datum::Int4(i32::try_from(average_width).unwrap_or(i32::MAX)),
            Datum::Float4(distinct),
            Datum::Int2(1),
            Datum::Int2(stakind2),
            Datum::Text(mcv_frequencies),
            Datum::Text(mcv_values),
            Datum::Text(String::new()),
            Datum::Text(histogram_values),
        ];
        rows.push(AuxRow::new(PG_STATISTIC_RELATION, values)?);
    }
    Ok(rows)
}
