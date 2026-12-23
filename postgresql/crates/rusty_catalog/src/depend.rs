//! Dependency tracking, the in-memory form of `pg_depend` rows, and drop
//! planning.
//!
//! A dependency row says that one catalog object (`dependent`) depends on
//! another (`referenced`). The [`DependencyKind`] records PostgreSQL's
//! `deptype`: a normal dependency requires dropping the dependent too, an
//! automatic one drops it with the referenced object, an internal one is part
//! of the referenced object, and extension membership ties an object to its
//! extension.
//!
//! [`plan_drop`] turns the graph into a dependency-safe drop order for
//! `DROP ... RESTRICT` and `DROP ... CASCADE`, and [`Catalog::apply_drop`]
//! executes a plan.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::catalog::Catalog;
use crate::error::CatalogError;
use crate::oid::{
    Oid, PG_ATTRIBUTE_RELATION, PG_AUTHID_RELATION, PG_CLASS_RELATION, PG_CONSTRAINT_RELATION,
    PG_DATABASE_RELATION, PG_EXTENSION_RELATION, PG_INDEX_RELATION, PG_NAMESPACE_RELATION,
    PG_PROC_RELATION, PG_TYPE_RELATION,
};

/// Address of a catalog object, like PostgreSQL's `ObjectAddress`.
///
/// `class` is the OID of the catalog relation holding the object (for example
/// `pg_class` for a table), `object` is the object's OID, and `sub_id` is a
/// column number for sub-objects such as table columns (`0` for whole objects).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectAddress {
    /// OID of the system catalog that stores the object.
    pub class: Oid,
    /// OID of the object inside that catalog.
    pub object: Oid,
    /// Sub-object identifier, usually an attribute number or `0`.
    pub sub_id: u32,
}

impl ObjectAddress {
    /// Creates an address for a whole object (`sub_id` = 0).
    pub const fn new(class: Oid, object: Oid) -> Self {
        Self {
            class,
            object,
            sub_id: 0,
        }
    }

    /// Creates an address for a sub-object such as a table column.
    pub const fn with_sub_id(class: Oid, object: Oid, sub_id: u32) -> Self {
        Self {
            class,
            object,
            sub_id,
        }
    }

    /// Returns `true` for objects of the shared catalogs `pg_authid` and
    /// `pg_database`.
    ///
    /// Shared objects are visible to every database of a cluster. Their
    /// dependency rows are handled like any other address; `pg_shdepend` rows
    /// are a separate catalog.
    pub fn is_shared(self) -> bool {
        matches!(self.class, PG_AUTHID_RELATION | PG_DATABASE_RELATION)
    }
}

impl fmt::Display for ObjectAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.sub_id == 0 {
            write!(f, "{}/{}", self.class.value(), self.object.value())
        } else {
            write!(
                f,
                "{}/{}.{}",
                self.class.value(),
                self.object.value(),
                self.sub_id
            )
        }
    }
}

/// The `pg_depend.deptype` code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DependencyKind {
    /// A normal dependency: dropping the referenced object requires dropping
    /// the dependent one too (`n`).
    #[default]
    Normal,
    /// An automatic dependency: the dependent is dropped with the referenced
    /// object without a prompt (`a`).
    Auto,
    /// An internal dependency: the dependent is part of the referenced object
    /// (`i`).
    Internal,
    /// A dependency created by an extension (`e`).
    Extension,
    /// An automatic dependency created by an extension (`x`).
    AutoExtension,
    /// A pinned dependency: the referenced object must never be dropped (`p`).
    Pin,
}

impl DependencyKind {
    /// Returns the one-byte `pg_depend.deptype` code.
    pub const fn code(self) -> char {
        match self {
            Self::Normal => 'n',
            Self::Auto => 'a',
            Self::Internal => 'i',
            Self::Extension => 'e',
            Self::AutoExtension => 'x',
            Self::Pin => 'p',
        }
    }

    /// Parses a `pg_depend.deptype` code.
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'n' => Some(Self::Normal),
            'a' => Some(Self::Auto),
            'i' => Some(Self::Internal),
            'e' => Some(Self::Extension),
            'x' => Some(Self::AutoExtension),
            'p' => Some(Self::Pin),
            _ => None,
        }
    }

    /// Returns `true` for extension-membership edges.
    pub const fn is_extension(self) -> bool {
        matches!(self, Self::Extension | Self::AutoExtension)
    }
}

/// One `pg_depend` row: `dependent` depends on `referenced`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Dependency {
    /// The object that depends on another.
    pub dependent: ObjectAddress,
    /// The object being depended on.
    pub referenced: ObjectAddress,
    /// Dependency strength.
    pub kind: DependencyKind,
}

