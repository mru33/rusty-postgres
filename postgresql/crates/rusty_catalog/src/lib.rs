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
//! A cluster directory contains `base/1/<relation OID>` heap files, the
//! `pg_xact` commit log, per-relation WAL under `pg_wal/<relation OID>` and the
//! `catalog.meta` header. Heap rows carry MVCC headers, so a row written by an
//! aborted or crashed transaction is never loaded: [`CatalogStore::open`]
//! scans with a snapshot and consults the durable commit log. The header is
//! checksummed and written atomically.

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
pub mod meta;
pub mod name;
pub mod namespace;
pub mod oid;
pub mod relation;
pub mod role;
pub mod store;
pub mod system;
pub mod type_entry;

pub use acl::{ALL_PRIVILEGES, Acl, AclItem, PUBLIC, Privilege, Privileges};
pub use cache::{CacheEntry, CacheKey, CacheKind, CacheStats, CatalogCache, InvalidationMessage};
pub use catalog::{Catalog, DEFAULT_SEARCH_PATH};
pub use constraint::{ConstraintEntry, ConstraintKind};
pub use database::{DatabaseEntry, ENCODING_UTF8};
pub use depend::{Dependency, DependencyKind, ObjectAddress};
pub use error::CatalogError;
pub use function::{FunctionEntry, FunctionKind, Volatility};
pub use index::IndexEntry;
pub use meta::{CATALOG_META_FILE, CatalogMeta};
pub use name::{Ident, MAX_IDENTIFIER_BYTES, NAMEDATALEN, truncate_identifier};
pub use namespace::Namespace;
pub use oid::{
    BOOTSTRAP_SUPERUSER, BTREE_AM, COLUMNAR_AM, FIRST_BOOTSTRAP_OBJECT_ID, FIRST_NORMAL_OBJECT_ID,
    HEAP_AM, OID_ACLITEM, OID_ACLITEM_ARRAY, OID_ANY, OID_BPCHAR, OID_CID, OID_INT2VECTOR,
    OID_OIDVECTOR, OID_PG_NODE_TREE, OID_RECORD, OID_TEXT_ARRAY, OID_UNKNOWN, OID_VARCHAR,
    OID_VOID, OID_XID, OID_XID8, Oid, OidAllocator, PG_AM_RELATION, PG_ATTRDEF_RELATION,
    PG_ATTRIBUTE_RELATION, PG_AUTH_MEMBERS_RELATION, PG_AUTHID_RELATION, PG_CATALOG_NAMESPACE,
    PG_CLASS_RELATION, PG_COLLATION_RELATION, PG_CONSTRAINT_RELATION, PG_DATABASE_OWNER_ROLE,
    PG_DATABASE_RELATION, PG_DEPEND_RELATION, PG_DESCRIPTION_RELATION, PG_ENUM_RELATION,
    PG_EXTENSION_RELATION, PG_INDEX_RELATION, PG_NAMESPACE_RELATION, PG_POLICY_RELATION,
    PG_PROC_RELATION, PG_PUBLICATION_RELATION, PG_REWRITE_RELATION, PG_SHDEPEND_RELATION,
    PG_STATISTIC_RELATION, PG_SUBSCRIPTION_RELATION, PG_TOAST_NAMESPACE, PG_TRIGGER_RELATION,
    PG_TYPE_RELATION, POSTGRES_DATABASE, PUBLIC_NAMESPACE, TEMPLATE0_DATABASE, TEMPLATE1_DATABASE,
};
pub use relation::{Attribute, Persistence, RelKind, Relation, RelationOptions};
pub use role::RoleEntry;
pub use store::{CatalogSnapshotHandle, CatalogStore, CatalogTransaction, DdlKind, DdlPayload};
pub use system::{
    ACCESS_METHODS, AUX_CATALOGS, AuxCatalog, AuxRow, CatalogRow, SYSTEM_INDEXES, SYSTEM_RELATIONS,
    SystemColumn, SystemIndex, SystemRelation, access_method_name, access_method_oid, aux_catalog,
    datum_oid, encode_index_key, oid_datum, system_index, system_index_by_oid, system_relation,
    system_relation_width,
};
pub use type_entry::{TypeCategory, TypeEntry};
