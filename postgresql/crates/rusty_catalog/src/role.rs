//! Role entries, the in-memory form of `pg_authid` rows.

use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// A role (user or group) from `pg_authid`.
///
/// Passwords and password expiry are not part of this entry; the
/// `pg_authid.rolpassword` column is written as NULL.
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
    /// Hashed password (`rolpassword`), or `None` when no password is set.
    pub password: Option<String>,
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
            password: None,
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

    /// Sets the hashed password.
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }
}

/// The options of one role membership.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoleMembershipOptions {
    /// The member may grant the role to others (`ADMIN OPTION`).
    pub admin: bool,
    /// The member inherits the role's privileges (`INHERIT OPTION`).
    pub inherit: bool,
    /// The member may `SET ROLE` to the role (`SET OPTION`).
    pub set: bool,
}

impl RoleMembershipOptions {
    /// The default options of a fresh `GRANT role TO member`: inherit and set,
    /// no admin.
    pub const fn grant() -> Self {
        Self {
            admin: false,
            inherit: true,
            set: true,
        }
    }
}
/// One `pg_auth_members` row: `member` is a member of `role`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthMemberEntry {
    /// Row OID (`pg_auth_members.oid`).
    pub oid: Oid,
    /// The granted role (`roleid`).
    pub role: Oid,
    /// The role receiving the membership (`member`).
    pub member: Oid,
    /// The role that made the grant (`grantor`).
    pub grantor: Oid,
    /// Whether the member may re-grant the role (`admin_option`).
    pub admin_option: bool,
    /// Whether the member inherits the role's privileges (`inherit_option`).
    pub inherit_option: bool,
    /// Whether the member may `SET ROLE` to this role (`set_option`).
    pub set_option: bool,
}

impl AuthMemberEntry {
    /// Creates a membership without admin option that inherits and may be
    /// set to.
    pub const fn new(oid: Oid, role: Oid, member: Oid, grantor: Oid) -> Self {
        Self {
            oid,
            role,
            member,
            grantor,
            admin_option: false,
            inherit_option: true,
            set_option: true,
        }
    }

    /// Sets the admin option.
    pub const fn with_admin_option(mut self, admin_option: bool) -> Self {
        self.admin_option = admin_option;
        self
    }

    /// Sets the inherit option.
    pub const fn with_inherit_option(mut self, inherit_option: bool) -> Self {
        self.inherit_option = inherit_option;
        self
    }

    /// Sets the set option.
    pub const fn with_set_option(mut self, set_option: bool) -> Self {
        self.set_option = set_option;
        self
    }
}
