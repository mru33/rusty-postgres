//! The in-memory [`Catalog`] container and its lookup APIs.
//!
//! The catalog owns every metadata object of a cluster: namespaces,
//! relations and their attributes, types, functions, constraints, indexes,
//! databases, roles, dependency rows and the OID allocator. Lookups by name
//! apply PostgreSQL identifier folding and, for schema-scoped objects,
//! `search_path` resolution.
//!
//! ## MVCC
//!
//! The in-memory container is a single image: writers take `&mut self` and
//! readers `&self`. Durable changes go through [`crate::CatalogStore`], which
//! writes heap rows carrying transaction headers and commits them through the
//! MVCC commit log. On open, rows are scanned through a snapshot, so rows from
//! aborted or uncommitted transactions are never loaded.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusty_types::Datum;

use crate::acl::{Acl, PUBLIC, Privilege, Privileges};
use crate::constraint::ConstraintEntry;
use crate::database::DatabaseEntry;
use crate::depend::{Dependency, ObjectAddress};
use crate::error::CatalogError;
use crate::function::FunctionEntry;
use crate::index::IndexEntry;
use crate::name::Ident;
use crate::namespace::Namespace;
use crate::oid::{
    Oid, OidAllocator, PG_ATTRDEF_RELATION, PG_ATTRIBUTE_RELATION, PG_AUTHID_RELATION,
    PG_CLASS_RELATION, PG_CONSTRAINT_RELATION, PG_DATABASE_RELATION, PG_INDEX_RELATION,
    PG_NAMESPACE_RELATION, PG_PROC_RELATION, PG_TYPE_RELATION,
};
use crate::relation::{Attribute, PartitionBound, PartitionKey, RelKind, Relation};
use crate::role::{AuthMemberEntry, RoleEntry, RoleMembershipOptions};
use crate::statistics::RelationStatistics;
use crate::system::{AuxRow, datum_oid, encode_index_key, system_index};
use crate::type_entry::TypeEntry;

/// The default `search_path`: `pg_catalog` followed by `public`.
///
/// `pg_catalog` is always searched first even when it is absent from the
/// path, matching PostgreSQL.
pub const DEFAULT_SEARCH_PATH: &[&str] = &["pg_catalog", "public"];

/// The catalog of one cluster, held entirely in memory.
///
/// Construct an empty catalog with [`Catalog::new`] or a fully bootstrapped
/// one with [`Catalog::bootstrap`]. All maps are keyed by OID and iterate in
/// OID order, which keeps metadata output deterministic.
#[derive(Clone, Debug)]
pub struct Catalog {
    namespaces: BTreeMap<Oid, Namespace>,
    namespace_names: HashMap<String, Oid>,
    relations: BTreeMap<Oid, Relation>,
    relation_names: HashMap<Oid, HashMap<String, Oid>>,
    types: BTreeMap<Oid, TypeEntry>,
    type_names: HashMap<Oid, HashMap<String, Oid>>,
    composite_fields: BTreeMap<Oid, Vec<(String, Oid)>>,
    declared_types: BTreeMap<(Oid, i16), Oid>,
    functions: BTreeMap<Oid, FunctionEntry>,
    function_names: HashMap<Oid, HashMap<String, Vec<Oid>>>,
    constraints: BTreeMap<Oid, ConstraintEntry>,
    indexes: BTreeMap<Oid, IndexEntry>,
    databases: BTreeMap<Oid, DatabaseEntry>,
    database_names: HashMap<String, Oid>,
    roles: BTreeMap<Oid, RoleEntry>,
    role_names: HashMap<String, Oid>,
    auth_members: BTreeMap<Oid, AuthMemberEntry>,
    auth_member_keys: HashMap<(Oid, Oid), Oid>,
    aux: BTreeMap<(Oid, Vec<u8>), AuxRow>,
    dependencies: Vec<Dependency>,
    relation_statistics: BTreeMap<Oid, RelationStatistics>,
    oid_allocator: OidAllocator,
    search_path: Vec<String>,
}

impl Catalog {
    /// Creates an empty catalog with the default `search_path`.
    pub fn new() -> Self {
        Self {
            namespaces: BTreeMap::new(),
            namespace_names: HashMap::new(),
            relations: BTreeMap::new(),
            relation_names: HashMap::new(),
            types: BTreeMap::new(),
            type_names: HashMap::new(),
            composite_fields: BTreeMap::new(),
            declared_types: BTreeMap::new(),
            functions: BTreeMap::new(),
            function_names: HashMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            databases: BTreeMap::new(),
            database_names: HashMap::new(),
            roles: BTreeMap::new(),
            role_names: HashMap::new(),
            auth_members: BTreeMap::new(),
            auth_member_keys: HashMap::new(),
            aux: BTreeMap::new(),
            dependencies: Vec::new(),
            relation_statistics: BTreeMap::new(),
            oid_allocator: OidAllocator::new(),
            search_path: DEFAULT_SEARCH_PATH
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
        }
    }

    /// Creates a catalog populated with the bootstrap definitions of an
    /// empty cluster: `pg_catalog`, `pg_toast` and `public` namespaces, the
    /// core types, the core system relations (schema only), the default
    /// roles and databases, and their `pg_depend` rows.
    ///
    /// # Errors
    ///
    /// Returns an error only if the built-in bootstrap definitions are
    /// internally inconsistent, which would be a bug.
    pub fn bootstrap() -> Result<Self, CatalogError> {
        let mut catalog = Self::new();
        crate::bootstrap::populate(&mut catalog)?;
        Ok(catalog)
    }

    // -----------------------------------------------------------------------
    // OIDs and search path
    // -----------------------------------------------------------------------

    /// Returns the OID allocator.
    pub fn oid_allocator(&self) -> &OidAllocator {
        &self.oid_allocator
    }

    /// Allocates a fresh OID for a new catalog object.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::OutOfOids`] when the OID space is exhausted.
    pub fn allocate_oid(&mut self) -> Result<Oid, CatalogError> {
        self.oid_allocator.allocate()
    }

    /// Marks `oid` as already in use so the allocator never returns it.
    ///
    /// Returns `true` when the allocator moved forward, and `false` when the
    /// OID was already below the next candidate.
    pub fn reserve_oid(&mut self, oid: Oid) -> bool {
        self.oid_allocator.reserve(oid)
    }

    /// Returns `true` if any catalog object currently uses `oid`.
    ///
    /// PostgreSQL OIDs are unique per system catalog rather than globally;
    /// this helper is a bootstrap-time convenience that assumes the usual
    /// global allocation.
    pub fn contains_oid(&self, oid: Oid) -> bool {
        self.namespaces.contains_key(&oid)
            || self.relations.contains_key(&oid)
            || self.types.contains_key(&oid)
            || self.functions.contains_key(&oid)
            || self.constraints.contains_key(&oid)
            || self.indexes.contains_key(&oid)
            || self.databases.contains_key(&oid)
            || self.roles.contains_key(&oid)
    }

    /// Returns the current `search_path`.
    pub fn search_path(&self) -> &[String] {
        &self.search_path
    }

    /// Replaces the `search_path`.
    ///
    /// Each entry is parsed as a SQL identifier, so unquoted entries are
    /// folded to lower case. Entries naming nonexistent namespaces are kept
    /// but ignored during resolution, as in PostgreSQL.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if an entry is not a valid
    /// identifier.
    pub fn set_search_path(&mut self, path: &[&str]) -> Result<(), CatalogError> {
        let mut entries = Vec::with_capacity(path.len());
        for entry in path {
            entries.push(Ident::parse(entry)?.into_string());
        }
        self.search_path = entries;
        Ok(())
    }

    /// Restores [`DEFAULT_SEARCH_PATH`].
    pub fn reset_search_path(&mut self) {
        self.search_path = DEFAULT_SEARCH_PATH
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect();
    }

    /// Returns the namespaces in effective search order.
    ///
    /// `pg_catalog` comes first implicitly (unless already listed), then the
    /// `search_path` entries in order, with duplicates removed. Entries that
    /// do not name an existing namespace are skipped.
    fn search_path_namespaces(&self) -> Vec<&Namespace> {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut result = Vec::new();
        let entries =
            std::iter::once("pg_catalog").chain(self.search_path.iter().map(String::as_str));
        for name in entries {
            if !seen.insert(name) {
                continue;
            }
            if let Some(oid) = self.namespace_names.get(name) {
                if let Some(namespace) = self.namespaces.get(oid) {
                    result.push(namespace);
                }
            }
        }
        result
    }