impl Dependency {
    /// Creates a dependency row.
    pub const fn new(
        dependent: ObjectAddress,
        referenced: ObjectAddress,
        kind: DependencyKind,
    ) -> Self {
        Self {
            dependent,
            referenced,
            kind,
        }
    }
}

/// Whether a drop refuses or cascades to dependent objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropBehavior {
    /// Refuse the drop when anything depends on the target.
    Restrict,
    /// Drop dependent objects as well.
    Cascade,
}

/// A dependency-safe drop plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DropPlan {
    /// Objects to drop, dependents before the objects they depend on.
    pub order: Vec<ObjectAddress>,
    /// Objects that cannot be dropped by this plan, each with the extension
    /// addresses that must be dropped first.
    pub blocked: Vec<(ObjectAddress, Vec<ObjectAddress>)>,
}

impl DropPlan {
    /// Returns `true` when the plan drops nothing.
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Returns `true` when `address` is in the drop order.
    pub fn contains(&self, address: ObjectAddress) -> bool {
        self.order.contains(&address)
    }

    /// Returns the extension addresses blocking `address`, if any.
    pub fn blocked_by(&self, address: ObjectAddress) -> Option<&[ObjectAddress]> {
        self.blocked
            .iter()
            .find(|(blocked, _)| *blocked == address)
            .map(|(_, extensions)| extensions.as_slice())
    }
}

/// What [`Catalog::apply_drop`] removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DropReport {
    /// Objects processed, in plan order.
    pub dropped: Vec<ObjectAddress>,
}

impl Catalog {
    /// Returns the objects that directly depend on any object with OID `oid`.
    ///
    /// OIDs are unique per catalog, not globally; use
    /// [`Catalog::direct_dependents`] for an exact address.
    pub fn dependents(&self, oid: Oid) -> Vec<ObjectAddress> {
        let mut result: Vec<ObjectAddress> = self
            .dependency_rows()
            .filter(|dependency| dependency.referenced.object == oid)
            .map(|dependency| dependency.dependent)
            .collect();
        result.sort_unstable();
        result.dedup();
        result
    }

    /// Returns the objects that any object with OID `oid` directly depends on.
    ///
    /// OIDs are unique per catalog, not globally; use
    /// [`Catalog::direct_dependencies`] for an exact address.
    pub fn dependencies(&self, oid: Oid) -> Vec<ObjectAddress> {
        let mut result: Vec<ObjectAddress> = self
            .dependency_rows()
            .filter(|dependency| dependency.dependent.object == oid)
            .map(|dependency| dependency.referenced)
            .collect();
        result.sort_unstable();
        result.dedup();
        result
    }

    /// Returns the objects that directly depend on `address`.
    pub fn direct_dependents(&self, address: ObjectAddress) -> Vec<ObjectAddress> {
        let mut result: Vec<ObjectAddress> = self
            .dependents_of(address)
            .map(|dependency| dependency.dependent)
            .collect();
        result.sort_unstable();
        result.dedup();
        result
    }

    /// Returns the objects `address` directly depends on.
    pub fn direct_dependencies(&self, address: ObjectAddress) -> Vec<ObjectAddress> {
        let mut result: Vec<ObjectAddress> = self
            .dependencies_of(address)
            .map(|dependency| dependency.referenced)
            .collect();
        result.sort_unstable();
        result.dedup();
        result
    }

    /// Returns the extension `address` belongs to, if any.
    ///
    /// Extension membership is an `e` or `x` dependency on a `pg_extension`
    /// object.
    pub fn extension_of(&self, address: ObjectAddress) -> Option<ObjectAddress> {
        self.dependencies_of(address)
            .find(|dependency| {
                dependency.kind.is_extension()
                    && dependency.referenced.class == PG_EXTENSION_RELATION
            })
            .map(|dependency| dependency.referenced)
    }

    /// Returns the transitive set of objects that depend on any object with
    /// OID `oid`.
    ///
    /// Traversal is cycle-safe: each object is expanded once. Extension
    /// members are included but not expanded unless their extension is also
    /// in the closure, because a member is dropped with its extension.
    pub fn dependent_closure(&self, oid: Oid) -> BTreeSet<ObjectAddress> {
        let starts = self.dependents(oid);
        let full = self.reachable_from(starts.clone());
        let extensions: BTreeSet<ObjectAddress> = full
            .iter()
            .filter_map(|object| self.extension_of(*object))
            .filter(|extension| full.contains(extension))
            .collect();
        self.closure_with_extension_boundary(starts, &extensions)
    }

    fn reachable_from(&self, starts: Vec<ObjectAddress>) -> BTreeSet<ObjectAddress> {
        let mut result = BTreeSet::new();
        let mut queue: VecDeque<ObjectAddress> = starts.into();
        while let Some(current) = queue.pop_front() {
            if !result.insert(current) {
                continue;
            }
            for dependent in self.direct_dependents(current) {
                queue.push_back(dependent);
            }
        }
        result
    }

