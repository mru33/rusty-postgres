//! Dependency tracking, the in-memory form of `pg_depend` rows.

use crate::oid::Oid;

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
            'p' => Some(Self::Pin),
            _ => None,
        }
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
