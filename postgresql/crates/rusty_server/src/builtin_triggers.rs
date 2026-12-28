//! Built-in trigger functions.
//!
//! PostgreSQL exposes `tsvector_update_trigger`,
//! `tsvector_update_trigger_column` and
//! `suppress_redundant_updates_trigger` as built-in functions. They have
//! registry `pg_proc` rows but no user-defined `FunctionMeta`, so the trigger
//! firing path dispatches them here by name.

use std::sync::OnceLock;

use rusty_funcs::Registry;
use rusty_plpgsql::{TriggerContext, TriggerLevel, TriggerOp, TriggerResult, TriggerWhen};
use rusty_types::Datum;

use crate::error::DbError;

/// Name of the `tsvector_update_trigger` built-in.
pub(crate) const TSVECTOR_UPDATE_TRIGGER: &str = "tsvector_update_trigger";
/// Name of the `tsvector_update_trigger_column` built-in.
pub(crate) const TSVECTOR_UPDATE_TRIGGER_COLUMN: &str = "tsvector_update_trigger_column";
/// Name of the `suppress_redundant_updates_trigger` built-in.
pub(crate) const SUPPRESS_REDUNDANT_UPDATES_TRIGGER: &str = "suppress_redundant_updates_trigger";

/// The built-in trigger function names.
const BUILTIN_TRIGGER_FUNCTIONS: [&str; 3] = [
    TSVECTOR_UPDATE_TRIGGER,
    TSVECTOR_UPDATE_TRIGGER_COLUMN,
    SUPPRESS_REDUNDANT_UPDATES_TRIGGER,
];

/// SQLSTATE for a trigger function called in an unsupported trigger context.
const TRIGGER_PROTOCOL_VIOLATED: &str = "39P01";

/// Returns the shared built-in function registry.
fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::bootstrap)
}

/// Returns whether `name` is a built-in trigger function.
pub(crate) fn is_builtin_trigger_function(name: &str) -> bool {
    BUILTIN_TRIGGER_FUNCTIONS.contains(&name)
}

/// Returns the registry OID of a built-in trigger function.
pub(crate) fn oid_for_name(name: &str) -> Option<u32> {
    if !is_builtin_trigger_function(name) {
        return None;
    }
    registry()
        .iter()
        .find(|definition| definition.name == name)
        .map(|definition| definition.oid)
}

/// Returns the built-in trigger function name for a registry OID.
pub(crate) fn name_for_oid(oid: u32) -> Option<&'static str> {
    let definition = registry().get_by_oid(oid)?;
    is_builtin_trigger_function(definition.name).then_some(definition.name)
}

/// Invokes a built-in trigger function with the trigger's context.
pub(crate) fn invoke(name: &str, context: &TriggerContext) -> Result<TriggerResult, DbError> {
    match name {
        TSVECTOR_UPDATE_TRIGGER => tsvector_update_trigger(context, false),
        TSVECTOR_UPDATE_TRIGGER_COLUMN => tsvector_update_trigger(context, true),
        SUPPRESS_REDUNDANT_UPDATES_TRIGGER => suppress_redundant_updates_trigger(context),
        other => Err(DbError::new(
            "42883",
            format!("function {other}() does not exist"),
        )),
    }
}