    fn closure_with_extension_boundary(
        &self,
        starts: Vec<ObjectAddress>,
        extensions: &BTreeSet<ObjectAddress>,
    ) -> BTreeSet<ObjectAddress> {
        let mut result = BTreeSet::new();
        let mut queue: VecDeque<ObjectAddress> = starts.into();
        while let Some(current) = queue.pop_front() {
            if !result.insert(current) {
                continue;
            }
            if let Some(extension) = self.extension_of(current)
                && !extensions.contains(&extension)
            {
                continue;
            }
            for dependent in self.direct_dependents(current) {
                queue.push_back(dependent);
            }
        }
        result
    }

    /// Applies a drop plan, removing the objects and their dependency rows.
    ///
    /// The plan is applied to a copy that replaces the catalog only when every
    /// step succeeds, so a failure leaves the catalog unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when an object cannot be removed.
    pub fn apply_drop(&mut self, plan: &DropPlan) -> Result<DropReport, CatalogError> {
        let mut staged = self.clone();
        let report = staged.apply_drop_in_place(plan)?;
        *self = staged;
        Ok(report)
    }

    /// Validates and renders a drop plan without changing the catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when an object cannot be removed.
    pub fn apply_drop_dry_run(&self, plan: &DropPlan) -> Result<DropReport, CatalogError> {
        let mut staged = self.clone();
        staged.apply_drop_in_place(plan)
    }

    fn apply_drop_in_place(&mut self, plan: &DropPlan) -> Result<DropReport, CatalogError> {
        let mut dropped = Vec::with_capacity(plan.order.len());
        for address in &plan.order {
            match self.drop_object(*address) {
                Ok(()) | Err(CatalogError::NotFound(_)) => dropped.push(*address),
                Err(error) => return Err(error),
            }
        }
        let addresses: BTreeSet<ObjectAddress> = dropped.iter().copied().collect();
        self.remove_dependencies_for(&addresses);
        Ok(DropReport { dropped })
    }

    fn drop_object(&mut self, address: ObjectAddress) -> Result<(), CatalogError> {
        match address.class {
            PG_CLASS_RELATION => self.drop_relation(address.object),
            PG_ATTRIBUTE_RELATION => {
                let attnum = i16::try_from(address.sub_id).map_err(|_| {
                    CatalogError::InvalidOperation(format!(
                        "attribute number {} does not fit in i16",
                        address.sub_id
                    ))
                })?;
                self.drop_attribute(address.object, attnum)
            }
            PG_NAMESPACE_RELATION => self.drop_namespace(address.object),
            PG_TYPE_RELATION => self.drop_type(address.object),
            PG_PROC_RELATION => self.drop_function(address.object),
            PG_INDEX_RELATION => self.drop_index(address.object),
            PG_CONSTRAINT_RELATION => self.drop_constraint(address.object),
            PG_AUTHID_RELATION => self.drop_role(address.object),
            PG_DATABASE_RELATION => self.drop_database(address.object),
            other => Err(CatalogError::InvalidOperation(format!(
                "cannot drop objects of catalog OID {}",
                other.value()
            ))),
        }
    }

    /// Returns the owner of `address`, when the object has one.
    ///
    /// Relations, attributes, namespaces, databases and functions carry an
    /// explicit owner. Indexes and constraints use their relation's owner,
    /// and types use their namespace's owner. Shared role addresses and
    /// auxiliary rows return `None`; only superusers may drop those.
    pub fn object_owner(&self, address: ObjectAddress) -> Option<Oid> {
        match address.class {
            PG_CLASS_RELATION | PG_ATTRIBUTE_RELATION => self
                .relation_by_oid(address.object)
                .ok()
                .map(|entry| entry.owner),
            PG_NAMESPACE_RELATION => self
                .namespace_by_oid(address.object)
                .ok()
                .map(|entry| entry.owner),
            PG_DATABASE_RELATION => self
                .database_by_oid(address.object)
                .ok()
                .map(|entry| entry.owner),
            PG_PROC_RELATION => self
                .function_by_oid(address.object)
                .ok()
                .map(|entry| entry.owner),
            PG_TYPE_RELATION => self
                .type_by_oid(address.object)
                .ok()
                .and_then(|entry| self.namespace_by_oid(entry.namespace).ok())
                .map(|entry| entry.owner),
            PG_INDEX_RELATION => self
                .index_by_oid(address.object)
                .ok()
                .and_then(|entry| self.relation_by_oid(entry.relation).ok())
                .map(|entry| entry.owner),
            PG_CONSTRAINT_RELATION => self
                .constraint_by_oid(address.object)
                .ok()
                .and_then(|entry| self.relation_by_oid(entry.relation).ok())
                .map(|entry| entry.owner),
            _ => None,
        }
    }
}

