//! Privilege inquiry functions: `has_*_privilege`.
//!
//! The function registry has no catalog or session role context. The
//! bootstrap superuser (`postgres`) holds every privilege on existing objects
//! and other roles hold none. References that are zero OIDs or empty names
//! denote unknown objects. Privilege lists are validated as PostgreSQL's
//! comma-separated, case-insensitive privilege keywords.

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_OID, OID_TEXT};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Name of the bootstrap superuser role.
const BOOTSTRAP_SUPERUSER_NAME: &str = "postgres";

/// OID of the bootstrap superuser role (`BOOTSTRAP_SUPERUSERID`).
const BOOTSTRAP_SUPERUSER_OID: u32 = 10;

/// A role or object reference that may be given by name or by OID.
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
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_table_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_schema_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_schema_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_database_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_database_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_function_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_function_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_sequence_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_type_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_type_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_language_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_language_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;

    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_TEXT, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_TEXT, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_OID, OID_TEXT, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
    )?;
    scalar(
        registry,
        "has_any_column_privilege",
        &[OID_OID, OID_OID, OID_TEXT],
        OID_BOOL,
        true,
        generic_privilege,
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
    for name in [
        "has_foreign_data_wrapper_privilege",
        "has_largeobject_privilege",
        "has_parameter_privilege",
        "has_server_privilege",
        "has_tablespace_privilege",
    ] {
        for args in GENERIC_PRIVILEGE_SIGNATURES {
            scalar(registry, name, args, OID_BOOL, true, generic_privilege)?;
        }
    }
    Ok(())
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

/// Evaluates a privilege check against the registry's role/object model.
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

/// Common implementation of the two- and three-argument `has_*_privilege`
/// overloads: `(object, privilege)` and `(user, object, privilege)`.
fn generic_privilege(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.len() {
        2 => {
            let object = NameOrOid::from_datum(args.first())?;
            let privileges = text_arg(args, 1)?;
            let user = NameOrOid::Name(BOOTSTRAP_SUPERUSER_NAME.to_owned());
            evaluate(&user, &object, privileges, None)
        }
        3 => {
            let user = NameOrOid::from_datum(args.first())?;
            let object = NameOrOid::from_datum(args.get(1))?;
            let privileges = text_arg(args, 2)?;
            evaluate(&user, &object, privileges, None)
        }
        _ => Err(FuncError::InvalidArgument(
            "expected object and privilege arguments".to_owned(),
        )),
    }
}

/// Implementation of `has_column_privilege`:
/// `(table, column, privilege)` and `(user, table, column, privilege)`.
fn column_privilege(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.len() {
        3 => {
            let object = NameOrOid::from_datum(args.first())?;
            let column = text_arg(args, 1)?;
            let privileges = text_arg(args, 2)?;
            let user = NameOrOid::Name(BOOTSTRAP_SUPERUSER_NAME.to_owned());
            evaluate(&user, &object, privileges, Some(column))
        }
        4 => {
            let user = NameOrOid::from_datum(args.first())?;
            let object = NameOrOid::from_datum(args.get(1))?;
            let column = text_arg(args, 2)?;
            let privileges = text_arg(args, 3)?;
            evaluate(&user, &object, privileges, Some(column))
        }
        _ => Err(FuncError::InvalidArgument(
            "expected table, column and privilege arguments".to_owned(),
        )),
    }
}
