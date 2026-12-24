//! Catalog helpers shared by the DDL statements.

use std::collections::HashSet;

use rusty_catalog::{Catalog, CatalogError, IndexEntry, Oid};
use rusty_sql::ast::TypeName;

use crate::error::SpiBridgeError;

/// Resolves a parsed SQL type name to a type OID.
pub(crate) fn resolve_type_name(type_name: &TypeName) -> Result<u32, SpiBridgeError> {
    if !type_name.array_dims.is_empty() {
        return Err(SpiBridgeError::Unsupported(
            "array types are not supported".to_owned(),
        ));
    }
    let words = type_name.words.join(" ");
    let oid = match words.as_str() {
        "int" | "integer" | "int4" => rusty_types::oid::OID_INT4,
        "bigint" | "int8" => rusty_types::oid::OID_INT8,
        "smallint" | "int2" => rusty_types::oid::OID_INT2,
        "text" => rusty_types::oid::OID_TEXT,
        "varchar" | "character varying" => rusty_planner::types::OID_VARCHAR,
        "char" | "character" | "bpchar" => rusty_planner::types::OID_BPCHAR,
        "bool" | "boolean" => rusty_types::oid::OID_BOOL,
        "numeric" | "decimal" => rusty_types::oid::OID_NUMERIC,
        "real" | "float4" => rusty_types::oid::OID_FLOAT4,
        "double precision" | "float8" | "float" => rusty_types::oid::OID_FLOAT8,
        "date" => rusty_types::oid::OID_DATE,
        "timestamp" | "timestamp without time zone" => rusty_types::oid::OID_TIMESTAMP,
        "timestamptz" | "timestamp with time zone" => rusty_types::oid::OID_TIMESTAMPTZ,
        "time" | "time without time zone" => rusty_types::oid::OID_TIME,
        "timetz" | "time with time zone" => rusty_types::oid::OID_TIMETZ,
        "interval" => rusty_types::oid::OID_INTERVAL,
        "uuid" => rusty_types::oid::OID_UUID,
        "json" => rusty_types::oid::OID_JSON,
        "jsonb" => rusty_types::oid::OID_JSONB,
        "name" => rusty_types::oid::OID_NAME,
        "oid" => rusty_types::oid::OID_OID,
        _ => {
            return Err(SpiBridgeError::Sql {
                sqlstate: "42704".to_owned(),
                message: format!("type \"{words}\" does not exist"),
            });
        }
    };
    Ok(oid)
}

/// Returns the next free attribute number of a relation.
pub(crate) fn next_attribute_number(
    catalog: &Catalog,
    relation: Oid,
) -> Result<i16, SpiBridgeError> {
    let relation = catalog.relation_by_oid(relation)?;
    Ok(relation
        .columns
        .iter()
        .map(|column| column.attnum)
        .max()
        .unwrap_or(0)
        .saturating_add(1))
}

/// Finds an index by name.
pub(crate) fn index_by_name<'a>(catalog: &'a Catalog, name: &str) -> Option<&'a IndexEntry> {
    catalog.indexes().find(|index| index.name == name)
}

/// Rebuilds `catalog` without the given relations and indexes.
///
/// The catalog container has no removal API, so a `DROP` constructs a fresh
/// catalog from the surviving entries. Dependencies that mention a dropped
/// object are dropped with it.
pub(crate) fn catalog_without(
    catalog: &Catalog,
    relations: &HashSet<Oid>,
    indexes: &HashSet<Oid>,
) -> Result<Catalog, CatalogError> {
    let mut rebuilt = Catalog::new();
    for namespace in catalog.namespaces() {
        rebuilt.add_namespace(namespace.clone())?;
    }
    for relation in catalog.relations() {
        if !relations.contains(&relation.oid) {
            rebuilt.add_relation(relation.clone())?;
        }
    }
    for entry in catalog.types() {
        rebuilt.add_type(entry.clone())?;
    }
    for function in catalog.functions() {
        rebuilt.add_function(function.clone())?;
    }
    for constraint in catalog.constraints() {
        if relations.contains(&constraint.relation)
            || relations.contains(&constraint.referenced_relation)
            || indexes.contains(&constraint.index_oid)
        {
            continue;
        }
        rebuilt.add_constraint(constraint.clone())?;
    }
    for index in catalog.indexes() {
        if relations.contains(&index.relation) || indexes.contains(&index.oid) {
            continue;
        }
        rebuilt.add_index(index.clone())?;
    }
    for database in catalog.databases() {
        rebuilt.add_database(database.clone())?;
    }
    for role in catalog.roles() {
        rebuilt.add_role(role.clone())?;
    }
    for dependency in catalog.dependency_rows() {
        if relations.contains(&dependency.dependent.object)
            || relations.contains(&dependency.referenced.object)
        {
            continue;
        }
        rebuilt.add_dependency(*dependency)?;
    }
    let search_path: Vec<&str> = catalog.search_path().iter().map(String::as_str).collect();
    rebuilt.set_search_path(&search_path)?;
    Ok(rebuilt)
}
