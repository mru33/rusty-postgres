//! pg_catalog introspection function stubs for PostgreSQL parity.

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_OID, OID_TEXT};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

fn null_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for name in [
        "pg_get_functiondef",
        "pg_get_viewdef",
        "pg_get_indexdef",
        "pg_get_constraintdef",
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
    scalar(registry, "pg_get_serial_sequence", &[OID_TEXT, OID_TEXT], OID_TEXT, false, null_stub)?;
    scalar(registry, "pg_get_userbyid", &[OID_OID], OID_TEXT, false, null_stub)?;
    scalar(registry, "pg_get_replica_identity_index", &[OID_OID], OID_OID, false, null_stub)?;
    scalar(registry, "pg_get_replica_identity", &[OID_OID], OID_TEXT, false, null_stub)?;
    Ok(())
}
