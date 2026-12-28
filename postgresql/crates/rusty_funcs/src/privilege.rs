//! Privilege inquiry functions: `has_*_privilege`.
//!
//! The function registry has no catalog or session role context. The
//! embedding server installs a thread-local [`PrivilegeProvider`] through
//! [`set_privilege_provider`] while it evaluates a statement; the provider
//! resolves roles and objects against the live catalog and evaluates their
//! ACLs. Without a provider (or when a provider reports an unknown object
//! kind) the legacy behavior applies: the bootstrap superuser (`postgres`)
//! holds every privilege on existing objects and other roles hold none.
//! References that are zero OIDs or empty names denote unknown objects.
//! Privilege lists are validated as PostgreSQL's comma-separated,
//! case-insensitive privilege keywords.

use std::cell::RefCell;
use std::sync::Arc;

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT8, OID_OID, OID_TEXT};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Name of the bootstrap superuser role.
const BOOTSTRAP_SUPERUSER_NAME: &str = "postgres";

/// How a privilege inquiry names the user whose privileges are checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivilegeUser {
    /// A role name as given by the caller.
    Name(String),
    /// A role OID.
    Oid(u32),
}

/// How a privilege inquiry names the object whose ACL is checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivilegeObject {
    /// An object name as given by the caller.
    Name(String),
    /// An object OID.
    Oid(u32),
}

/// One object-specific ACL inquiry made by a `has_*_privilege` function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivilegeRequest {
    /// User to check; `None` selects the session's effective user.
    pub user: Option<PrivilegeUser>,
    /// Object kind such as `"table"`, `"schema"`, `"database"`, `"function"`,
    /// `"column"`, `"any_column"` or `"sequence"`.
    pub object_kind: &'static str,
    /// Object name or OID.
    pub object: PrivilegeObject,
    /// Comma-separated privilege keywords as given by the caller.
    pub privilege: String,
    /// Column name for `has_column_privilege`.
    pub column: Option<String>,
}

/// Error reported by a privilege provider, carrying an explicit SQLSTATE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivilegeProviderError {
    /// PostgreSQL SQLSTATE code.
    pub sqlstate: &'static str,
    /// User-facing error message.
    pub message: String,
}

impl PrivilegeProviderError {
    /// Creates a provider error from a SQLSTATE and message.
    pub fn new(sqlstate: &'static str, message: String) -> Self {
        Self { sqlstate, message }
    }
}

/// Callback evaluating one `has_*_privilege` inquiry against live catalog
/// state.
///
/// `Ok(Some(allowed))` is the evaluated answer, `Ok(None)` asks the function
/// to fall back to the legacy bootstrap-superuser check, and `Err` reports a
/// SQLSTATE-coded error such as an unknown role or object.
pub type PrivilegeProvider =
    Arc<dyn Fn(&PrivilegeRequest) -> Result<Option<bool>, PrivilegeProviderError> + Send + Sync>;

thread_local! {
    /// Per-thread privilege provider used by `has_*_privilege` functions.
    static PRIVILEGE_PROVIDER: RefCell<Option<PrivilegeProvider>> = const { RefCell::new(None) };
}

/// Installs the privilege provider for the current thread.
///
/// Passing `None` clears the provider and restores the legacy superuser-only
/// evaluation.
pub fn set_privilege_provider(provider: Option<PrivilegeProvider>) {
    PRIVILEGE_PROVIDER.with(|slot| *slot.borrow_mut() = provider);
}

/// Returns the privilege provider installed on the current thread.
fn privilege_provider() -> Option<PrivilegeProvider> {
    PRIVILEGE_PROVIDER.with(|slot| slot.borrow().clone())
}

/// OID of the bootstrap superuser role (`BOOTSTRAP_SUPERUSERID`).
const BOOTSTRAP_SUPERUSER_OID: u32 = 10;

/// A role or object reference that may be given by name or by OID.
#[derive(Clone)]
enum NameOrOid {
    /// A textual name.
    Name(String),
    /// A numeric OID.
    Oid(u32),
}