    // -----------------------------------------------------------------------
    // Namespaces
    // -----------------------------------------------------------------------

    /// Inserts a namespace.
    ///
    /// The stored name is validated and truncated to 63 bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] if the OID or the name is already
    /// present, and [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_namespace(&mut self, mut namespace: Namespace) -> Result<(), CatalogError> {
        namespace.name = Ident::stored(&namespace.name)?.into_string();
        if self.namespaces.contains_key(&namespace.oid) {
            return Err(CatalogError::Duplicate(format!(
                "namespace OID {}",
                namespace.oid.value()
            )));
        }
        if self.namespace_names.contains_key(&namespace.name) {
            return Err(CatalogError::Duplicate(format!(
                "namespace \"{}\"",
                namespace.name
            )));
        }
        self.oid_allocator.reserve(namespace.oid);
        self.namespace_names
            .insert(namespace.name.clone(), namespace.oid);
        self.namespaces.insert(namespace.oid, namespace);
        Ok(())
    }

    /// Creates a namespace with a freshly allocated OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if `owner` is not a known role,
    /// [`CatalogError::Duplicate`] if the name exists, and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn create_namespace(&mut self, name: &str, owner: Oid) -> Result<Oid, CatalogError> {
        if !self.roles.contains_key(&owner) {
            return Err(CatalogError::NotFound(format!(
                "role OID {}",
                owner.value()
            )));
        }
        let ident = Ident::parse(name)?;
        if self.namespace_names.contains_key(ident.as_str()) {
            return Err(CatalogError::Duplicate(format!(
                "namespace \"{}\"",
                ident.as_str()
            )));
        }
        let oid = self.allocate_oid()?;
        let namespace = Namespace::new(oid, ident.as_str(), owner)?;
        self.add_namespace(namespace)?;
        Ok(oid)
    }

    /// Looks up a namespace by name, applying identifier folding.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no namespace matches and
    /// [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn namespace(&self, name: &str) -> Result<&Namespace, CatalogError> {
        let ident = Ident::parse(name)?;
        self.namespace_names
            .get(ident.as_str())
            .and_then(|oid| self.namespaces.get(oid))
            .ok_or_else(|| CatalogError::NotFound(format!("namespace \"{name}\"")))
    }

    /// Looks up a namespace by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no namespace has that OID.
    pub fn namespace_by_oid(&self, oid: Oid) -> Result<&Namespace, CatalogError> {
        self.namespaces
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("namespace OID {}", oid.value())))
    }

    /// Iterates over all namespaces in OID order.
    pub fn namespaces(&self) -> impl Iterator<Item = &Namespace> {
        self.namespaces.values()
    }

    // -----------------------------------------------------------------------
    // Relations and attributes
    // -----------------------------------------------------------------------

    /// Inserts a relation.
    ///
    /// The stored name is validated and truncated to 63 bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace is unknown,
    /// [`CatalogError::Duplicate`] if the OID exists or the name is taken in
    /// that namespace, and [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_relation(&mut self, mut relation: Relation) -> Result<(), CatalogError> {
        relation.name = Ident::stored(&relation.name)?.into_string();
        if !self.namespaces.contains_key(&relation.namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                relation.namespace.value()
            )));
        }
        if self.relations.contains_key(&relation.oid) {
            return Err(CatalogError::Duplicate(format!(
                "relation OID {}",
                relation.oid.value()
            )));
        }
        if self
            .relation_names
            .get(&relation.namespace)
            .is_some_and(|by_name| by_name.contains_key(&relation.name))
        {
            return Err(CatalogError::Duplicate(format!(
                "relation \"{}\" in namespace OID {}",
                relation.name,
                relation.namespace.value()
            )));
        }
        self.oid_allocator.reserve(relation.oid);
        self.relation_names
            .entry(relation.namespace)
            .or_default()
            .insert(relation.name.clone(), relation.oid);
        self.relations.insert(relation.oid, relation);
        Ok(())
    }

    /// Creates a relation with a freshly allocated OID and no columns.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace or owner role is
    /// unknown, [`CatalogError::Duplicate`] if the name is taken, and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn create_relation(
        &mut self,
        namespace: Oid,
        name: &str,
        relkind: RelKind,
        owner: Oid,
    ) -> Result<Oid, CatalogError> {
        if !self.namespaces.contains_key(&namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                namespace.value()
            )));
        }
        if !self.roles.contains_key(&owner) {
            return Err(CatalogError::NotFound(format!(
                "role OID {}",
                owner.value()
            )));
        }
        let ident = Ident::parse(name)?;
        let oid = self.allocate_oid()?;
        let relation = Relation::new(oid, ident.as_str(), namespace, relkind, owner)?;
        self.add_relation(relation)?;
        Ok(oid)
    }

    /// Resolves an unqualified relation name through `search_path`.
    ///
    /// `pg_catalog` is always searched first, so a user relation cannot
    /// shadow a system catalog of the same name.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no namespace on the path has the
    /// relation and [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn relation(&self, name: &str) -> Result<&Relation, CatalogError> {
        let ident = Ident::parse(name)?;
        for namespace in self.search_path_namespaces() {
            if let Some(oid) = self
                .relation_names
                .get(&namespace.oid)
                .and_then(|by_name| by_name.get(ident.as_str()))
            {
                if let Some(relation) = self.relations.get(oid) {
                    return Ok(relation);
                }
            }
        }
        Err(CatalogError::NotFound(format!("relation \"{name}\"")))
    }

    /// Looks up a relation in one specific namespace.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace or relation does
    /// not exist and [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn relation_in(&self, namespace: Oid, name: &str) -> Result<&Relation, CatalogError> {
        if !self.namespaces.contains_key(&namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                namespace.value()
            )));
        }
        let ident = Ident::parse(name)?;
        self.relation_names
            .get(&namespace)
            .and_then(|by_name| by_name.get(ident.as_str()))
            .and_then(|oid| self.relations.get(oid))
            .ok_or_else(|| {
                CatalogError::NotFound(format!(
                    "relation \"{name}\" in namespace OID {}",
                    namespace.value()
                ))
            })
    }

    /// Looks up a relation by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no relation has that OID.
    pub fn relation_by_oid(&self, oid: Oid) -> Result<&Relation, CatalogError> {
        self.relations
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", oid.value())))
    }

    /// Iterates over all relations in OID order.
    pub fn relations(&self) -> impl Iterator<Item = &Relation> {
        self.relations.values()
    }

    /// Iterates over the relations of one namespace in OID order.
    pub fn relations_in(&self, namespace: Oid) -> impl Iterator<Item = &Relation> {
        self.relations
            .values()
            .filter(move |relation| relation.namespace == namespace)
    }

    /// Iterates over the direct children of `parent` in OID order.
    pub fn children(&self, parent: Oid) -> impl Iterator<Item = &Relation> {
        self.relations
            .values()
            .filter(move |relation| relation.parents.contains(&parent))
    }

    /// Returns `true` when `parent` has at least one child
    /// (`pg_class.relhassubclass`).
    pub fn has_children(&self, parent: Oid) -> bool {
        self.relations
            .values()
            .any(|relation| relation.parents.contains(&parent))
    }

    /// Collects every descendant of `parent` depth-first, excluding
    /// `parent` itself.
    pub fn descendants(&self, parent: Oid) -> Vec<Oid> {
        let mut out = Vec::new();
        let mut pending = vec![parent];
        while let Some(current) = pending.pop() {
            for child in self.children(current) {
                if child.oid != parent && !out.contains(&child.oid) {
                    out.push(child.oid);
                    pending.push(child.oid);
                }
            }
        }
        out
    }

    /// Returns every relation in the inheritance tree rooted at `oid`,
    /// including `oid` itself, in depth-first order.
    pub fn inheritance_tree(&self, oid: Oid) -> Vec<Oid> {
        let mut out = vec![oid];
        out.extend(self.descendants(oid));
        out
    }

    /// Returns the direct partition children of `parent` in sequence order.
    pub fn partitions(&self, parent: Oid) -> Vec<&Relation> {
        let mut children: Vec<&Relation> = self
            .children(parent)
            .filter(|relation| relation.is_partition())
            .collect();
        children.sort_by_key(|relation| relation.oid);
        children
    }

    /// Returns the closest ancestor of `child` that owns a partition key,
    /// starting with `child` itself.
    pub fn partition_root(&self, child: Oid) -> Option<&Relation> {
        let mut current = self.relation_by_oid(child).ok()?;
        if current.partition_key.is_some() {
            return Some(current);
        }
        for _ in 0..64 {
            let parent = *current.parents.first()?;
            current = self.relation_by_oid(parent).ok()?;
            if current.partition_key.is_some() {
                return Some(current);
            }
        }
        None
    }

    /// Sets the parent list of a relation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation does not exist.
    pub fn set_relation_parents(
        &mut self,
        oid: Oid,
        parents: Vec<Oid>,
    ) -> Result<(), CatalogError> {
        let relation = self
            .relations
            .get_mut(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", oid.value())))?;
        relation.parents = parents;
        Ok(())
    }

    /// Sets the partition bound of a relation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation does not exist.
    pub fn set_partition_bound(
        &mut self,
        oid: Oid,
        bound: Option<PartitionBound>,
    ) -> Result<(), CatalogError> {
        let relation = self
            .relations
            .get_mut(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", oid.value())))?;
        relation.partition_bound = bound;
        Ok(())
    }

    /// Sets the partition key of a relation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation does not exist.
    pub fn set_partition_key(
        &mut self,
        oid: Oid,
        key: Option<PartitionKey>,
    ) -> Result<(), CatalogError> {
        let relation = self
            .relations
            .get_mut(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", oid.value())))?;
        relation.partition_key = key;
        Ok(())
    }

    /// Removes a relation together with its indexes, constraints and
    /// dependency rows.
    ///
    /// Attributes live inside the relation entry, so they are removed with
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no relation has that OID.
    pub fn drop_relation(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let relation = self
            .relations
            .remove(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", oid.value())))?;
        if let Some(by_name) = self.relation_names.get_mut(&relation.namespace) {
            by_name.remove(&relation.name);
        }
        self.indexes.retain(|_, index| index.relation != oid);
        self.constraints
            .retain(|_, constraint| constraint.relation != oid);
        self.dependencies.retain(|dependency| {
            !((dependency.dependent.class == crate::oid::PG_CLASS_RELATION
                && dependency.dependent.object == oid)
                || (dependency.referenced.class == crate::oid::PG_CLASS_RELATION
                    && dependency.referenced.object == oid))
        });
        self.aux.retain(|(catalog, _), row| {
            !(*catalog == PG_ATTRDEF_RELATION && row.values.get(1).and_then(datum_oid) == Some(oid))
        });
        self.relation_statistics.remove(&oid);
        Ok(())
    }

    /// Returns the collected statistics for `oid`, if `ANALYZE` has run on it.
    #[must_use]
    pub fn relation_statistics(&self, oid: Oid) -> Option<&RelationStatistics> {
        self.relation_statistics.get(&oid)
    }

    /// Stores fresh statistics for `oid`, replacing any previous entry.
    pub fn set_relation_statistics(&mut self, oid: Oid, statistics: RelationStatistics) {
        self.relation_statistics.insert(oid, statistics);
    }

    /// Removes the collected statistics for `oid`.
    pub fn clear_relation_statistics(&mut self, oid: Oid) {
        self.relation_statistics.remove(&oid);
    }

    /// Removes a namespace and the relations, types and functions it contains.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no namespace has that OID.
    pub fn drop_namespace(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let namespace = self
            .namespaces
            .get(&oid)
            .cloned()
            .ok_or_else(|| CatalogError::NotFound(format!("namespace OID {}", oid.value())))?;
        let relations: Vec<Oid> = self.relations_in(oid).map(|entry| entry.oid).collect();
        for relation in relations {
            self.drop_relation(relation)?;
        }
        let types: Vec<Oid> = self
            .types
            .iter()
            .filter(|(_, entry)| entry.namespace == oid)
            .map(|(type_oid, _)| *type_oid)
            .collect();
        for type_oid in types {
            self.drop_type(type_oid)?;
        }
        let functions: Vec<Oid> = self
            .functions
            .iter()
            .filter(|(_, entry)| entry.namespace == oid)
            .map(|(function_oid, _)| *function_oid)
            .collect();
        for function in functions {
            self.drop_function(function)?;
        }
        self.namespace_names.remove(&namespace.name);
        self.namespaces.remove(&oid);
        Ok(())
    }

    /// Removes a type entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no type has that OID.
    pub fn drop_type(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let entry = self
            .types
            .remove(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("type OID {}", oid.value())))?;
        if let Some(by_name) = self.type_names.get_mut(&entry.namespace) {
            by_name.remove(&entry.name);
        }
        Ok(())
    }

    /// Removes a function entry and its overload index entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no function has that OID.
    pub fn drop_function(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let entry = self
            .functions
            .remove(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("function OID {}", oid.value())))?;
        if let Some(by_name) = self.function_names.get_mut(&entry.namespace)
            && let Some(overloads) = by_name.get_mut(&entry.name)
        {
            overloads.retain(|candidate| *candidate != oid);
            if overloads.is_empty() {
                by_name.remove(&entry.name);
            }
        }
        Ok(())
    }

    /// Removes an index entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no index has that OID.
    pub fn drop_index(&mut self, oid: Oid) -> Result<(), CatalogError> {
        self.indexes
            .remove(&oid)
            .map(|_| ())
            .ok_or_else(|| CatalogError::NotFound(format!("index OID {}", oid.value())))
    }

    /// Removes a constraint entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no constraint has that OID.
    pub fn drop_constraint(&mut self, oid: Oid) -> Result<(), CatalogError> {
        self.constraints
            .remove(&oid)
            .map(|_| ())
            .ok_or_else(|| CatalogError::NotFound(format!("constraint OID {}", oid.value())))
    }

    /// Removes a role and every membership row that mentions it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no role has that OID.
    pub fn drop_role(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let role = self
            .roles
            .remove(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("role OID {}", oid.value())))?;
        self.role_names.remove(&role.name);
        self.auth_member_keys
            .retain(|(role, member), _| *role != oid && *member != oid);
        self.auth_members
            .retain(|_, entry| entry.role != oid && entry.member != oid);
        Ok(())
    }

    /// Removes a database entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no database has that OID.
    pub fn drop_database(&mut self, oid: Oid) -> Result<(), CatalogError> {
        let database = self
            .databases
            .remove(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("database OID {}", oid.value())))?;
        self.database_names.remove(&database.name);
        Ok(())
    }

    /// Removes every dependency row whose dependent or referenced address is
    /// in `addresses`.
    pub fn remove_dependencies_for(&mut self, addresses: &BTreeSet<ObjectAddress>) {
        self.dependencies.retain(|dependency| {
            !addresses.contains(&dependency.dependent)
                && !addresses.contains(&dependency.referenced)
        });
    }

    /// Appends an attribute to a relation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation is unknown and
    /// [`CatalogError::Duplicate`] on a duplicate column name or attribute
    /// number.
    pub fn add_attribute(
        &mut self,
        relation: Oid,
        attribute: Attribute,
    ) -> Result<(), CatalogError> {
        let relation = self
            .relations
            .get_mut(&relation)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", relation.value())))?;
        relation.add_attribute(attribute)
    }

    /// Looks up a live column of a relation by name, applying identifier
    /// folding. Dropped columns are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation or column does not
    /// exist and [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn attribute(&self, relation: Oid, name: &str) -> Result<&Attribute, CatalogError> {
        self.relation_by_oid(relation)?.attribute(name)
    }

    /// Looks up a column by attribute number, including dropped columns.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation or attribute number
    /// does not exist.
    pub fn attribute_by_number(
        &self,
        relation: Oid,
        attnum: i16,
    ) -> Result<&Attribute, CatalogError> {
        self.relation_by_oid(relation)?.attribute_by_number(attnum)
    }

    /// Marks a column as dropped.
    ///
    /// The column stays addressable by attribute number but disappears from
    /// name lookups, mirroring `pg_attribute.attisdropped`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation or attribute number
    /// does not exist.
    pub fn drop_attribute(&mut self, relation: Oid, attnum: i16) -> Result<(), CatalogError> {
        let relation = self
            .relations
            .get_mut(&relation)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", relation.value())))?;
        let relation_name = relation.name.clone();
        let attribute = relation
            .columns
            .iter_mut()
            .find(|attribute| attribute.attnum == attnum)
            .ok_or_else(|| {
                CatalogError::NotFound(format!(
                    "attribute number {attnum} of relation \"{relation_name}\""
                ))
            })?;
        attribute.dropped = true;
        Ok(())
    }

    /// Sets or clears the default expression projected onto an attribute.
    ///
    /// The durable source of defaults is `pg_attrdef`; this updates the
    /// in-memory projection while the catalog store loads or changes that
    /// relation.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the relation or attribute number
    /// does not exist.
    pub fn set_attribute_default(
        &mut self,
        relation: Oid,
        attnum: i16,
        default_expr: Option<String>,
    ) -> Result<(), CatalogError> {
        let relation_entry = self
            .relations
            .get_mut(&relation)
            .ok_or_else(|| CatalogError::NotFound(format!("relation OID {}", relation.value())))?;
        let attribute = relation_entry
            .columns
            .iter_mut()
            .find(|attribute| attribute.attnum == attnum)
            .ok_or_else(|| {
                CatalogError::NotFound(format!(
                    "attribute number {attnum} of relation \"{}\"",
                    relation_entry.name
                ))
            })?;
        attribute.default_expr = default_expr;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------

    /// Inserts a type entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace is unknown,
    /// [`CatalogError::Duplicate`] if the OID exists or the name is taken in
    /// that namespace, and [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_type(&mut self, mut entry: TypeEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if !self.namespaces.contains_key(&entry.namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                entry.namespace.value()
            )));
        }
        if self.types.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "type OID {}",
                entry.oid.value()
            )));
        }
        if self
            .type_names
            .get(&entry.namespace)
            .is_some_and(|by_name| by_name.contains_key(&entry.name))
        {
            return Err(CatalogError::Duplicate(format!(
                "type \"{}\" in namespace OID {}",
                entry.name,
                entry.namespace.value()
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.type_names
            .entry(entry.namespace)
            .or_default()
            .insert(entry.name.clone(), entry.oid);
        self.types.insert(entry.oid, entry);
        Ok(())
    }

    /// Resolves an unqualified type name through `search_path`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no namespace on the path has the
    /// type and [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn type_entry(&self, name: &str) -> Result<&TypeEntry, CatalogError> {
        let ident = Ident::parse(name)?;
        for namespace in self.search_path_namespaces() {
            if let Some(oid) = self
                .type_names
                .get(&namespace.oid)
                .and_then(|by_name| by_name.get(ident.as_str()))
            {
                if let Some(entry) = self.types.get(oid) {
                    return Ok(entry);
                }
            }
        }
        Err(CatalogError::NotFound(format!("type \"{name}\"")))
    }

    /// Looks up a type in one specific namespace.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace or type does not
    /// exist and [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn type_in(&self, namespace: Oid, name: &str) -> Result<&TypeEntry, CatalogError> {
        if !self.namespaces.contains_key(&namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                namespace.value()
            )));
        }
        let ident = Ident::parse(name)?;
        self.type_names
            .get(&namespace)
            .and_then(|by_name| by_name.get(ident.as_str()))
            .and_then(|oid| self.types.get(oid))
            .ok_or_else(|| {
                CatalogError::NotFound(format!(
                    "type \"{name}\" in namespace OID {}",
                    namespace.value()
                ))
            })
    }

    /// Looks up a type by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no type has that OID.
    pub fn type_by_oid(&self, oid: Oid) -> Result<&TypeEntry, CatalogError> {
        self.types
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("type OID {}", oid.value())))
    }

    /// Iterates over all types in OID order.
    pub fn types(&self) -> impl Iterator<Item = &TypeEntry> {
        self.types.values()
    }

    /// Records the attribute names and types of a composite type.
    pub fn set_composite_fields(&mut self, type_oid: Oid, fields: Vec<(String, Oid)>) {
        self.composite_fields.insert(type_oid, fields);
    }

    /// Returns the attributes of a composite type in declaration order.
    ///
    /// Each entry is `(attribute name, attribute type OID)`. Returns `None`
    /// when `type_oid` is not a known composite type.
    pub fn composite_fields(&self, type_oid: Oid) -> Option<&[(String, Oid)]> {
        self.composite_fields.get(&type_oid).map(Vec::as_slice)
    }

    /// Records the declared (user-visible) type of one relation column.
    ///
    /// The stored catalog attribute keeps the executor's representation type
    /// (for example `text` for composite columns); the planner uses this map
    /// to recover the declared type when analyzing field access and DML.
    pub fn set_declared_type(&mut self, relation: Oid, attnum: i16, type_oid: Oid) {
        self.declared_types.insert((relation, attnum), type_oid);
    }

    /// Returns the declared type of one relation column, if known.
    pub fn declared_type(&self, relation: Oid, attnum: i16) -> Option<Oid> {
        self.declared_types.get(&(relation, attnum)).copied()
    }

    /// Removes the declared type of one relation column.
    pub fn clear_declared_type(&mut self, relation: Oid, attnum: i16) {
        self.declared_types.remove(&(relation, attnum));
    }

    // -----------------------------------------------------------------------
    // Functions
    // -----------------------------------------------------------------------

    /// Inserts a function entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the namespace is unknown,
    /// [`CatalogError::Duplicate`] if the OID exists or the same name and
    /// argument types are already defined in that namespace, and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_function(&mut self, mut entry: FunctionEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if !self.namespaces.contains_key(&entry.namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                entry.namespace.value()
            )));
        }
        if self.functions.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "function OID {}",
                entry.oid.value()
            )));
        }
        let duplicate = self
            .function_names
            .get(&entry.namespace)
            .and_then(|by_name| by_name.get(&entry.name))
            .is_some_and(|overloads| {
                overloads.iter().any(|oid| {
                    self.functions
                        .get(oid)
                        .is_some_and(|existing| existing.arg_types == entry.arg_types)
                })
            });
        if duplicate {
            return Err(CatalogError::Duplicate(format!(
                "function \"{}\" with the same argument types in namespace OID {}",
                entry.name,
                entry.namespace.value()
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.function_names
            .entry(entry.namespace)
            .or_default()
            .entry(entry.name.clone())
            .or_default()
            .push(entry.oid);
        self.functions.insert(entry.oid, entry);
        Ok(())
    }

    /// Looks up a function by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no function has that OID.
    pub fn function_by_oid(&self, oid: Oid) -> Result<&FunctionEntry, CatalogError> {
        self.functions
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("function OID {}", oid.value())))
    }

    /// Resolves a function by name and exact argument types through
    /// `search_path`.
    ///
    /// No implicit casts are applied; the argument type list must match
    /// exactly.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no overload matches and
    /// [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn find_function(
        &self,
        name: &str,
        arg_types: &[Oid],
    ) -> Result<&FunctionEntry, CatalogError> {
        let ident = Ident::parse(name)?;
        for namespace in self.search_path_namespaces() {
            let Some(overloads) = self
                .function_names
                .get(&namespace.oid)
                .and_then(|by_name| by_name.get(ident.as_str()))
            else {
                continue;
            };
            for oid in overloads {
                if let Some(entry) = self.functions.get(oid) {
                    if entry.arg_types.as_slice() == arg_types {
                        return Ok(entry);
                    }
                }
            }
        }
        Err(CatalogError::NotFound(format!(
            "function \"{name}\" with {} argument type(s)",
            arg_types.len()
        )))
    }

    /// Iterates over all functions in OID order.
    pub fn functions(&self) -> impl Iterator<Item = &FunctionEntry> {
        self.functions.values()
    }

    // -----------------------------------------------------------------------
    // Constraints and indexes
    // -----------------------------------------------------------------------

    /// Inserts a constraint entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if its relation is unknown,
    /// [`CatalogError::Duplicate`] if the OID exists, and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_constraint(&mut self, mut entry: ConstraintEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if entry.relation.is_valid() && !self.relations.contains_key(&entry.relation) {
            return Err(CatalogError::NotFound(format!(
                "relation OID {}",
                entry.relation.value()
            )));
        }
        if self.constraints.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "constraint OID {}",
                entry.oid.value()
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.constraints.insert(entry.oid, entry);
        Ok(())
    }

    /// Looks up a constraint by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no constraint has that OID.
    pub fn constraint_by_oid(&self, oid: Oid) -> Result<&ConstraintEntry, CatalogError> {
        self.constraints
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("constraint OID {}", oid.value())))
    }

    /// Iterates over the constraints of one relation.
    pub fn constraints_on(&self, relation: Oid) -> impl Iterator<Item = &ConstraintEntry> {
        self.constraints
            .values()
            .filter(move |constraint| constraint.relation == relation)
    }

    /// Iterates over every constraint in OID order.
    pub fn constraints(&self) -> impl Iterator<Item = &ConstraintEntry> {
        self.constraints.values()
    }

    /// Inserts an index entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the indexed relation is unknown,
    /// [`CatalogError::Duplicate`] if the OID exists, and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_index(&mut self, mut entry: IndexEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if !self.relations.contains_key(&entry.relation) {
            return Err(CatalogError::NotFound(format!(
                "relation OID {}",
                entry.relation.value()
            )));
        }
        if self.indexes.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "index OID {}",
                entry.oid.value()
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.indexes.insert(entry.oid, entry);
        Ok(())
    }

    /// Looks up an index by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no index has that OID.
    pub fn index_by_oid(&self, oid: Oid) -> Result<&IndexEntry, CatalogError> {
        self.indexes
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("index OID {}", oid.value())))
    }

    /// Iterates over the indexes of one relation.
    pub fn indexes_on(&self, relation: Oid) -> impl Iterator<Item = &IndexEntry> {
        self.indexes
            .values()
            .filter(move |index| index.relation == relation)
    }

    /// Iterates over every index in OID order.
    pub fn indexes(&self) -> impl Iterator<Item = &IndexEntry> {
        self.indexes.values()
    }

    // -----------------------------------------------------------------------
    // Databases and roles
    // -----------------------------------------------------------------------

    /// Inserts a database entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] if the OID or name exists and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_database(&mut self, mut entry: DatabaseEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if self.databases.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "database OID {}",
                entry.oid.value()
            )));
        }
        if self.database_names.contains_key(&entry.name) {
            return Err(CatalogError::Duplicate(format!(
                "database \"{}\"",
                entry.name
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.database_names.insert(entry.name.clone(), entry.oid);
        self.databases.insert(entry.oid, entry);
        Ok(())
    }

    /// Creates a database with a freshly allocated OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if `owner` is not a known role,
    /// [`CatalogError::Duplicate`] if the name exists, and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn create_database(&mut self, name: &str, owner: Oid) -> Result<Oid, CatalogError> {
        if !self.roles.contains_key(&owner) {
            return Err(CatalogError::NotFound(format!(
                "role OID {}",
                owner.value()
            )));
        }
        let ident = Ident::parse(name)?;
        if self.database_names.contains_key(ident.as_str()) {
            return Err(CatalogError::Duplicate(format!(
                "database \"{}\"",
                ident.as_str()
            )));
        }
        let oid = self.allocate_oid()?;
        let entry = DatabaseEntry::new(oid, ident.as_str(), owner)?;
        self.add_database(entry)?;
        Ok(oid)
    }

    /// Looks up a database by name, applying identifier folding.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no database matches and
    /// [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn database(&self, name: &str) -> Result<&DatabaseEntry, CatalogError> {
        let ident = Ident::parse(name)?;
        self.database_names
            .get(ident.as_str())
            .and_then(|oid| self.databases.get(oid))
            .ok_or_else(|| CatalogError::NotFound(format!("database \"{name}\"")))
    }

    /// Looks up a database by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no database has that OID.
    pub fn database_by_oid(&self, oid: Oid) -> Result<&DatabaseEntry, CatalogError> {
        self.databases
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("database OID {}", oid.value())))
    }

    /// Iterates over all databases in OID order.
    pub fn databases(&self) -> impl Iterator<Item = &DatabaseEntry> {
        self.databases.values()
    }

    /// Inserts a role entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] if the OID or name exists and
    /// [`CatalogError::InvalidName`] for an invalid name.
    pub fn add_role(&mut self, mut entry: RoleEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if self.roles.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "role OID {}",
                entry.oid.value()
            )));
        }
        if self.role_names.contains_key(&entry.name) {
            return Err(CatalogError::Duplicate(format!("role \"{}\"", entry.name)));
        }
        self.oid_allocator.reserve(entry.oid);
        self.role_names.insert(entry.name.clone(), entry.oid);
        self.roles.insert(entry.oid, entry);
        Ok(())
    }

    /// Looks up a role by name, applying identifier folding.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no role matches and
    /// [`CatalogError::InvalidName`] for an invalid identifier.
    pub fn role(&self, name: &str) -> Result<&RoleEntry, CatalogError> {
        let ident = Ident::parse(name)?;
        self.role_names
            .get(ident.as_str())
            .and_then(|oid| self.roles.get(oid))
            .ok_or_else(|| CatalogError::NotFound(format!("role \"{name}\"")))
    }

    /// Looks up a role by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no role has that OID.
    pub fn role_by_oid(&self, oid: Oid) -> Result<&RoleEntry, CatalogError> {
        self.roles
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("role OID {}", oid.value())))
    }

    /// Iterates over all roles in OID order.
    pub fn roles(&self) -> impl Iterator<Item = &RoleEntry> {
        self.roles.values()
    }

    // -----------------------------------------------------------------------
    // Replacement
    // -----------------------------------------------------------------------

    /// Replaces or inserts a namespace by OID, keeping name lookups in sync.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] when another namespace already uses
    /// the name and [`CatalogError::InvalidName`] for an invalid name.
    pub fn replace_namespace(&mut self, mut namespace: Namespace) -> Result<(), CatalogError> {
        namespace.name = Ident::stored(&namespace.name)?.into_string();
        if let Some(existing) = self.namespaces.get(&namespace.oid)
            && self.namespace_names.get(&existing.name) == Some(&namespace.oid)
        {
            self.namespace_names.remove(&existing.name);
        }
        if let Some(other) = self.namespace_names.get(&namespace.name)
            && *other != namespace.oid
        {
            return Err(CatalogError::Duplicate(format!(
                "namespace \"{}\"",
                namespace.name
            )));
        }
        self.oid_allocator.reserve(namespace.oid);
        self.namespace_names
            .insert(namespace.name.clone(), namespace.oid);
        self.namespaces.insert(namespace.oid, namespace);
        Ok(())
    }

    /// Replaces or inserts a relation by OID, keeping name lookups in sync.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] when the namespace is unknown,
    /// [`CatalogError::Duplicate`] when another relation in the namespace uses
    /// the name and [`CatalogError::InvalidName`] for an invalid name.
    pub fn replace_relation(&mut self, mut relation: Relation) -> Result<(), CatalogError> {
        relation.name = Ident::stored(&relation.name)?.into_string();
        if !self.namespaces.contains_key(&relation.namespace) {
            return Err(CatalogError::NotFound(format!(
                "namespace OID {}",
                relation.namespace.value()
            )));
        }
        if let Some(existing) = self.relations.get(&relation.oid)
            && let Some(by_name) = self.relation_names.get_mut(&existing.namespace)
            && by_name.get(&existing.name) == Some(&relation.oid)
        {
            by_name.remove(&existing.name);
        }
        if let Some(other) = self
            .relation_names
            .get(&relation.namespace)
            .and_then(|by_name| by_name.get(&relation.name))
            && *other != relation.oid
        {
            return Err(CatalogError::Duplicate(format!(
                "relation \"{}\" in namespace OID {}",
                relation.name,
                relation.namespace.value()
            )));
        }
        self.oid_allocator.reserve(relation.oid);
        self.relation_names
            .entry(relation.namespace)
            .or_default()
            .insert(relation.name.clone(), relation.oid);
        self.relations.insert(relation.oid, relation);
        Ok(())
    }

    /// Replaces or inserts a type by OID, keeping name lookups in sync.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] when another type in the namespace
    /// uses the name and [`CatalogError::InvalidName`] for an invalid name.
    pub fn replace_type(&mut self, mut entry: TypeEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if let Some(existing) = self.types.get(&entry.oid)
            && let Some(by_name) = self.type_names.get_mut(&existing.namespace)
            && by_name.get(&existing.name) == Some(&entry.oid)
        {
            by_name.remove(&existing.name);
        }
        if let Some(other) = self
            .type_names
            .get(&entry.namespace)
            .and_then(|by_name| by_name.get(&entry.name))
            && *other != entry.oid
        {
            return Err(CatalogError::Duplicate(format!(
                "type \"{}\" in namespace OID {}",
                entry.name,
                entry.namespace.value()
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.type_names
            .entry(entry.namespace)
            .or_default()
            .insert(entry.name.clone(), entry.oid);
        self.types.insert(entry.oid, entry);
        Ok(())
    }

    /// Replaces or inserts a function by OID, keeping name lookups in sync.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] for an invalid name.
    pub fn replace_function(&mut self, mut entry: FunctionEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if let Some(existing) = self.functions.get(&entry.oid) {
            if let Some(overloads) = self
                .function_names
                .get_mut(&existing.namespace)
                .and_then(|by_name| by_name.get_mut(&existing.name))
            {
                overloads.retain(|candidate| *candidate != entry.oid);
                if overloads.is_empty()
                    && let Some(by_name) = self.function_names.get_mut(&existing.namespace)
                {
                    by_name.remove(&existing.name);
                }
            }
        }
        let overloads = self
            .function_names
            .entry(entry.namespace)
            .or_default()
            .entry(entry.name.clone())
            .or_default();
        if !overloads.contains(&entry.oid) {
            overloads.push(entry.oid);
        }
        self.oid_allocator.reserve(entry.oid);
        self.functions.insert(entry.oid, entry);
        Ok(())
    }

    /// Replaces or inserts a database by OID, keeping name lookups in sync.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] when another database uses the name.
    pub fn replace_database(&mut self, mut entry: DatabaseEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if let Some(existing) = self.databases.get(&entry.oid)
            && self.database_names.get(&existing.name) == Some(&entry.oid)
        {
            self.database_names.remove(&existing.name);
        }
        if let Some(other) = self.database_names.get(&entry.name)
            && *other != entry.oid
        {
            return Err(CatalogError::Duplicate(format!(
                "database \"{}\"",
                entry.name
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.database_names.insert(entry.name.clone(), entry.oid);
        self.databases.insert(entry.oid, entry);
        Ok(())
    }

    /// Replaces or inserts a role by OID, keeping name lookups in sync.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] when another role uses the name.
    pub fn replace_role(&mut self, mut entry: RoleEntry) -> Result<(), CatalogError> {
        entry.name = Ident::stored(&entry.name)?.into_string();
        if let Some(existing) = self.roles.get(&entry.oid)
            && self.role_names.get(&existing.name) == Some(&entry.oid)
        {
            self.role_names.remove(&existing.name);
        }
        if let Some(other) = self.role_names.get(&entry.name)
            && *other != entry.oid
        {
            return Err(CatalogError::Duplicate(format!("role \"{}\"", entry.name)));
        }
        self.oid_allocator.reserve(entry.oid);
        self.role_names.insert(entry.name.clone(), entry.oid);
        self.roles.insert(entry.oid, entry);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Dependencies
    // -----------------------------------------------------------------------

    /// Records a `pg_depend` row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] if exactly this dependency is
    /// already recorded.
    pub fn add_dependency(&mut self, dependency: Dependency) -> Result<(), CatalogError> {
        if self.dependencies.contains(&dependency) {
            return Err(CatalogError::Duplicate(format!(
                "dependency {}:{} -> {}:{}",
                dependency.dependent.class.value(),
                dependency.dependent.object.value(),
                dependency.referenced.class.value(),
                dependency.referenced.object.value()
            )));
        }
        self.dependencies.push(dependency);
        Ok(())
    }

    /// Iterates over what `address` depends on (rows where it is the
    /// dependent).
    pub fn dependencies_of(&self, address: ObjectAddress) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .filter(move |dependency| dependency.dependent == address)
    }

    /// Iterates over every recorded dependency row.
    pub fn dependency_rows(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies.iter()
    }

    /// Iterates over what depends on `address` (rows where it is the
    /// referenced object).
    pub fn dependents_of(&self, address: ObjectAddress) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .filter(move |dependency| dependency.referenced == address)
    }

    /// Returns `true` if `dependent` depends on `referenced`.
    pub fn has_dependency(&self, dependent: ObjectAddress, referenced: ObjectAddress) -> bool {
        self.dependencies.iter().any(|dependency| {
            dependency.dependent == dependent && dependency.referenced == referenced
        })
    }

    /// Returns the number of recorded dependency rows.
    pub fn dependency_count(&self) -> usize {
        self.dependencies.len()
    }

    // -----------------------------------------------------------------------
    // Permissions
    // -----------------------------------------------------------------------

    /// Checks a privilege for `role` on an object owned by `owner`.
    ///
    /// The owner and superusers pass; everybody else is denied by the
    /// owner-only default ACL. Unknown roles are treated as non-superusers.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::PermissionDenied`] when access is not allowed.
    pub fn check_access(
        &self,
        owner: Oid,
        role: Oid,
        privilege: Privilege,
    ) -> Result<(), CatalogError> {
        if self.is_superuser(role) || role == owner {
            return Ok(());
        }
        Err(CatalogError::PermissionDenied(format!(
            "{privilege} on object owned by role OID {}",
            owner.value()
        )))
    }

    /// Returns `true` when `role` is a superuser.
    pub fn is_superuser(&self, role: Oid) -> bool {
        self.roles.get(&role).is_some_and(|entry| entry.superuser)
    }

    /// Returns the roles `role` acts as: itself plus every role it inherits
    /// through membership.
    ///
    /// A role with `rolinherit = false` (and no superuser bit) keeps only its
    /// own identity.
    pub fn effective_roles(&self, role: Oid) -> BTreeSet<Oid> {
        let mut result = BTreeSet::new();
        self.collect_roles(role, &mut result);
        result
    }

    fn collect_roles(&self, role: Oid, result: &mut BTreeSet<Oid>) {
        if !result.insert(role) {
            return;
        }
        if let Some(entry) = self.roles.get(&role)
            && (entry.inherit || entry.superuser)
        {
            for membership in self
                .auth_members
                .values()
                .filter(|membership| membership.member == role && membership.inherit_option)
            {
                self.collect_roles(membership.role, result);
            }
        }
    }

    /// Checks `privilege` for `role` on `object`.
    ///
    /// The object owner and superusers always pass. Otherwise an ACL item
    /// granted to the role, one of its effective roles, or `PUBLIC` must
    /// contain the privilege.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the object has no owner/ACL
    /// entry for its address.
    pub fn has_privilege(
        &self,
        role: Oid,
        object: ObjectAddress,
        privilege: Privilege,
    ) -> Result<bool, CatalogError> {
        let (owner, acl) = self.owner_and_acl(object).ok_or_else(|| {
            CatalogError::NotFound(format!(
                "catalog object OID {} in catalog OID {}",
                object.object.value(),
                object.class.value()
            ))
        })?;
        if self.is_superuser(role) || role == owner {
            return Ok(true);
        }
        // An empty database ACL is PostgreSQL's default `datacl` (NULL):
        // PUBLIC may connect and create temporary tables.
        if object.class == PG_DATABASE_RELATION
            && acl.is_empty()
            && matches!(privilege, Privilege::Connect | Privilege::Temporary)
        {
            return Ok(true);
        }
        let roles = self.effective_roles(role);
        if roles.contains(&owner) || acl.has_privilege(PUBLIC, privilege) {
            return Ok(true);
        }
        Ok(roles
            .iter()
            .any(|grantee| acl.has_privilege(*grantee, privilege)))
    }

    /// Grants `privileges` on `object` to `grantee`.
    ///
    /// The grantor is recorded in the ACL item. Grant-option checks are not
    /// enforced.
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
        let (_, acl) = self.owner_and_acl_mut(object).ok_or_else(|| {
            CatalogError::NotFound(format!("catalog object OID {}", object.object.value()))
        })?;
        acl.grant(grantor, grantee, privileges);
        Ok(())
    }

    /// Revokes `privileges` on `object` from `grantee`.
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
        let (_, acl) = self.owner_and_acl_mut(object).ok_or_else(|| {
            CatalogError::NotFound(format!("catalog object OID {}", object.object.value()))
        })?;
        acl.revoke(grantee, privileges);
        Ok(())
    }

    fn owner_and_acl(&self, object: ObjectAddress) -> Option<(Oid, &Acl)> {
        match object.class {
            PG_CLASS_RELATION => self
                .relations
                .get(&object.object)
                .map(|entry| (entry.owner, &entry.acl)),
            PG_ATTRIBUTE_RELATION => self.relations.get(&object.object).and_then(|entry| {
                entry
                    .columns
                    .iter()
                    .find(|attribute| u32::try_from(attribute.attnum).ok() == Some(object.sub_id))
                    .map(|attribute| (entry.owner, &attribute.acl))
            }),
            PG_NAMESPACE_RELATION => self
                .namespaces
                .get(&object.object)
                .map(|entry| (entry.owner, &entry.acl)),
            PG_DATABASE_RELATION => self
                .databases
                .get(&object.object)
                .map(|entry| (entry.owner, &entry.acl)),
            PG_PROC_RELATION => self
                .functions
                .get(&object.object)
                .map(|entry| (entry.owner, &entry.acl)),
            _ => None,
        }
    }

    fn owner_and_acl_mut(&mut self, object: ObjectAddress) -> Option<(Oid, &mut Acl)> {
        match object.class {
            PG_CLASS_RELATION => self
                .relations
                .get_mut(&object.object)
                .map(|entry| (entry.owner, &mut entry.acl)),
            PG_ATTRIBUTE_RELATION => self.relations.get_mut(&object.object).and_then(|entry| {
                let owner = entry.owner;
                entry
                    .columns
                    .iter_mut()
                    .find(|attribute| u32::try_from(attribute.attnum).ok() == Some(object.sub_id))
                    .map(|attribute| (owner, &mut attribute.acl))
            }),
            PG_NAMESPACE_RELATION => self
                .namespaces
                .get_mut(&object.object)
                .map(|entry| (entry.owner, &mut entry.acl)),
            PG_DATABASE_RELATION => self
                .databases
                .get_mut(&object.object)
                .map(|entry| (entry.owner, &mut entry.acl)),
            PG_PROC_RELATION => self
                .functions
                .get_mut(&object.object)
                .map(|entry| (entry.owner, &mut entry.acl)),
            _ => None,
        }
    }

    /// Grants role `role` to `member`.
    ///
    /// Returns the new `pg_auth_members` entry, or `None` when the membership
    /// already exists.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown role and
    /// [`CatalogError::InvalidOperation`] for self-membership or a cycle.
    pub fn grant_role(
        &mut self,
        role: Oid,
        member: Oid,
    ) -> Result<Option<AuthMemberEntry>, CatalogError> {
        self.grant_role_with(role, member, Oid::INVALID, RoleMembershipOptions::grant())
    }

    /// Grants role `role` to `member` with explicit membership options.
    ///
    /// An existing membership has its options replaced.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Catalog::grant_role`].
    pub fn grant_role_with(
        &mut self,
        role: Oid,
        member: Oid,
        grantor: Oid,
        options: RoleMembershipOptions,
    ) -> Result<Option<AuthMemberEntry>, CatalogError> {
        if role == member {
            return Err(CatalogError::InvalidOperation(
                "a role cannot be a member of itself".into(),
            ));
        }
        if !self.roles.contains_key(&role) {
            return Err(CatalogError::NotFound(format!("role OID {}", role.value())));
        }
        if !self.roles.contains_key(&member) {
            return Err(CatalogError::NotFound(format!(
                "role OID {}",
                member.value()
            )));
        }
        if self.role_reaches(role, member) {
            return Err(CatalogError::InvalidOperation(
                "role membership would form a cycle".into(),
            ));
        }
        if let Some(oid) = self.auth_member_keys.get(&(role, member)) {
            let entry = self.auth_members.get_mut(oid).ok_or_else(|| {
                CatalogError::Corrupt(format!(
                    "pg_auth_members key ({}, {}) points at missing OID {}",
                    role.value(),
                    member.value(),
                    oid.value()
                ))
            })?;
            entry.grantor = grantor;
            entry.admin_option = options.admin;
            entry.inherit_option = options.inherit;
            entry.set_option = options.set;
            return Ok(Some(*entry));
        }
        let oid = self.allocate_oid()?;
        let entry = AuthMemberEntry::new(oid, role, member, grantor)
            .with_admin_option(options.admin)
            .with_inherit_option(options.inherit)
            .with_set_option(options.set);
        self.add_auth_member(entry)?;
        Ok(Some(entry))
    }

    /// Returns `true` when `member` may `SET ROLE` to `role`.
    ///
    /// A superuser may set any role; otherwise the target must be the member
    /// itself or reachable through memberships that carry the set option.
    pub fn can_set_role(&self, member: Oid, role: Oid) -> bool {
        if member == role || self.is_superuser(member) {
            return true;
        }
        let mut stack = vec![member];
        let mut seen = BTreeSet::new();
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            for membership in self
                .auth_members
                .values()
                .filter(|membership| membership.member == current && membership.set_option)
            {
                if membership.role == role {
                    return true;
                }
                stack.push(membership.role);
            }
        }
        false
    }

    /// Revokes role `role` from `member`.
    ///
    /// Returns the removed `pg_auth_members` entry, or `None` when no such
    /// membership exists.
    pub fn revoke_role(
        &mut self,
        role: Oid,
        member: Oid,
    ) -> Result<Option<AuthMemberEntry>, CatalogError> {
        let Some(oid) = self.auth_member_keys.remove(&(role, member)) else {
            return Ok(None);
        };
        let entry = self.auth_members.remove(&oid).ok_or_else(|| {
            CatalogError::Corrupt(format!(
                "pg_auth_members key ({}, {}) points at missing OID {}",
                role.value(),
                member.value(),
                oid.value()
            ))
        })?;
        Ok(Some(entry))
    }

    /// Returns `true` when `target` is reachable from `start` through role
    /// membership edges, ignoring inheritance flags.
    fn role_reaches(&self, start: Oid, target: Oid) -> bool {
        let mut stack = vec![start];
        let mut seen = BTreeSet::new();
        while let Some(role) = stack.pop() {
            if !seen.insert(role) {
                continue;
            }
            if role == target {
                return true;
            }
            for membership in self
                .auth_members
                .values()
                .filter(|membership| membership.member == role)
            {
                stack.push(membership.role);
            }
        }
        false
    }

    // -----------------------------------------------------------------------
    // Role membership
    // -----------------------------------------------------------------------

    /// Inserts a `pg_auth_members` row.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] for an unknown role or member,
    /// [`CatalogError::Duplicate`] for an existing OID or `(role, member)`
    /// pair.
    pub fn add_auth_member(&mut self, entry: AuthMemberEntry) -> Result<(), CatalogError> {
        if !self.roles.contains_key(&entry.role) {
            return Err(CatalogError::NotFound(format!(
                "role OID {}",
                entry.role.value()
            )));
        }
        if !self.roles.contains_key(&entry.member) {
            return Err(CatalogError::NotFound(format!(
                "role OID {}",
                entry.member.value()
            )));
        }
        if self.auth_members.contains_key(&entry.oid) {
            return Err(CatalogError::Duplicate(format!(
                "pg_auth_members OID {}",
                entry.oid.value()
            )));
        }
        if self
            .auth_member_keys
            .contains_key(&(entry.role, entry.member))
        {
            return Err(CatalogError::Duplicate(format!(
                "pg_auth_members ({}, {})",
                entry.role.value(),
                entry.member.value()
            )));
        }
        self.oid_allocator.reserve(entry.oid);
        self.auth_member_keys
            .insert((entry.role, entry.member), entry.oid);
        self.auth_members.insert(entry.oid, entry);
        Ok(())
    }

    /// Looks up a `pg_auth_members` row by OID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no row has that OID.
    pub fn auth_member_by_oid(&self, oid: Oid) -> Result<&AuthMemberEntry, CatalogError> {
        self.auth_members
            .get(&oid)
            .ok_or_else(|| CatalogError::NotFound(format!("pg_auth_members OID {}", oid.value())))
    }

    /// Looks up the membership of `member` in `role`.
    pub fn auth_member(&self, role: Oid, member: Oid) -> Option<&AuthMemberEntry> {
        self.auth_member_keys
            .get(&(role, member))
            .and_then(|oid| self.auth_members.get(oid))
    }

    /// Iterates over every `pg_auth_members` row in OID order.
    pub fn auth_members(&self) -> impl Iterator<Item = &AuthMemberEntry> {
        self.auth_members.values()
    }

    // -----------------------------------------------------------------------
    // Auxiliary catalogs
    // -----------------------------------------------------------------------

    /// Inserts a row into an auxiliary system catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] if the row's natural key exists,
    /// [`CatalogError::NotFound`] for an unknown auxiliary catalog and
    /// [`CatalogError::InvalidOperation`] for an unencodable key.
    pub fn add_aux_row(&mut self, row: AuxRow) -> Result<(), CatalogError> {
        let key = row.key()?;
        if self.aux.contains_key(&(row.catalog, key.clone())) {
            return Err(CatalogError::Duplicate(format!(
                "row in auxiliary catalog OID {} with key {key:?}",
                row.catalog.value()
            )));
        }
        if let Some(oid) = row.values.first().and_then(datum_oid) {
            self.oid_allocator.reserve(oid);
        }
        self.aux.insert((row.catalog, key), row);
        Ok(())
    }

    /// Looks up an auxiliary row by catalog and key values.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no row matches and
    /// [`CatalogError::InvalidOperation`] for an unencodable key.
    pub fn aux_row(&self, catalog: Oid, key: &[Datum]) -> Result<&AuxRow, CatalogError> {
        let encoded = encode_index_key(key)?;
        self.aux_row_by_key(catalog, &encoded)
    }

    /// Looks up an auxiliary row by catalog and encoded key.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no row matches.
    pub fn aux_row_by_key(&self, catalog: Oid, key: &[u8]) -> Result<&AuxRow, CatalogError> {
        self.aux.get(&(catalog, key.to_vec())).ok_or_else(|| {
            CatalogError::NotFound(format!(
                "row in auxiliary catalog OID {} with key {key:?}",
                catalog.value()
            ))
        })
    }

    /// Iterates over the rows of one auxiliary catalog.
    pub fn aux_rows(&self, catalog: Oid) -> impl Iterator<Item = &AuxRow> {
        self.aux
            .iter()
            .filter(move |((candidate, _), _)| *candidate == catalog)
            .map(|(_, row)| row)
    }

    /// Iterates over every auxiliary row.
    pub fn aux_rows_all(&self) -> impl Iterator<Item = &AuxRow> {
        self.aux.values()
    }

    /// Removes an auxiliary row by catalog and key values.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no row matches and
    /// [`CatalogError::InvalidOperation`] for an unencodable key.
    pub fn remove_aux_row(&mut self, catalog: Oid, key: &[Datum]) -> Result<AuxRow, CatalogError> {
        let encoded = encode_index_key(key)?;
        self.aux.remove(&(catalog, encoded)).ok_or_else(|| {
            CatalogError::NotFound(format!(
                "row in auxiliary catalog OID {} with key {key:?}",
                catalog.value()
            ))
        })
    }

    /// Removes an auxiliary row by catalog and encoded key.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no row matches.
    pub fn remove_aux_row_by_key(
        &mut self,
        catalog: Oid,
        key: &[u8],
    ) -> Result<AuxRow, CatalogError> {
        self.aux.remove(&(catalog, key.to_vec())).ok_or_else(|| {
            CatalogError::NotFound(format!(
                "row in auxiliary catalog OID {} with key {key:?}",
                catalog.value()
            ))
        })
    }

    // -----------------------------------------------------------------------
    // System index lookups
    // -----------------------------------------------------------------------

    /// Resolves `key` through the named system index.
    ///
    /// The indexes are the B-tree maps the catalog maintains for its primary
    /// and unique keys, exposed under their `pg_index` names.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if the index or the keyed object
    /// does not exist and [`CatalogError::InvalidOperation`] for a malformed
    /// key.
    pub fn lookup_by_index(
        &self,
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
        match index_name {
            "pg_class_oid_index" => {
                let relation = self.relation_by_oid(key_oid(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_CLASS_RELATION, relation.oid)])
            }
            "pg_class_relname_nsp_index" => {
                let relation =
                    self.relation_in(key_oid(key, 1, index_name)?, key_text(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_CLASS_RELATION, relation.oid)])
            }
            "pg_attribute_relid_attnum_index" => {
                let relation = key_oid(key, 0, index_name)?;
                let attnum = key_i16(key, 1, index_name)?;
                let attribute = self.attribute_by_number(relation, attnum)?;
                Ok(vec![ObjectAddress::with_sub_id(
                    PG_ATTRIBUTE_RELATION,
                    relation,
                    u32::try_from(attribute.attnum).unwrap_or(0),
                )])
            }
            "pg_type_oid_index" => {
                let entry = self.type_by_oid(key_oid(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_TYPE_RELATION, entry.oid)])
            }
            "pg_type_typname_nsp_index" => {
                let entry =
                    self.type_in(key_oid(key, 1, index_name)?, key_text(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_TYPE_RELATION, entry.oid)])
            }
            "pg_namespace_nspname_index" => {
                let entry = self.namespace(key_text(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_NAMESPACE_RELATION, entry.oid)])
            }
            "pg_namespace_oid_index" => {
                let entry = self.namespace_by_oid(key_oid(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_NAMESPACE_RELATION, entry.oid)])
            }
            "pg_proc_oid_index" => {
                let entry = self.function_by_oid(key_oid(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_PROC_RELATION, entry.oid)])
            }
            "pg_database_datname_index" => {
                let entry = self.database(key_text(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_DATABASE_RELATION, entry.oid)])
            }
            "pg_authid_rolname_index" => {
                let entry = self.role(key_text(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_AUTHID_RELATION, entry.oid)])
            }
            "pg_index_indexrelid_index" => {
                let entry = self.index_by_oid(key_oid(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_INDEX_RELATION, entry.oid)])
            }
            "pg_constraint_oid_index" => {
                let entry = self.constraint_by_oid(key_oid(key, 0, index_name)?)?;
                Ok(vec![ObjectAddress::new(PG_CONSTRAINT_RELATION, entry.oid)])
            }
            "pg_depend_depender_index" => {
                let address = ObjectAddress::with_sub_id(
                    key_oid(key, 0, index_name)?,
                    key_oid(key, 1, index_name)?,
                    key_u32(key, 2, index_name)?,
                );
                let addresses: BTreeSet<ObjectAddress> = self
                    .dependencies_of(address)
                    .map(|dependency| dependency.referenced)
                    .collect();
                Ok(addresses.into_iter().collect())
            }
            "pg_depend_reference_index" => {
                let address = ObjectAddress::with_sub_id(
                    key_oid(key, 0, index_name)?,
                    key_oid(key, 1, index_name)?,
                    key_u32(key, 2, index_name)?,
                );
                let addresses: BTreeSet<ObjectAddress> = self
                    .dependents_of(address)
                    .map(|dependency| dependency.dependent)
                    .collect();
                Ok(addresses.into_iter().collect())
            }
            other => Err(CatalogError::NotFound(format!(
                "system index \"{other}\" lookup"
            ))),
        }
    }
}

