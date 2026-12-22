//! Role entries, the in-memory form of `pg_authid` rows.

use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// A role (user or group) from `pg_authid`.
///
/// Passwords and password expiry are deliberately absent: credentials will be
/// held by the authentication layer, not by the catalog entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleEntry {
    /// Role OID (`pg_authid.oid`).
    pub oid: Oid,
    /// Role name (`rolname`), stored in normalized form.
    pub name: String,
    /// Bypasses every permission check (`rolsuper`).
    pub superuser: bool,
    /// Inherits privileges of granted roles (`rolinherit`).
    pub inherit: bool,
    /// May create roles (`rolcreaterole`).
    pub create_role: bool,
    /// May create databases (`rolcreatedb`).
    pub create_db: bool,
    /// May log in (`rolcanlogin`).
    pub login: bool,
    /// May initiate replication (`rolreplication`).
    pub replication: bool,
    /// Bypasses row-level security (`rolbypassrls`).
    pub bypass_rls: bool,
    /// Connection limit (`rolconnlimit`), `-1` for unlimited.
    pub connection_limit: i32,
}

impl RoleEntry {
    /// Creates a plain `NOLOGIN` role with no special attributes.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(oid: Oid, name: impl AsRef<str>) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            superuser: false,
            inherit: true,
            create_role: false,
            create_db: false,
            login: false,
            replication: false,
            bypass_rls: false,
            connection_limit: -1,
        })
    }

    /// Sets the superuser flag.
    pub fn with_superuser(mut self, superuser: bool) -> Self {
        self.superuser = superuser;
        self
    }

    /// Sets the login flag.
    pub fn with_login(mut self, login: bool) -> Self {
        self.login = login;
        self
    }

    /// Sets the `INHERIT` flag.
    pub fn with_inherit(mut self, inherit: bool) -> Self {
        self.inherit = inherit;
        self
    }

    /// Sets the connection limit.
    pub fn with_connection_limit(mut self, limit: i32) -> Self {
        self.connection_limit = limit;
        self
    }
}