impl NameOrOid {
    /// Extracts a name or OID argument.
    fn from_datum(value: Option<&Datum>) -> Result<Self, FuncError> {
        match value {
            Some(Datum::Text(name)) => Ok(Self::Name(name.clone())),
            Some(Datum::Oid(oid)) => Ok(Self::Oid(*oid)),
            Some(Datum::Int4(oid)) => u32::try_from(*oid)
                .map(Self::Oid)
                .map_err(|_| FuncError::Overflow),
            Some(Datum::Int8(oid)) => u32::try_from(*oid)
                .map(Self::Oid)
                .map_err(|_| FuncError::Overflow),
            Some(Datum::RegRole(value)) => Ok(Self::Oid(value.0)),
            Some(Datum::RegClass(value)) => Ok(Self::Oid(value.0)),
            Some(Datum::RegNamespace(value)) => Ok(Self::Oid(value.0)),
            Some(Datum::RegProc(value)) => Ok(Self::Oid(value.0)),
            Some(Datum::RegType(value)) => Ok(Self::Oid(value.0)),
            other => Err(wrong_type("text or oid", other)),
        }
    }

    /// Whether this reference denotes the bootstrap superuser.
    fn is_bootstrap_superuser(&self) -> bool {
        match self {
            Self::Name(name) => name.eq_ignore_ascii_case(BOOTSTRAP_SUPERUSER_NAME),
            Self::Oid(oid) => *oid == BOOTSTRAP_SUPERUSER_OID,
        }
    }

    /// Whether this reference denotes an existing object.
    fn exists(&self) -> bool {
        match self {
            Self::Name(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    false
                } else {
                    trimmed.parse::<u32>().map_or(true, |oid| oid != 0)
                }
            }
            Self::Oid(oid) => *oid != 0,
        }
    }
}

