//! ACL placeholder used until real `aclitem[]` support lands.
//!
//! PostgreSQL stores per-object grants as `aclitem[]` and resolves access
//! through the owner, the role's memberships, `PUBLIC` grants and superuser
//! status. None of that is implemented yet. This module models the
//! owner-only default so callers can already write permission checks.

use std::fmt;

use crate::error::CatalogError;
use crate::oid::Oid;

/// The privilege being checked.
///
/// The variants mirror PostgreSQL's ACL privilege letters. Every privilege is
/// treated the same by the placeholder implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Privilege {
    /// `SELECT`.
    Select,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
    /// `CREATE` (on schemas, databases, tablespaces).
    Create,
    /// `USAGE` (on schemas, sequences, types).
    Usage,
    /// `EXECUTE` (on functions).
    Execute,
    /// `CONNECT` (on databases).
    Connect,
    /// `TEMP` (on databases).
    Temporary,
}

impl Privilege {
    /// Returns the privilege's SQL keyword.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Create => "CREATE",
            Self::Usage => "USAGE",
            Self::Execute => "EXECUTE",
            Self::Connect => "CONNECT",
            Self::Temporary => "TEMP",
        }
    }
}

impl fmt::Display for Privilege {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Placeholder for a PostgreSQL ACL.
///
/// Today this is the "owner only" default: the owner has every privilege,
/// superusers bypass checks, and everybody else is denied. Explicit grants,
/// `PUBLIC`, and role membership will extend this type without changing the
/// call sites that use [`AclPlaceholder::check`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AclPlaceholder {
    explicit_grants: usize,
}

impl AclPlaceholder {
    /// Returns the default owner-only ACL.
    pub const fn owner_only() -> Self {
        Self { explicit_grants: 0 }
    }

    /// Returns the number of explicit grant entries.
    ///
    /// Always zero until real ACL storage lands.
    pub const fn explicit_grants(&self) -> usize {
        self.explicit_grants
    }

    /// Checks `privilege` for `role` on an object owned by `owner`.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::PermissionDenied`] unless `role` is the owner
    /// or a superuser.
    pub fn check(
        &self,
        owner: Oid,
        role: Oid,
        is_superuser: bool,
        privilege: Privilege,
    ) -> Result<(), CatalogError> {
        if role == owner || is_superuser {
            return Ok(());
        }
        Err(CatalogError::PermissionDenied(format!(
            "{privilege} on object owned by role OID {}",
            owner.value()
        )))
    }
}
