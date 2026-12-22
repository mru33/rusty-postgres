//! The in-memory [`Catalog`] container and its lookup APIs.
//!
//! The catalog owns every metadata object of a cluster: namespaces,
//! relations and their attributes, types, functions, constraints, indexes,
//! databases, roles, dependency rows and the OID allocator. Lookups by name
//! apply PostgreSQL identifier folding and, for schema-scoped objects,
//! `search_path` resolution.
//!
//! ## MVCC integration
//!
//! There is no `Snapshot` parameter yet. The catalog is a single mutable
//! image: writers take `&mut self`, readers take `&self`, so one thread never
//! observes a torn update. When catalog rows move into system tables with
//! `xmin`/`xmax`, a `CatalogSnapshot` built from an MVCC snapshot will wrap
//! this container and filter rows by visibility before returning entries.
//! Because lookups return borrowed entries from owned maps, the wrapper can
//! materialize the visible subset (or clone entries) without changing call
//! sites. Syscache invalidation will layer on top of the same boundary.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::acl::{AclPlaceholder, Privilege};
use crate::constraint::ConstraintEntry;
use crate::database::DatabaseEntry;
use crate::depend::{Dependency, ObjectAddress};
use crate::error::CatalogError;
use crate::function::FunctionEntry;
use crate::index::IndexEntry;
use crate::name::Ident;
use crate::namespace::Namespace;
use crate::oid::Oid;
use crate::oid::OidAllocator;
use crate::relation::{Attribute, RelKind, Relation};
use crate::role::RoleEntry;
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
    functions: BTreeMap<Oid, FunctionEntry>,
    function_names: HashMap<Oid, HashMap<String, Vec<Oid>>>,
    constraints: BTreeMap<Oid, ConstraintEntry>,
    indexes: BTreeMap<Oid, IndexEntry>,
    databases: BTreeMap<Oid, DatabaseEntry>,
    database_names: HashMap<String, Oid>,
    roles: BTreeMap<Oid, RoleEntry>,
    role_names: HashMap<String, Oid>,
    dependencies: Vec<Dependency>,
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
            functions: BTreeMap::new(),
            function_names: HashMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            databases: BTreeMap::new(),
            database_names: HashMap::new(),
            roles: BTreeMap::new(),
            role_names: HashMap::new(),
            dependencies: Vec::new(),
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
    /// The current ACL implementation is the owner-only placeholder described
    /// in [`crate::acl`]: the owner and superusers pass, everybody else is
    /// denied. Unknown roles are treated as non-superusers.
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
        let is_superuser = self.roles.get(&role).is_some_and(|entry| entry.superuser);
        AclPlaceholder::owner_only().check(owner, role, is_superuser, privilege)
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}
