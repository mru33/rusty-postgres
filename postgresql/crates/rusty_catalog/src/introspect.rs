//! Catalog introspection helpers used by the server, `psql` and `pg_dump`.
//!
//! Every method is implemented on [`Catalog`] and reads only its public
//! lookup API, so the same helpers work for a bootstrapped in-memory catalog
//! and for one loaded from a [`crate::CatalogStore`].
//!
//! Rendered SQL follows PostgreSQL's `pg_get_*def` conventions: identifiers
//! are quoted with [`quote_ident`], constraint definitions omit the
//! `CONSTRAINT name` prefix, and index definitions name the index unqualified
//! while qualifying the indexed table.

use rusty_types::Datum;

use crate::catalog::Catalog;
use crate::constraint::{ConstraintKind, ForeignKeyAction};
use crate::name::quote_ident;
use crate::oid::{
    BTREE_AM, Oid, PG_ATTRIBUTE_RELATION, PG_CLASS_RELATION, PG_DESCRIPTION_RELATION,
};
use crate::relation::{Persistence, RelKind};
use crate::system::{access_method_name, oid_datum};

/// One column of a [`RelationDescription`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDescription {
    /// Attribute number.
    pub attnum: i16,
    /// Column name.
    pub name: String,
    /// SQL type name.
    pub type_name: String,
    /// `psql`-style definition: name, type, `NOT NULL`, default.
    pub definition: String,
    /// Whether the column is `NOT NULL`.
    pub not_null: bool,
    /// Default expression, if any.
    pub default: Option<String>,
    /// Comment from `pg_description`, if any.
    pub comment: Option<String>,
}

/// One index of a [`RelationDescription`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDescription {
    /// Index OID.
    pub oid: Oid,
    /// Index name.
    pub name: String,
    /// Rendered `CREATE INDEX` statement.
    pub definition: String,
}

/// One constraint of a [`RelationDescription`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintDescription {
    /// Constraint OID.
    pub oid: Oid,
    /// Constraint name.
    pub name: String,
    /// Rendered constraint definition.
    pub definition: String,
}

/// An aggregated description of one relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationDescription {
    /// Relation OID.
    pub oid: Oid,
    /// Schema-qualified, quoted relation name.
    pub qualified_name: String,
    /// Relation kind.
    pub kind: RelKind,
    /// Table access method name.
    pub access_method: String,
    /// Owning role OID.
    pub owner: Oid,
    /// Owning role name, when the role exists.
    pub owner_name: Option<String>,
    /// Crash-safety class.
    pub persistence: Persistence,
    /// Columns in attribute-number order, dropped columns excluded.
    pub columns: Vec<ColumnDescription>,
    /// Indexes of the relation.
    pub indexes: Vec<IndexDescription>,
    /// Constraints of the relation.
    pub constraints: Vec<ConstraintDescription>,
    /// Comment on the relation itself, if any.
    pub comment: Option<String>,
}

impl Catalog {
    /// Returns the schema-qualified, quoted name of a relation.
    pub fn relation_qualified_name(&self, oid: Oid) -> Option<String> {
        let relation = self.relation_by_oid(oid).ok()?;
        let namespace = self.namespace_by_oid(relation.namespace).ok()?;
        Some(format!(
            "{}.{}",
            quote_ident(&namespace.name),
            quote_ident(&relation.name)
        ))
    }

    /// Returns the SQL type name for a type OID.
    ///
    /// Array types render as `element[]`. Internal catalog names are mapped to
    /// their SQL spellings (`int4` to `integer`, `bool` to `boolean`, and so
    /// on). Type modifiers are not applied.
    pub fn type_name(&self, oid: Oid) -> Option<String> {
        self.type_name_at(oid, 0)
    }

    fn type_name_at(&self, oid: Oid, depth: usize) -> Option<String> {
        let entry = self.type_by_oid(oid).ok()?;
        if entry.element_oid.is_valid()
            && depth < 8
            && let Some(element) = self.type_name_at(entry.element_oid, depth + 1)
        {
            return Some(format!("{element}[]"));
        }
        Some(sql_type_name(&entry.name).to_owned())
    }

