//! Schema (namespace) entries, the in-memory form of `pg_namespace` rows.

use crate::acl::Acl;
use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// A schema: a named namespace that owns relations, types and functions.
///
/// Mirrors one row of `pg_namespace` (`oid`, `nspname`, `nspowner`,
/// `nspacl`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Namespace {
    /// The namespace OID (`pg_namespace.oid`).
    pub oid: Oid,
    /// The schema name (`pg_namespace.nspname`), stored in normalized form.
    pub name: String,
    /// The owning role OID (`pg_namespace.nspowner`).
    pub owner: Oid,
    /// The schema ACL (`pg_namespace.nspacl`); empty means owner-only.
    pub acl: Acl,
}

impl Namespace {
    /// Creates a namespace entry.
    ///
    /// The name is validated and truncated to 63 bytes but its case is
    /// preserved: callers pass the already-normalized name (folded for
    /// unquoted SQL, exact for quoted SQL).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(oid: Oid, name: impl AsRef<str>, owner: Oid) -> Result<Self, CatalogError> {
        let name = Ident::stored(name.as_ref())?.into_string();
        Ok(Self {
            oid,
            name,
            owner,
            acl: Acl::default(),
        })
    }

    /// Sets the schema ACL.
    pub fn with_acl(mut self, acl: Acl) -> Self {
        self.acl = acl;
        self
    }
}
