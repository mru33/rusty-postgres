//! System catalog and durable catalog storage for Rusty PostgreSQL.
//!
//! PostgreSQL keeps its metadata in ordinary tables (`pg_class`, `pg_type`,
//! `pg_attribute`, ...) and caches rows in the "syscache". This crate provides
//! both layers:
//!
//! * [`catalog`] is the in-memory metadata model: typed entries for
//!   namespaces, relations and attributes, types, functions, constraints,
//!   indexes, databases and roles, held in a [`Catalog`] with OID allocation
//!   and name/`search_path` lookups.
//! * [`system`] defines the heap-backed system relation schemas and the row
//!   codec that maps entries to tuples.
//! * [`store`] is the durable layer: [`CatalogStore`] loads every system
//!   relation into memory at open and runs DDL through
//!   [`CatalogTransaction`]s that write heap rows, commit through the MVCC
//!   commit log, and only then publish the in-memory change.
//! * [`cache`] is the OID-keyed syscache/relcache invalidated by a generation
//!   counter.
//! * [`meta`] is the CRC-checked catalog header holding the generation, next
//!   OID and next transaction id.
//! * [`oid`] defines the [`Oid`] newtype, PostgreSQL's well-known OIDs and the
//!   wraparound-aware [`OidAllocator`].
//! * [`name`] implements PostgreSQL identifier folding, quoting, validation
//!   and 63-byte truncation.
//!
//! The individual entry types live in [`relation`], [`type_entry`],
//! [`function`], [`constraint`], [`index`], [`database`], [`role`],
//! [`namespace`], [`depend`] and [`acl`].
//!
//! ## Durability
//!
//! A cluster directory contains `base/1/<relation OID>` heap files, B-tree
//! index files under `base/1/index/`, the `pg_xact` commit log, per-relation
//! heap WAL under `pg_wal/<relation OID>`, the catalog WAL under
//! `pg_wal/catalog`, the `catalog.meta` header and the `pg_control` checkpoint
//! file.
//!
//! Every logical catalog change (row insert, row delete, index entry and
//! metadata update) is written to the catalog WAL before the page it
//! describes. [`CatalogStore::open`] replays that WAL from the checkpoint
//! recorded in `pg_control`, marks transactions left in progress as aborted,
//! repairs a stale header from the newest metadata record, rebuilds indexes
//! that disagree with their heaps, and then loads the catalog through an MVCC
//! snapshot. [`CatalogStore::checkpoint`] flushes the heaps and advances the
//! redo LSN. The header is checksummed and written atomically.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod acl;
mod bootstrap;
pub mod cache;
pub mod catalog;
pub mod constraint;
pub mod database;
pub mod depend;
pub mod error;
pub mod function;
pub mod index;
pub mod introspect;
pub mod meta;
pub mod name;
pub mod namespace;
pub mod oid;
pub mod redo;
pub mod relation;
pub mod role;
pub mod statistics;
pub mod store;
pub mod system;
pub mod type_entry;