/// Plans a `DROP ... RESTRICT` or `DROP ... CASCADE` for `address`.
///
/// `RESTRICT` returns [`CatalogError::Blocked`] listing the direct dependents
/// when any exist; internal and pinned dependencies never block, and a
/// dropped extension's members go with it. `CASCADE` computes the dependent
/// closure and returns a topological order with dependents before the objects
/// they depend on. Extension members whose extension is not part of the plan
/// are reported in [`DropPlan::blocked`] instead of being dropped.
///
/// # Errors
///
/// Returns [`CatalogError::Blocked`] for a `RESTRICT` drop with dependents and
/// [`CatalogError::DependencyCycle`] when the cascade subgraph has a cycle.
pub fn plan_drop(
    catalog: &Catalog,
    address: ObjectAddress,
    behavior: DropBehavior,
) -> Result<DropPlan, CatalogError> {
    match behavior {
        DropBehavior::Restrict => {
            let blocking: Vec<ObjectAddress> = catalog
                .dependents_of(address)
                .filter(|dependency| blocks_restrict(address, dependency))
                .map(|dependency| dependency.dependent)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !blocking.is_empty() {
                return Err(CatalogError::Blocked {
                    object: address,
                    dependents: blocking,
                });
            }
            Ok(DropPlan {
                order: vec![address],
                blocked: Vec::new(),
            })
        }
        DropBehavior::Cascade => {
            let roots: BTreeSet<ObjectAddress> = BTreeSet::from([address]);
            let starts = catalog.direct_dependents(address);
            let full = catalog.reachable_from(starts.clone());
            let extensions: BTreeSet<ObjectAddress> = full
                .iter()
                .filter_map(|object| catalog.extension_of(*object))
                .filter(|extension| full.contains(extension) || roots.contains(extension))
                .collect();
            let closure = catalog.closure_with_extension_boundary(starts, &extensions);
            let mut nodes = closure;
            nodes.insert(address);

            let mut blocked = Vec::new();
            for object in &nodes {
                if *object == address {
                    continue;
                }
                if let Some(extension) = catalog.extension_of(*object)
                    && !extensions.contains(&extension)
                {
                    blocked.push((*object, vec![extension]));
                }
            }
            let droppable: BTreeSet<ObjectAddress> = nodes
                .iter()
                .copied()
                .filter(|object| {
                    !blocked
                        .iter()
                        .any(|(blocked_object, _)| blocked_object == object)
                })
                .collect();
            let order = topological_order(catalog, &droppable)?;
            Ok(DropPlan { order, blocked })
        }
    }
}

/// Returns `true` when a dependency prevents a `RESTRICT` drop.
fn blocks_restrict(address: ObjectAddress, dependency: &Dependency) -> bool {
    match dependency.kind {
        DependencyKind::Internal | DependencyKind::Pin => false,
        DependencyKind::Extension | DependencyKind::AutoExtension => {
            !(address.class == PG_EXTENSION_RELATION && dependency.referenced == address)
        }
        DependencyKind::Normal | DependencyKind::Auto => true,
    }
}

/// Sorts `nodes` so that every object precedes the objects it depends on.
fn topological_order(
    catalog: &Catalog,
    nodes: &BTreeSet<ObjectAddress>,
) -> Result<Vec<ObjectAddress>, CatalogError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Color {
        White,
        Gray,
        Black,
    }

    fn visit(
        catalog: &Catalog,
        node: ObjectAddress,
        nodes: &BTreeSet<ObjectAddress>,
        colors: &mut BTreeMap<ObjectAddress, Color>,
        postorder: &mut Vec<ObjectAddress>,
    ) -> Result<(), CatalogError> {
        colors.insert(node, Color::Gray);
        for referenced in catalog.direct_dependencies(node) {
            if !nodes.contains(&referenced) {
                continue;
            }
            match colors.get(&referenced).copied().unwrap_or(Color::White) {
                Color::White => visit(catalog, referenced, nodes, colors, postorder)?,
                Color::Gray => {
                    let cycle: Vec<ObjectAddress> = colors
                        .iter()
                        .filter(|(_, color)| **color == Color::Gray)
                        .map(|(address, _)| *address)
                        .collect();
                    return Err(CatalogError::DependencyCycle(cycle));
                }
                Color::Black => {}
            }
        }
        colors.insert(node, Color::Black);
        postorder.push(node);
        Ok(())
    }

    let mut colors: BTreeMap<ObjectAddress, Color> =
        nodes.iter().map(|node| (*node, Color::White)).collect();
    let mut postorder = Vec::with_capacity(nodes.len());
    for node in nodes {
        if colors.get(node).copied().unwrap_or(Color::White) == Color::White {
            visit(catalog, *node, nodes, &mut colors, &mut postorder)?;
        }
    }
    postorder.reverse();
    Ok(postorder)
}