/// Registers all `has_*_privilege` functions and their common overloads.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "has_table_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        table_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        table_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        table_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        table_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        table_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        table_privilege,
    )?;

    scalar(
        registry,
        "has_schema_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        schema_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        schema_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        schema_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        schema_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        schema_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        schema_privilege,
    )?;

    scalar(
        registry,
        "has_database_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        database_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        database_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        database_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        database_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        database_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        database_privilege,
    )?;

    scalar(
        registry,
        "has_function_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        function_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        function_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        function_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        function_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        function_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        function_privilege,
    )?;

    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        sequence_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        sequence_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        sequence_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        sequence_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        sequence_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        sequence_privilege,
    )?;

    scalar(
        registry,
        "has_type_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        type_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        type_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        type_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        type_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        type_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        type_privilege,
    )?;

    scalar(
        registry,
        "has_language_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        language_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        language_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        language_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        language_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        language_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        language_privilege,
    )?;

    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        any_column_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        any_column_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        any_column_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        any_column_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        any_column_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        any_column_privilege,
    )?;

    scalar(
        registry,
        "has_column_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        column_privilege,
    )?;
    scalar(
        registry,
        "has_column_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        column_privilege,
    )?;
    scalar(
        registry,
        "has_column_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        column_privilege,
    )?;
    scalar(
        registry,
        "has_column_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        column_privilege,
    )?;
    scalar(
        registry,
        "has_column_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        column_privilege,
    )?;
    scalar(
        registry,
        "has_column_privilege",
        &[OID_OID, OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        column_privilege,
    )?;

    const GENERIC_PRIVILEGE_SIGNATURES: [&[u32]; 6] = [
        &[OID_TEXT, OID_TEXT],
        &[OID_OID, OID_TEXT],
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        &[OID_TEXT, OID_OID, OID_TEXT],
        &[OID_OID, OID_TEXT, OID_TEXT],
        &[OID_OID, OID_OID, OID_TEXT],
    ];
    for (name, function) in [
        (
            "has_foreign_data_wrapper_privilege",
            foreign_data_wrapper_privilege as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        (
            "has_largeobject_privilege",
            largeobject_privilege as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        (
            "has_parameter_privilege",
            parameter_privilege as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        (
            "has_server_privilege",
            server_privilege as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        (
            "has_tablespace_privilege",
            tablespace_privilege as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
    ] {
        for args in GENERIC_PRIVILEGE_SIGNATURES {
            scalar(registry, name, args, OID_BOOL, true, function)?;
        }
    }

    // PostgreSQL's pg_has_role overloads take a role name or OID for the
    // current user form, and user + role name/OID plus a privilege keyword.
    // Integer overloads let untyped SQL integer literals resolve directly;
    // `(user, role)` pairs are also accepted as a membership shorthand.
    const PG_HAS_ROLE_SIGNATURES: [&[u32]; 26] = [
        &[OID_TEXT, OID_TEXT],
        &[OID_OID, OID_TEXT],
        &[OID_INT4, OID_TEXT],
        &[OID_INT8, OID_TEXT],
        &[OID_TEXT, OID_OID],
        &[OID_OID, OID_OID],
        &[OID_TEXT, OID_INT4],
        &[OID_OID, OID_INT4],
        &[OID_INT4, OID_OID],
        &[OID_INT4, OID_INT4],
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        &[OID_TEXT, OID_OID, OID_TEXT],
        &[OID_TEXT, OID_INT4, OID_TEXT],
        &[OID_TEXT, OID_INT8, OID_TEXT],
        &[OID_OID, OID_TEXT, OID_TEXT],
        &[OID_OID, OID_OID, OID_TEXT],
        &[OID_OID, OID_INT4, OID_TEXT],
        &[OID_OID, OID_INT8, OID_TEXT],
        &[OID_INT4, OID_TEXT, OID_TEXT],
        &[OID_INT4, OID_OID, OID_TEXT],
        &[OID_INT4, OID_INT4, OID_TEXT],
        &[OID_INT4, OID_INT8, OID_TEXT],
        &[OID_INT8, OID_TEXT, OID_TEXT],
        &[OID_INT8, OID_OID, OID_TEXT],
        &[OID_INT8, OID_INT4, OID_TEXT],
        &[OID_INT8, OID_INT8, OID_TEXT],
    ];
    for args in PG_HAS_ROLE_SIGNATURES {
        scalar(registry, "pg_has_role", args, OID_BOOL, true, pg_has_role)?;
    }
    Ok(())
}

/// Validates a `pg_has_role` privilege keyword.
///
/// PostgreSQL accepts `MEMBER`, `USAGE` and `SET` (plus their
/// `WITH GRANT/ADMIN OPTION` forms), case-insensitively. Anything else
/// reports SQLSTATE `22023`, matching the `has_*_privilege` helpers.
fn validate_role_privilege(privileges: &str) -> Result<(), FuncError> {
    for raw in privileges.split(',') {
        let token = raw.trim();
        let normalized = token
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        match normalized.as_str() {
            "MEMBER" | "USAGE" | "SET" | "MEMBER WITH GRANT OPTION"
            | "MEMBER WITH ADMIN OPTION" | "USAGE WITH GRANT OPTION"
            | "USAGE WITH ADMIN OPTION" | "SET WITH GRANT OPTION"
            | "SET WITH ADMIN OPTION" => {}
            _ => {
                return Err(FuncError::InvalidArgument(format!(
                    "unrecognized privilege type \"{token}\""
                )));
            }
        }
    }
    Ok(())
}

/// Maps a role reference to a known OID.
///
/// The registry has no role catalog, so only the bootstrap superuser and the
/// predefined `pg_database_owner` role are known. Unknown roles resolve to
/// `None` and have no membership.
fn known_role_oid(role: &NameOrOid) -> Option<u32> {
    match role {
        NameOrOid::Name(name) => {
            if name.eq_ignore_ascii_case(BOOTSTRAP_SUPERUSER_NAME) {
                Some(BOOTSTRAP_SUPERUSER_OID)
            } else if name.eq_ignore_ascii_case("pg_database_owner") {
                Some(6171)
            } else {
                None
            }
        }
        NameOrOid::Oid(BOOTSTRAP_SUPERUSER_OID) => Some(BOOTSTRAP_SUPERUSER_OID),
        NameOrOid::Oid(6171) => Some(6171),
        NameOrOid::Oid(_) => None,
    }
}

/// `pg_has_role(user, role, privilege)` and `pg_has_role(role, privilege)`.
///
/// The current user is the bootstrap superuser `postgres`. The superuser is
/// treated as a member of every known role, and any existing role is a member
/// of itself. Unknown roles return `false` (there is no role catalog to raise
/// PostgreSQL's `role "..." does not exist` error against).
fn pg_has_role(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.len() {
        2 => {
            if let Some(Datum::Text(privilege)) = args.get(1) {
                validate_role_privilege(privilege)?;
                let user = NameOrOid::Name(BOOTSTRAP_SUPERUSER_NAME.to_owned());
                let role = NameOrOid::from_datum(args.first())?;
                Ok(Datum::Bool(role_has_privilege(&user, &role)))
            } else {
                // Convenience `(user, role)` membership form.
                let user = NameOrOid::from_datum(args.first())?;
                let role = NameOrOid::from_datum(args.get(1))?;
                Ok(Datum::Bool(role_has_privilege(&user, &role)))
            }
        }
        3 => {
            validate_role_privilege(text_arg(args, 2)?)?;
            let user = NameOrOid::from_datum(args.first())?;
            let role = NameOrOid::from_datum(args.get(1))?;
            Ok(Datum::Bool(role_has_privilege(&user, &role)))
        }
        _ => Err(FuncError::InvalidArgument(
            "expected role and privilege arguments".to_owned(),
        )),
    }
}

/// Evaluates role membership for `pg_has_role`.
fn role_has_privilege(user: &NameOrOid, role: &NameOrOid) -> bool {
    let user_oid = known_role_oid(user);
    let role_oid = known_role_oid(role);
    match (user_oid, role_oid) {
        (Some(user_oid), Some(role_oid)) => {
            user_oid == BOOTSTRAP_SUPERUSER_OID || user_oid == role_oid
        }
        _ => {
            // A role that is not in the small known set still matches itself
            // when both references are identical non-empty values.
            !role_is_empty(role) && same_role_reference(user, role)
        }
    }
}

/// Returns whether a role reference is empty/invalid.
fn role_is_empty(role: &NameOrOid) -> bool {
    match role {
        NameOrOid::Name(name) => name.trim().is_empty(),
        NameOrOid::Oid(oid) => *oid == 0,
    }
}

/// Compares two role references without a catalog.
fn same_role_reference(left: &NameOrOid, right: &NameOrOid) -> bool {
    match (left, right) {
        (NameOrOid::Name(a), NameOrOid::Name(b)) => a.eq_ignore_ascii_case(b),
        (NameOrOid::Oid(a), NameOrOid::Oid(b)) => a == b,
        (NameOrOid::Name(_), NameOrOid::Oid(_))
        | (NameOrOid::Oid(_), NameOrOid::Name(_)) => false,
    }
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Extracts a text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

/// Validates PostgreSQL privilege keywords in a comma-separated list.
fn validate_privileges(privileges: &str) -> Result<(), FuncError> {
    if privileges.trim().is_empty() {
        return Ok(());
    }
    for raw in privileges.split(',') {
        let token = raw.trim();
        let normalized = token
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        match normalized.as_str() {
            "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "TRUNCATE" | "REFERENCES" | "TRIGGER"
            | "CREATE" | "CONNECT" | "TEMPORARY" | "TEMP" | "EXECUTE" | "USAGE" | "SET"
            | "ALTER SYSTEM" | "MAINTAIN" => {}
            _ => {
                return Err(FuncError::InvalidArgument(format!(
                    "unrecognized privilege type \"{token}\""
                )));
            }
        }
    }
    Ok(())
}

/// Evaluates a privilege check against the legacy role/object model.
fn evaluate(
    user: &NameOrOid,
    object: &NameOrOid,
    privileges: &str,
    column: Option<&str>,
) -> Result<Datum, FuncError> {
    validate_privileges(privileges)?;
    let column_exists = column.is_none_or(|name| !name.trim().is_empty());
    let allowed = column_exists && object.exists() && user.is_bootstrap_superuser();
    Ok(Datum::Bool(allowed))
}

/// Converts a reference to its provider form.
fn privilege_user(user: &NameOrOid) -> PrivilegeUser {
    match user {
        NameOrOid::Name(name) => PrivilegeUser::Name(name.clone()),
        NameOrOid::Oid(oid) => PrivilegeUser::Oid(*oid),
    }
}

/// Converts an object reference to its provider form.
fn privilege_object(object: &NameOrOid) -> PrivilegeObject {
    match object {
        NameOrOid::Name(name) => PrivilegeObject::Name(name.clone()),
        NameOrOid::Oid(oid) => PrivilegeObject::Oid(*oid),
    }
}

/// Evaluates a privilege inquiry against the installed provider, falling back
/// to the legacy role/object model when no provider can answer it.
fn evaluate_for_kind(
    kind: &'static str,
    user: Option<&NameOrOid>,
    object: &NameOrOid,
    privileges: &str,
    column: Option<&str>,
) -> Result<Datum, FuncError> {
    validate_privileges(privileges)?;
    if let Some(provider) = privilege_provider() {
        let request = PrivilegeRequest {
            user: user.map(privilege_user),
            object_kind: kind,
            object: privilege_object(object),
            privilege: privileges.to_owned(),
            column: column.map(str::to_owned),
        };
        match provider(&request) {
            Ok(Some(allowed)) => return Ok(Datum::Bool(allowed)),
            Ok(None) => {}
            Err(error) => {
                return Err(FuncError::Runtime {
                    sqlstate: error.sqlstate,
                    message: error.message,
                });
            }
        }
    }
    let fallback_user = user
        .cloned()
        .unwrap_or_else(|| NameOrOid::Name(BOOTSTRAP_SUPERUSER_NAME.to_owned()));
    evaluate(&fallback_user, object, privileges, column)
}

/// Common implementation of the two- and three-argument `has_*_privilege`
/// overloads for one object kind: `(object, privilege)` and
/// `(user, object, privilege)`.
fn generic_privilege_for(kind: &'static str, args: &[Datum]) -> Result<Datum, FuncError> {
    match args.len() {
        2 => {
            let object = NameOrOid::from_datum(args.first())?;
            let privileges = text_arg(args, 1)?;
            evaluate_for_kind(kind, None, &object, privileges, None)
        }
        3 => {
            let user = NameOrOid::from_datum(args.first())?;
            let object = NameOrOid::from_datum(args.get(1))?;
            let privileges = text_arg(args, 2)?;
            evaluate_for_kind(kind, Some(&user), &object, privileges, None)
        }
        _ => Err(FuncError::InvalidArgument(
            "expected object and privilege arguments".to_owned(),
        )),
    }
}

macro_rules! generic_privilege_function {
    ($name:ident, $kind:literal) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            generic_privilege_for($kind, args)
        }
    };
}

generic_privilege_function!(table_privilege, "table");
generic_privilege_function!(schema_privilege, "schema");
generic_privilege_function!(database_privilege, "database");
generic_privilege_function!(function_privilege, "function");
generic_privilege_function!(sequence_privilege, "sequence");
generic_privilege_function!(type_privilege, "type");
generic_privilege_function!(language_privilege, "language");
generic_privilege_function!(any_column_privilege, "any_column");
generic_privilege_function!(foreign_data_wrapper_privilege, "foreign_data_wrapper");
generic_privilege_function!(largeobject_privilege, "largeobject");
generic_privilege_function!(parameter_privilege, "parameter");
generic_privilege_function!(server_privilege, "server");
generic_privilege_function!(tablespace_privilege, "tablespace");

/// Implementation of `has_column_privilege`:
/// `(table, column, privilege)` and `(user, table, column, privilege)`.
fn column_privilege(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.len() {
        3 => {
            let object = NameOrOid::from_datum(args.first())?;
            let column = text_arg(args, 1)?;
            let privileges = text_arg(args, 2)?;
            evaluate_for_kind("column", None, &object, privileges, Some(column))
        }
        4 => {
            let user = NameOrOid::from_datum(args.first())?;
            let object = NameOrOid::from_datum(args.get(1))?;
            let column = text_arg(args, 2)?;
            let privileges = text_arg(args, 3)?;
            evaluate_for_kind("column", Some(&user), &object, privileges, Some(column))
        }
        _ => Err(FuncError::InvalidArgument(
            "expected table, column and privilege arguments".to_owned(),
        )),
    }
}