    /// Returns a `CREATE [UNIQUE] INDEX` statement for an index.
    ///
    /// Expression columns and partial-index predicates come from the
    /// `pg_index` entry.
    pub fn indexdef(&self, index_oid: Oid) -> Option<String> {
        let index = self.index_by_oid(index_oid).ok()?;
        let table = self.relation_qualified_name(index.relation)?;
        let mut parts = Vec::new();
        let mut expression_position = 0;
        for column in &index.columns {
            match *column {
                0 => {
                    if let Some(expression) = index.expressions.get(expression_position) {
                        parts.push(expression.clone());
                    }
                    expression_position += 1;
                }
                positive if positive > 0 => {
                    let name = self
                        .attribute_by_number(index.relation, positive)
                        .map_or_else(
                            |_| format!("column_{positive}"),
                            |entry| quote_ident(&entry.name),
                        );
                    parts.push(name);
                }
                system => parts.push(format!("system_column_{}", -i32::from(system))),
            }
        }
        for expression in index.expressions.iter().skip(expression_position) {
            parts.push(expression.clone());
        }
        let unique = if index.unique { "UNIQUE " } else { "" };
        let mut definition = format!(
            "CREATE {unique}INDEX {} ON {table} USING {} ({})",
            quote_ident(&index.name),
            index_method_name(index.access_method),
            parts.join(", ")
        );
        if let Some(predicate) = &index.predicate
            && !predicate.is_empty()
        {
            definition.push_str(&format!(" WHERE {predicate}"));
        }
        Some(definition)
    }

    /// Returns the definition of a constraint.
    ///
    /// The rendering covers `CHECK`, `NOT NULL`, `UNIQUE`, `PRIMARY KEY`,
    /// `FOREIGN KEY ... REFERENCES ... ON DELETE/UPDATE` and `EXCLUDE`. Like
    /// PostgreSQL's `pg_get_constraintdef`, the `CONSTRAINT name` prefix is
    /// not included.
    pub fn constraintdef(&self, constraint_oid: Oid) -> Option<String> {
        let constraint = self.constraint_by_oid(constraint_oid).ok()?;
        match constraint.kind {
            ConstraintKind::Check => Some(format!(
                "CHECK ({})",
                constraint.expression.as_deref().unwrap_or("true")
            )),
            ConstraintKind::NotNull => Some("NOT NULL".to_owned()),
            ConstraintKind::Unique => Some(format!(
                "UNIQUE ({})",
                self.constraint_columns(constraint.relation, &constraint.columns)
            )),
            ConstraintKind::PrimaryKey => Some(format!(
                "PRIMARY KEY ({})",
                self.constraint_columns(constraint.relation, &constraint.columns)
            )),
            ConstraintKind::Exclusion => Some(format!(
                "EXCLUDE ({})",
                self.constraint_columns(constraint.relation, &constraint.columns)
            )),
            ConstraintKind::ForeignKey => {
                let referenced = self.relation_qualified_name(constraint.referenced_relation)?;
                let mut definition = format!(
                    "FOREIGN KEY ({}) REFERENCES {referenced}",
                    self.constraint_columns(constraint.relation, &constraint.columns)
                );
                if !constraint.referenced_columns.is_empty() {
                    definition.push_str(&format!(
                        " ({})",
                        self.constraint_columns(
                            constraint.referenced_relation,
                            &constraint.referenced_columns
                        )
                    ));
                }
                if constraint.on_delete != ForeignKeyAction::NoAction {
                    definition.push_str(&format!(" ON DELETE {}", constraint.on_delete.sql()));
                }
                if constraint.on_update != ForeignKeyAction::NoAction {
                    definition.push_str(&format!(" ON UPDATE {}", constraint.on_update.sql()));
                }
                Some(definition)
            }
        }
    }

