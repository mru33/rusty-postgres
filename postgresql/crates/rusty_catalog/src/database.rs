//! Database entries, the in-memory form of `pg_database` rows.

use crate::acl::Acl;
use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// `PG_UTF8`: the server encoding code for UTF-8 in `pg_database.encoding`.
pub const ENCODING_UTF8: u32 = 6;

/// A database (`pg_database`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseEntry {
    /// Database OID (`pg_database.oid`).
    pub oid: Oid,
    /// Database name (`datname`), stored in normalized form.
    pub name: String,
    /// Owning role OID (`datdba`).
    pub owner: Oid,
    /// Server encoding (`encoding`); see [`ENCODING_UTF8`].
    pub encoding: u32,
    /// Whether new connections are allowed (`datallowconn`).
    pub allow_connections: bool,
    /// Whether the database can be used as a `CREATE DATABASE` template
    /// (`datistemplate`).
    pub is_template: bool,
    /// The database ACL (`pg_database.datacl`); empty means owner-only.
    pub acl: Acl,
}

impl DatabaseEntry {
    /// Creates a UTF-8 database that allows connections and is not a
    /// template.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(oid: Oid, name: impl AsRef<str>, owner: Oid) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            owner,
            encoding: ENCODING_UTF8,
            allow_connections: true,
            is_template: false,
            acl: Acl::default(),
        })
    }

    /// Marks the database as a template.
    pub fn as_template(mut self) -> Self {
        self.is_template = true;
        self
    }

    /// Disallows new connections, as `template0` does.
    pub fn without_connections(mut self) -> Self {
        self.allow_connections = false;
        self
    }

    /// Sets the database ACL.
    pub fn with_acl(mut self, acl: Acl) -> Self {
        self.acl = acl;
        self
    }
}
