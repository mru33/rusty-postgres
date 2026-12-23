//! The syscache/relcache for catalog entries.
//!
//! Entries are keyed by the OID of the system catalog they came from and a
//! typed [`CacheKey`]. Committed DDL changes publish
//! [`InvalidationMessage`]s: a message either drops one key from one catalog
//! or every entry of that catalog. The generation counter mirrors the durable
//! catalog generation and is bumped once per invalidation batch, so consumers
//! can cheaply detect whether anything changed before inspecting entries.

use std::collections::HashMap;

use crate::constraint::ConstraintEntry;
use crate::database::DatabaseEntry;
use crate::function::FunctionEntry;
use crate::index::IndexEntry;
use crate::namespace::Namespace;
use crate::oid::{
    Oid, PG_AUTHID_RELATION, PG_CLASS_RELATION, PG_CONSTRAINT_RELATION, PG_DATABASE_RELATION,
    PG_INDEX_RELATION, PG_NAMESPACE_RELATION, PG_PROC_RELATION, PG_TYPE_RELATION,
};
use crate::relation::Attribute;
use crate::relation::Relation;
use crate::role::RoleEntry;
use crate::type_entry::TypeEntry;

/// The catalog a cached entry came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CacheKind {
    /// A `pg_namespace` entry.
    Namespace,
    /// A `pg_class` entry.
    Relation,
    /// A `pg_type` entry.
    TypeEntry,
    /// A `pg_proc` entry.
    Function,
    /// A `pg_index` entry.
    Index,
    /// A `pg_constraint` entry.
    Constraint,
    /// A `pg_database` entry.
    Database,
    /// A `pg_authid` entry.
    Role,
}

impl CacheKind {
    /// Returns the OID of the system catalog backing this cache.
    pub const fn catalog_oid(self) -> Oid {
        match self {
            Self::Namespace => PG_NAMESPACE_RELATION,
            Self::Relation => PG_CLASS_RELATION,
            Self::TypeEntry => PG_TYPE_RELATION,
            Self::Function => PG_PROC_RELATION,
            Self::Index => PG_INDEX_RELATION,
            Self::Constraint => PG_CONSTRAINT_RELATION,
            Self::Database => PG_DATABASE_RELATION,
            Self::Role => PG_AUTHID_RELATION,
        }
    }
}

/// The key of a cached entry inside one system catalog.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CacheKey {
    /// A single OID (the usual catalog primary key).
    Oid(Oid),
    /// A relation OID and attribute number (`pg_attribute`).
    OidAttnum(Oid, i16),
    /// A name (`pg_namespace.nspname`, `pg_class.relname`, ...).
    Name(String),
    /// A namespace OID and a name (`pg_type.typname`, `pg_class.relname`).
    OidName(Oid, String),
    /// An opaque key for auxiliary catalogs.
    Bytes(Vec<u8>),
}

/// One invalidation message, shaped like PostgreSQL's shared invalidation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidationMessage {
    /// Catalog the message applies to.
    pub catalog: Oid,
    /// The affected key, or `None` to drop every entry of the catalog.
    pub key: Option<CacheKey>,
}

impl InvalidationMessage {
    /// Invalidates every entry of `catalog`.
    pub const fn all(catalog: Oid) -> Self {
        Self { catalog, key: None }
    }

    /// Invalidates one key of `catalog`.
    pub fn key(catalog: Oid, key: CacheKey) -> Self {
        Self {
            catalog,
            key: Some(key),
        }
    }
}

/// A cached catalog entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheEntry {
    /// A cached namespace.
    Namespace(Namespace),
    /// A cached relation.
    Relation(Relation),
    /// A cached attribute.
    Attribute(Attribute),
    /// A cached type.
    Type(TypeEntry),
    /// A cached function.
    Function(FunctionEntry),
    /// A cached index.
    Index(IndexEntry),
    /// A cached constraint.
    Constraint(ConstraintEntry),
    /// A cached database.
    Database(DatabaseEntry),
    /// A cached role.
    Role(RoleEntry),
}

/// Counters reported by [`CatalogCache::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Successful lookups.
    pub hits: u64,
    /// Lookups that found nothing.
    pub misses: u64,
    /// Number of entries currently cached.
    pub entries: usize,
    /// Generation the cache contents belong to.
    pub generation: u64,
}

/// An OID-keyed catalog cache tagged with a generation counter.
#[derive(Clone, Debug)]
pub struct CatalogCache {
    generation: u64,
    entries: HashMap<(Oid, CacheKey), CacheEntry>,
    hits: u64,
    misses: u64,
}

impl CatalogCache {
    /// Creates an empty cache for `generation`.
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            entries: HashMap::new(),
            hits: 0,
            misses: 0,
        }
    }

    /// Returns the generation the cache contents belong to.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the cache counters.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits,
            misses: self.misses,
            entries: self.entries.len(),
            generation: self.generation,
        }
    }

    /// Looks up an entry by cache kind and OID.
    pub fn lookup(&mut self, kind: CacheKind, oid: Oid) -> Option<&CacheEntry> {
        self.lookup_key(kind.catalog_oid(), &CacheKey::Oid(oid))
    }

    /// Looks up an entry by catalog OID and key.
    pub fn lookup_key(&mut self, catalog: Oid, key: &CacheKey) -> Option<&CacheEntry> {
        match self.entries.get(&(catalog, key.clone())) {
            Some(entry) => {
                self.hits += 1;
                Some(entry)
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// Inserts an entry under a cache kind and OID.
    pub fn insert(&mut self, kind: CacheKind, oid: Oid, entry: CacheEntry) {
        self.insert_key(kind.catalog_oid(), CacheKey::Oid(oid), entry);
    }

    /// Inserts an entry under a catalog OID and key.
    pub fn insert_key(&mut self, catalog: Oid, key: CacheKey, entry: CacheEntry) {
        self.entries.insert((catalog, key), entry);
    }

    /// Applies invalidation messages and adopts `generation`.
    ///
    /// Returns the number of entries dropped. The generation is set even when
    /// no entry matched, which is the fast path consumers use to notice that
    /// the catalog changed.
    pub fn invalidate(&mut self, generation: u64, messages: &[InvalidationMessage]) -> usize {
        self.generation = generation;
        if messages.is_empty() {
            return 0;
        }
        let before = self.entries.len();
        self.entries.retain(|(catalog, key), _| {
            !messages.iter().any(|message| {
                message.catalog == *catalog
                    && message.key.as_ref().is_none_or(|wanted| wanted == key)
            })
        });
        before - self.entries.len()
    }

    /// Drops every entry and adopts `generation`.
    pub fn invalidate_all(&mut self, generation: u64) {
        self.entries.clear();
        self.generation = generation;
    }

    /// Returns the number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when nothing is cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