    fn constraint_columns(&self, relation: Oid, columns: &[i16]) -> String {
        columns
            .iter()
            .filter_map(|attnum| {
                self.attribute_by_number(relation, *attnum)
                    .ok()
                    .map(|attribute| quote_ident(&attribute.name))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Returns the default expression of a column.
    ///
    /// The `pg_attrdef` row is authoritative; when no such row exists the
    /// projected `Attribute::default_expr` is used, which keeps in-memory
    /// catalogs without a durable store working.
    pub fn column_default(&self, relation: Oid, attnum: i16) -> Option<String> {
        let key = [oid_datum(relation), Datum::Int2(attnum)];
        if let Ok(row) = self.aux_row(crate::oid::PG_ATTRDEF_RELATION, &key)
            && let Some(Datum::Text(expression)) = row.values.get(3)
        {
            return Some(expression.clone());
        }
        self.attribute_by_number(relation, attnum)
            .ok()
            .and_then(|attribute| attribute.default_expr.clone())
    }

    /// Returns a `psql`-style column definition: name, type, `NOT NULL` and
    /// default.
    ///
    /// Dropped or missing columns return `None`.
    pub fn column_definition(&self, relation: Oid, attnum: i16) -> Option<String> {
        let attribute = self.attribute_by_number(relation, attnum).ok()?;
        if attribute.dropped {
            return None;
        }
        let type_name = self
            .type_name(attribute.type_oid)
            .unwrap_or_else(|| format!("oid_{}", attribute.type_oid.value()));
        let mut definition = format!("{} {type_name}", quote_ident(&attribute.name));
        if attribute.not_null {
            definition.push_str(" NOT NULL");
        }
        if let Some(default) = self.column_default(relation, attnum) {
            definition.push_str(&format!(" DEFAULT {default}"));
        }
        Some(definition)
    }

    /// Returns the identity signature of a function: `schema.name(arg types)`.
    ///
    /// The return type is not part of the identity signature.
    pub fn function_signature(&self, oid: Oid) -> Option<String> {
        let function = self.function_by_oid(oid).ok()?;
        let name = quote_ident(&function.name);
        let qualified = match self.namespace_by_oid(function.namespace) {
            Ok(namespace) => format!("{}.{name}", quote_ident(&namespace.name)),
            Err(_) => name,
        };
        let arguments = function
            .arg_types
            .iter()
            .map(|argument| {
                self.type_name(*argument)
                    .unwrap_or_else(|| format!("oid_{}", argument.value()))
            })
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("{qualified}({arguments})"))
    }

    /// Aggregates everything `psql` needs for `\d` into one description.
    ///
    /// Returns `None` when the relation does not exist.
    pub fn describe_relation(&self, oid: Oid) -> Option<RelationDescription> {
        let relation = self.relation_by_oid(oid).ok()?;
        let qualified_name = self.relation_qualified_name(oid)?;
        let owner_name = self
            .role_by_oid(relation.owner)
            .ok()
            .map(|role| role.name.clone());
        let columns = relation
            .visible_attributes()
            .map(|attribute| ColumnDescription {
                attnum: attribute.attnum,
                name: attribute.name.clone(),
                type_name: self
                    .type_name(attribute.type_oid)
                    .unwrap_or_else(|| format!("oid_{}", attribute.type_oid.value())),
                definition: self
                    .column_definition(oid, attribute.attnum)
                    .unwrap_or_default(),
                not_null: attribute.not_null,
                default: self.column_default(oid, attribute.attnum),
                comment: self.catalog_comment(
                    PG_ATTRIBUTE_RELATION,
                    oid,
                    u32::try_from(attribute.attnum).unwrap_or(0),
                ),
            })
            .collect();
        let indexes = self
            .indexes_on(oid)
            .map(|index| IndexDescription {
                oid: index.oid,
                name: index.name.clone(),
                definition: self.indexdef(index.oid).unwrap_or_default(),
            })
            .collect();
        let constraints = self
            .constraints_on(oid)
            .map(|constraint| ConstraintDescription {
                oid: constraint.oid,
                name: constraint.name.clone(),
                definition: self.constraintdef(constraint.oid).unwrap_or_default(),
            })
            .collect();
        Some(RelationDescription {
            oid,
            qualified_name,
            kind: relation.relkind,
            access_method: relation.options.access_method.clone(),
            owner: relation.owner,
            owner_name,
            persistence: relation.persistence,
            columns,
            indexes,
            constraints,
            comment: self.catalog_comment(PG_CLASS_RELATION, oid, 0),
        })
    }

    fn catalog_comment(&self, classoid: Oid, object: Oid, sub_id: u32) -> Option<String> {
        let key = [
            oid_datum(object),
            oid_datum(classoid),
            Datum::Int4(i32::from_ne_bytes(sub_id.to_ne_bytes())),
        ];
        let row = self.aux_row(PG_DESCRIPTION_RELATION, &key).ok()?;
        match row.values.get(3) {
            Some(Datum::Text(text)) => Some(text.clone()),
            _ => None,
        }
    }
}

/// Maps internal catalog type names to their SQL spellings.
fn sql_type_name(name: &str) -> &str {
    match name {
        "int2" => "smallint",
        "int4" => "integer",
        "int8" => "bigint",
        "bool" => "boolean",
        "float4" => "real",
        "float8" => "double precision",
        "bpchar" => "character",
        "varchar" => "character varying",
        "timestamp" => "timestamp without time zone",
        "timestamptz" => "timestamp with time zone",
        "time" => "time without time zone",
        other => other,
    }
}

/// Returns the index access method name, including the built-in B-tree.
fn index_method_name(oid: Oid) -> String {
    if oid == BTREE_AM {
        return "btree".to_owned();
    }
    access_method_name(oid).map_or_else(|| format!("am_{}", oid.value()), str::to_owned)
}
