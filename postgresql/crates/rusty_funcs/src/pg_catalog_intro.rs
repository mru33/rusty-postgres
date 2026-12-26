//! pg_catalog introspection function stubs for PostgreSQL parity.
//!
//! These are pure (catalog-context-free) implementations that return plausible
//! values for common client introspection queries. They intentionally avoid
//! depending on server catalog state; richer answers require engine-level
//! handling.

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT8, OID_OID, OID_TEXT};

use crate::error::FuncError;
use crate::registry::{scalar, Registry};

fn null_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn null_oid_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn true_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(true))
}

fn false_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

fn pg_get_userbyid(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = match args.first() {
        Some(Datum::Oid(oid)) => *oid,
        Some(Datum::Int4(v)) if *v >= 0 => *v as u32,
        Some(Datum::Int8(v)) if *v >= 0 => *v as u32,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected oid, got {}",
                other.type_name()
            )))
        }
    };
    let name = match oid {
        10 => "postgres",
        0 => "unknown",
        _ => "postgres",
    };
    Ok(Datum::Text(name.to_owned()))
}

fn pg_get_expr(args: &[Datum]) -> Result<Datum, FuncError> {
    // (pg_node_tree, relation_oid [, pretty_bool]) -> text
    // Without catalog node-tree decoding, return NULL for NULL input and
    // otherwise echo back a text node when it is already textual.
    match args.first() {
        None | Some(Datum::Null) => Ok(Datum::Null),
        Some(Datum::Text(t)) => {
            if t.is_empty() {
                Ok(Datum::Null)
            } else {
                Ok(Datum::Text(t.clone()))
            }
        }
        Some(other) => Ok(Datum::Text(other.to_string())),
    }
}

fn pg_table_is_visible(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Oid(0)) => Ok(Datum::Bool(false)),
        Some(Datum::Oid(_)) => Ok(Datum::Bool(true)),
        Some(Datum::Int4(v)) => Ok(Datum::Bool(*v != 0)),
        Some(Datum::Int8(v)) => Ok(Datum::Bool(*v != 0)),
        Some(Datum::Null) | None => Ok(Datum::Null),
        Some(other) => Err(FuncError::InvalidArgument(format!(
            "expected oid, got {}",
            other.type_name()
        ))),
    }
}

fn pg_get_indexdef_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    // Without catalog access we cannot reconstruct the index definition.
    Ok(Datum::Null)
}

fn pg_get_constraintdef_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

fn pg_get_viewdef_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    // Single-arg OID -> text definition stubs.
    for name in [
        "pg_get_functiondef",
        "pg_get_tabledef",
        "pg_get_function_arguments",
        "pg_get_function_result",
        "pg_get_function_identity_arguments",
        "pg_get_ruledef",
        "pg_get_triggerdef",
        "pg_get_partkeydef",
        "pg_get_partconstrdef",
    ] {
        scalar(registry, name, &[OID_OID], OID_TEXT, false, null_stub)?;
    }

    // Definitions that have common multi-arg overloads.
    scalar(registry, "pg_get_viewdef", &[OID_OID], OID_TEXT, false, pg_get_viewdef_stub)?;
    scalar(registry, "pg_get_viewdef", &[OID_OID, OID_BOOL], OID_TEXT, false, pg_get_viewdef_stub)?;
    scalar(registry, "pg_get_viewdef", &[OID_OID, OID_INT4], OID_TEXT, false, pg_get_viewdef_stub)?;

    scalar(registry, "pg_get_indexdef", &[OID_OID], OID_TEXT, false, pg_get_indexdef_stub)?;
    scalar(registry, "pg_get_indexdef", &[OID_OID, OID_INT4, OID_BOOL], OID_TEXT, false, pg_get_indexdef_stub)?;

    scalar(registry, "pg_get_constraintdef", &[OID_OID], OID_TEXT, false, pg_get_constraintdef_stub)?;
    scalar(registry, "pg_get_constraintdef", &[OID_OID, OID_BOOL], OID_TEXT, false, pg_get_constraintdef_stub)?;

    // pg_get_expr(pg_node_tree, relation_oid [, pretty_bool])
    scalar(registry, "pg_get_expr", &[OID_TEXT, OID_OID], OID_TEXT, false, pg_get_expr)?;
    scalar(registry, "pg_get_expr", &[OID_TEXT, OID_OID, OID_BOOL], OID_TEXT, false, pg_get_expr)?;

    scalar(
        registry,
        "pg_get_serial_sequence",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT,
        false,
        null_stub,
    )?;
    scalar(registry, "pg_get_userbyid", &[OID_OID], OID_TEXT, false, pg_get_userbyid)?;
    scalar(registry, "pg_get_userbyid", &[OID_INT4], OID_TEXT, false, pg_get_userbyid)?;
    scalar(registry, "pg_get_userbyid", &[OID_INT8], OID_TEXT, false, pg_get_userbyid)?;
    scalar(
        registry,
        "pg_get_replica_identity_index",
        &[OID_OID],
        OID_OID,
        false,
        null_oid_stub,
    )?;
    scalar(registry, "pg_get_replica_identity", &[OID_OID], OID_TEXT, false, null_stub)?;

    // Object description helpers (return NULL without comment catalog state).
    scalar(registry, "obj_description", &[OID_OID, OID_TEXT], OID_TEXT, false, null_stub)?;
    scalar(registry, "col_description", &[OID_OID, OID_INT4], OID_TEXT, false, null_stub)?;
    scalar(registry, "shobj_description", &[OID_OID, OID_TEXT], OID_TEXT, false, null_stub)?;

    // Visibility helpers used heavily by psql introspection queries.
    for name in [
        "pg_table_is_visible",
        "pg_type_is_visible",
        "pg_function_is_visible",
        "pg_operator_is_visible",
        "pg_opclass_is_visible",
        "pg_opfamily_is_visible",
        "pg_collation_is_visible",
        "pg_conversion_is_visible",
        "pg_ts_parser_is_visible",
        "pg_ts_dict_is_visible",
        "pg_ts_template_is_visible",
        "pg_ts_config_is_visible",
        "pg_is_other_temp_schema",
    ] {
        let is_temp = name == "pg_is_other_temp_schema";
        let f = if is_temp { false_stub as fn(&[Datum]) -> Result<Datum, FuncError> } else if name == "pg_table_is_visible" { pg_table_is_visible as fn(&[Datum]) -> Result<Datum, FuncError> } else { true_stub as fn(&[Datum]) -> Result<Datum, FuncError> };
        scalar(registry, name, &[OID_OID], OID_BOOL, false, f)?;
        scalar(registry, name, &[OID_INT4], OID_BOOL, false, f)?;
        scalar(registry, name, &[OID_INT8], OID_BOOL, false, f)?;
    }
    scalar(registry, "pg_my_temp_schema", &[], OID_OID, false, null_oid_stub)?;

    Ok(())
}
