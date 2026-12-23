//! Type entries, the in-memory form of `pg_type` rows.

use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// A `pg_type.typcategory` code, grouped the way PostgreSQL groups types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TypeCategory {
    /// Array types (`A`).
    Array,
    /// Boolean types (`B`).
    Boolean,
    /// Composite types (`C`).
    Composite,
    /// Date/time types (`D`).
    DateTime,
    /// Enum types (`E`).
    Enum,
    /// Geometric types (`G`).
    Geometric,
    /// Network address types (`I`).
    Network,
    /// Numeric types (`N`).
    Numeric,
    /// Pseudo-types (`P`).
    Pseudo,
    /// Range types (`R`).
    Range,
    /// String types (`S`).
    String,
    /// Timespan types (`T`).
    Timespan,
    /// User-defined types (`U`), the default.
    #[default]
    User,
    /// Bit-string types (`V`).
    BitString,
    /// Unknown type (`X`).
    Unknown,
    /// Internal-use types (`Z`).
    Internal,
}

impl TypeCategory {
    /// Returns the one-byte category code.
    pub const fn code(self) -> char {
        match self {
            Self::Array => 'A',
            Self::Boolean => 'B',
            Self::Composite => 'C',
            Self::DateTime => 'D',
            Self::Enum => 'E',
            Self::Geometric => 'G',
            Self::Network => 'I',
            Self::Numeric => 'N',
            Self::Pseudo => 'P',
            Self::Range => 'R',
            Self::String => 'S',
            Self::Timespan => 'T',
            Self::User => 'U',
            Self::BitString => 'V',
            Self::Unknown => 'X',
            Self::Internal => 'Z',
        }
    }

    /// Parses a category code.
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'A' => Some(Self::Array),
            'B' => Some(Self::Boolean),
            'C' => Some(Self::Composite),
            'D' => Some(Self::DateTime),
            'E' => Some(Self::Enum),
            'G' => Some(Self::Geometric),
            'I' => Some(Self::Network),
            'N' => Some(Self::Numeric),
            'P' => Some(Self::Pseudo),
            'R' => Some(Self::Range),
            'S' => Some(Self::String),
            'T' => Some(Self::Timespan),
            'U' => Some(Self::User),
            'V' => Some(Self::BitString),
            'X' => Some(Self::Unknown),
            'Z' => Some(Self::Internal),
            _ => None,
        }
    }
}

/// A type definition (`pg_type`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeEntry {
    /// Type OID (`pg_type.oid`).
    pub oid: Oid,
    /// Type name (`typname`), stored in normalized form.
    pub name: String,
    /// Namespace OID (`typnamespace`).
    pub namespace: Oid,
    /// Storage length in bytes (`typlen`).
    ///
    /// Negative sentinels follow PostgreSQL: `-1` for varlena types and `-2`
    /// for C strings.
    pub typlen: i16,
    /// Whether the type is passed by value (`typbyval`).
    pub typbyval: bool,
    /// Type category (`typcategory`).
    pub category: TypeCategory,
    /// OID of this type's array type (`typarray`), or [`Oid::INVALID`].
    pub array_oid: Oid,
    /// For array types, the OID of the element type (`typelem`); otherwise
    /// [`Oid::INVALID`].
    pub element_oid: Oid,
}

impl TypeEntry {
    /// Creates a non-array type entry.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(
        oid: Oid,
        name: impl AsRef<str>,
        namespace: Oid,
        typlen: i16,
        typbyval: bool,
        category: TypeCategory,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            namespace,
            typlen,
            typbyval,
            category,
            array_oid: Oid::INVALID,
            element_oid: Oid::INVALID,
        })
    }

    /// Creates an array type entry with `element_oid` as its element type.
    ///
    /// Array types are varlena, passed by reference and in category
    /// [`TypeCategory::Array`]; their own `typarray` is invalid, as in
    /// PostgreSQL.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn array(
        oid: Oid,
        name: impl AsRef<str>,
        namespace: Oid,
        element_oid: Oid,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            namespace,
            typlen: -1,
            typbyval: false,
            category: TypeCategory::Array,
            array_oid: Oid::INVALID,
            element_oid,
        })
    }

    /// Sets the array type OID for this type.
    pub fn with_array(mut self, array_oid: Oid) -> Self {
        self.array_oid = array_oid;
        self
    }

    /// Returns `true` for array types (those with an element type).
    pub fn is_array(&self) -> bool {
        self.element_oid.is_valid()
    }
}