pub use acl::{ALL_PRIVILEGES, Acl, AclItem, PUBLIC, Privilege, Privileges};
pub use cache::{CacheEntry, CacheKey, CacheKind, CacheStats, CatalogCache, InvalidationMessage};
pub use catalog::{Catalog, DEFAULT_SEARCH_PATH};
pub use constraint::{ConstraintEntry, ConstraintKind, ForeignKeyAction};
pub use database::{DatabaseEntry, ENCODING_UTF8};
pub use depend::{
    Dependency, DependencyKind, DropBehavior, DropPlan, DropReport, ObjectAddress, plan_drop,
};
pub use error::CatalogError;
pub use function::{FunctionEntry, FunctionKind, Volatility};
pub use index::{IndexColumnOption, IndexEntry};
pub use introspect::{
    ColumnDescription, ConstraintDescription, IndexDescription, RelationDescription,
};
pub use meta::{CATALOG_META_FILE, CatalogMeta};
pub use name::{Ident, MAX_IDENTIFIER_BYTES, NAMEDATALEN, quote_ident, truncate_identifier};
pub use namespace::Namespace;
pub use oid::{
    BOOTSTRAP_SUPERUSER, BRIN_AM, BTREE_AM, COLUMNAR_AM, FIRST_BOOTSTRAP_OBJECT_ID,
    FIRST_NORMAL_OBJECT_ID, GIN_AM, HEAP_AM, INFORMATION_SCHEMA_NAMESPACE, OID_ACLITEM,
    OID_ACLITEM_ARRAY, OID_ANY, OID_BPCHAR, OID_CID, OID_INT2VECTOR, OID_OIDVECTOR,
    OID_PG_NODE_TREE, OID_RECORD, OID_TEXT_ARRAY, OID_UNKNOWN, OID_VARCHAR, OID_VOID, OID_XID,
    OID_XID8, Oid, OidAllocator, PG_AM_RELATION, PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION,
    PG_AUTH_MEMBERS_RELATION, PG_AUTHID_RELATION, PG_CATALOG_NAMESPACE, PG_CLASS_RELATION,
    PG_COLLATION_RELATION, PG_CONSTRAINT_RELATION, PG_DATABASE_OWNER_ROLE, PG_DATABASE_RELATION,
    PG_DEPEND_RELATION, PG_DESCRIPTION_RELATION, PG_ENUM_RELATION, PG_EXTENSION_RELATION,
    PG_INDEX_RELATION, PG_INHERITS_RELATION, PG_LANGUAGE_RELATION, PG_NAMESPACE_RELATION,
    PG_PARTITIONED_TABLE_RELATION, PG_POLICY_RELATION, PG_PROC_RELATION,
    PG_PUBLICATION_NAMESPACE_RELATION, PG_PUBLICATION_REL_RELATION, PG_PUBLICATION_RELATION,
    PG_REWRITE_RELATION, PG_SHDEPEND_RELATION, PG_SHDESCRIPTION_RELATION, PG_STATISTIC_RELATION,
    PG_SUBSCRIPTION_REL_RELATION, PG_SUBSCRIPTION_RELATION, PG_TABLESPACE_RELATION,
    PG_TOAST_NAMESPACE, PG_TRIGGER_RELATION, PG_TYPE_RELATION, POSTGRES_DATABASE, PUBLIC_NAMESPACE,
    TEMPLATE0_DATABASE, TEMPLATE1_DATABASE,
};
pub use redo::{
    CATALOG_INDEX_DELETE, CATALOG_INDEX_INSERT, CATALOG_META, CATALOG_RMID, CATALOG_ROW_DELETE,
    CATALOG_ROW_INSERT, CATALOG_ROW_UPDATE, CatalogRecord, CatalogRedo, CatalogRedoOutcome,
    abort_in_progress_xids,
};
pub use relation::{
    Attribute, PartitionBound, PartitionBoundValue, PartitionKey, PartitionKeyColumn,
    PartitionStrategy, Persistence, RelKind, Relation, RelationOptions,
};
pub use role::{AuthMemberEntry, RoleEntry, RoleMembershipOptions};
pub use statistics::{ColumnStatistics, MAX_COMMON_VALUES, RelationStatistics};
pub use store::{
    CatalogCheckpoint, CatalogSnapshotHandle, CatalogStore, CatalogTransaction, DdlKind, DdlPayload,
};
pub use system::{
    ACCESS_METHODS, AUX_CATALOGS, AccessMethod, AuxCatalog, AuxRow, CatalogRow, SYSTEM_INDEXES,
    SYSTEM_RELATIONS, SystemColumn, SystemIndex, SystemRelation, access_method_name,
    access_method_oid, aux_catalog, datum_oid, encode_index_key, oid_datum, system_index,
    system_index_by_oid, system_relation, system_relation_width, type_length,
};
pub use type_entry::{TypeCategory, TypeEntry};
