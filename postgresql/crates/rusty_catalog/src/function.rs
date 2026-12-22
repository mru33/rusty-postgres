//! Function entries, the in-memory form of `pg_proc` rows.

use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// What kind of routine a `pg_proc` row describes (`prokind`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FunctionKind {
    /// An ordinary function (`f`).
    #[default]
    Normal,
    /// An aggregate (`a`).
    Aggregate,
    /// A window function (`w`).
    Window,
    /// A procedure (`p`).
    Procedure,
}

impl FunctionKind {
    /// Returns the one-byte `pg_proc.prokind` code.
    pub const fn code(self) -> char {
        match self {
            Self::Normal => 'f',
            Self::Aggregate => 'a',
            Self::Window => 'w',
            Self::Procedure => 'p',
        }
    }
}

/// Volatility class of a function (`pg_proc.provolatile`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Volatility {
    /// Always returns the same result for the same arguments (`i`).
    Immutable,
    /// May change within a statement (`s`).
    Stable,
    /// May change on every call (`v`), the default.
    #[default]
    Volatile,
}

impl Volatility {
    /// Returns the one-byte `pg_proc.provolatile` code.
    pub const fn code(self) -> char {
        match self {
            Self::Immutable => 'i',
            Self::Stable => 's',
            Self::Volatile => 'v',
        }
    }
}

/// A function, aggregate, window function or procedure (`pg_proc`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionEntry {
    /// Function OID (`pg_proc.oid`).
    pub oid: Oid,
    /// Function name (`proname`), stored in normalized form.
    pub name: String,
    /// Namespace OID (`pronamespace`).
    pub namespace: Oid,
    /// Owning role OID (`proowner`).
    pub owner: Oid,
    /// Input argument type OIDs (`proargtypes`), in order.
    pub arg_types: Vec<Oid>,
    /// Return type OID (`prorettype`).
    pub return_type: Oid,
    /// Implementation text (`prosrc`): a Rust symbol, SQL body or internal name.
    pub source: String,
    /// Routine kind (`prokind`).
    pub kind: FunctionKind,
    /// Volatility (`provolatile`).
    pub volatility: Volatility,
    /// Whether the function returns `NULL` on `NULL` input (`proisstrict`).
    pub strict: bool,
}

impl FunctionEntry {
    /// Creates a normal, volatile, non-strict function.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(
        oid: Oid,
        name: impl AsRef<str>,
        namespace: Oid,
        owner: Oid,
        arg_types: Vec<Oid>,
        return_type: Oid,
        source: impl Into<String>,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            namespace,
            owner,
            arg_types,
            return_type,
            source: source.into(),
            kind: FunctionKind::Normal,
            volatility: Volatility::Volatile,
            strict: false,
        })
    }

    /// Sets the routine kind.
    pub fn with_kind(mut self, kind: FunctionKind) -> Self {
        self.kind = kind;
        self
    }

    /// Sets the volatility.
    pub fn with_volatility(mut self, volatility: Volatility) -> Self {
        self.volatility = volatility;
        self
    }

    /// Sets the strictness flag.
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Renders a human-readable signature such as `foo(int4, text)`.
    pub fn signature(&self) -> String {
        let args: Vec<String> = self.arg_types.iter().map(|oid| oid.to_string()).collect();
        format!("{}({})", self.name, args.join(", "))
    }
}
