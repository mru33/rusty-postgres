//! In-memory system catalog and bootstrap definitions for Rusty PostgreSQL.
//!
//! PostgreSQL keeps its metadata in ordinary tables (`pg_class`, `pg_type`,
//! `pg_attribute`, ...) and caches rows in the "syscache". This crate starts
//! with the metadata model itself: typed entries for namespaces, relations and
//! attributes, types, functions, constraints, indexes, databases and roles,
//! held in a single [`Catalog`] container.
//!
//! * [`catalog`] owns the container, OID allocation and name/search-path
//!   lookups.
//! * [`oid`] defines the [`Oid`] newtype, PostgreSQL's well-known OIDs and the
//!   wraparound-aware [`OidAllocator`].
//! * [`name`] implements PostgreSQL identifier folding, quoting, validation
//!   and 63-byte truncation.
//! * [`relation`], [`type_entry`], [`function`], [`constraint`], [`index`],
//!   [`database`], [`role`], [`namespace`], [`depend`] and [`acl`] define the
//!   individual catalog entry types.
//! * [`Catalog::bootstrap`] populates an empty cluster with the fixed rows
//!   PostgreSQL's `initdb` would create (schema-only system relations, core
//!   types, default roles and databases).
//!
//! ## No MVCC yet
//!
//! The catalog is a single mutable in-memory image and exposes no `Snapshot`
//! parameter. Readers take `&self` and writers `&mut self`, so a thread never
//! sees a torn update. When catalog rows move into system tables carrying
//! `xmin`/`xmax`, a `CatalogSnapshot` built from an MVCC snapshot will wrap
//! this container and filter rows by visibility; syscache invalidation will
//! sit on the same boundary. Lookups return borrowed entries from owned maps,
//! so the wrapper can materialize a visible subset without changing call
//! sites.
//!
//! ## Current gaps
//!
//! The bootstrap defines *definitions*, not stored rows: there is no heap or
//! columnar storage of `pg_class` tuples yet, no syscache or invalidation
//! messages, and no real `aclitem[]` evaluation (ACLs are owner-only
//! placeholders). Relation row types, functions, operators and `pg_attrdef`
//! entries are likewise not bootstrapped yet.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod acl;
mod bootstrap;
pub mod catalog;
pub mod constraint;
pub mod database;
pub mod depend;
pub mod error;
pub mod function;
pub mod index;
pub mod name;
pub mod namespace;
pub mod oid;
pub mod relation;
pub mod role;
pub mod type_entry;

pub use acl::{AclPlaceholder, Privilege};
pub use catalog::{Catalog, DEFAULT_SEARCH_PATH};
pub use constraint::{ConstraintEntry, ConstraintKind};
pub use database::{DatabaseEntry, ENCODING_UTF8};
pub use depend::{Dependency, DependencyKind, ObjectAddress};
pub use error::CatalogError;
pub use function::{FunctionEntry, FunctionKind, Volatility};
pub use index::IndexEntry;
pub use name::{Ident, MAX_IDENTIFIER_BYTES, NAMEDATALEN, truncate_identifier};
pub use namespace::Namespace;
pub use oid::{
    BOOTSTRAP_SUPERUSER, FIRST_BOOTSTRAP_OBJECT_ID, FIRST_NORMAL_OBJECT_ID, OID_ACLITEM,
    OID_ACLITEM_ARRAY, OID_ANY, OID_BPCHAR, OID_CID, OID_INT2VECTOR, OID_OIDVECTOR,
    OID_PG_NODE_TREE, OID_RECORD, OID_TEXT_ARRAY, OID_UNKNOWN, OID_VARCHAR, OID_VOID, OID_XID,
    OID_XID8, Oid, OidAllocator, PG_AM_RELATION, PG_ATTRIBUTE_RELATION, PG_AUTHID_RELATION,
    PG_CATALOG_NAMESPACE, PG_CLASS_RELATION, PG_CONSTRAINT_RELATION, PG_DATABASE_OWNER_ROLE,
    PG_DATABASE_RELATION, PG_DEPEND_RELATION, PG_INDEX_RELATION, PG_NAMESPACE_RELATION,
    PG_PROC_RELATION, PG_TOAST_NAMESPACE, PG_TYPE_RELATION, POSTGRES_DATABASE, PUBLIC_NAMESPACE,
    TEMPLATE0_DATABASE, TEMPLATE1_DATABASE,
};
pub use relation::{Attribute, Persistence, RelKind, Relation, RelationOptions};
pub use role::RoleEntry;
pub use type_entry::{TypeCategory, TypeEntry};