/// Implements `tsvector_update_trigger` and `tsvector_update_trigger_column`.
///
/// Trigger arguments are `<tsvector_column>, <config>, <text_column>...`,
/// where `<config>` is either a text search configuration name or, when
/// `config_from_column` is true, the name of a column holding that name.
fn tsvector_update_trigger(
    context: &TriggerContext,
    config_from_column: bool,
) -> Result<TriggerResult, DbError> {
    let function_name = if config_from_column {
        TSVECTOR_UPDATE_TRIGGER_COLUMN
    } else {
        TSVECTOR_UPDATE_TRIGGER
    };
    if context.when != TriggerWhen::Before {
        return Err(protocol_error(format!(
            "{function_name} must be fired BEFORE event"
        )));
    }
    if context.level != TriggerLevel::Row {
        return Err(protocol_error(format!(
            "{function_name} must be fired FOR EACH ROW"
        )));
    }
    if !matches!(context.op, TriggerOp::Insert | TriggerOp::Update) {
        return Err(protocol_error(format!(
            "{function_name} must be fired for INSERT or UPDATE"
        )));
    }
    let Some(new_fields) = &context.new else {
        return Err(protocol_error(format!(
            "{function_name} requires a NEW row"
        )));
    };
    if context.argv.len() < 3 {
        return Err(DbError::new(
            "22023",
            format!("{function_name} requires at least 3 arguments"),
        ));
    }

    let tsvector_column = &context.argv[0];
    let Some(tsvector_index) = new_fields
        .iter()
        .position(|(name, _)| name == tsvector_column)
    else {
        return Err(missing_column(tsvector_column, context));
    };

    let config = if config_from_column {
        let config_column = &context.argv[1];
        let value = column_value(new_fields, config_column, context)?;
        match value {
            Datum::Null => {
                let mut fields = new_fields.clone();
                fields[tsvector_index].1 = Datum::Null;
                return Ok(TriggerResult {
                    row: Some(fields),
                    notices: Vec::new(),
                });
            }
            Datum::Text(text) => text.clone(),
            other => other.to_string(),
        }
    } else {
        context.argv[1].clone()
    };

    let mut combined = String::new();
    for (position, column) in context.argv[2..].iter().enumerate() {
        let value = column_value(new_fields, column, context)?;
        if position != 0 {
            combined.push(' ');
        }
        if !value.is_null() {
            combined.push_str(&value.to_string());
        }
    }

    let vector = registry()
        .call("to_tsvector", &[Datum::Text(config), Datum::Text(combined)])
        .map_err(|error| DbError::new(error.sqlstate(), error.to_string()))?;
    let mut fields = new_fields.clone();
    fields[tsvector_index].1 = vector;
    Ok(TriggerResult {
        row: Some(fields),
        notices: Vec::new(),
    })
}

/// Implements `suppress_redundant_updates_trigger`.
///
/// Returns `NULL` (skipping the update) when every `NEW` column equals the
/// corresponding `OLD` column, and `NEW` otherwise.
fn suppress_redundant_updates_trigger(context: &TriggerContext) -> Result<TriggerResult, DbError> {
    if context.when != TriggerWhen::Before {
        return Err(protocol_error(
            "suppress_redundant_updates_trigger must be fired BEFORE event",
        ));
    }
    if context.level != TriggerLevel::Row {
        return Err(protocol_error(
            "suppress_redundant_updates_trigger must be fired FOR EACH ROW",
        ));
    }
    if context.op != TriggerOp::Update {
        return Err(protocol_error(
            "suppress_redundant_updates_trigger must be fired for UPDATE",
        ));
    }
    let Some(old_fields) = &context.old else {
        return Err(protocol_error(
            "suppress_redundant_updates_trigger requires an OLD row",
        ));
    };
    let Some(new_fields) = &context.new else {
        return Err(protocol_error(
            "suppress_redundant_updates_trigger requires a NEW row",
        ));
    };

    let mut unchanged = old_fields.len() == new_fields.len();
    if unchanged {
        for (name, old_value) in old_fields {
            let Some((_, new_value)) = new_fields.iter().find(|(field, _)| field == name) else {
                unchanged = false;
                break;
            };
            if !datums_equal(old_value, new_value) {
                unchanged = false;
                break;
            }
        }
    }

    Ok(TriggerResult {
        row: if unchanged {
            None
        } else {
            Some(new_fields.clone())
        },
        notices: Vec::new(),
    })
}

/// Builds a trigger-protocol error.
fn protocol_error(message: impl Into<String>) -> DbError {
    DbError::new(TRIGGER_PROTOCOL_VIOLATED, message)
}

/// Builds the error for a trigger argument naming a missing table column.
fn missing_column(column: &str, context: &TriggerContext) -> DbError {
    DbError::new(
        "42703",
        format!(
            "column \"{column}\" of relation \"{}\" does not exist",
            context.table_name
        ),
    )
}

/// Reads a column value from a trigger's NEW row.
fn column_value<'a>(
    fields: &'a [(String, Datum)],
    column: &str,
    context: &TriggerContext,
) -> Result<&'a Datum, DbError> {
    fields
        .iter()
        .find(|(name, _)| name == column)
        .map(|(_, value)| value)
        .ok_or_else(|| missing_column(column, context))
}

/// Compares two datums for equality, treating NULL = NULL as equal and
/// NULL versus a non-NULL value as unequal.
fn datums_equal(left: &Datum, right: &Datum) -> bool {
    match (left.is_null(), right.is_null()) {
        (true, true) => true,
        (true, false) | (false, true) => false,
        (false, false) => {
            if left == right {
                return true;
            }
            matches!(
                registry().call("eq", &[left.clone(), right.clone()]),
                Ok(Datum::Bool(true))
            )
        }
    }
}