fn key_oid(key: &[Datum], index: usize, index_name: &str) -> Result<Oid, CatalogError> {
    key.get(index).and_then(datum_oid).ok_or_else(|| {
        CatalogError::InvalidOperation(format!(
            "index {index_name} key column {index} is not an OID"
        ))
    })
}

fn key_u32(key: &[Datum], index: usize, index_name: &str) -> Result<u32, CatalogError> {
    match key.get(index) {
        Some(Datum::Int4(raw)) => Ok(u32::from_ne_bytes(raw.to_ne_bytes())),
        Some(Datum::Int2(raw)) => Ok(u32::from(u16::from_ne_bytes(i16::to_ne_bytes(*raw)))),
        _ => Err(CatalogError::InvalidOperation(format!(
            "index {index_name} key column {index} is not a u32"
        ))),
    }
}

fn key_i16(key: &[Datum], index: usize, index_name: &str) -> Result<i16, CatalogError> {
    match key.get(index) {
        Some(Datum::Int2(raw)) => Ok(*raw),
        Some(Datum::Int4(raw)) => i16::try_from(*raw).map_err(|_| {
            CatalogError::InvalidOperation(format!(
                "index {index_name} key column {index} is not an i16"
            ))
        }),
        _ => Err(CatalogError::InvalidOperation(format!(
            "index {index_name} key column {index} is not an i16"
        ))),
    }
}

fn key_text<'a>(key: &'a [Datum], index: usize, index_name: &str) -> Result<&'a str, CatalogError> {
    match key.get(index) {
        Some(Datum::Text(text)) => Ok(text),
        _ => Err(CatalogError::InvalidOperation(format!(
            "index {index_name} key column {index} is not text"
        ))),
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}
